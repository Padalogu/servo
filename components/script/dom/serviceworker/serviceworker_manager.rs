/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

//! The service worker manager persists the descriptor of any registered service workers.
//! It also stores an active workers map, which holds descriptors of running service workers.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Sender, select, unbounded};
use fonts::FontContext;
use net_traits::{CoreResourceMsg, CustomResponseMediator, ResourceThreads};
use servo_base::generic_channel::{self, GenericCallback, GenericSender, RoutedReceiver};
use servo_base::id::{PipelineId, PipelineNamespace, ServiceWorkerId, ServiceWorkerRegistrationId};
use servo_config::pref;
use servo_constellation_traits::{
    DOMMessage, Job, JobError, JobResult, JobResultValue, JobType, SWManagerSenders, ScopeThings,
    ServiceWorkerAlgorithm, ServiceWorkerAlgorithmResult, ServiceWorkerClientInfo,
    ServiceWorkerManagerFactory, ServiceWorkerManagerMsg, ServiceWorkerMsg,
    ServiceWorkerRegistrationInfo, ServiceWorkerState,
};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::dom::abstractworker::MessageData;
use crate::dom::serviceworkerglobalscope::{
    ServiceWorkerControlMsg, ServiceWorkerGlobalScope, ServiceWorkerScriptMsg,
};
use crate::dom::serviceworkerregistration::longest_prefix_match;
use crate::runtime::script_runtime::ThreadSafeJSContext;

enum Message {
    FromResource(CustomResponseMediator),
    FromConstellation(Box<ServiceWorkerMsg>),
}

/// <https://w3c.github.io/ServiceWorker/#dfn-service-worker>
#[derive(Clone)]
pub(crate) struct ServiceWorker {
    pub(crate) id: ServiceWorkerId,
    pub(crate) script_url: ServoUrl,
    pub(crate) sender: Sender<ServiceWorkerScriptMsg>,
    pub(crate) state: ServiceWorkerState,
    pub(crate) script_bytes: Option<Vec<u8>>,
}

impl ServiceWorker {
    fn new(
        script_url: ServoUrl,
        sender: Sender<ServiceWorkerScriptMsg>,
        id: ServiceWorkerId,
    ) -> ServiceWorker {
        ServiceWorker {
            id,
            script_url,
            sender,
            state: ServiceWorkerState::Parsed,
            script_bytes: None,
        }
    }

    fn forward_dom_message(&self, msg: DOMMessage, source_client: Option<ServiceWorkerClientInfo>) {
        let DOMMessage {
            origin,
            data,
            pipeline_id,
        } = msg;
        let _ = self.sender.send(ServiceWorkerScriptMsg::ClientDOMMessage {
            msg: MessageData {
                origin,
                pipeline_id,
                data: Box::new(data),
            },
            source_client,
        });
    }

    fn send_message(&self, msg: ServiceWorkerScriptMsg) {
        let _ = self.sender.send(msg);
    }
}

struct WorkerThreadHandle {
    control_sender: Sender<ServiceWorkerControlMsg>,
    _join_handle: JoinHandle<()>,
    context: ThreadSafeJSContext,
    closing: Arc<AtomicBool>,
}

impl WorkerThreadHandle {
    fn terminate(&self) {
        let _ = self.control_sender.send(ServiceWorkerControlMsg::Exit);
        self.closing.store(true, Ordering::SeqCst);
        self.context.request_interrupt_callback();
    }
}

impl Drop for WorkerThreadHandle {
    fn drop(&mut self) {
        self.terminate();
    }
}

/// <https://w3c.github.io/ServiceWorker/#service-worker-registration-concept>
struct ServiceWorkerRegistration {
    id: ServiceWorkerRegistrationId,
    scope_url: ServoUrl,
    storage_key: ImmutableOrigin,
    active_worker: Option<ServiceWorker>,
    waiting_worker: Option<ServiceWorker>,
    installing_worker: Option<ServiceWorker>,
    worker_handles: HashMap<ServiceWorkerId, WorkerThreadHandle>,
}

impl ServiceWorkerRegistration {
    pub(crate) fn new(
        scope_url: ServoUrl,
        storage_key: ImmutableOrigin,
    ) -> ServiceWorkerRegistration {
        ServiceWorkerRegistration {
            id: ServiceWorkerRegistrationId::new(),
            scope_url,
            storage_key,
            active_worker: None,
            waiting_worker: None,
            installing_worker: None,
            worker_handles: HashMap::new(),
        }
    }

    fn note_worker_thread(&mut self, worker_id: ServiceWorkerId, handle: WorkerThreadHandle) {
        self.worker_handles.insert(worker_id, handle);
    }

    fn terminate_worker(&mut self, worker_id: ServiceWorkerId) {
        self.worker_handles.remove(&worker_id);
    }

    fn get_newest_worker(&self) -> Option<ServiceWorker> {
        self.installing_worker
            .as_ref()
            .or(self.waiting_worker.as_ref())
            .or(self.active_worker.as_ref())
            .cloned()
    }

    fn info(&self) -> Option<ServiceWorkerRegistrationInfo> {
        let script_url = self.get_newest_worker()?.script_url;
        Some(ServiceWorkerRegistrationInfo {
            id: self.id,
            installing_worker: self.installing_worker.as_ref().map(|w| w.id),
            waiting_worker: self.waiting_worker.as_ref().map(|w| w.id),
            active_worker: self.active_worker.as_ref().map(|w| w.id),
            storage_key: self.storage_key.clone(),
            scope_url: self.scope_url.clone(),
            script_url,
        })
    }
}

struct PendingRegisterJob {
    job: Job,
    worker: ServiceWorker,
}

struct ReadyWaiter {
    op_id: u64,
    client_url: ServoUrl,
    result_handler: GenericCallback<ServiceWorkerAlgorithmResult>,
}

/// A structure managing all registrations and workers for a given origin & partition.
pub struct ServiceWorkerManager {
    is_private: bool,
    container_id: Option<String>,
    origin: ImmutableOrigin,
    registrations: HashMap<ServoUrl, ServiceWorkerRegistration>,
    controlled_clients: HashMap<PipelineId, ServoUrl>,
    pending_register_jobs: HashMap<ServiceWorkerId, PendingRegisterJob>,
    pending_ready_waiters: Vec<ReadyWaiter>,
    skip_waiting_workers: HashSet<ServiceWorkerId>,
    own_sender: GenericSender<ServiceWorkerMsg>,
    constellation_sender: GenericSender<ServiceWorkerManagerMsg>,
    resource_threads: ResourceThreads,
    own_port: RoutedReceiver<ServiceWorkerMsg>,
    resource_receiver: RoutedReceiver<CustomResponseMediator>,
    font_context: Arc<FontContext>,
}

impl ServiceWorkerManager {
    #[allow(clippy::too_many_arguments)]
    fn new(
        is_private: bool,
        container_id: Option<String>,
        origin: ImmutableOrigin,
        own_sender: GenericSender<ServiceWorkerMsg>,
        constellation_sender: GenericSender<ServiceWorkerManagerMsg>,
        resource_threads: ResourceThreads,
        from_constellation_receiver: RoutedReceiver<ServiceWorkerMsg>,
        resource_port: RoutedReceiver<CustomResponseMediator>,
        font_context: Arc<FontContext>,
    ) -> ServiceWorkerManager {
        PipelineNamespace::auto_install();

        ServiceWorkerManager {
            is_private,
            container_id,
            origin,
            registrations: HashMap::new(),
            controlled_clients: HashMap::new(),
            pending_register_jobs: HashMap::new(),
            pending_ready_waiters: Vec::new(),
            skip_waiting_workers: HashSet::new(),
            own_sender,
            constellation_sender,
            resource_threads,
            own_port: from_constellation_receiver,
            resource_receiver: resource_port,
            font_context,
        }
    }

    fn controlled_clients_count(&self, scope_url: &ServoUrl) -> usize {
        self.controlled_clients
            .values()
            .filter(|scope| *scope == scope_url)
            .count()
    }

    pub(crate) fn get_matching_scope(&self, load_url: &ServoUrl) -> Option<ServoUrl> {
        let mut best_scope: Option<&ServoUrl> = None;
        for scope in self.registrations.keys() {
            if longest_prefix_match(scope, load_url) &&
                best_scope.is_none_or(|best| scope.as_str().len() > best.as_str().len())
            {
                best_scope = Some(scope);
            }
        }
        best_scope.cloned()
    }

    fn handle_message(&mut self) {
        while let Ok(message) = self.receive_message() {
            let should_continue = match message {
                Message::FromConstellation(msg) => self.handle_message_from_constellation(*msg),
                Message::FromResource(msg) => self.handle_message_from_resource(msg),
            };
            if !should_continue {
                self.registrations.clear();
                self.pending_register_jobs.clear();
                self.pending_ready_waiters.clear();
                let _ = self
                    .resource_threads
                    .core_thread
                    .send(CoreResourceMsg::RemoveNetworkMediator(self.origin.clone()));
                break;
            }
        }
    }

    fn handle_message_from_resource(&mut self, mediator: CustomResponseMediator) -> bool {
        if serviceworker_enabled() &&
            let Some(scope) = self.get_matching_scope(&mediator.scope_match_url) &&
            let Some(registration) = self.registrations.get(&scope) &&
            let Some(ref worker) = registration.active_worker &&
            matches!(
                worker.state,
                ServiceWorkerState::Activating | ServiceWorkerState::Activated
            )
        {
            worker.send_message(ServiceWorkerScriptMsg::Response(mediator));
            return true;
        }
        let _ = mediator.response_chan.send(None);
        true
    }

    fn receive_message(&mut self) -> generic_channel::ReceiveResult<Message> {
        select! {
            recv(self.own_port) -> result_msg => generic_channel::to_receive_result::<ServiceWorkerMsg>(result_msg).map(|msg| Message::FromConstellation(Box::new(msg))),
            recv(self.resource_receiver) -> result_msg => generic_channel::to_receive_result::<CustomResponseMediator>(result_msg).map(Message::FromResource),
        }
    }

    fn broadcast_registration_state(
        constellation_sender: &GenericSender<ServiceWorkerManagerMsg>,
        is_private: bool,
        container_id: &Option<String>,
        origin: &ImmutableOrigin,
        registration: &ServiceWorkerRegistration,
    ) {
        let Some(script_url) = registration.get_newest_worker().map(|w| w.script_url) else {
            return;
        };
        let _ = constellation_sender.send(ServiceWorkerManagerMsg::UpdateRegistrationState {
            is_private,
            container_id: container_id.clone(),
            registration_id: registration.id,
            scope_url: registration.scope_url.clone(),
            script_url,
            installing_worker: registration.installing_worker.as_ref().map(|w| w.id),
            waiting_worker: registration.waiting_worker.as_ref().map(|w| w.id),
            active_worker: registration.active_worker.as_ref().map(|w| w.id),
            origin: origin.clone(),
        });
    }

    fn update_worker_state(
        constellation_sender: &GenericSender<ServiceWorkerManagerMsg>,
        is_private: bool,
        container_id: &Option<String>,
        worker: &mut ServiceWorker,
        state: ServiceWorkerState,
    ) {
        debug_assert!(!matches!(state, ServiceWorkerState::Parsed));
        worker.state = state.clone();
        let origin = worker.script_url.origin();
        if constellation_sender
            .send(ServiceWorkerManagerMsg::UpdateWorkerState {
                is_private,
                container_id: container_id.clone(),
                worker_id: worker.id,
                state,
                origin,
            })
            .is_err()
        {
            error!("Failed to send UpdateWorkerState message to constellation.");
        }
    }

    fn try_activate(&mut self, scope_url: &ServoUrl) {
        let controlled_count = self.controlled_clients_count(scope_url);
        let worker_to_activate = {
            let Some(registration) = self.registrations.get_mut(scope_url) else {
                return;
            };
            let Some(waiting) = registration.waiting_worker.as_ref() else {
                return;
            };
            let should_activate = registration.active_worker.is_none() ||
                self.skip_waiting_workers.remove(&waiting.id) ||
                controlled_count == 0;
            if !should_activate {
                return;
            }
            if let Some(mut old_active) = registration.active_worker.take() {
                Self::update_worker_state(
                    &self.constellation_sender,
                    self.is_private,
                    &self.container_id,
                    &mut old_active,
                    ServiceWorkerState::Redundant,
                );
                registration.terminate_worker(old_active.id);
            }
            let mut next_active = registration.waiting_worker.take().unwrap();
            Self::update_worker_state(
                &self.constellation_sender,
                self.is_private,
                &self.container_id,
                &mut next_active,
                ServiceWorkerState::Activating,
            );
            registration.active_worker = Some(next_active.clone());
            Self::broadcast_registration_state(
                &self.constellation_sender,
                self.is_private,
                &self.container_id,
                &self.origin,
                registration,
            );
            next_active
        };
        worker_to_activate.send_message(ServiceWorkerScriptMsg::Activate);
    }

    fn resolve_ready_waiters_for_scope(&mut self, scope_url: &ServoUrl) {
        let Some(registration) = self.registrations.get(scope_url) else {
            return;
        };
        let is_activated = registration
            .active_worker
            .as_ref()
            .is_some_and(|w| matches!(w.state, ServiceWorkerState::Activated));
        if !is_activated {
            return;
        }
        let Some(info) = registration.info() else {
            return;
        };
        let waiters = std::mem::take(&mut self.pending_ready_waiters);
        let mut remaining = Vec::new();
        for waiter in waiters {
            if self
                .get_matching_scope(&waiter.client_url)
                .is_some_and(|matched| &matched == scope_url)
            {
                let _ = waiter
                    .result_handler
                    .send(ServiceWorkerAlgorithmResult::Ready(
                        waiter.op_id,
                        info.clone(),
                    ));
            } else {
                remaining.push(waiter);
            }
        }
        self.pending_ready_waiters = remaining;
    }

    fn handle_message_from_constellation(&mut self, msg: ServiceWorkerMsg) -> bool {
        match msg {
            ServiceWorkerMsg::Timeout(_scope) => {},
            ServiceWorkerMsg::ForwardDOMMessage {
                msg,
                scope_url,
                source_client,
            } => {
                if let Some(registration) = self.registrations.get_mut(&scope_url) {
                    if let Some(ref worker) = registration.active_worker {
                        worker.forward_dom_message(msg, source_client);
                    } else if let Some(ref worker) = registration.waiting_worker {
                        worker.forward_dom_message(msg, source_client);
                    } else if let Some(ref worker) = registration.installing_worker {
                        worker.forward_dom_message(msg, source_client);
                    }
                }
            },
            ServiceWorkerMsg::PostMessageToClient {
                target_pipeline_id,
                data,
                source,
                scope_url,
                origin,
            } => {
                let script_url = self
                    .registrations
                    .get(&scope_url)
                    .and_then(|reg| {
                        [
                            &reg.active_worker,
                            &reg.waiting_worker,
                            &reg.installing_worker,
                        ]
                        .into_iter()
                        .flatten()
                        .find(|w| w.id == source)
                        .map(|w| w.script_url.clone())
                        .or_else(|| reg.get_newest_worker().map(|w| w.script_url))
                    })
                    .unwrap_or_else(|| scope_url.clone());
                let _ = self
                    .constellation_sender
                    .send(ServiceWorkerManagerMsg::PostMessageToClient {
                        is_private: self.is_private,
                        container_id: self.container_id.clone(),
                        origin,
                        target_pipeline_id,
                        data,
                        source,
                        scope_url,
                        script_url,
                    });
            },
            ServiceWorkerMsg::MatchAllClients {
                scope_url: _,
                worker_id,
                include_uncontrolled,
                client_type,
                callback,
            } => {
                let _ = self
                    .constellation_sender
                    .send(ServiceWorkerManagerMsg::MatchAllClients {
                        is_private: self.is_private,
                        container_id: self.container_id.clone(),
                        origin: self.origin.clone(),
                        worker_id,
                        include_uncontrolled,
                        client_type,
                        callback,
                    });
            },
            ServiceWorkerMsg::GetClient {
                scope_url: _,
                worker_id: _,
                client_id,
                callback,
            } => {
                let _ = self
                    .constellation_sender
                    .send(ServiceWorkerManagerMsg::GetClient {
                        is_private: self.is_private,
                        container_id: self.container_id.clone(),
                        origin: self.origin.clone(),
                        client_id,
                        callback,
                    });
            },
            ServiceWorkerMsg::HandleAlgorithm(algorithm) => match algorithm {
                ServiceWorkerAlgorithm::StartRegister(job) => {
                    self.handle_register_job(job);
                },
                ServiceWorkerAlgorithm::Unregister(job) => {
                    self.handle_unregister_job(job);
                },
                ServiceWorkerAlgorithm::Update(job) => {
                    self.handle_update_job(job);
                },
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistration {
                    op_id,
                    storage_key,
                    client_url,
                    result_handler,
                } => {
                    self.handle_match_registration(op_id, storage_key, client_url, result_handler);
                },
                ServiceWorkerAlgorithm::GetRegistrations {
                    op_id,
                    storage_key,
                    result_handler,
                } => {
                    let infos: Vec<ServiceWorkerRegistrationInfo> = self
                        .registrations
                        .values()
                        .filter(|reg| reg.storage_key == storage_key)
                        .filter_map(|reg| reg.info())
                        .collect();
                    let _ = result_handler.send(ServiceWorkerAlgorithmResult::GetRegistrations(
                        op_id, infos,
                    ));
                },
                ServiceWorkerAlgorithm::WaitForReady {
                    op_id,
                    storage_key: _,
                    client_url,
                    result_handler,
                } => {
                    if let Some(scope) = self.get_matching_scope(&client_url) &&
                        let Some(reg) = self.registrations.get(&scope) &&
                        reg.active_worker
                            .as_ref()
                            .is_some_and(|w| matches!(w.state, ServiceWorkerState::Activated)) &&
                        let Some(info) = reg.info()
                    {
                        let _ =
                            result_handler.send(ServiceWorkerAlgorithmResult::Ready(op_id, info));
                    } else {
                        self.pending_ready_waiters.push(ReadyWaiter {
                            op_id,
                            client_url,
                            result_handler,
                        });
                    }
                },
                ServiceWorkerAlgorithm::RegisterClientCallback { .. } => {},
            },
            ServiceWorkerMsg::WorkerScriptLoaded {
                scope_url,
                worker_id,
                ok,
                unchanged,
                script_bytes,
                error,
            } => {
                self.handle_worker_script_loaded(
                    scope_url,
                    worker_id,
                    ok,
                    unchanged,
                    script_bytes,
                    error,
                );
            },
            ServiceWorkerMsg::InstallCompleted {
                scope_url,
                worker_id,
                ok,
            } => {
                self.handle_install_completed(scope_url, worker_id, ok);
            },
            ServiceWorkerMsg::ActivateCompleted {
                scope_url,
                worker_id,
                ok,
            } => {
                self.handle_activate_completed(scope_url, worker_id, ok);
            },
            ServiceWorkerMsg::SkipWaiting {
                scope_url,
                worker_id,
            } => {
                self.skip_waiting_workers.insert(worker_id);
                self.try_activate(&scope_url);
            },
            ServiceWorkerMsg::ClaimClients {
                scope_url,
                worker_id,
                callback,
            } => {
                if let Some(registration) = self.registrations.get(&scope_url) &&
                    let Some(ref active) = registration.active_worker &&
                    active.id == worker_id &&
                    matches!(
                        active.state,
                        ServiceWorkerState::Activating | ServiceWorkerState::Activated
                    )
                {
                    let mut callback_slot = Some(callback);
                    let done_cb = GenericCallback::new(move |res: Result<(), _>| {
                        if let Some(cb) = callback_slot.take() {
                            let _ = cb.send(res.is_ok());
                        }
                    })
                    .ok();
                    let _ = self
                        .constellation_sender
                        .send(ServiceWorkerManagerMsg::ControllerChanged {
                            is_private: self.is_private,
                            container_id: self.container_id.clone(),
                            origin: self.origin.clone(),
                            scope_url,
                            script_url: active.script_url.clone(),
                            worker_id,
                            callback: done_cb,
                        });
                } else {
                    let _ = callback.send(false);
                }
            },
            ServiceWorkerMsg::ClientNavigated {
                pipeline_id,
                client_url,
            } => {
                let prev_scope = self.controlled_clients.remove(&pipeline_id);
                if let Some(ref old_scope) = prev_scope &&
                    self.controlled_clients_count(old_scope) == 0
                {
                    self.try_activate(old_scope);
                }
                if let Some(scope_url) = self.get_matching_scope(&client_url) &&
                    let Some(reg) = self.registrations.get(&scope_url) &&
                    let Some(ref active) = reg.active_worker &&
                    matches!(
                        active.state,
                        ServiceWorkerState::Activating | ServiceWorkerState::Activated
                    )
                {
                    self.controlled_clients
                        .insert(pipeline_id, scope_url.clone());
                    let _ = self.constellation_sender.send(
                        ServiceWorkerManagerMsg::ClientControllerAssigned {
                            is_private: self.is_private,
                            container_id: self.container_id.clone(),
                            origin: self.origin.clone(),
                            pipeline_id,
                            scope_url,
                            script_url: active.script_url.clone(),
                            worker_id: active.id,
                        },
                    );
                }
            },
            ServiceWorkerMsg::ClientRemoved { pipeline_id } => {
                if let Some(old_scope) = self.controlled_clients.remove(&pipeline_id) &&
                    self.controlled_clients_count(&old_scope) == 0
                {
                    self.try_activate(&old_scope);
                }
            },
            ServiceWorkerMsg::SyncControlledClients {
                scope_url,
                pipeline_ids,
            } => {
                self.controlled_clients
                    .retain(|_, scope| scope != &scope_url);
                let is_empty = pipeline_ids.is_empty();
                for pid in pipeline_ids {
                    self.controlled_clients.insert(pid, scope_url.clone());
                }
                if is_empty {
                    self.try_activate(&scope_url);
                }
            },
            ServiceWorkerMsg::Exit => return false,
            ServiceWorkerMsg::SetNetworkOnlineState(online) => {
                for registration in self.registrations.values() {
                    for worker in [
                        &registration.active_worker,
                        &registration.waiting_worker,
                        &registration.installing_worker,
                    ] {
                        let Some(worker) = worker else { continue };
                        worker.send_message(ServiceWorkerScriptMsg::SetNetworkOnlineState(online));
                    }
                }
            },
        }
        true
    }

    fn handle_worker_script_loaded(
        &mut self,
        scope_url: ServoUrl,
        worker_id: ServiceWorkerId,
        ok: bool,
        unchanged: bool,
        script_bytes: Option<Vec<u8>>,
        error: Option<JobError>,
    ) {
        let Some(PendingRegisterJob { job, mut worker }) =
            self.pending_register_jobs.remove(&worker_id)
        else {
            return;
        };

        if unchanged {
            let reg_info = if let Some(reg) = self.registrations.get_mut(&scope_url) {
                reg.terminate_worker(worker_id);
                reg.info()
            } else {
                None
            };
            if let Some(info) = reg_info {
                let result_val = if job.job_type == JobType::Update {
                    JobResultValue::Update
                } else {
                    JobResultValue::Register(info)
                };
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.op_id,
                    JobResult::ResolvePromise(result_val),
                ));
            } else {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.op_id,
                    JobResult::RejectPromise(JobError::TypeError),
                ));
            }
            return;
        }

        if !ok {
            let should_remove_reg = if let Some(reg) = self.registrations.get_mut(&scope_url) {
                reg.terminate_worker(worker_id);
                reg.active_worker.is_none() &&
                    reg.waiting_worker.is_none() &&
                    reg.installing_worker.is_none()
            } else {
                false
            };
            if should_remove_reg {
                self.registrations.remove(&scope_url);
            }
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.op_id,
                JobResult::RejectPromise(error.unwrap_or(JobError::TypeError)),
            ));
            return;
        }

        worker.script_bytes = script_bytes;
        Self::update_worker_state(
            &self.constellation_sender,
            self.is_private,
            &self.container_id,
            &mut worker,
            ServiceWorkerState::Installing,
        );
        let is_update = job.job_type == JobType::Update;
        if is_update {
            // Per SW Install algorithm: resolve `registration.update()` first so callers awaiting
            // `await registration.update(); await wait_for_update(...)` observe `updatefound`.
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.op_id,
                JobResult::ResolvePromise(JobResultValue::Update),
            ));
            let Some(registration) = self.registrations.get_mut(&scope_url) else {
                return;
            };
            registration.installing_worker = Some(worker.clone());
            Self::broadcast_registration_state(
                &self.constellation_sender,
                self.is_private,
                &self.container_id,
                &self.origin,
                registration,
            );
        } else {
            let reg_info = {
                let Some(registration) = self.registrations.get_mut(&scope_url) else {
                    let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                        job.op_id,
                        JobResult::RejectPromise(JobError::TypeError),
                    ));
                    return;
                };
                registration.installing_worker = Some(worker.clone());
                Self::broadcast_registration_state(
                    &self.constellation_sender,
                    self.is_private,
                    &self.container_id,
                    &self.origin,
                    registration,
                );
                registration.info()
            };

            if let Some(info) = reg_info {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.op_id,
                    JobResult::ResolvePromise(JobResultValue::Register(info)),
                ));
            } else {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.op_id,
                    JobResult::RejectPromise(JobError::TypeError),
                ));
                return;
            }
        }

        worker.send_message(ServiceWorkerScriptMsg::Install);
    }

    fn handle_install_completed(
        &mut self,
        scope_url: ServoUrl,
        worker_id: ServiceWorkerId,
        ok: bool,
    ) {
        let mut should_try_activate = false;
        let mut should_remove_reg = false;
        if let Some(registration) = self.registrations.get_mut(&scope_url) {
            if registration
                .installing_worker
                .as_ref()
                .is_some_and(|w| w.id == worker_id)
            {
                let mut worker = registration.installing_worker.take().unwrap();
                if ok {
                    Self::update_worker_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        &mut worker,
                        ServiceWorkerState::Installed,
                    );
                    if let Some(mut old_waiting) = registration.waiting_worker.take() {
                        Self::update_worker_state(
                            &self.constellation_sender,
                            self.is_private,
                            &self.container_id,
                            &mut old_waiting,
                            ServiceWorkerState::Redundant,
                        );
                        registration.terminate_worker(old_waiting.id);
                    }
                    registration.waiting_worker = Some(worker);
                    Self::broadcast_registration_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        &self.origin,
                        registration,
                    );
                    should_try_activate = true;
                } else {
                    Self::update_worker_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        &mut worker,
                        ServiceWorkerState::Redundant,
                    );
                    registration.terminate_worker(worker.id);
                    Self::broadcast_registration_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        &self.origin,
                        registration,
                    );
                    should_remove_reg =
                        registration.active_worker.is_none() && registration.waiting_worker.is_none();
                }
            }
        }
        if should_remove_reg {
            self.registrations.remove(&scope_url);
        } else if should_try_activate {
            self.try_activate(&scope_url);
        }
    }

    fn handle_activate_completed(
        &mut self,
        scope_url: ServoUrl,
        worker_id: ServiceWorkerId,
        ok: bool,
    ) {
        let mut activated = false;
        let mut controller_info = None;
        if let Some(registration) = self.registrations.get_mut(&scope_url) {
            if registration
                .active_worker
                .as_ref()
                .is_some_and(|w| w.id == worker_id)
            {
                if ok {
                    let worker = registration.active_worker.as_mut().unwrap();
                    Self::update_worker_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        worker,
                        ServiceWorkerState::Activated,
                    );
                    controller_info = Some((worker.script_url.clone(), worker.id));
                    Self::broadcast_registration_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        &self.origin,
                        registration,
                    );
                    activated = true;
                } else if let Some(mut worker) = registration.active_worker.take() {
                    Self::update_worker_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        &mut worker,
                        ServiceWorkerState::Redundant,
                    );
                    registration.terminate_worker(worker.id);
                    Self::broadcast_registration_state(
                        &self.constellation_sender,
                        self.is_private,
                        &self.container_id,
                        &self.origin,
                        registration,
                    );
                }
            }
        }
        if activated {
            self.resolve_ready_waiters_for_scope(&scope_url);
            if let Some((script_url, id)) = controller_info {
                let _ = self
                    .constellation_sender
                    .send(ServiceWorkerManagerMsg::ControllerChanged {
                        is_private: self.is_private,
                        container_id: self.container_id.clone(),
                        origin: self.origin.clone(),
                        scope_url,
                        script_url,
                        worker_id: id,
                        callback: None,
                    });
            }
        }
    }

    /// <https://w3c.github.io/ServiceWorker/#unregister>
    fn handle_unregister_job(&mut self, job: Job) {
        let removed = self.registrations.remove(&job.scope_url).is_some();
        if removed {
            self.controlled_clients
                .retain(|_, scope| scope != &job.scope_url);
            let _ = self
                .constellation_sender
                .send(ServiceWorkerManagerMsg::ClearScopeControllers {
                    is_private: self.is_private,
                    container_id: self.container_id.clone(),
                    origin: self.origin.clone(),
                    scope_url: job.scope_url.clone(),
                });
        }
        let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
            job.op_id,
            JobResult::ResolvePromise(JobResultValue::Unregister(removed)),
        ));
    }

    /// <https://w3c.github.io/ServiceWorker/#match-service-worker-registration>
    fn handle_match_registration(
        &self,
        op_id: u64,
        storage_key: ImmutableOrigin,
        client_url: ServoUrl,
        result_handler: GenericCallback<ServiceWorkerAlgorithmResult>,
    ) {
        let client_url_string = client_url.as_str();
        let mut matching_scope_string = String::new();
        for (entry_storage_key, entry_scope) in self.registrations.keys().map(|k| (k.origin(), k)) {
            if storage_key == entry_storage_key &&
                client_url_string.starts_with(entry_scope.as_str()) &&
                entry_scope.as_str().len() > matching_scope_string.len()
            {
                matching_scope_string = entry_scope.as_str().to_owned();
            }
        }

        let info = if matching_scope_string.is_empty() {
            None
        } else if let Ok(parsed_scope) = ServoUrl::parse(&matching_scope_string) {
            self.registrations
                .get(&parsed_scope)
                .and_then(|reg| reg.info())
        } else {
            None
        };

        let _ = result_handler.send(
            ServiceWorkerAlgorithmResult::MatchServiceWorkerRegistration(op_id, info),
        );
    }

    /// <https://w3c.github.io/ServiceWorker/#register-algorithm>
    fn handle_register_job(&mut self, job: Job) {
        if !job.script_url.origin().is_potentially_trustworthy() {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.op_id,
                JobResult::RejectPromise(JobError::SecurityError),
            ));
            return;
        }

        if job.script_url.origin() != job.referrer.origin() ||
            job.scope_url.origin() != job.referrer.origin()
        {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.op_id,
                JobResult::RejectPromise(JobError::SecurityError),
            ));
            return;
        }

        if let Some(registration) = self.registrations.get(&job.scope_url) {
            if let Some(newest_worker) = registration.get_newest_worker() &&
                newest_worker.script_url == job.script_url &&
                let Some(info) = registration.info()
            {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.op_id,
                    JobResult::ResolvePromise(JobResultValue::Register(info)),
                ));
                return;
            }
            self.handle_update_job(job);
            return;
        }

        let new_registration =
            ServiceWorkerRegistration::new(job.scope_url.clone(), job.storage_key.clone());
        self.registrations
            .insert(job.scope_url.clone(), new_registration);

        self.handle_update_job(job);
    }

    /// <https://w3c.github.io/ServiceWorker/#update>
    fn handle_update_job(&mut self, job: Job) {
        let Some(registration) = self.registrations.get_mut(&job.scope_url) else {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.op_id,
                JobResult::RejectPromise(JobError::TypeError),
            ));
            return;
        };

        let Some(scope_things) = job.scope_things.clone() else {
            if let Some(info) = registration.info() {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.op_id,
                    JobResult::ResolvePromise(JobResultValue::Register(info)),
                ));
            } else {
                let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                    job.op_id,
                    JobResult::RejectPromise(JobError::TypeError),
                ));
            }
            return;
        };

        let registration_id = registration.id;
        let existing_script_bytes = registration
            .get_newest_worker()
            .filter(|w| w.script_url == job.script_url)
            .and_then(|w| w.script_bytes);
        let Some((new_worker, handle)) = update_serviceworker(
            self.own_sender.clone(),
            job.scope_url.clone(),
            scope_things,
            self.font_context.clone(),
            registration_id,
            existing_script_bytes,
        ) else {
            let _ = job.client.send(ServiceWorkerAlgorithmResult::Job(
                job.op_id,
                JobResult::RejectPromise(JobError::TypeError),
            ));
            return;
        };

        let worker_id = new_worker.id;
        registration.note_worker_thread(worker_id, handle);
        self.pending_register_jobs.insert(
            worker_id,
            PendingRegisterJob {
                job,
                worker: new_worker,
            },
        );
    }
}

/// <https://w3c.github.io/ServiceWorker/#update-algorithm>
fn update_serviceworker(
    own_sender: GenericSender<ServiceWorkerMsg>,
    scope_url: ServoUrl,
    mut scope_things: ScopeThings,
    font_context: Arc<FontContext>,
    registration_id: ServiceWorkerRegistrationId,
    existing_script_bytes: Option<Vec<u8>>,
) -> Option<(ServiceWorker, WorkerThreadHandle)> {
    let (sender, receiver) = unbounded();
    #[cfg(feature = "devtools")]
    let devtools_receiver = {
        use devtools_traits::{DevtoolsPageInfo, ScriptToDevtoolsControlMsg};

        let (devtools_sender, devtools_receiver) = generic_channel::channel().unwrap();

        scope_things.init.from_devtools_sender = Some(devtools_sender);

        if let Some(ref chan) = scope_things.devtools_chan &&
            let Some(ref sender) = scope_things.init.from_devtools_sender
        {
            let page_info = DevtoolsPageInfo {
                title: format!("Service Worker for {}", scope_things.script_url),
                url: scope_things.script_url.clone(),
                is_top_level_global: false,
                is_service_worker: true,
            };
            let _ = chan.send(ScriptToDevtoolsControlMsg::NewGlobal(
                (
                    scope_things.browsing_context_id,
                    scope_things.init.pipeline_id,
                    Some(scope_things.worker_id),
                    scope_things.webview_id,
                ),
                sender.clone(),
                page_info,
            ));
        }

        Some(devtools_receiver)
    };

    #[cfg(not(feature = "devtools"))]
    let devtools_receiver = None;

    let worker_id = ServiceWorkerId::new();

    let (control_sender, control_receiver) = unbounded();
    let (context_sender, context_receiver) = unbounded();
    let closing = Arc::new(AtomicBool::new(false));

    let join_handle = ServiceWorkerGlobalScope::run_serviceworker_scope(
        scope_things.clone(),
        sender.clone(),
        receiver,
        devtools_receiver,
        own_sender,
        scope_url,
        control_receiver,
        context_sender,
        closing.clone(),
        font_context,
        worker_id,
        registration_id,
        existing_script_bytes,
    );

    let context = context_receiver.recv().ok()?;

    Some((
        ServiceWorker::new(scope_things.script_url, sender, worker_id),
        WorkerThreadHandle {
            control_sender,
            _join_handle: join_handle,
            context,
            closing,
        },
    ))
}

impl ServiceWorkerManagerFactory for ServiceWorkerManager {
    fn create(sw_senders: SWManagerSenders, origin: ImmutableOrigin) {
        let Some((resource_chan, resource_port)) = generic_channel::channel() else {
            warn!("Failed to create channel for ServiceWorkerManager");
            return;
        };

        let SWManagerSenders {
            is_private,
            container_id,
            constellation_sender,
            resource_threads,
            own_sender,
            receiver,
            system_font_service_sender,
            paint_api,
        } = sw_senders;

        let from_constellation = receiver.route_preserving_errors();
        let resource_port = resource_port.route_preserving_errors();
        let _ = resource_threads
            .core_thread
            .send(CoreResourceMsg::NetworkMediator(
                resource_chan,
                origin.clone(),
            ));

        let font_context = Arc::new(FontContext::new(
            Arc::new(system_font_service_sender.to_proxy()),
            paint_api,
            resource_threads.clone(),
        ));

        let swmanager_thread = move || {
            ServiceWorkerManager::new(
                is_private,
                container_id,
                origin,
                own_sender,
                constellation_sender,
                resource_threads,
                from_constellation,
                resource_port,
                font_context,
            )
            .handle_message()
        };
        if thread::Builder::new()
            .name("SvcWorkerManager".to_owned())
            .spawn(swmanager_thread)
            .is_err()
        {
            warn!("ServiceWorkerManager thread spawning failed");
        }
    }
}

pub(crate) fn serviceworker_enabled() -> bool {
    pref!(dom_serviceworker_enabled)
}

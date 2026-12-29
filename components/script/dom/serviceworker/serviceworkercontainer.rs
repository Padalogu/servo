/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::default::Default;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use script_bindings::cell::DomRefCell;
use script_bindings::inheritance::Castable;
use script_bindings::reflector::reflect_dom_object;
use servo_base::generic_channel::GenericCallback;
use servo_constellation_traits::{
    Job, JobError, JobResult, JobResultValue, JobType, ScriptToConstellationMessage,
    ServiceWorkerAlgorithm, ServiceWorkerAlgorithmResult, ServiceWorkerRegistrationInfo,
};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::dom::bindings::codegen::Bindings::ServiceWorkerContainerBinding::{
    RegistrationOptions, ServiceWorkerContainerMethods,
};
use crate::dom::bindings::codegen::UnionTypes::WindowProxyOrMessagePortOrServiceWorker;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::bindings::structuredclone;
use crate::dom::event::Event;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::Promise;
use crate::dom::serviceworker::ServiceWorker;
use crate::dom::serviceworkerregistration::ServiceWorkerRegistration;
use crate::dom::types::MessageEvent;
use crate::dom::{RootedPromise, TracedPromise};

/// <https://w3c.github.io/ServiceWorker/#serviceworkercontainer>
#[dom_struct]
pub(crate) struct ServiceWorkerContainer {
    eventtarget: EventTarget,
    controller: MutNullableDom<ServiceWorker>,
    ready_promise: DomRefCell<Option<TracedPromise>>,
    next_op_id: Cell<u64>,

    /// Pending results keyed by operation id for
    /// <https://w3c.github.io/ServiceWorker/#algorithms>
    pending_algorithm_results: DomRefCell<Vec<(u64, TracedPromise)>>,

    /// Handler of algorithm results.
    #[no_trace]
    callback: DomRefCell<Option<GenericCallback<ServiceWorkerAlgorithmResult>>>,
}

impl ServiceWorkerContainer {
    fn new_inherited() -> ServiceWorkerContainer {
        ServiceWorkerContainer {
            eventtarget: EventTarget::new_inherited(),
            controller: Default::default(),
            ready_promise: Default::default(),
            next_op_id: Cell::new(1),
            pending_algorithm_results: Default::default(),
            callback: Default::default(),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<ServiceWorkerContainer> {
        let container = reflect_dom_object(
            cx,
            Box::new(ServiceWorkerContainer::new_inherited()),
            global,
        );
        container.register_client_callback();
        container
    }

    fn ensure_callback(&self) -> GenericCallback<ServiceWorkerAlgorithmResult> {
        if let Some(cb) = self.callback.borrow().as_ref() {
            return cb.clone();
        }

        let global = self.global();
        let response_listener = Trusted::new(self);

        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |message| {
            let response_listener = response_listener.clone();
            let response = match message {
                Ok(inner) => inner,
                Err(err) => {
                    return error!(
                        "Error in Service worker algorithm result handlings {:?}.",
                        err
                    );
                },
            };
            task_source.queue(task!(set_request_result_to_database: move |cx| {
                let container = response_listener.root();
                container.handle_algorithm_result(cx, response)
            }));
        })
        .expect("Could not create callback");

        *self.callback.borrow_mut() = Some(callback.clone());
        callback
    }

    fn register_client_callback(&self) {
        let global = self.global();
        let Some(storage_key) = global.obtain_storage_key() else {
            return;
        };
        let result_handler = self.ensure_callback();
        let _ = global.script_to_constellation_chan().send(
            ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::RegisterClientCallback {
                    storage_key,
                    client_url: global.creation_url(),
                    result_handler,
                },
            ),
        );
    }

    pub(crate) fn set_controller(&self, cx: &mut JSContext, worker: &ServiceWorker) {
        self.controller.set(Some(worker));
        self.upcast::<EventTarget>()
            .fire_event(cx, atom!("controllerchange"));
    }

    fn allocate_op_id(&self) -> u64 {
        let op_id = self.next_op_id.get();
        self.next_op_id.set(op_id.wrapping_add(1).max(1));
        op_id
    }

    fn take_pending_promise(&self, cx: &JSContext, op_id: u64) -> Option<RootedPromise> {
        let mut pending = self.pending_algorithm_results.borrow_mut();
        let idx = pending.iter().position(|(id, _)| *id == op_id)?;
        let (_, promise) = pending.swap_remove(idx);
        Some(promise.root(cx))
    }

    fn registration_from_info(
        &self,
        cx: &mut JSContext,
        info: ServiceWorkerRegistrationInfo,
    ) -> DomRoot<ServiceWorkerRegistration> {
        self.global().get_serviceworker_registration(
            cx,
            &info.script_url,
            &info.scope_url,
            info.id,
            info.installing_worker,
            info.waiting_worker,
            info.active_worker,
        )
    }

    fn handle_job_result(&self, cx: &mut JSContext, result: JobResult, promise: &RootedPromise) {
        match result {
            JobResult::RejectPromise(error) => match error {
                JobError::TypeError => {
                    promise.reject_error(
                        cx,
                        Error::Type(c"Failed to register a ServiceWorker".to_owned()),
                    );
                },
                JobError::SecurityError => {
                    promise.reject_error(cx, Error::Security(None));
                },
            },
            JobResult::ResolvePromise(value) => match value {
                JobResultValue::Unregister(success) => {
                    promise.resolve_native(cx, &success);
                },
                JobResultValue::Update => {
                    promise.resolve_native(cx, &());
                },
                JobResultValue::Register(value) => {
                    let registration = self.registration_from_info(cx, value);
                    promise.resolve_native(cx, &*registration);
                },
            },
        }
    }

    fn handle_match_registration_result(
        &self,
        cx: &mut JSContext,
        registration_info: Option<ServiceWorkerRegistrationInfo>,
        promise: &RootedPromise,
    ) {
        let Some(info) = registration_info else {
            promise.resolve_native(cx, &());
            return;
        };
        let registration = self.registration_from_info(cx, info);
        promise.resolve_native(cx, &*registration);
    }

    fn handle_algorithm_result(&self, cx: &mut JSContext, result: ServiceWorkerAlgorithmResult) {
        match result {
            ServiceWorkerAlgorithmResult::Job(op_id, job_result) => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    return;
                };
                self.handle_job_result(cx, job_result, &promise);
            },
            ServiceWorkerAlgorithmResult::MatchServiceWorkerRegistration(
                op_id,
                registration_info,
            ) => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    return;
                };
                self.handle_match_registration_result(cx, registration_info, &promise);
            },
            ServiceWorkerAlgorithmResult::GetRegistrations(op_id, infos) => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    return;
                };
                let registrations: Vec<DomRoot<ServiceWorkerRegistration>> = infos
                    .into_iter()
                    .map(|info| self.registration_from_info(cx, info))
                    .collect();
                promise.resolve_native(cx, &registrations);
            },
            ServiceWorkerAlgorithmResult::Ready(op_id, info) => {
                let Some(promise) = self.take_pending_promise(cx, op_id) else {
                    return;
                };
                let registration = self.registration_from_info(cx, info);
                promise.resolve_native(cx, &*registration);
            },
            ServiceWorkerAlgorithmResult::MessageFromWorker {
                message,
                source,
                scope_url,
                script_url,
                origin,
            } => {
                let global = self.global();
                let source_sw = global.get_serviceworker(cx, &script_url, &scope_url, source);

                rooted!(&in(cx) let mut message_val = UndefinedValue());
                if let Ok(ports) =
                    structuredclone::read(cx, &global, message, message_val.handle_mut())
                {
                    let source_union =
                        WindowProxyOrMessagePortOrServiceWorker::ServiceWorker(source_sw);
                    let event = MessageEvent::new(
                        cx,
                        &global,
                        atom!("message"),
                        false,
                        false,
                        message_val.handle(),
                        DOMString::from(origin.ascii_serialization()),
                        Some(&source_union),
                        DOMString::new(),
                        ports,
                    );
                    event.upcast::<Event>().fire(cx, self.upcast());
                } else {
                    error!("Failed to deserialize message ports in message from service worker.");
                }
            },
        }
    }

    fn get_or_setup_callback(
        &self,
        promise: &RootedPromise,
    ) -> (u64, GenericCallback<ServiceWorkerAlgorithmResult>) {
        let op_id = self.allocate_op_id();
        self.pending_algorithm_results
            .borrow_mut()
            .push((op_id, promise.to_traced()));
        let callback = self.ensure_callback();
        (op_id, callback)
    }

    /// Continuation for
    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-unregister>
    pub(crate) fn create_and_schedule_unregister_job(
        &self,
        cx: &mut JSContext,
        storage_key: ImmutableOrigin,
        scope: ServoUrl,
        script_url: ServoUrl,
        promise: &RootedPromise,
    ) {
        let global = self.global();
        let (op_id, result_handler) = self.get_or_setup_callback(promise);

        let job = Job::create_job(
            op_id,
            JobType::Unregister,
            scope,
            script_url,
            result_handler,
            global.creation_url(),
            None,
            storage_key,
        );

        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::Unregister(job),
            ))
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(cx, op_id) {
                p.reject_error(
                    cx,
                    Error::Type(c"Failed to unregister a ServiceWorker".to_owned()),
                );
            }
        }
    }

    /// Continuation for
    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerregistration-update>
    pub(crate) fn create_and_schedule_update_job(
        &self,
        cx: &mut JSContext,
        storage_key: ImmutableOrigin,
        scope: ServoUrl,
        script_url: ServoUrl,
        promise: &RootedPromise,
    ) {
        let global = self.global();
        let (op_id, result_handler) = self.get_or_setup_callback(promise);
        let scope_things =
            ServiceWorkerRegistration::create_scope_things(&global, script_url.clone());

        let job = Job::create_job(
            op_id,
            JobType::Update,
            scope,
            script_url,
            result_handler,
            global.creation_url(),
            scope_things,
            storage_key,
        );

        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::Update(job),
            ))
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(cx, op_id) {
                p.reject_error(
                    cx,
                    Error::Type(c"Failed to update a ServiceWorker".to_owned()),
                );
            }
        }
    }
}

impl ServiceWorkerContainerMethods<crate::DomTypeHolder> for ServiceWorkerContainer {
    /// <https://w3c.github.io/ServiceWorker/#service-worker-container-controller-attribute>
    fn GetController(&self) -> Option<DomRoot<ServiceWorker>> {
        self.controller.get()
    }

    /// <https://w3c.github.io/ServiceWorker/#navigator-service-worker-ready>
    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        if let Some(ref existing) = *self.ready_promise.borrow() {
            return existing.root(cx);
        }
        let global = self.global();
        let promise = Promise::new(cx, &global);
        *self.ready_promise.borrow_mut() = Some(promise.to_traced());

        if let Some(storage_key) = global.obtain_storage_key() {
            let (op_id, result_handler) = self.get_or_setup_callback(&promise);
            let _ = global.script_to_constellation_chan().send(
                ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                    ServiceWorkerAlgorithm::WaitForReady {
                        op_id,
                        storage_key,
                        client_url: global.creation_url(),
                        result_handler,
                    },
                ),
            );
        }
        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-register>
    fn Register(
        &self,
        realm: &mut CurrentRealm,
        script_url: USVString,
        options: &RegistrationOptions,
    ) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new_in_realm(realm);
        let USVString(ref script_url) = script_url;

        let api_base_url = global.api_base_url();
        let script_url = match api_base_url.join(script_url) {
            Ok(url) => url,
            Err(_) => {
                promise.reject_error(realm, Error::Type(c"Invalid script URL".to_owned()));
                return promise;
            },
        };

        let scope = match options.scope {
            Some(ref scope) => {
                let USVString(inner_scope) = scope;
                match api_base_url.join(inner_scope) {
                    Ok(url) => url,
                    Err(_) => {
                        promise.reject_error(realm, Error::Type(c"Invalid scope URL".to_owned()));
                        return promise;
                    },
                }
            },
            None => match script_url.join("./") {
                Ok(url) => url,
                Err(_) => {
                    promise.reject_error(realm, Error::Type(c"Invalid default scope URL".to_owned()));
                    return promise;
                },
            },
        };

        match script_url.scheme() {
            "https" | "http" => {},
            _ => {
                promise.reject_error(
                    realm,
                    Error::Type(c"Only secure origins are allowed".to_owned()),
                );
                return promise;
            },
        }
        if script_url.path().to_ascii_lowercase().contains("%2f") ||
            script_url.path().to_ascii_lowercase().contains("%5c")
        {
            promise.reject_error(
                realm,
                Error::Type(c"Script URL contains forbidden characters".to_owned()),
            );
            return promise;
        }

        match scope.scheme() {
            "https" | "http" => {},
            _ => {
                promise.reject_error(
                    realm,
                    Error::Type(c"Only secure origins are allowed".to_owned()),
                );
                return promise;
            },
        }
        if scope.path().to_ascii_lowercase().contains("%2f") ||
            scope.path().to_ascii_lowercase().contains("%5c")
        {
            promise.reject_error(
                realm,
                Error::Type(c"Scope URL contains forbidden characters".to_owned()),
            );
            return promise;
        }

        let Some(scope_things) =
            ServiceWorkerRegistration::create_scope_things(&global, script_url.clone())
        else {
            promise.reject_error(
                realm,
                Error::Security(Some(
                    "Service worker registration requires a Window context".into(),
                )),
            );
            return promise;
        };

        let Some(storage_key) = global.obtain_storage_key() else {
            promise.reject_error(
                realm,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };

        let (op_id, result_handler) = self.get_or_setup_callback(&promise);

        let job = Job::create_job(
            op_id,
            JobType::Register,
            scope,
            script_url,
            result_handler,
            global.creation_url(),
            Some(scope_things),
            storage_key,
        );

        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::StartRegister(job),
            ))
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(realm, op_id) {
                p.reject_error(
                    realm,
                    Error::Type(c"Failed to register a ServiceWorker".to_owned()),
                );
            }
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#navigator-service-worker-getRegistration>
    fn GetRegistration(&self, realm: &mut CurrentRealm, client_url: USVString) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new_in_realm(realm);

        let Some(storage_key) = global.obtain_storage_key() else {
            promise.reject_error(
                realm,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };

        let mut client_url = match global.api_base_url().join(&client_url.0) {
            Ok(url) => url,
            Err(_) => {
                promise.reject_error(realm, Error::Type(c"Failed to parse clientURL".to_owned()));
                return promise;
            },
        };

        client_url.set_fragment(None);

        if &client_url.origin() != global.origin().immutable() {
            promise.reject_error(realm, Error::Security(None));
            return promise;
        }

        let (op_id, result_handler) = self.get_or_setup_callback(&promise);

        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::MatchServiceWorkerRegistration {
                    op_id,
                    client_url,
                    storage_key,
                    result_handler,
                },
            ))
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(realm, op_id) {
                p.reject_error(
                    realm,
                    Error::Type(
                        c"Failed to send MatchServiceWorkerRegistration algorithm".to_owned(),
                    ),
                );
            }
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#navigator-service-worker-getRegistrations>
    fn GetRegistrations(&self, cx: &mut JSContext) -> RootedPromise {
        let global = self.global();
        let promise = Promise::new(cx, &global);

        let Some(storage_key) = global.obtain_storage_key() else {
            promise.reject_error(
                cx,
                Error::Type(c"Failed to obtain a storage key".to_owned()),
            );
            return promise;
        };

        let (op_id, result_handler) = self.get_or_setup_callback(&promise);

        if global
            .script_to_constellation_chan()
            .send(ScriptToConstellationMessage::ServiceWorkerAlgorithm(
                ServiceWorkerAlgorithm::GetRegistrations {
                    op_id,
                    storage_key,
                    result_handler,
                },
            ))
            .is_err()
        {
            if let Some(p) = self.take_pending_promise(cx, op_id) {
                p.reject_error(
                    cx,
                    Error::Type(c"Failed to send GetRegistrations algorithm".to_owned()),
                );
            }
        }

        promise
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-startmessages>
    fn StartMessages(&self) {}

    // <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-oncontrollerchange>
    event_handler!(controllerchange, GetOncontrollerchange, SetOncontrollerchange);

    // <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-onerror>
    event_handler!(error, GetOnerror, SetOnerror);

    // <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-onmessage>
    event_handler!(message, GetOnmessage, SetOnmessage);

    // <https://w3c.github.io/ServiceWorker/#dom-serviceworkercontainer-onmessageerror>
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);
}

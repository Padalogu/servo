/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

#![cfg_attr(crown, allow(crown::jscontext_first_arg))]

use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, after};
#[cfg(feature = "devtools")]
use devtools_traits::DevtoolScriptControlMsg;
use dom_struct::dom_struct;
use fonts::FontContext;
use http::header::{HeaderName, HeaderValue};
use http::{HeaderMap, StatusCode};
use js::context::{JSContext, RawJSContext};
use js::conversions::{ConversionResult, FromJSValConvertible};
use js::jsapi::JS_AddInterruptCallback;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use mime::Mime;
use net_traits::blob_url_store::UrlWithBlobClaim;
use net_traits::request::{
    CacheMode, CredentialsMode, Destination, InsecureRequestsPolicy, ParserMetadata, Referrer,
    RequestBuilder,
};
use net_traits::{CustomResponse, CustomResponseMediator};
use rand::random;
use script_bindings::interfaces::HasOrigin;
use servo_base::generic_channel::{
    GenericCallback, GenericReceiver, GenericSend, GenericSender, RoutedReceiver,
};
use servo_base::id::{PipelineId, ServiceWorkerId, ServiceWorkerRegistrationId, WebViewId};
use servo_config::pref;
use servo_constellation_traits::{
    JobError, ScopeThings, ServiceWorkerClientInfo, ServiceWorkerMsg, StructuredSerializedData,
    WorkerGlobalScopeInit, WorkerScriptLoadOrigin,
};
use servo_url::{MutableOrigin, ServoUrl};
use style::thread_state::{self, ThreadState};

use crate::dom::abstractworker::{MessageData, WorkerScriptMsg};
use crate::dom::abstractworkerglobalscope::{WorkerEventLoopMethods, run_worker_event_loop};
use crate::dom::bindings::codegen::Bindings::ClientBinding::FrameType;
use crate::dom::bindings::codegen::Bindings::ReadableStreamDefaultReaderBinding::ReadableStreamDefaultReaderMethods;
use crate::dom::bindings::codegen::Bindings::RequestBinding::RequestMethods;
use crate::dom::bindings::codegen::Bindings::ResponseBinding::{
    ResponseMethods, ResponseType as DOMResponseType,
};
use crate::dom::bindings::codegen::Bindings::ServiceWorkerGlobalScopeBinding;
use crate::dom::bindings::codegen::Bindings::ServiceWorkerGlobalScopeBinding::ServiceWorkerGlobalScopeMethods;
use crate::dom::bindings::codegen::Bindings::WorkerBinding::WorkerType;
use crate::dom::bindings::codegen::UnionTypes::ClientOrServiceWorkerOrMessagePort;
use crate::dom::bindings::error::{Error, ErrorToJsval};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::bindings::structuredclone;
use crate::dom::bindings::trace::CustomTraceable;
use crate::dom::bindings::utils::define_all_exposed_interfaces;
use crate::dom::client::Client;
use crate::dom::clients::Clients;
use crate::dom::cookiestore::cookiestore::CookieStore;
use crate::dom::csp::Violation;
#[cfg(feature = "devtools")]
use crate::dom::debugger::debuggerglobalscope::DebuggerGlobalScope;
use crate::dom::dedicatedworkerglobalscope::AutoWorkerReset;
use crate::dom::event::Event;
use crate::dom::extendableevent::ExtendableEvent;
use crate::dom::extendablemessageevent::ExtendableMessageEvent;
use crate::dom::fetch::request::Request;
use crate::dom::fetch::response::Response;
use crate::dom::fetchevent::FetchEvent;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, wait_for_all};
use crate::dom::serviceworkerregistration::ServiceWorkerRegistration;
use crate::dom::stream::readablestreamdefaultreader::ReadableStreamDefaultReader;
#[cfg(feature = "webgpu")]
use crate::dom::webgpu::identityhub::IdentityHub;
use crate::dom::windowclient::WindowClient;
use crate::dom::worker::TrustedWorkerAddress;
use crate::dom::workerglobalscope::{
    WorkerDebuggerGlobalScope, WorkerDevtoolsControlMsg, WorkerGlobalScope,
};
use crate::fetch::body::BodyMixin;
use crate::fetch::fetch::{CspViolationsProcessor, load_whole_resource};
use crate::messaging::{CommonScriptMsg, ScriptEventLoopSender};
use crate::realms::enter_auto_realm;
use crate::runtime::script_runtime::{IntroductionType, Runtime, ThreadSafeJSContext};
use crate::dom::htmlscriptelement::SCRIPT_JS_MIMES;
use crate::scripting::fetching_options::ScriptFetchOptions;
use crate::scripting::script_execution::{RethrowErrors, ScriptOptions};
use crate::tasks::task_queue::{QueuedTask, QueuedTaskConversion, TaskQueue};

/// Messages used to control service worker event loop
#[derive(MallocSizeOf)]
pub(crate) enum ServiceWorkerScriptMsg {
    /// Message common to all workers
    CommonWorker(WorkerScriptMsg),
    /// DOM message posted from a client window with live client metadata
    ClientDOMMessage {
        msg: MessageData,
        source_client: Option<ServiceWorkerClientInfo>,
    },
    /// Dispatch `install` ExtendableEvent and report completion to ServiceWorkerManager
    Install,
    /// Dispatch `activate` ExtendableEvent and report completion to ServiceWorkerManager
    Activate,
    /// Message to request a custom response by the service worker
    Response(CustomResponseMediator),
    /// Wake-up call from the task queue.
    WakeUp,
    /// Message to set online state on service worker
    SetNetworkOnlineState(bool),
}

impl QueuedTaskConversion for ServiceWorkerScriptMsg {
    fn pipeline_id(&self) -> Option<PipelineId> {
        None
    }

    fn into_queued_task(self) -> Option<QueuedTask> {
        let script_msg = match self {
            ServiceWorkerScriptMsg::CommonWorker(WorkerScriptMsg::Common(script_msg)) => script_msg,
            _ => return None,
        };
        let (event_category, task, pipeline_id, task_source) = match script_msg {
            CommonScriptMsg::Task(category, boxed, pipeline_id, task_source) => {
                (category, boxed, pipeline_id, task_source)
            },
            _ => return None,
        };
        Some(QueuedTask {
            worker: None,
            event_category,
            task,
            pipeline_id,
            task_source,
        })
    }

    fn from_queued_task(queued_task: QueuedTask) -> Self {
        let script_msg = CommonScriptMsg::Task(
            queued_task.event_category,
            queued_task.task,
            queued_task.pipeline_id,
            queued_task.task_source,
        );
        ServiceWorkerScriptMsg::CommonWorker(WorkerScriptMsg::Common(script_msg))
    }

    fn inactive_msg() -> Self {
        panic!("Workers should never receive messages marked as inactive");
    }

    fn wake_up_msg() -> Self {
        ServiceWorkerScriptMsg::WakeUp
    }

    fn is_wake_up(&self) -> bool {
        matches!(self, ServiceWorkerScriptMsg::WakeUp)
    }
}

/// Messages sent from the owning registration.
pub(crate) enum ServiceWorkerControlMsg {
    /// Shutdown.
    Exit,
}

pub(crate) enum MixedMessage {
    ServiceWorker(ServiceWorkerScriptMsg),
    #[cfg(feature = "devtools")]
    Devtools(DevtoolScriptControlMsg),
    Control(ServiceWorkerControlMsg),
    Timer,
}

struct ServiceWorkerCspProcessor {}

impl CspViolationsProcessor for ServiceWorkerCspProcessor {
    fn process_csp_violations(&self, _cx: &mut JSContext, _violations: Vec<Violation>) {}
}

#[dom_struct]
pub(crate) struct ServiceWorkerGlobalScope {
    workerglobalscope: WorkerGlobalScope,

    #[no_trace]
    task_queue: TaskQueue<ServiceWorkerScriptMsg>,

    own_sender: Sender<ServiceWorkerScriptMsg>,

    #[no_trace]
    time_out_port: Receiver<Instant>,

    #[no_trace]
    swmanager_sender: GenericSender<ServiceWorkerMsg>,

    #[no_trace]
    scope_url: ServoUrl,

    #[no_trace]
    control_receiver: Receiver<ServiceWorkerControlMsg>,

    #[no_trace]
    worker_id: ServiceWorkerId,

    #[no_trace]
    registration_id: ServiceWorkerRegistrationId,

    #[no_trace]
    webview_id: WebViewId,

    clients: MutNullableDom<Clients>,

    registration: MutNullableDom<ServiceWorkerRegistration>,

    cookie_store: MutNullableDom<CookieStore>,
}

impl WorkerEventLoopMethods for ServiceWorkerGlobalScope {
    type WorkerMsg = ServiceWorkerScriptMsg;
    type ControlMsg = ServiceWorkerControlMsg;
    type Event = MixedMessage;

    fn task_queue(&self) -> &TaskQueue<ServiceWorkerScriptMsg> {
        &self.task_queue
    }

    fn handle_event(&self, event: MixedMessage, cx: &mut JSContext) -> bool {
        self.handle_mixed_message(event, cx)
    }

    fn handle_worker_post_event(
        &self,
        _worker: &TrustedWorkerAddress,
    ) -> Option<AutoWorkerReset<'_>> {
        None
    }

    fn from_control_msg(msg: ServiceWorkerControlMsg) -> MixedMessage {
        MixedMessage::Control(msg)
    }

    fn from_worker_msg(msg: ServiceWorkerScriptMsg) -> MixedMessage {
        MixedMessage::ServiceWorker(msg)
    }

    #[cfg(feature = "devtools")]
    fn from_devtools_msg(msg: DevtoolScriptControlMsg) -> MixedMessage {
        MixedMessage::Devtools(msg)
    }

    fn from_timer_msg() -> MixedMessage {
        MixedMessage::Timer
    }

    fn control_receiver(&self) -> &Receiver<ServiceWorkerControlMsg> {
        &self.control_receiver
    }
}

impl ServiceWorkerGlobalScope {
    #[allow(clippy::too_many_arguments)]
    fn new_inherited(
        init: WorkerGlobalScopeInit,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        time_out_port: Receiver<Instant>,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        worker_id: ServiceWorkerId,
        registration_id: ServiceWorkerRegistrationId,
        webview_id: WebViewId,
    ) -> ServiceWorkerGlobalScope {
        ServiceWorkerGlobalScope {
            workerglobalscope: WorkerGlobalScope::new_inherited(
                init,
                DOMString::new(),
                WorkerType::Classic,
                worker_url,
                runtime,
                from_devtools_receiver,
                closing,
                #[cfg(feature = "webgpu")]
                Arc::new(IdentityHub::default()),
                InsecureRequestsPolicy::DoNotUpgrade,
                font_context,
                Some(ScriptEventLoopSender::ServiceWorker(own_sender.clone())),
            ),
            task_queue: TaskQueue::new(receiver),
            own_sender,
            time_out_port,
            swmanager_sender,
            scope_url,
            control_receiver,
            worker_id,
            registration_id,
            webview_id,
            clients: Default::default(),
            registration: Default::default(),
            cookie_store: Default::default(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        init: WorkerGlobalScopeInit,
        worker_url: ServoUrl,
        from_devtools_receiver: Option<RoutedReceiver<WorkerDevtoolsControlMsg>>,
        runtime: Runtime,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        time_out_port: Receiver<Instant>,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        debugger_global: Option<&WorkerDebuggerGlobalScope>,
        worker_id: ServiceWorkerId,
        registration_id: ServiceWorkerRegistrationId,
        webview_id: WebViewId,
        cx: &mut JSContext,
    ) -> DomRoot<ServiceWorkerGlobalScope> {
        let scope = Box::new(ServiceWorkerGlobalScope::new_inherited(
            init,
            worker_url,
            from_devtools_receiver,
            runtime,
            own_sender,
            receiver,
            time_out_port,
            swmanager_sender,
            scope_url,
            control_receiver,
            closing,
            font_context,
            worker_id,
            registration_id,
            webview_id,
        ));
        let scope = ServiceWorkerGlobalScopeBinding::Wrap::<crate::DomTypeHolder>(
            cx,
            &scope.origin(),
            scope,
        );
        #[cfg(feature = "devtools")]
        scope
            .upcast::<WorkerGlobalScope>()
            .init_debugger_global(debugger_global, cx);

        scope
    }

    pub(crate) fn webview_id(&self) -> WebViewId {
        self.webview_id
    }

    pub(crate) fn scope_url(&self) -> &ServoUrl {
        &self.scope_url
    }

    /// <https://w3c.github.io/ServiceWorker/#run-service-worker-algorithm>
    #[expect(unsafe_code)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run_serviceworker_scope(
        scope_things: ScopeThings,
        own_sender: Sender<ServiceWorkerScriptMsg>,
        receiver: Receiver<ServiceWorkerScriptMsg>,
        devtools_receiver: Option<GenericReceiver<WorkerDevtoolsControlMsg>>,
        swmanager_sender: GenericSender<ServiceWorkerMsg>,
        scope_url: ServoUrl,
        control_receiver: Receiver<ServiceWorkerControlMsg>,
        context_sender: Sender<ThreadSafeJSContext>,
        closing: Arc<AtomicBool>,
        font_context: Arc<FontContext>,
        worker_id: ServiceWorkerId,
        registration_id: ServiceWorkerRegistrationId,
        existing_script_bytes: Option<Vec<u8>>,
    ) -> JoinHandle<()> {
        let ScopeThings {
            script_url,
            init,
            worker_load_origin,
            webview_id,
            ..
        } = scope_things;

        let serialized_worker_url = script_url.to_string();
        let origin = scope_url.origin();
        thread::Builder::new()
            .name(format!("SW:{}", script_url.debug_compact()))
            .spawn(move || {
                thread_state::initialize(ThreadState::SCRIPT | ThreadState::IN_WORKER);
                let runtime = Runtime::new(None);
                // SAFETY: We are in a new thread, so this first cx.
                let mut cx = unsafe { runtime.cx() };
                let cx = &mut cx;
                let context_for_interrupt = runtime.thread_safe_js_context();
                let _ = context_sender.send(context_for_interrupt);

                let WorkerScriptLoadOrigin {
                    referrer_url,
                    referrer_policy,
                    pipeline_id,
                } = worker_load_origin;

                #[cfg(feature = "devtools")]
                let debugger_global = DebuggerGlobalScope::new(
                    pipeline_id,
                    init.to_devtools_sender.clone(),
                    init.from_devtools_sender
                        .clone()
                        .expect("Guaranteed by update_serviceworker"),
                    init.mem_profiler_chan.clone(),
                    init.time_profiler_chan.clone(),
                    init.script_to_constellation_chan.clone(),
                    init.script_to_embedder_chan.clone(),
                    init.resource_threads.clone(),
                    init.storage_threads.clone(),
                    #[cfg(feature = "webgpu")]
                    Arc::new(IdentityHub::default()),
                    cx,
                );
                #[cfg(feature = "devtools")]
                debugger_global.execute(cx);

                let sw_lifetime_timeout = pref!(dom_serviceworker_timeout_seconds) as u64;
                let time_out_port = after(Duration::new(sw_lifetime_timeout, 0));

                #[cfg(feature = "devtools")]
                let devtools_mpsc_port =
                    devtools_receiver.map(|receiver| receiver.route_preserving_errors());
                #[cfg(not(feature = "devtools"))]
                let devtools_mpsc_port = None;
                #[cfg(feature = "devtools")]
                let debugger_global_for_scope = Some(&*debugger_global);
                #[cfg(not(feature = "devtools"))]
                let debugger_global_for_scope: Option<&WorkerDebuggerGlobalScope> = None;

                let resource_threads_sender = init.resource_threads.sender();
                #[cfg(feature = "devtools")]
                let devtools_enabled = init.to_devtools_sender.is_some();
                let swmanager_sender_notify = swmanager_sender.clone();
                let scope_url_notify = scope_url.clone();
                let service_worker_global_scope = ServiceWorkerGlobalScope::new(
                    init,
                    script_url.clone(),
                    devtools_mpsc_port,
                    runtime,
                    own_sender,
                    receiver,
                    time_out_port,
                    swmanager_sender,
                    scope_url,
                    control_receiver,
                    closing,
                    font_context,
                    debugger_global_for_scope,
                    worker_id,
                    registration_id,
                    webview_id,
                    cx,
                );

                let worker_global_scope = service_worker_global_scope.upcast::<WorkerGlobalScope>();
                let global_scope = service_worker_global_scope.upcast::<GlobalScope>();

                #[cfg(feature = "devtools")]
                if devtools_enabled {
                    debugger_global.fire_add_debuggee(
                        cx,
                        global_scope,
                        pipeline_id,
                        Some(worker_global_scope.worker_id()),
                    );
                }

                let referrer = referrer_url
                    .map(Referrer::ReferrerUrl)
                    .unwrap_or_else(|| global_scope.get_referrer());

                let mut request = RequestBuilder::new(
                    Some(webview_id),
                    UrlWithBlobClaim::from_url_without_having_claimed_blob(script_url),
                    referrer,
                )
                .destination(Destination::ServiceWorker)
                .credentials_mode(CredentialsMode::Include)
                .parser_metadata(ParserMetadata::NotParserInserted)
                .use_url_credentials(true)
                .pipeline_id(Some(pipeline_id))
                .referrer_policy(referrer_policy)
                .policy_container(global_scope.policy_container())
                .origin(origin);
                if existing_script_bytes.is_some() {
                    request = request.cache_mode(CacheMode::Reload);
                }

                let (url, source) = match load_whole_resource(
                    request,
                    &resource_threads_sender,
                    service_worker_global_scope.upcast(),
                    &ServiceWorkerCspProcessor {},
                    cx,
                ) {
                    Err(_) => {
                        error!("error loading script {}", serialized_worker_url);
                        let _ = swmanager_sender_notify.send(ServiceWorkerMsg::WorkerScriptLoaded {
                            scope_url: scope_url_notify,
                            worker_id,
                            ok: false,
                            unchanged: false,
                            script_bytes: None,
                            error: Some(JobError::TypeError),
                        });
                        global_scope.tear_down();
                        worker_global_scope.clear_js_runtime();
                        return;
                    },
                    Ok((metadata, bytes, _)) => {
                        let valid_mime = metadata.content_type.clone().is_some_and(|ct| {
                            let mime: Mime = ct.into_inner().into();
                            SCRIPT_JS_MIMES.contains(&mime.essence_str())
                        });
                        if !metadata.status.is_success() || !valid_mime {
                            let err = if !valid_mime {
                                JobError::SecurityError
                            } else {
                                JobError::TypeError
                            };
                            let _ =
                                swmanager_sender_notify.send(ServiceWorkerMsg::WorkerScriptLoaded {
                                    scope_url: scope_url_notify,
                                    worker_id,
                                    ok: false,
                                    unchanged: false,
                                    script_bytes: None,
                                    error: Some(err),
                                });
                            global_scope.tear_down();
                            worker_global_scope.clear_js_runtime();
                            return;
                        }
                        (metadata.final_url, bytes)
                    },
                };

                if existing_script_bytes.as_deref() == Some(source.as_slice()) {
                    let _ = swmanager_sender_notify.send(ServiceWorkerMsg::WorkerScriptLoaded {
                        scope_url: scope_url_notify,
                        worker_id,
                        ok: true,
                        unchanged: true,
                        script_bytes: None,
                        error: None,
                    });
                    global_scope.tear_down();
                    worker_global_scope.clear_js_runtime();
                    return;
                }

                unsafe {
                    JS_AddInterruptCallback(cx.raw_cx(), Some(interrupt_callback));
                }

                let eval_ok = {
                    let mut realm = enter_auto_realm(cx, worker_global_scope);
                    let mut realm = realm.current_realm();
                    define_all_exposed_interfaces(&mut realm, global_scope);
                    if pref!(dom_cookiestore_enabled) {
                        let cookie_store = CookieStore::new(&mut realm, global_scope);
                        service_worker_global_scope
                            .cookie_store
                            .set(Some(&cookie_store));
                    }

                    let script = global_scope.create_a_classic_script(
                        &mut realm,
                        String::from_utf8_lossy(&source),
                        url,
                        ScriptOptions::External,
                        ScriptFetchOptions::default_classic_script(),
                        Some(IntroductionType::WORKER),
                        1,
                    );
                    global_scope
                        .run_a_classic_script(&mut realm, script, RethrowErrors::Yes, None)
                        .is_ok()
                };

                let _ = swmanager_sender_notify.send(ServiceWorkerMsg::WorkerScriptLoaded {
                    scope_url: scope_url_notify,
                    worker_id,
                    ok: eval_ok,
                    unchanged: false,
                    script_bytes: eval_ok.then_some(source),
                    error: (!eval_ok).then_some(JobError::TypeError),
                });

                if !eval_ok {
                    global_scope.tear_down();
                    worker_global_scope.clear_js_runtime();
                    return;
                }

                let reporter_name = format!("service-worker-reporter-{}", random::<u64>());
                global_scope.mem_profiler_chan().run_with_memory_reporting(
                    || {
                        while !worker_global_scope.is_closing() &&
                            !service_worker_global_scope.has_timed_out()
                        {
                            run_worker_event_loop(&*service_worker_global_scope, None, cx);
                        }
                    },
                    reporter_name,
                    service_worker_global_scope.event_loop_sender(),
                    CommonScriptMsg::CollectReports,
                );

                global_scope.tear_down();
                worker_global_scope.clear_js_runtime();
            })
            .expect("Thread spawning failed")
    }

    fn handle_mixed_message(&self, msg: MixedMessage, cx: &mut JSContext) -> bool {
        match msg {
            #[cfg(feature = "devtools")]
            MixedMessage::Devtools(msg) => self
                .upcast::<WorkerGlobalScope>()
                .handle_devtools_message(msg, cx),
            MixedMessage::ServiceWorker(msg) => {
                self.handle_script_event(msg, cx);
            },
            MixedMessage::Control(ServiceWorkerControlMsg::Exit) => {
                return false;
            },
            MixedMessage::Timer => {},
        }
        true
    }

    fn has_timed_out(&self) -> bool {
        false
    }

    fn dispatch_lifecycle_event(&self, cx: &mut JSContext, is_install: bool) {
        let scope = self.upcast::<WorkerGlobalScope>();
        let global = scope.upcast::<GlobalScope>();
        let mut realm = enter_auto_realm(cx, scope);
        let cx = &mut realm.current_realm();
        let event_name = if is_install {
            stylo_atoms::Atom::from("install")
        } else {
            atom!("activate")
        };
        let event = ExtendableEvent::new(cx, self, event_name, false, false);
        event.upcast::<Event>().fire(cx, self.upcast());
        event.set_extensions_allowed(false);

        let promises = event.take_extend_lifetime_promises(cx);
        let sw_sender_ok = self.swmanager_sender.clone();
        let scope_url_ok = self.scope_url.clone();
        let worker_id = self.worker_id;

        let sw_sender_err = self.swmanager_sender.clone();
        let scope_url_err = self.scope_url.clone();

        if promises.is_empty() {
            let msg = if is_install {
                ServiceWorkerMsg::InstallCompleted {
                    scope_url: scope_url_ok,
                    worker_id,
                    ok: true,
                }
            } else {
                ServiceWorkerMsg::ActivateCompleted {
                    scope_url: scope_url_ok,
                    worker_id,
                    ok: true,
                }
            };
            let _ = sw_sender_ok.send(msg);
            return;
        }

        let success_steps = Rc::new(move |_cx: &mut JSContext, _results: Vec<HandleValue>| {
            let msg = if is_install {
                ServiceWorkerMsg::InstallCompleted {
                    scope_url: scope_url_ok.clone(),
                    worker_id,
                    ok: true,
                }
            } else {
                ServiceWorkerMsg::ActivateCompleted {
                    scope_url: scope_url_ok.clone(),
                    worker_id,
                    ok: true,
                }
            };
            let _ = sw_sender_ok.send(msg);
        });
        let failure_steps = Rc::new(move |_cx: &mut JSContext, _reason: HandleValue| {
            let msg = if is_install {
                ServiceWorkerMsg::InstallCompleted {
                    scope_url: scope_url_err.clone(),
                    worker_id,
                    ok: false,
                }
            } else {
                ServiceWorkerMsg::ActivateCompleted {
                    scope_url: scope_url_err.clone(),
                    worker_id,
                    ok: false,
                }
            };
            let _ = sw_sender_err.send(msg);
        });
        wait_for_all(cx, global, promises, success_steps, failure_steps);
    }

    fn handle_fetch_event(&self, cx: &mut JSContext, mediator: CustomResponseMediator) {
        let scope = self.upcast::<WorkerGlobalScope>();
        let global = scope.upcast::<GlobalScope>();
        let mut realm = enter_auto_realm(cx, scope);
        let cx = &mut realm.current_realm();

        let request = Request::from_sw_mediator(cx, global, &mediator);
        let aborted = Arc::new(AtomicBool::new(false));
        let active_reader: Arc<Mutex<Option<Trusted<ReadableStreamDefaultReader>>>> =
            Arc::new(Mutex::new(None));

        if let Some(abort_register_chan) = mediator.abort_register_chan.clone() {
            let aborted_cb = aborted.clone();
            let active_reader_cb = active_reader.clone();
            let trusted_signal = Trusted::new(&*request.Signal());
            let task_source = global
                .task_manager()
                .dom_manipulation_task_source()
                .to_sendable();
            if let Ok(cancel_cb) =
                GenericCallback::new(move |msg: Result<Option<Vec<u8>>, _>| {
                    let Ok(serialized_reason) = msg else {
                        return;
                    };
                    if aborted_cb.swap(true, Ordering::AcqRel) {
                        return;
                    }
                    let trusted_signal = trusted_signal.clone();
                    let active_reader_task = active_reader_cb.clone();
                    task_source.queue(task!(sw_abort_fetch: move |cx| {
                        let signal = trusted_signal.root();
                        let signal_global = signal.global();
                        {
                            let mut realm = enter_auto_realm(cx, &*signal_global);
                            let cx = &mut realm.current_realm();
                            rooted!(&in(cx) let mut reason = UndefinedValue());
                            let mut decoded = false;
                            if let Some(ref bytes) = serialized_reason &&
                                let Ok(data) =
                                    postcard::from_bytes::<StructuredSerializedData>(bytes) &&
                                structuredclone::read(
                                    cx,
                                    &signal_global,
                                    data,
                                    reason.handle_mut(),
                                )
                                .is_ok()
                            {
                                decoded = true;
                            }
                            if !decoded {
                                Error::Abort(None).to_jsval(
                                    cx,
                                    &signal_global,
                                    reason.handle_mut(),
                                );
                            }
                            signal.signal_abort(cx, reason.handle());
                        }
                        let pending_reader = active_reader_task
                            .lock()
                            .ok()
                            .and_then(|mut guard| guard.take());
                        if let Some(trusted_reader) = pending_reader {
                            let reader = trusted_reader.root();
                            let reader_global = reader.global();
                            let mut realm = enter_auto_realm(cx, &*reader_global);
                            let cx = &mut realm.current_realm();
                            rooted!(&in(cx) let mut reason = UndefinedValue());
                            Error::Abort(None).to_jsval(cx, &reader_global, reason.handle_mut());
                            let cancel_promise = reader.Cancel(cx, reason.handle());
                            cancel_promise.set_promise_is_handled(cx);
                        }
                    }));
                })
            {
                let _ = abort_register_chan.send(cancel_cb);
            }
        }

        let event = FetchEvent::new(
            cx,
            self,
            atom!("fetch"),
            false,
            true,
            &request,
            DOMString::from(mediator.client_id),
            DOMString::from(mediator.resulting_client_id),
        );
        event.upcast::<Event>().fire(cx, self.upcast());
        event.upcast::<ExtendableEvent>().set_extensions_allowed(false);

        let Some(resp_promise) = event.take_response_promise(cx) else {
            if !aborted.load(Ordering::Acquire) {
                let _ = mediator.response_chan.send(None);
            }
            return;
        };

        let response_chan_ok = mediator.response_chan.clone();
        let response_chan_err = mediator.response_chan;
        let aborted_err = aborted.clone();
        let aborted_ok = aborted;
        let active_reader_ok = active_reader;

        let failure_steps = Rc::new(move |_cx: &mut JSContext, _reason: HandleValue| {
            if aborted_err.load(Ordering::Acquire) {
                return;
            }
            let _ = response_chan_err.send(Some(CustomResponse::network_error()));
        });

        let success_steps = Rc::new(move |cx: &mut JSContext, results: Vec<HandleValue>| {
            if aborted_ok.load(Ordering::Acquire) {
                return;
            }
            let Some(val) = results.into_iter().next() else {
                let _ = response_chan_ok.send(Some(CustomResponse::network_error()));
                return;
            };
            let Ok(ConversionResult::Success(resp)) =
                <DomRoot<Response> as FromJSValConvertible>::from_jsval(cx, val, ())
            else {
                let _ = response_chan_ok.send(Some(CustomResponse::network_error()));
                return;
            };
            if matches!(resp.Type(), DOMResponseType::Error) {
                let _ = response_chan_ok.send(Some(CustomResponse::network_error()));
                return;
            }
            let status = StatusCode::from_u16(resp.Status()).unwrap_or(StatusCode::OK);
            let status_text = String::from_utf8_lossy(&resp.StatusText()).into_owned();
            let mut headers = HeaderMap::new();
            for (name, value) in resp.Headers(cx).sort_and_combine() {
                if let (Ok(hname), Ok(hval)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_bytes(&value),
                ) {
                    headers.append(hname, hval);
                }
            }
            if let Some(stream) = resp.body() {
                let Ok(reader) = stream.acquire_default_reader(cx) else {
                    let _ = response_chan_ok.send(Some(CustomResponse::network_error()));
                    return;
                };
                if let Ok(mut guard) = active_reader_ok.lock() {
                    *guard = Some(Trusted::new(&*reader));
                }
                if aborted_ok.load(Ordering::Acquire) {
                    let _ = active_reader_ok.lock().map(|mut g| g.take());
                    rooted!(&in(cx) let mut reason = UndefinedValue());
                    Error::Abort(None).to_jsval(cx, &reader.global(), reason.handle_mut());
                    let cancel_promise = reader.Cancel(cx, reason.handle());
                    cancel_promise.set_promise_is_handled(cx);
                    return;
                }
                let chan_read_ok = response_chan_ok.clone();
                let chan_read_err = response_chan_ok.clone();
                let aborted_read_ok = aborted_ok.clone();
                let aborted_read_err = aborted_ok.clone();
                let reader_clear_ok = active_reader_ok.clone();
                let reader_clear_err = active_reader_ok.clone();
                reader.read_all_bytes(
                    cx,
                    Rc::new(move |_cx, bytes| {
                        let _ = reader_clear_ok.lock().map(|mut g| g.take());
                        if aborted_read_ok.load(Ordering::Acquire) {
                            return;
                        }
                        let _ = chan_read_ok.send(Some(CustomResponse::new(
                            headers.clone(),
                            (status, status_text.clone()),
                            bytes.to_vec(),
                        )));
                    }),
                    Rc::new(move |_cx, _err| {
                        let _ = reader_clear_err.lock().map(|mut g| g.take());
                        if aborted_read_err.load(Ordering::Acquire) {
                            return;
                        }
                        let _ = chan_read_err.send(Some(CustomResponse::network_error()));
                    }),
                );
            } else {
                let _ = response_chan_ok.send(Some(CustomResponse::new(
                    headers,
                    (status, status_text),
                    Vec::new(),
                )));
            }
        });

        wait_for_all(cx, global, vec![resp_promise], success_steps, failure_steps);
    }

    fn dispatch_client_dom_message(
        &self,
        cx: &mut JSContext,
        msg: MessageData,
        source_client: Option<ServiceWorkerClientInfo>,
    ) {
        let scope = self.upcast::<WorkerGlobalScope>();
        let target = self.upcast();

        let mut realm = enter_auto_realm(cx, scope);
        let cx = &mut realm.current_realm();

        rooted!(&in(cx) let mut message = UndefinedValue());
        let client = if let Some(ref info) = source_client {
            DomRoot::upcast::<Client>(WindowClient::from_info(
                cx,
                scope.upcast(),
                self.swmanager_sender.clone(),
                info,
                self.worker_id,
                self.scope_url.clone(),
            ))
        } else {
            Client::new(
                cx,
                scope.upcast(),
                self.swmanager_sender.clone(),
                msg.pipeline_id,
                msg.pipeline_id.to_string(),
                self.scope_url.clone(),
                FrameType::None,
                self.worker_id,
                self.scope_url.clone(),
            )
        };
        let origin = DOMString::from(msg.origin.ascii_serialization());
        if let Ok(ports) =
            structuredclone::read(cx, scope.upcast(), *msg.data, message.handle_mut())
        {
            ExtendableMessageEvent::dispatch_jsval(
                cx,
                target,
                scope.upcast(),
                message.handle(),
                origin,
                Some(&ClientOrServiceWorkerOrMessagePort::Client(client)),
                ports,
            );
        } else {
            ExtendableMessageEvent::dispatch_error(cx, target, scope.upcast());
        }
    }

    fn handle_script_event(&self, msg: ServiceWorkerScriptMsg, cx: &mut JSContext) {
        use self::ServiceWorkerScriptMsg::*;

        match msg {
            ClientDOMMessage { msg, source_client } => {
                self.dispatch_client_dom_message(cx, msg, source_client);
            },
            CommonWorker(WorkerScriptMsg::DOMMessage(msg)) => {
                self.dispatch_client_dom_message(cx, msg, None);
            },
            CommonWorker(WorkerScriptMsg::Common(msg)) => {
                self.upcast::<WorkerGlobalScope>().process_event(msg, cx);
            },
            Install => {
                self.dispatch_lifecycle_event(cx, true);
            },
            Activate => {
                self.dispatch_lifecycle_event(cx, false);
            },
            Response(mediator) => {
                self.handle_fetch_event(cx, mediator);
            },
            WakeUp => {},
            SetNetworkOnlineState(online) => {
                self.upcast::<WorkerGlobalScope>()
                    .set_network_online_state(online);
            },
        }
    }

    pub(crate) fn event_loop_sender(&self) -> ScriptEventLoopSender {
        ScriptEventLoopSender::ServiceWorker(self.own_sender.clone())
    }
}

#[expect(unsafe_code)]
unsafe extern "C" fn interrupt_callback(cx: *mut RawJSContext) -> bool {
    let mut cx = unsafe { JSContext::from_ptr(std::ptr::NonNull::new(cx).unwrap()) };
    let mut realm = CurrentRealm::assert(&mut cx);

    let global = GlobalScope::from_current_realm(&mut realm);
    let worker =
        DomRoot::downcast::<WorkerGlobalScope>(global).expect("global is not a worker scope");
    assert!(worker.is::<ServiceWorkerGlobalScope>());

    !worker.is_closing()
}

impl ServiceWorkerGlobalScopeMethods<crate::DomTypeHolder> for ServiceWorkerGlobalScope {
    /// <https://w3c.github.io/ServiceWorker/#service-worker-global-scope-clients-attribute>
    fn Clients(&self, cx: &mut JSContext) -> DomRoot<Clients> {
        self.clients.or_init(|| {
            Clients::new(
                cx,
                self.upcast::<GlobalScope>(),
                self.swmanager_sender.clone(),
                self.scope_url.clone(),
                self.worker_id,
            )
        })
    }

    /// <https://w3c.github.io/ServiceWorker/#service-worker-global-scope-registration-attribute>
    fn Registration(&self, cx: &mut JSContext) -> DomRoot<ServiceWorkerRegistration> {
        self.registration.or_init(|| {
            ServiceWorkerRegistration::new(
                cx,
                self.upcast::<GlobalScope>(),
                self.scope_url.clone(),
                self.registration_id,
            )
        })
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-serviceworkerglobalscope-cookiestore>
    fn CookieStore(&self) -> DomRoot<CookieStore> {
        self.cookie_store
            .get()
            .expect("cookieStore initialized before script evaluation")
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-skipwaiting>
    fn SkipWaiting(&self, cx: &mut JSContext) -> RootedPromise {
        let promise = Promise::new(cx, self.upcast::<GlobalScope>());
        let _ = self.swmanager_sender.send(ServiceWorkerMsg::SkipWaiting {
            scope_url: self.scope_url.clone(),
            worker_id: self.worker_id,
        });
        promise.resolve_native(cx, &());
        promise
    }

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-oninstall
    event_handler!(install, GetOninstall, SetOninstall);

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onactivate
    event_handler!(activate, GetOnactivate, SetOnactivate);

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onfetch
    event_handler!(fetch, GetOnfetch, SetOnfetch);

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onmessage
    event_handler!(message, GetOnmessage, SetOnmessage);

    // https://w3c.github.io/ServiceWorker/#dom-serviceworkerglobalscope-onmessageerror
    event_handler!(messageerror, GetOnmessageerror, SetOnmessageerror);
}

impl HasOrigin for ServiceWorkerGlobalScope {
    fn origin(&self) -> MutableOrigin {
        self.upcast::<WorkerGlobalScope>().origin()
    }
}

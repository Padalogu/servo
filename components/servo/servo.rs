/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, Ref, RefCell, RefMut};
use std::cmp::max;
use std::collections::HashMap;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use accesskit::ActionRequest;
use crossbeam_channel::{Receiver, Sender, unbounded};
pub use embedder_traits::*;
use env_logger::Builder as EnvLoggerBuilder;
use fonts::SystemFontService;
#[cfg(all(
    feature = "multiprocess",
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64"),
    not(target_env = "ohos"),
))]
use gaol::sandbox::{ChildSandbox, ChildSandboxMethods};
#[cfg(feature = "multiprocess")]
use ipc_channel::ipc::{self, IpcSender};
use layout::LayoutFactoryImpl;
#[cfg(feature = "multiprocess")]
use layout_api::ScriptThreadFactory;
use log::{Log, Metadata, Record, debug, warn};
use media::{GlApi, NativeDisplay, WindowGLContext};
use net::connector::{
    CnameBlockFilter, clear_dns_cache, clear_tls_certificate_overrides,
    has_tls_certificate_override, set_cname_block_filter, set_cname_test_overrides,
};
use net::embedder::NetToEmbedderMsg;
use net::request_interceptor::{
    FastWebResourceFilter, HttpTraceObserver, set_fast_web_resource_filter,
    set_http_trace_observer,
};
#[cfg(feature = "multiprocess")]
use net::image_cache::ImageCacheFactoryImpl;
use net::protocols::ProtocolRegistry;
use net::resource_thread::{new_container_resource_threads, new_resource_threads};
#[cfg(feature = "multiprocess")]
use net_traits::FetchThread;
use net_traits::ResourceThreads;
use paint::{InitialPaintState, Paint};
pub use paint_api::rendering_context::RenderingContext;
use paint_api::{CrossProcessPaintApi, PaintMessage, PaintProxy, VideoFrameObserver};
use profile::{mem as profile_mem, time as profile_time};
use profile_traits::mem::MemoryReportResult;
#[cfg(feature = "multiprocess")]
use profile_traits::mem::{ProfilerMsg, Reporter};
use profile_traits::{mem, time};
use rustc_hash::FxHashMap;
use script::JSEngineSetup;
#[cfg(feature = "multiprocess")]
use script::ServiceWorkerManager;
#[cfg(feature = "multiprocess")]
use servo_background_hang_monitor::HangMonitorRegister;
use servo_base::generic_channel::{GenericCallback, RoutedReceiver, SendError};
#[cfg(feature = "bluetooth")]
use servo_base::generic_channel::GenericSender;
pub use servo_base::id::WebViewId;
use servo_base::id::{
    EMBEDDER_PIPELINE_NAMESPACE_ID, PIPELINE_NAMESPACE, PipelineId, PipelineNamespace,
};
#[cfg(feature = "bluetooth")]
use servo_bluetooth::BluetoothThreadFactory;
#[cfg(feature = "bluetooth")]
use servo_bluetooth_traits::BluetoothRequest;
use servo_config::opts::{DiagnosticsLoggingOption, Opts};
use servo_config::prefs::{PrefValue, Preferences};
use servo_config::{opts, pref, prefs};
#[cfg(feature = "multiprocess")]
use servo_constellation::UnprivilegedContent;
#[cfg(all(
    feature = "multiprocess",
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64"),
    not(target_env = "ohos"),
))]
use servo_constellation::content_process_sandbox_profile;
use servo_constellation::{
    Constellation, ConstellationToEmbedderMsg, FromEmbedderLogger, InitialConstellationState,
};
#[cfg(feature = "multiprocess")]
use servo_constellation::{FromScriptLogger, NewScriptEventLoopProcessInfo};
use servo_constellation_traits::EmbedderToConstellationMessage;
#[cfg(feature = "multiprocess")]
use servo_constellation_traits::ScriptToConstellationSender;
use servo_geometry::{
    DeviceIndependentIntRect, convert_rect_to_css_pixel, convert_size_to_css_pixel,
};
use servo_media::ServoMedia;
use servo_media::player::context::GlContext;
use servo_wakelock::DefaultWakeLockDelegate;
use storage::{
    new_container_storage_threads, new_ephemeral_container_storage_threads, new_storage_threads,
};
use storage_traits::StorageThreads;
#[cfg(feature = "multiprocess")]
use style::global_style_data::StyleThreadPool;
#[cfg(feature = "webxr")]
use webxr::WebXrRegistry;

use crate::clipboard_delegate::StringRequest;
#[cfg(feature = "gamepad")]
use crate::gamepad_delegate::{GamepadHapticEffectRequest, GamepadHapticEffectRequestType};
use crate::geolocation_delegate::{PositionRequest, PositionWatch};
use crate::javascript_evaluator::JavaScriptEvaluator;
use crate::network_manager::NetworkManager;
use crate::proxies::ConstellationProxy;
use crate::responders::ServoErrorChannel;
use crate::servo_delegate::{DefaultServoDelegate, ServoDelegate, ServoError};
use crate::site_data_manager::{CookieOperationResponse, SiteDataManager};
use crate::webview::{MINIMUM_WEBVIEW_SIZE, WebView, WebViewHandle};
use crate::webview_delegate::{
    AllowOrDenyRequest, AuthenticationRequest, BluetoothDeviceSelectionRequest, EmbedderControl,
    FilePicker, NavigationRequest, PermissionRequest, ProtocolHandlerRegistration,
    WebAuthnCreateRequest, WebAuthnGetRequest, WebAuthnIsUvpaaRequest, WebResourceLoad,
};

#[cfg(all(
    feature = "media-gstreamer",
    not(any(target_os = "android", target_env = "ohos"))
))]
mod media_platform {
    use servo_media_gstreamer::GStreamerBackend;

    use super::ServoMedia;

    #[cfg(any(windows, target_os = "macos"))]
    pub fn init() {
        ServoMedia::init_with_backend(|| {
            use servo_media::BackendInit;

            let mut plugin_dir = std::env::current_exe().unwrap();
            plugin_dir.pop();

            if cfg!(target_os = "macos") {
                plugin_dir.push("lib");
            }

            let plugin_list = crate::gstreamer_plugins::gstreamer_plugins();
            match GStreamerBackend::init_with_plugins(plugin_dir, &plugin_list) {
                Ok(backend) => return backend,
                Err(error) => {
                    log::warn!(
                        "Error initializing GStreamer: {error:?}. \
                        Trying fallback initialization."
                    );
                },
            }

            GStreamerBackend::init()
        });
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    pub fn init() {
        ServoMedia::init::<GStreamerBackend>();
    }
}

#[cfg(target_env = "ohos")]
mod media_platform {
    use servo_media_ohos::OhosBackend;

    use super::ServoMedia;
    pub fn init() {
        ServoMedia::init::<OhosBackend>();
    }
}

#[cfg(all(
    not(target_env = "ohos"),
    not(all(feature = "media-gstreamer", not(target_os = "android")))
))]
mod media_platform {
    use super::ServoMedia;
    pub fn init() {
        ServoMedia::init::<servo_media_dummy::DummyBackend>();
    }
}

#[allow(clippy::enum_variant_names)]
enum Message {
    FromNet(NetToEmbedderMsg),
    FromConstellation(ConstellationToEmbedderMsg),
    FromUnknown(EmbedderMsg),
}

/// Holds a prebuilt `crossbeam_channel::Select` over the crossbeam
/// receivers so our [`spin_event_loop`] loop doesn't rebuild it on every
/// iteration.
///
/// [`spin_event_loop`]: ServoInner::spin_event_loop
struct EmbedderMessageSelector<'a> {
    select: crossbeam_channel::Select<'a>,
    receivers: (
        &'a Receiver<EmbedderMsg>,
        &'a Receiver<NetToEmbedderMsg>,
        &'a Receiver<ConstellationToEmbedderMsg>,
    ),
}

impl<'a> EmbedderMessageSelector<'a> {
    fn new(
        embedder_receiver: &'a Receiver<EmbedderMsg>,
        net_embedder_receiver: &'a Receiver<NetToEmbedderMsg>,
        constellation_embedder_receiver: &'a Receiver<ConstellationToEmbedderMsg>,
    ) -> Self {
        let mut select = crossbeam_channel::Select::new();
        // The order of `.recv()` calls **must** match the order of fields in `receivers`.
        // In `try_recv()` we assume the `select` index matches the order of receivers in the tuple.
        let embedder_index = select.recv(embedder_receiver);
        debug_assert_eq!(embedder_index, 0);
        let net_embedder_index = select.recv(net_embedder_receiver);
        debug_assert_eq!(net_embedder_index, 1);
        let constellation_embedder_index = select.recv(constellation_embedder_receiver);
        debug_assert_eq!(constellation_embedder_index, 2);
        Self {
            select,
            receivers: (
                embedder_receiver,
                net_embedder_receiver,
                constellation_embedder_receiver,
            ),
        }
    }

    #[servo_tracing::instrument(
        level = "debug",
        name = "EmbedderMessageSelector::try_recv_one_message",
        skip_all
    )]
    fn try_recv_one_message(&mut self) -> Option<Message> {
        let operation = self.select.try_select().ok()?;
        let index = operation.index();
        if index == 0 {
            let message = operation.recv(self.receivers.0).ok()?;
            Some(Message::FromUnknown(message))
        } else if index == 1 {
            let message = operation.recv(self.receivers.1).ok()?;
            Some(Message::FromNet(message))
        } else if index == 2 {
            let message = operation.recv(self.receivers.2).ok()?;
            Some(Message::FromConstellation(message))
        } else {
            log::error!("No select operation registered for {index:?}");
            None
        }
    }
}

pub struct PendingHandledInputEvent {
    pub event_id: InputEventId,
    pub webview_id: WebViewId,
}

struct ServoInner {
    delegate: RefCell<Rc<dyn ServoDelegate>>,
    paint: Rc<RefCell<Paint>>,
    constellation_proxy: ConstellationProxy,
    embedder_receiver: Receiver<EmbedderMsg>,
    net_embedder_receiver: Receiver<NetToEmbedderMsg>,
    constellation_embedder_receiver: Receiver<ConstellationToEmbedderMsg>,
    network_manager: Rc<RefCell<NetworkManager>>,
    site_data_manager: SiteDataManager,
    /// A struct that tracks ongoing JavaScript evaluations and is responsible for
    /// calling the callback when the evaluation is complete.
    javascript_evaluator: Rc<RefCell<JavaScriptEvaluator>>,
    /// Tracks whether we are in the process of shutting down, or have shut down.
    /// This is shared with `WebView`s and the `ServoRenderer`.
    shutdown_state: Rc<Cell<ShutdownState>>,
    /// A map  [`WebView`]s that are managed by this [`Servo`] instance. These are stored
    /// as `Weak` references so that the embedding application can control their lifetime.
    /// When accessed, `Servo` will be reponsible for cleaning up the invalid `Weak`
    /// references.
    webviews: RefCell<FxHashMap<WebViewId, Weak<WebViewHandle>>>,
    servo_errors: ServoErrorChannel,
    /// For single-process Servo instances, this field controls the initialization
    /// and deinitialization of the JS Engine. Multiprocess Servo instances have their
    /// own instance that exists in the content process instead.
    _js_engine_setup: Option<JSEngineSetup>,
    /// [`InputEventId`]s that have been handled, but for which the embedder has
    /// not been notified yet.
    pending_handled_input_events: RefCell<Vec<PendingHandledInputEvent>>,
    /// An [`EventLoopWaker`] used to wake up the main embedder event loop.
    event_loop_waker: Box<dyn EventLoopWaker>,
    /// Geolocation watches that have been handed to a GeolocationDelegate grouped by the pipeline
    /// that asked for them.
    geolocation_watches: RefCell<FxHashMap<PipelineId, Vec<GeolocationWatchId>>>,
    /// Tracks whether `LostConnectionWithBackend` has already been reported to the delegate.
    reported_backend_disconnect: Cell<bool>,
    /// Latest per-pipeline modular viewport optimization metrics reported by script threads.
    viewport_metrics: RefCell<FxHashMap<(WebViewId, PipelineId), ViewportOptimizationMetrics>>,
    #[cfg(feature = "multiprocess")]
    prefs_observer_id: Option<u64>,
    /// This thread needs to be joined when exiting to prevent us initializing the RNG
    /// during shutdown, which caused aborts.
    tls_prewarm_thread: Option<JoinHandle<()>>,
}

impl ServoInner {
    fn get_webview_handle(&self, id: WebViewId) -> Option<WebView> {
        self.webviews
            .borrow()
            .get(&id)
            .and_then(WebView::from_weak_handle)
    }

    /// Forget a geolocation watch, returning whether we were still tracking it.
    fn untrack_geolocation_watch(&self, watch_id: &GeolocationWatchId) -> bool {
        let mut watches = self.geolocation_watches.borrow_mut();
        let Some(pipeline_watches) = watches.get_mut(&watch_id.pipeline_id) else {
            return false;
        };
        let Some(index) = pipeline_watches.iter().position(|id| id == watch_id) else {
            return false;
        };
        pipeline_watches.swap_remove(index);
        if pipeline_watches.is_empty() {
            watches.remove(&watch_id.pipeline_id);
        }
        true
    }

    /// Tell the GeolocationDelegate to stop a watch, if we still believe it to be running.
    fn stop_geolocation_watch(&self, watch_id: &GeolocationWatchId) {
        if !self.untrack_geolocation_watch(watch_id) {
            return;
        }
        if let Some(webview) = self.get_webview_handle(watch_id.webview_id) {
            webview
                .geolocation_delegate()
                .stop_watch(webview.clone(), watch_id);
        }
    }

    fn drain_embedder_and_status_messages(&self) {
        let mut selector = EmbedderMessageSelector::new(
            &self.embedder_receiver,
            &self.net_embedder_receiver,
            &self.constellation_embedder_receiver,
        );
        // Only handle incoming embedder messages if `Paint` hasn't already started shutting down.
        while let Some(message) = selector.try_recv_one_message() {
            match message {
                Message::FromUnknown(message) => self.handle_embedder_message(message),
                Message::FromNet(message) => self.handle_net_embedder_message(message),
                Message::FromConstellation(message) => {
                    self.handle_constellation_embedder_message(message)
                },
            }
            if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
                break;
            }
        }
        let pending_handled_input_events =
            std::mem::take(&mut *self.pending_handled_input_events.borrow_mut());
        for PendingHandledInputEvent {
            event_id,
            webview_id,
        } in pending_handled_input_events
        {
            self.paint.borrow_mut().notify_input_event_handled(
                webview_id,
                event_id,
                InputEventResult::DispatchFailed,
            );
            if let Some(webview) = self.get_webview_handle(webview_id) {
                webview.delegate().notify_input_event_handled(
                    webview,
                    event_id,
                    InputEventResult::DispatchFailed,
                );
            }
        }

        if self.constellation_proxy.disconnected() &&
            !self.reported_backend_disconnect.replace(true)
        {
            self.delegate
                .borrow()
                .notify_error(ServoError::LostConnectionWithBackend);
        }
    }

    #[servo_tracing::instrument(level = "debug", skip_all)]
    fn spin_event_loop(&self) -> bool {
        if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
            return false;
        }

        {
            let paint = self.paint.borrow();
            let mut messages = Vec::new();
            while let Ok(message) = paint.receiver().try_recv() {
                match message {
                    Ok(message) => messages.push(message),
                    Err(error) => {
                        warn!("Router deserialization error: {error}. Ignoring this PaintMessage.")
                    },
                }
            }
            paint.handle_messages(messages);
        }

        self.drain_embedder_and_status_messages();

        self.paint.borrow_mut().perform_updates();
        self.resend_accessibility_root_nodes_for_viewport_changes();
        self.send_new_frame_ready_messages();
        self.handle_delegate_errors();
        self.clean_up_destroyed_webview_handles();

        if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
            return false;
        }

        true
    }

    #[servo_tracing::instrument(level = "debug", skip_all)]
    fn spin_embedder_messages_without_paint(&self) -> bool {
        if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
            return false;
        }

        self.drain_embedder_and_status_messages();
        self.handle_delegate_errors();
        self.clean_up_destroyed_webview_handles();

        if self.shutdown_state.get() == ShutdownState::FinishedShuttingDown {
            return false;
        }

        !self.paint.borrow().receiver().is_empty()
    }

    /// Resend the root accessibility node for any [`WebView`] whose viewport geometry changed
    /// post-last-spin (see [`WebView::note_accessibility_viewport_changed()`]). This runs
    /// after `perform_updates` so the paint `RefCell` is no longer borrowed, and our
    /// embedder-facing methods calling into the [`WebViewDelegate`] avoid re-entrant
    /// borrows within the embedder!
    fn resend_accessibility_root_nodes_for_viewport_changes(&self) {
        // Collect handles first so the `webviews` borrow is released before we call into the
        // WebViewDelegate, which the embedder may re-enter.
        let webviews: Vec<WebView> = self
            .webviews
            .borrow()
            .values()
            .filter_map(WebView::from_weak_handle)
            .collect();
        for webview in webviews {
            if webview.take_accessibility_viewport_changed() {
                webview.send_accessibility_root_node();
            }
        }
    }

    fn send_new_frame_ready_messages(&self) {
        let webviews_needing_repaint = self.paint.borrow().webviews_needing_repaint();

        for webview in webviews_needing_repaint
            .iter()
            .filter_map(|webview_id| self.get_webview_handle(*webview_id))
        {
            webview.delegate().notify_new_frame_ready(webview);
        }
    }

    fn handle_delegate_errors(&self) {
        while let Some(error) = self.servo_errors.try_recv() {
            self.delegate.borrow().notify_error(error);
        }
    }

    fn clean_up_destroyed_webview_handles(&self) {
        // Remove any webview handles that have been destroyed and would not be upgradable.
        // Note that `retain` is O(capacity) because it visits empty buckets, so it may be worth
        // calling `shrink_to_fit` at some point to deal with cases where a long-running Servo
        // instance goes from many open webviews to only a few.
        self.webviews
            .borrow_mut()
            .retain(|_webview_id, webview| webview.strong_count() > 0);
    }

    fn finish_shutting_down(&self) {
        debug!("Servo received message that Constellation shutdown is complete");
        self.shutdown_state.set(ShutdownState::FinishedShuttingDown);
        self.paint.borrow_mut().finish_shutting_down();
    }

    fn handle_net_embedder_message(&self, message: NetToEmbedderMsg) {
        match message {
            NetToEmbedderMsg::SelectFiles(control_id, file_picker_request, response_sender) => {
                if file_picker_request.accept_current_paths_for_testing {
                    let _ = response_sender.send(Some(file_picker_request.current_paths));
                    return;
                }
                if let Some(webview) = self.get_webview_handle(control_id.webview_id) {
                    webview.delegate().show_embedder_control(
                        webview,
                        EmbedderControl::FilePicker(FilePicker {
                            id: control_id,
                            file_picker_request,
                            response_sender: Some(response_sender),
                        }),
                    );
                }
            },
            NetToEmbedderMsg::WebResourceRequested(
                webview_id,
                web_resource_request,
                response_sender,
            ) => {
                if let Some(webview) =
                    webview_id.and_then(|webview_id| self.get_webview_handle(webview_id))
                {
                    let web_resource_load = WebResourceLoad::new(
                        web_resource_request,
                        response_sender,
                        self.servo_errors.sender(),
                    );
                    webview
                        .delegate()
                        .load_web_resource(webview, web_resource_load);
                } else {
                    let web_resource_load = WebResourceLoad::new(
                        web_resource_request,
                        response_sender,
                        self.servo_errors.sender(),
                    );
                    self.delegate.borrow().load_web_resource(web_resource_load);
                }
            },
            NetToEmbedderMsg::RequestAuthentication(
                webview_id,
                url,
                for_proxy,
                response_sender,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let authentication_request = AuthenticationRequest::new(
                        url.into_url(),
                        for_proxy,
                        response_sender,
                        self.servo_errors.sender(),
                    );
                    webview
                        .delegate()
                        .request_authentication(webview, authentication_request);
                }
            },
            NetToEmbedderMsg::EmbedderCookieOperationResponseWithCookies(operation_id, cookies) => {
                self.site_data_manager.handle_cookie_response(
                    operation_id,
                    CookieOperationResponse::Cookies(cookies),
                );
            },
            NetToEmbedderMsg::EmbedderCookieOperationResponse(operation_id) => {
                self.site_data_manager
                    .handle_cookie_response(operation_id, CookieOperationResponse::Done);
            },
        }
    }

    fn handle_embedder_message(&self, message: EmbedderMsg) {
        match message {
            EmbedderMsg::Status(webview_id, status_text) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_status_text(status_text);
                }
            },
            EmbedderMsg::ChangePageTitle(webview_id, title) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_page_title(title);
                }
            },
            EmbedderMsg::MoveTo(webview_id, position) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().request_move_to(webview, position);
                }
            },
            EmbedderMsg::ResizeTo(webview_id, size) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .request_resize_to(webview, size.max(MINIMUM_WEBVIEW_SIZE));
                }
            },
            EmbedderMsg::ShowSimpleDialog(webview_id, simple_dialog) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().show_embedder_control(
                        webview,
                        EmbedderControl::SimpleDialog(simple_dialog.into()),
                    );
                }
            },
            EmbedderMsg::AllowProtocolHandlerRequest(
                webview_id,
                registration_update,
                response_sender,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let ProtocolHandlerUpdateRegistration {
                        scheme,
                        url,
                        register_or_unregister,
                    } = registration_update;
                    let protocol_handler_registration = ProtocolHandlerRegistration {
                        scheme,
                        url: url.into_url(),
                        register_or_unregister,
                    };
                    let allow_deny_request = AllowOrDenyRequest::new(
                        response_sender,
                        AllowOrDeny::Deny,
                        self.servo_errors.sender(),
                    );
                    webview.delegate().request_protocol_handler(
                        webview,
                        protocol_handler_registration,
                        allow_deny_request,
                    );
                }
            },
            EmbedderMsg::AllowUnload(webview_id, response_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = AllowOrDenyRequest::new(
                        response_sender,
                        AllowOrDeny::Allow,
                        self.servo_errors.sender(),
                    );
                    webview.delegate().request_unload(webview, request);
                }
            },
            EmbedderMsg::InputEventsHandled(webview_id, event_outcomes) => {
                let webview = self.get_webview_handle(webview_id);
                for InputEventOutcome {
                    id: input_event_id,
                    result,
                } in event_outcomes
                {
                    self.paint.borrow_mut().notify_input_event_handled(
                        webview_id,
                        input_event_id,
                        result,
                    );
                    if let Some(ref webview) = webview {
                        webview.delegate().notify_input_event_handled(
                            webview.clone(),
                            input_event_id,
                            result,
                        );
                    }
                }
            },
            EmbedderMsg::ClearClipboard(webview_id) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.clipboard_delegate().clear(webview);
                }
            },
            EmbedderMsg::GetClipboardText(webview_id, result_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .clipboard_delegate()
                        .get_text(webview, StringRequest::from(result_sender));
                }
            },
            EmbedderMsg::SetClipboardText(webview_id, string) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.clipboard_delegate().set_text(webview, string);
                }
            },
            EmbedderMsg::SetCursor(webview_id, cursor) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_cursor(cursor);
                }
            },
            EmbedderMsg::NewFavicon(webview_id, image) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_favicon(image);
                }
            },
            EmbedderMsg::NotifyLoadStatusChanged(webview_id, load_status) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_load_status(load_status);
                }
            },
            EmbedderMsg::NotifyFullscreenStateChanged(webview_id, fullscreen) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_fullscreen_state_changed(webview, fullscreen);
                }
            },
            EmbedderMsg::GetSelectedBluetoothDevice(webview_id, items, response_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().show_bluetooth_device_dialog(
                        webview,
                        BluetoothDeviceSelectionRequest::new(items, response_sender),
                    );
                }
            },
            EmbedderMsg::PromptPermission(webview_id, requested_feature, response_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let permission_request = PermissionRequest {
                        requested_feature,
                        allow_deny_request: AllowOrDenyRequest::new(
                            response_sender,
                            AllowOrDeny::Deny,
                            self.servo_errors.sender(),
                        ),
                    };
                    webview
                        .delegate()
                        .request_permission(webview, permission_request);
                }
            },
            EmbedderMsg::RequestPermission(webview_id, requested_feature, callback) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let permission_request = PermissionRequest {
                        requested_feature,
                        allow_deny_request: AllowOrDenyRequest::new_from_callback(
                            callback,
                            AllowOrDeny::Deny,
                            self.servo_errors.sender(),
                        ),
                    };
                    webview
                        .delegate()
                        .request_permission(webview, permission_request);
                }
            },
            EmbedderMsg::RequestGeolocationPosition(webview_id, options, result_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.geolocation_delegate().request_position(
                        webview.clone(),
                        PositionRequest::new(result_sender, options),
                    );
                }
            },
            EmbedderMsg::StartGeolocationWatch(watch_id, options, result_sender) => {
                if let Some(webview) = self.get_webview_handle(watch_id.webview_id) {
                    self.geolocation_watches
                        .borrow_mut()
                        .entry(watch_id.pipeline_id)
                        .or_default()
                        .push(watch_id.clone());
                    webview.geolocation_delegate().start_watch(
                        webview.clone(),
                        PositionWatch::new(watch_id, result_sender, options),
                    );
                }
            },
            EmbedderMsg::StopGeolocationWatch(watch_id) => {
                self.stop_geolocation_watch(&watch_id);
            },
            EmbedderMsg::OnDevtoolsStarted(port, token) => match port {
                Ok(port) => self
                    .delegate
                    .borrow()
                    .notify_devtools_server_started(port, token),
                Err(()) => self
                    .delegate
                    .borrow()
                    .notify_error(ServoError::DevtoolsFailedToStart),
            },
            EmbedderMsg::RequestDevtoolsConnection(response_sender) => {
                self.delegate
                    .borrow()
                    .request_devtools_connection(AllowOrDenyRequest::new(
                        response_sender,
                        AllowOrDeny::Deny,
                        self.servo_errors.sender(),
                    ));
            },
            #[cfg(feature = "gamepad")]
            EmbedderMsg::PlayGamepadHapticEffect(
                webview_id,
                gamepad_index,
                gamepad_haptic_effect_type,
                callback,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = GamepadHapticEffectRequest::new(
                        gamepad_index,
                        GamepadHapticEffectRequestType::Play(gamepad_haptic_effect_type),
                        Box::new(move |success| {
                            callback
                                .send(success)
                                .expect("Could not send message via callback")
                        }),
                    );
                    webview
                        .gamepad_delegate()
                        .handle_haptic_effect_request(request);
                }
            },
            #[cfg(feature = "gamepad")]
            EmbedderMsg::StopGamepadHapticEffect(webview_id, gamepad_index, callback) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = GamepadHapticEffectRequest::new(
                        gamepad_index,
                        GamepadHapticEffectRequestType::Stop,
                        Box::new(move |success| {
                            callback
                                .send(success)
                                .expect("Could not send message via callback")
                        }),
                    );
                    webview
                        .gamepad_delegate()
                        .handle_haptic_effect_request(request);
                }
            },
            EmbedderMsg::ShowNotification(webview_id, notification) => {
                match webview_id.and_then(|webview_id| self.get_webview_handle(webview_id)) {
                    Some(webview) => webview.delegate().show_notification(webview, notification),
                    None => self.delegate.borrow().show_notification(notification),
                }
            },
            EmbedderMsg::ShowConsoleApiMessage(webview_id, level, message) => {
                match webview_id.and_then(|webview_id| self.get_webview_handle(webview_id)) {
                    Some(webview) => webview
                        .delegate()
                        .show_console_message(webview, level, message),
                    None => self.delegate.borrow().show_console_message(level, message),
                }
            },
            EmbedderMsg::ShowEmbedderControl(control_id, position, embedder_control_request) => {
                if let Some(webview) = self.get_webview_handle(control_id.webview_id) {
                    webview.show_embedder_control(control_id, position, embedder_control_request);
                }
            },
            EmbedderMsg::HideEmbedderControl(control_id) => {
                if let Some(webview) = self.get_webview_handle(control_id.webview_id) {
                    webview
                        .delegate()
                        .hide_embedder_control(webview, control_id);
                }
            },
            EmbedderMsg::GetWindowRect(webview_id, response_sender) => {
                let window_rect = || {
                    let Some(webview) = self.get_webview_handle(webview_id) else {
                        return DeviceIndependentIntRect::default();
                    };
                    let hidpi_scale_factor = webview.hidpi_scale_factor();
                    let Some(screen_geometry) = webview.delegate().screen_geometry(webview) else {
                        return DeviceIndependentIntRect::default();
                    };

                    convert_rect_to_css_pixel(screen_geometry.window_rect, hidpi_scale_factor)
                };

                if let Err(error) = response_sender.send(window_rect()) {
                    warn!("Failed to respond to GetWindowRect: {error}");
                }
            },
            EmbedderMsg::GetScreenMetrics(webview_id, response_sender) => {
                let screen_metrics = || {
                    let Some(webview) = self.get_webview_handle(webview_id) else {
                        return ScreenMetrics::default();
                    };
                    let hidpi_scale_factor = webview.hidpi_scale_factor();
                    let Some(screen_geometry) = webview.delegate().screen_geometry(webview) else {
                        return ScreenMetrics::default();
                    };

                    ScreenMetrics {
                        screen_size: convert_size_to_css_pixel(
                            screen_geometry.size,
                            hidpi_scale_factor,
                        ),
                        available_size: convert_size_to_css_pixel(
                            screen_geometry.available_size,
                            hidpi_scale_factor,
                        ),
                    }
                };
                if let Err(error) = response_sender.send(screen_metrics()) {
                    warn!("Failed to respond to GetScreenMetrics: {error}");
                }
            },
            EmbedderMsg::AccessibilityTreeUpdate(webview_id, tree_update, epoch) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.process_accessibility_tree_update(tree_update, epoch);
                }
            },
            EmbedderMsg::WebAuthnCreateCredential(webview_id, options, callback) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request =
                        WebAuthnCreateRequest::new(options, callback, self.servo_errors.sender());
                    webview.delegate().request_webauthn_create(webview, request);
                }
            },
            EmbedderMsg::WebAuthnGetAssertion(webview_id, options, callback) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request =
                        WebAuthnGetRequest::new(options, callback, self.servo_errors.sender());
                    webview.delegate().request_webauthn_get(webview, request);
                }
            },
            EmbedderMsg::WebAuthnIsUvpaa(webview_id, callback) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = WebAuthnIsUvpaaRequest::new(callback, self.servo_errors.sender());
                    webview
                        .delegate()
                        .request_webauthn_is_uvpaa(webview, request);
                }
            },
            EmbedderMsg::ViewportOptimizationMetrics(webview_id, pipeline_id, metrics) => {
                self.viewport_metrics
                    .borrow_mut()
                    .insert((webview_id, pipeline_id), metrics);
            },
        }
    }

    fn handle_constellation_embedder_message(&self, message: ConstellationToEmbedderMsg) {
        match message {
            ConstellationToEmbedderMsg::ShutdownComplete => self.finish_shutting_down(),
            ConstellationToEmbedderMsg::AllowNavigationRequest(
                webview_id,
                pipeline_id,
                approval_id,
                servo_url,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    let request = NavigationRequest {
                        url: servo_url.into_url(),
                        pipeline_id,
                        approval_id,
                        constellation_proxy: self.constellation_proxy.clone(),
                        response_sent: false,
                    };
                    webview.delegate().request_navigation(webview, request);
                }
            },
            ConstellationToEmbedderMsg::AllowOpeningWebView(webview_id, response_sender) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.request_create_new(response_sender);
                }
            },
            ConstellationToEmbedderMsg::WebViewClosed(webview_id) => {
                self.viewport_metrics
                    .borrow_mut()
                    .retain(|(wv, _), _| *wv != webview_id);
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.delegate().notify_closed(webview);
                }
            },
            ConstellationToEmbedderMsg::FinishJavaScriptEvaluation(evaluation_id, result) => {
                self.javascript_evaluator
                    .borrow_mut()
                    .finish_evaluation(evaluation_id, result);
            },
            ConstellationToEmbedderMsg::InputEventsHandled(webview_id, event_outcomes) => {
                let webview = self.get_webview_handle(webview_id);
                for InputEventOutcome {
                    id: input_event_id,
                    result,
                } in event_outcomes
                {
                    self.paint.borrow_mut().notify_input_event_handled(
                        webview_id,
                        input_event_id,
                        result,
                    );
                    if let Some(ref webview) = webview {
                        webview.delegate().notify_input_event_handled(
                            webview.clone(),
                            input_event_id,
                            result,
                        );
                    }
                }
            },
            ConstellationToEmbedderMsg::HistoryTraversalComplete(webview_id, traversal_id) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_traversal_complete(webview.clone(), traversal_id);
                }
            },
            ConstellationToEmbedderMsg::HistoryChanged(
                webview_id,
                new_back_forward_list,
                current_list_index,
            ) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview.set_history(new_back_forward_list, current_list_index);
                }
            },
            ConstellationToEmbedderMsg::Panic(webview_id, reason, backtrace) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_crashed(webview, reason, backtrace);
                }
            },
            ConstellationToEmbedderMsg::PipelineExited(pipeline_id) => {
                self.viewport_metrics
                    .borrow_mut()
                    .retain(|(_, pid), _| *pid != pipeline_id);
                let orphaned = self
                    .geolocation_watches
                    .borrow()
                    .get(&pipeline_id)
                    .cloned()
                    .unwrap_or_default();
                for watch_id in orphaned {
                    self.stop_geolocation_watch(&watch_id);
                }
            },
            ConstellationToEmbedderMsg::MediaSessionEvent(webview_id, media_session_event) => {
                if let Some(webview) = self.get_webview_handle(webview_id) {
                    webview
                        .delegate()
                        .notify_media_session_event(webview, media_session_event);
                }
            },
        }
    }
}

impl Drop for ServoInner {
    fn drop(&mut self) {
        #[cfg(feature = "multiprocess")]
        if let Some(id) = self.prefs_observer_id.take() {
            prefs::remove_observer(id);
        }
        self.constellation_proxy
            .send(EmbedderToConstellationMessage::Exit);
        self.shutdown_state.set(ShutdownState::ShuttingDown);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while self.spin_event_loop() {
            if self.constellation_proxy.disconnected() || std::time::Instant::now() >= deadline {
                self.site_data_manager
                    .flush_public_resources_on_abnormal_exit();
                self.finish_shutting_down();
                break;
            }
            std::thread::sleep(Duration::from_micros(500));
        }
        self.paint.borrow().notify_memory_pressure();
        if let Some(join_handle) = self.tls_prewarm_thread.take() {
            let _ = join_handle.join();
        }
    }
}

#[cfg(feature = "devtools")]
type DevtoolsMessage = devtools_traits::DevtoolsControlMsg;

#[cfg(not(feature = "devtools"))]
type DevtoolsMessage = ();

/// An in-process handle to a `Servo` instance. Cloning the handle does not create a new instance
/// of `Servo`.
///
/// A `Servo` instance does everything necessary to render the web, primarily orchestrating the
/// interaction between JavaScript, CSS layout, rendering, and the client window.
///
/// Clients create an event loop to pump messages between the embedding
/// application and various browser components.
#[derive(Clone)]
pub struct Servo(Rc<ServoInner>);

impl Servo {
    #[servo_tracing::instrument(name = "Servo::new", skip(builder))]
    fn new(builder: ServoBuilder) -> Self {
        // Global configuration options, parsed from the command line.
        let opts = builder.opts.map(|opts| *opts).unwrap_or_default();
        opts::initialize_options(opts);
        let opts = opts::get();

        // Set the preferences globally.
        // TODO: It would be better to make these private to a particular Servo instance.
        let preferences = builder.preferences.map(|opts| *opts);
        servo_config::prefs::set(preferences.unwrap_or_default());

        use std::sync::atomic::Ordering;

        style::context::DEFAULT_DISABLE_STYLE_SHARING_CACHE.store(
            !pref!(layout_style_sharing_cache_enabled),
            Ordering::Relaxed,
        );
        style::context::DEFAULT_DUMP_STYLE_STATISTICS.store(
            opts.debug
                .is_enabled(DiagnosticsLoggingOption::StyleStatistics),
            Ordering::Relaxed,
        );

        if !opts.multiprocess {
            media_platform::init();
        }

        // Reserving a namespace to create WebViewId (idempotent across Servo restarts).
        if PIPELINE_NAMESPACE.with(|tls| tls.get().is_none()) {
            PipelineNamespace::install(EMBEDDER_PIPELINE_NAMESPACE_ID);
        }

        // Get both endpoints of a special channel for communication between
        // the client window and `Paint`. This channel is unique because
        // messages to client may need to pump a platform-specific event loop
        // to deliver the message.
        let event_loop_waker = builder.event_loop_waker;
        let wake_lock_provider = builder
            .wake_lock_delegate
            .unwrap_or_else(|| Box::new(DefaultWakeLockDelegate));
        let (paint_proxy, paint_receiver) = create_paint_channel(event_loop_waker.clone());
        let (constellation_proxy, embedder_to_constellation_receiver) = ConstellationProxy::new();
        let (embedder_proxy, embedder_receiver) = create_embedder_channel(event_loop_waker.clone());
        let (net_embedder_proxy, net_embedder_receiver) =
            create_generic_embedder_channel::<NetToEmbedderMsg>(event_loop_waker.clone());
        let (constellation_embedder_proxy, constellation_embedder_receiver) =
            create_generic_embedder_channel::<ConstellationToEmbedderMsg>(event_loop_waker.clone());
        let time_profiler_chan = profile_time::Profiler::create(
            &opts.time_profiling,
            opts.time_profiler_trace_path.clone(),
        );
        let mem_profiler_chan = profile_mem::Profiler::create();

        let mut devtools_sender: Option<Sender<DevtoolsMessage>> = None;
        #[cfg(feature = "devtools")]
        if pref!(devtools_server_enabled) {
            devtools_sender = Some(devtools::start_server(
                embedder_proxy.clone(),
                mem_profiler_chan.clone(),
            ))
        }

        // Important that this call is done in a single-threaded fashion, we
        // can't defer it after `create_constellation` has started.
        let js_engine_setup = if !opts.multiprocess {
            Some(script::init())
        } else {
            None
        };

        // Create the constellation, which maintains the engine pipelines, including script and
        // layout, as well as the navigation context.
        let mut protocols = ProtocolRegistry::with_internal_protocols();
        protocols.merge(builder.protocol_registry);

        // The `Paint` coordinates with the client window to create the final
        // rendered page and display it somewhere.
        let shutdown_state = Rc::new(Cell::new(ShutdownState::NotShuttingDown));
        let paint = Paint::new(InitialPaintState {
            paint_proxy: paint_proxy.clone(),
            receiver: paint_receiver,
            embedder_to_constellation_sender: constellation_proxy.sender(),
            time_profiler_chan: time_profiler_chan.clone(),
            mem_profiler_chan: mem_profiler_chan.clone(),
            shutdown_state: shutdown_state.clone(),
            event_loop_waker: event_loop_waker.clone(),
        });

        let protocols = Arc::new(protocols);
        let (public_resource_threads, private_resource_threads, async_runtime) =
            new_resource_threads(
                devtools_sender.clone(),
                time_profiler_chan.clone(),
                mem_profiler_chan.clone(),
                net_embedder_proxy.clone(),
                opts.config_dir.clone(),
                opts.certificate_path.clone(),
                opts.ignore_certificate_errors,
                protocols.clone(),
            );

        let (private_storage_threads, public_storage_threads) = new_storage_threads(
            mem_profiler_chan.clone(),
            opts.config_dir.clone(),
            opts.temporary_storage,
        );

        create_constellation(
            embedder_to_constellation_receiver,
            &paint.borrow(),
            embedder_proxy,
            net_embedder_proxy,
            constellation_embedder_proxy,
            paint_proxy,
            time_profiler_chan,
            mem_profiler_chan,
            devtools_sender,
            protocols,
            public_resource_threads.clone(),
            private_resource_threads.clone(),
            async_runtime,
            public_storage_threads.clone(),
            private_storage_threads.clone(),
            wake_lock_provider,
        );

        let tls_prewarm_thread = net::connector::prewarm_tls();

        #[cfg(feature = "multiprocess")]
        let prefs_observer_id = if opts::get().multiprocess {
            Some(prefs::add_removable_observer(Box::new(
                constellation_proxy.clone(),
            )))
        } else {
            None
        };

        Servo(Rc::new(ServoInner {
            delegate: RefCell::new(Rc::new(DefaultServoDelegate)),
            paint,
            network_manager: Rc::new(RefCell::new(NetworkManager::new(
                public_resource_threads.clone(),
                private_resource_threads.clone(),
                constellation_proxy.clone(),
            ))),
            site_data_manager: SiteDataManager::new(
                public_resource_threads,
                private_resource_threads,
                public_storage_threads,
                private_storage_threads,
                constellation_proxy.clone(),
            ),
            javascript_evaluator: Rc::new(RefCell::new(JavaScriptEvaluator::new(
                constellation_proxy.clone(),
            ))),
            constellation_proxy,
            embedder_receiver,
            net_embedder_receiver,
            constellation_embedder_receiver,
            shutdown_state,
            webviews: Default::default(),
            servo_errors: ServoErrorChannel::default(),
            _js_engine_setup: js_engine_setup,
            pending_handled_input_events: Default::default(),
            event_loop_waker,
            geolocation_watches: Default::default(),
            reported_backend_disconnect: Cell::new(false),
            viewport_metrics: Default::default(),
            #[cfg(feature = "multiprocess")]
            prefs_observer_id,
            tls_prewarm_thread,
        }))
    }

    pub fn delegate(&self) -> Rc<dyn ServoDelegate> {
        self.0.delegate.borrow().clone()
    }

    pub fn set_delegate(&self, delegate: Rc<dyn ServoDelegate>) {
        *self.0.delegate.borrow_mut() = delegate;
    }

    /// **EXPERIMENTAL:** Intialize GL accelerated media playback. This currently only works on a limited number
    /// of platforms. This should be run *before* creating [`Servo`] and its first [`WebView`].
    pub fn initialize_gl_accelerated_media(display: NativeDisplay, api: GlApi, context: GlContext) {
        WindowGLContext::initialize(display, api, context)
    }

    /// Spin the Servo event loop, which:
    ///
    ///   - Performs updates in `Paint`, such as queued pinch zoom events
    ///   - Runs delegate methods on all `WebView`s and `Servo` itself
    ///   - Maybe update the rendered `Paint` output, but *without* swapping buffers.
    pub fn spin_event_loop(&self) {
        self.0.spin_event_loop();
    }

    /// Registers or clears the global zero-IPC fast-path filter invoked directly by `net::RequestInterceptor`.
    pub fn set_fast_web_resource_filter(&self, filter: Option<FastWebResourceFilter>) {
        set_fast_web_resource_filter(filter);
    }

    /// Registers or clears the global CNAME uncloaking filter invoked during DNS resolution.
    pub fn set_cname_block_filter(&self, filter: Option<CnameBlockFilter>) {
        set_cname_block_filter(filter);
    }

    /// Registers deterministic offline `(original_host, canonical_host)` CNAME overrides for testing.
    pub fn set_cname_test_overrides(&self, overrides: Vec<(String, String)>) {
        set_cname_test_overrides(overrides);
    }

    /// Clears cached DNS resolutions and negative CNAME verdicts.
    pub fn clear_dns_cache(&self) {
        clear_dns_cache();
    }

    /// Returns `true` if `host` currently has an active user-accepted TLS certificate error override.
    pub fn has_tls_certificate_override(&self, host: &str) -> bool {
        has_tls_certificate_override(host)
    }

    /// Clears all active user-accepted TLS certificate error overrides.
    pub fn clear_tls_certificate_overrides(&self) {
        clear_tls_certificate_overrides();
    }

    /// Registers a one-shot embedder sandbox hook invoked inside `run_content_process`
    /// immediately after IPC bootstrap (`unprivileged_content_receiver.recv()` and `prefs::set`),
    /// before `script::init()` and `media_platform::init()`.
    ///
    /// If the hook returns `Err(msg)`, `run_content_process` logs to stderr and terminates
    /// fail-closed with exit code 1.
    #[cfg(feature = "multiprocess")]
    pub fn set_content_process_sandbox_hook(hook: fn() -> Result<(), String>) {
        let _ = CONTENT_PROCESS_SANDBOX_HOOK.set(hook);
    }

    /// Registers or clears the global HTTP trace observer invoked by `net::http_loader`.
    pub fn set_http_trace_observer(&self, observer: Option<HttpTraceObserver>) {
        set_http_trace_observer(observer);
    }

    /// Registers or clears a live raw video frame observer on `Paint` (used by Picture-in-Picture).
    pub fn set_video_frame_observer(&self, observer: Option<VideoFrameObserver>) {
        self.0.paint.borrow().set_video_frame_observer(observer);
    }

    /// Drains embedder, net, and constellation messages without running `Paint` updates or GL compositing.
    ///
    /// Returns `true` if `Paint` has queued messages needing a full [`Self::spin_event_loop`] pass.
    pub fn spin_embedder_messages_without_paint(&self) -> bool {
        self.0.spin_embedder_messages_without_paint()
    }

    pub fn setup_logging(&self) {
        let constellation_chan = self.0.constellation_proxy.sender();
        let env = env_logger::Env::default();
        let env_logger = EnvLoggerBuilder::from_env(env).build();
        let con_logger = FromEmbedderLogger::new(constellation_chan);

        let filter = max(env_logger.filter(), con_logger.filter());
        let logger = BothLogger(env_logger, con_logger);

        log::set_boxed_logger(Box::new(logger)).expect("Failed to set logger.");
        log::set_max_level(filter);
    }

    pub fn create_memory_report(&self, snd: GenericCallback<MemoryReportResult>) {
        self.0
            .constellation_proxy
            .send(EmbedderToConstellationMessage::CreateMemoryReport(snd));
    }

    pub fn execute_webdriver_command(&self, command: WebDriverCommandMsg) {
        self.0
            .constellation_proxy
            .send(EmbedderToConstellationMessage::WebDriverCommand(command));
    }

    pub fn set_preference(&self, name: &str, value: PrefValue) {
        let mut preferences = prefs::get().clone();
        preferences.set_value(name, value);
        prefs::set(preferences);
    }

    pub fn set_viewport_optimization_preferences(
        &self,
        enabled: bool,
        preload_margin: f64,
        directional_bias: f64,
        exit_hysteresis: f64,
    ) {
        let mut preferences = prefs::get().clone();
        preferences.viewport_optimization_enabled = enabled;
        preferences.viewport_optimization_preload_margin = preload_margin;
        preferences.viewport_optimization_directional_bias = directional_bias;
        preferences.viewport_optimization_exit_hysteresis = exit_hysteresis;
        prefs::set(preferences);
        if !opts::get().multiprocess {
            self.0.constellation_proxy.send(
                EmbedderToConstellationMessage::PreferencesUpdated(vec![
                    ("viewport_optimization_enabled", PrefValue::Bool(enabled)),
                    (
                        "viewport_optimization_preload_margin",
                        PrefValue::Float(preload_margin),
                    ),
                    (
                        "viewport_optimization_directional_bias",
                        PrefValue::Float(directional_bias),
                    ),
                    (
                        "viewport_optimization_exit_hysteresis",
                        PrefValue::Float(exit_hysteresis),
                    ),
                ]),
            );
        }
    }

    pub fn viewport_optimization_metrics(&self) -> ViewportOptimizationMetrics {
        let mut total = ViewportOptimizationMetrics::default();
        for metrics in self.0.viewport_metrics.borrow().values() {
            total.accumulate(metrics);
        }
        total
    }

    pub fn viewport_optimization_metrics_for_webview(
        &self,
        webview_id: WebViewId,
    ) -> ViewportOptimizationMetrics {
        let mut total = ViewportOptimizationMetrics::default();
        for ((wv, _), metrics) in self.0.viewport_metrics.borrow().iter() {
            if *wv == webview_id {
                total.accumulate(metrics);
            }
        }
        total
    }

    pub fn network_manager<'a>(&'a self) -> Ref<'a, NetworkManager> {
        self.0.network_manager.borrow()
    }

    pub fn site_data_manager(&self) -> &SiteDataManager {
        &self.0.site_data_manager
    }

    /// Clears all cookies, web storage, cache storage, service workers, HTTP cache, and on-disk
    /// storage for the given isolated container identifier.
    pub fn clear_container_data(&self, container_id: &str) {
        if container_id.is_empty() ||
            self.0.shutdown_state.get() != ShutdownState::NotShuttingDown
        {
            return;
        }
        self.0
            .constellation_proxy
            .send(EmbedderToConstellationMessage::ClearContainerData(
                container_id.to_owned(),
            ));
    }

    /// Returns a map from each active [`WebViewId`] to the OS process ID (PID) hosting its
    /// top-level script event loop (for real `/proc/<pid>` RSS/PSS telemetry).
    pub fn webview_process_pids(&self) -> HashMap<WebViewId, u32> {
        if self.0.shutdown_state.get() != ShutdownState::NotShuttingDown ||
            self.0.constellation_proxy.disconnected()
        {
            return HashMap::new();
        }
        let Some((sender, receiver)) = servo_base::generic_channel::channel() else {
            return HashMap::new();
        };
        self.0
            .constellation_proxy
            .send(EmbedderToConstellationMessage::GetWebViewProcessPids(
                sender,
            ));
        match receiver.recv() {
            Ok(entries) => entries.into_iter().collect(),
            Err(_) => HashMap::new(),
        }
    }

    pub fn notify_memory_pressure(&self, clear_http_cache: bool) {
        if self.0.shutdown_state.get() != ShutdownState::NotShuttingDown {
            return;
        }
        if clear_http_cache {
            self.network_manager().clear_cache();
        }
        self.0
            .constellation_proxy
            .send(EmbedderToConstellationMessage::MemoryPressure);
        self.paint().notify_memory_pressure();
    }

    /// When an [`ActionRequest`] is received from AccessKit, forward it to the appropriate document
    /// to fulfill the action in the request.
    ///
    /// For example, if an AccessKit adapter sends a request for an [`accesskit::Action::Click`]
    /// with a particular [`accesskit::TreeId`] and [`accesskit::NodeId`], determine which document
    /// contains the tree matching the [`accesskit::TreeId`] and forward the [`ActionRequest`]
    /// there, so that it can find the appropriate node to take the click action on.
    pub fn forward_accessibility_action(&self, action_request: ActionRequest) {
        self.0.constellation_proxy.send(
            EmbedderToConstellationMessage::ForwardAccessibilityAction(action_request),
        );
    }

    pub(crate) fn paint<'a>(&'a self) -> Ref<'a, Paint> {
        self.0.paint.borrow()
    }

    pub(crate) fn paint_mut<'a>(&'a self) -> RefMut<'a, Paint> {
        self.0.paint.borrow_mut()
    }

    pub(crate) fn event_loop_waker(&self) -> &dyn EventLoopWaker {
        &*self.0.event_loop_waker
    }

    pub(crate) fn webviews_mut<'a>(
        &'a self,
    ) -> RefMut<'a, FxHashMap<WebViewId, Weak<WebViewHandle>>> {
        self.0.webviews.borrow_mut()
    }

    pub(crate) fn constellation_proxy(&self) -> &ConstellationProxy {
        &self.0.constellation_proxy
    }

    pub(crate) fn javascript_evaluator_mut<'a>(&'a self) -> RefMut<'a, JavaScriptEvaluator> {
        self.0.javascript_evaluator.borrow_mut()
    }

    pub(crate) fn add_pending_handled_input_event(&self, residue_event: PendingHandledInputEvent) {
        self.0
            .pending_handled_input_events
            .borrow_mut()
            .push(residue_event);
    }

    #[cfg(feature = "webxr")]
    /// Registers a [`WebXrRegistry`]
    pub fn register_webxr_registry(&self, registry: Box<dyn WebXrRegistry>) {
        self.0.paint.borrow().register_webxr_registry(registry);
    }
}

fn create_embedder_channel(
    event_loop_waker: Box<dyn EventLoopWaker>,
) -> (EmbedderProxy, Receiver<EmbedderMsg>) {
    let (sender, receiver) = unbounded();
    (
        EmbedderProxy {
            sender,
            event_loop_waker,
        },
        receiver,
    )
}

fn create_generic_embedder_channel<T>(
    event_loop_waker: Box<dyn EventLoopWaker>,
) -> (GenericEmbedderProxy<T>, Receiver<T>) {
    let (sender, receiver) = unbounded();
    (
        GenericEmbedderProxy {
            sender,
            event_loop_waker,
        },
        receiver,
    )
}

fn create_paint_channel(
    event_loop_waker: Box<dyn EventLoopWaker>,
) -> (PaintProxy, RoutedReceiver<PaintMessage>) {
    let (sender, receiver) = unbounded();
    let sender_clone = sender.clone();
    let event_loop_waker_clone = event_loop_waker.clone();
    // This callback is equivalent to `PaintProxy::send`
    let result_callback = move |msg: Result<PaintMessage, SendError>| {
        if let Err(err) = sender_clone.send(msg) {
            warn!("Failed to send response ({:?}).", err);
        }
        event_loop_waker_clone.wake();
    };

    let generic_callback =
        GenericCallback::new(result_callback).expect("Failed to create callback");
    let cross_process_paint_api = CrossProcessPaintApi::new(generic_callback);
    let paint_proxy = PaintProxy {
        sender,
        cross_process_paint_api,
        event_loop_waker,
    };

    (paint_proxy, receiver)
}

#[expect(clippy::too_many_arguments)]
fn create_constellation(
    embedder_to_constellation_receiver: Receiver<EmbedderToConstellationMessage>,
    paint: &Paint,
    embedder_proxy: EmbedderProxy,
    net_embedder_proxy: GenericEmbedderProxy<NetToEmbedderMsg>,
    constellation_to_embedder_proxy: GenericEmbedderProxy<ConstellationToEmbedderMsg>,
    paint_proxy: PaintProxy,
    time_profiler_chan: time::ProfilerChan,
    mem_profiler_chan: mem::ProfilerChan,
    devtools_sender: Option<Sender<DevtoolsMessage>>,
    protocols: Arc<ProtocolRegistry>,
    public_resource_threads: ResourceThreads,
    private_resource_threads: ResourceThreads,
    async_runtime: Box<dyn net_traits::AsyncRuntime>,
    public_storage_threads: StorageThreads,
    private_storage_threads: StorageThreads,
    wake_lock_provider: Box<dyn embedder_traits::WakeLockDelegate>,
) {
    // Global configuration options, parsed from the command line.
    let opts = opts::get();

    #[cfg(feature = "bluetooth")]
    let bluetooth_thread: GenericSender<BluetoothRequest> =
        BluetoothThreadFactory::new(embedder_proxy.clone());

    let privileged_urls = protocols.privileged_urls();

    let system_font_service = Arc::new(
        SystemFontService::spawn(
            paint_proxy.cross_process_paint_api.clone(),
            mem_profiler_chan.clone(),
        )
        .to_proxy(),
    );

    let container_devtools_sender = devtools_sender.clone();
    let container_time_profiler_chan = time_profiler_chan.clone();
    let container_mem_profiler_chan = mem_profiler_chan.clone();
    let container_protocols = protocols.clone();
    let base_config_dir = opts.config_dir.clone();
    let certificate_path = opts.certificate_path.clone();
    let ignore_certificate_errors = opts.ignore_certificate_errors;
    let temporary_storage = opts.temporary_storage;
    let container_threads_factory: Box<
        dyn Fn(&str) -> (ResourceThreads, StorageThreads) + Send,
    > = Box::new(move |container_id: &str| {
        let valid_id = (1..=64).contains(&container_id.len()) &&
            container_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        let container_dir = if !temporary_storage && valid_id {
            base_config_dir
                .as_ref()
                .map(|dir| dir.join("containers").join(container_id))
        } else {
            None
        };
        let label = if valid_id { container_id } else { "ephemeral" };
        let resource_threads = new_container_resource_threads(
            container_devtools_sender.clone(),
            container_time_profiler_chan.clone(),
            container_mem_profiler_chan.clone(),
            net_embedder_proxy.clone(),
            container_dir.clone(),
            certificate_path.clone(),
            ignore_certificate_errors,
            container_protocols.clone(),
            label,
        );
        let storage_label = format!("container-{label}");
        let storage_threads = match container_dir {
            Some(dir) => new_container_storage_threads(
                container_mem_profiler_chan.clone(),
                dir,
                &storage_label,
            ),
            None => new_ephemeral_container_storage_threads(
                container_mem_profiler_chan.clone(),
                &storage_label,
            ),
        };
        (resource_threads, storage_threads)
    });

    let initial_state = InitialConstellationState {
        paint_proxy,
        embedder_proxy,
        constellation_to_embedder_proxy,
        #[cfg(feature = "devtools")]
        devtools_sender,
        #[cfg(feature = "bluetooth")]
        bluetooth_thread,
        system_font_service,
        public_resource_threads,
        private_resource_threads,
        public_storage_threads,
        private_storage_threads,
        time_profiler_chan,
        mem_profiler_chan,
        #[cfg(feature = "webxr")]
        webxr_registry: Some(paint.webxr_main_thread_registry()),
        #[cfg(not(feature = "webxr"))]
        webxr_registry: None,
        #[cfg(feature = "webgl")]
        webgl_threads: Some(paint.webgl_threads()),
        webrender_external_image_id_manager: paint.webrender_external_image_id_manager(),
        #[cfg(feature = "webgpu")]
        wgpu_image_map: paint.webgpu_image_map(),
        async_runtime,
        privileged_urls,
        wake_lock_provider,
        container_threads_factory,
    };

    let layout_factory = Arc::new(LayoutFactoryImpl());

    Constellation::<script::ScriptThread, script::ServiceWorkerManager>::start(
        embedder_to_constellation_receiver,
        initial_state,
        layout_factory,
        opts.random_pipeline_closure_probability,
        opts.random_pipeline_closure_seed,
        opts.hard_fail,
    );
}

// A logger that logs to two downstream loggers.
// This should probably be in the log crate.
struct BothLogger<Log1, Log2>(Log1, Log2);

impl<Log1, Log2> Log for BothLogger<Log1, Log2>
where
    Log1: Log,
    Log2: Log,
{
    fn enabled(&self, metadata: &Metadata) -> bool {
        self.0.enabled(metadata) || self.1.enabled(metadata)
    }

    fn log(&self, record: &Record) {
        self.0.log(record);
        self.1.log(record);
    }

    fn flush(&self) {
        self.0.flush();
        self.1.flush();
    }
}

#[cfg(feature = "multiprocess")]
fn set_logger(script_to_constellation_sender: ScriptToConstellationSender) {
    let con_logger = FromScriptLogger::new(script_to_constellation_sender);
    let env = env_logger::Env::default();
    let env_logger = EnvLoggerBuilder::from_env(env).build();

    let filter = max(env_logger.filter(), con_logger.filter());
    let logger = BothLogger(env_logger, con_logger);

    log::set_boxed_logger(Box::new(logger)).expect("Failed to set logger.");
    log::set_max_level(filter);
}

#[cfg(feature = "multiprocess")]
static CONTENT_PROCESS_SANDBOX_HOOK: std::sync::OnceLock<fn() -> Result<(), String>> =
    std::sync::OnceLock::new();

/// Content process entry point.
#[cfg(feature = "multiprocess")]
pub fn run_content_process(token: String) {
    let (unprivileged_content_sender, unprivileged_content_receiver) =
        ipc::channel::<UnprivilegedContent>().unwrap();
    let connection_bootstrap: IpcSender<IpcSender<UnprivilegedContent>> =
        IpcSender::connect(token).unwrap();
    connection_bootstrap
        .send(unprivileged_content_sender)
        .unwrap();

    let unprivileged_content = unprivileged_content_receiver.recv().unwrap();
    opts::initialize_options(unprivileged_content.opts());
    prefs::set(unprivileged_content.prefs().clone());

    // Enter embedder-provided content-process sandbox before script/media initialization (fail-closed).
    if let Some(hook) = CONTENT_PROCESS_SANDBOX_HOOK.get() {
        if let Err(err) = hook() {
            eprintln!("content-process sandbox hook failed (fail-closed): {err}");
            std::process::exit(1);
        }
    }

    // Enter the sandbox if necessary.
    if opts::get().sandbox {
        create_sandbox();
    }

    let _js_engine_setup = script::init();

    match unprivileged_content {
        UnprivilegedContent::ScriptEventLoop(new_event_loop_info) => {
            media_platform::init();
            run_script_event_loop_in_content_process(new_event_loop_info);
        },
        UnprivilegedContent::WarmSpare(bootstrap) => {
            media_platform::init();
            if let Some(new_event_loop_info) = bootstrap.wait_for_assignment() {
                prefs::set((*new_event_loop_info.prefs).clone());
                run_script_event_loop_in_content_process(new_event_loop_info);
            } else {
                StyleThreadPool::shutdown();
                FetchThread::exit();
            }
        },
        UnprivilegedContent::ServiceWorker(content) => {
            content.start::<ServiceWorkerManager>();
        },
    }
}

#[cfg(feature = "multiprocess")]
fn run_script_event_loop_in_content_process(new_event_loop_info: NewScriptEventLoopProcessInfo) {
    set_logger(
        new_event_loop_info
            .initial_script_state
            .script_to_constellation_sender
            .clone(),
    );
    let prev_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let payload = if let Some(s) = info.payload().downcast_ref::<&str>() {
            (*s).to_owned()
        } else if let Some(s) = info.payload().downcast_ref::<String>() {
            s.clone()
        } else {
            "Box<dyn Any>".to_owned()
        };
        log::error!("{location}: {payload}");
        prev_hook(info);
    }));

    register_system_memory_reporter_for_event_loop(&new_event_loop_info);

    let (background_hang_monitor_register, background_hang_monitor_join_handle) =
        HangMonitorRegister::init(
            new_event_loop_info.bhm_to_constellation_sender.clone(),
            new_event_loop_info.constellation_to_bhm_receiver,
            opts::get().background_hang_monitor,
        );

    let layout_factory = Arc::new(LayoutFactoryImpl());
    let script_join_handle = script::ScriptThread::create(
        new_event_loop_info.initial_script_state,
        layout_factory,
        Arc::new(ImageCacheFactoryImpl::new(
            new_event_loop_info.broken_image_icon_data,
        )),
        background_hang_monitor_register,
    );

    script_join_handle
        .join()
        .expect("Failed to join on the script thread.");
    background_hang_monitor_join_handle
        .join()
        .expect("Failed to join on the BHM background thread.");

    StyleThreadPool::shutdown();

    // Shut down the `FetchThread` if it had been started in the course of execution.
    FetchThread::exit();
}

#[cfg(all(
    feature = "multiprocess",
    not(target_os = "windows"),
    not(target_os = "ios"),
    not(target_os = "android"),
    not(target_arch = "arm"),
    not(target_arch = "aarch64"),
    not(target_arch = "riscv32"),
    not(target_arch = "riscv64"),
    not(target_env = "ohos"),
))]
fn create_sandbox() {
    ChildSandbox::new(content_process_sandbox_profile())
        .activate()
        .expect("Failed to activate sandbox!");
}

#[cfg(any(
    target_os = "windows",
    target_os = "ios",
    target_os = "android",
    target_arch = "arm",
    target_arch = "aarch64",
    target_arch = "riscv32",
    target_arch = "riscv64",
    target_env = "ohos",
))]
fn create_sandbox() {
    panic!("Sandboxing is not supported on Windows, iOS, ARM, RISC-V targets and android.");
}

struct DefaultEventLoopWaker;

impl EventLoopWaker for DefaultEventLoopWaker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(DefaultEventLoopWaker)
    }

    fn wake(&self) {}
}

/// Builder for [`Servo`].
pub struct ServoBuilder {
    opts: Option<Box<Opts>>,
    preferences: Option<Box<Preferences>>,
    event_loop_waker: Box<dyn EventLoopWaker>,
    protocol_registry: ProtocolRegistry,
    wake_lock_delegate: Option<Box<dyn embedder_traits::WakeLockDelegate>>,
}

impl Default for ServoBuilder {
    fn default() -> Self {
        Self {
            opts: Default::default(),
            preferences: Default::default(),
            event_loop_waker: Box::new(DefaultEventLoopWaker),
            protocol_registry: Default::default(),
            wake_lock_delegate: None,
        }
    }
}

impl ServoBuilder {
    pub fn build(self) -> Servo {
        Servo::new(self)
    }

    pub fn opts(mut self, opts: Opts) -> Self {
        self.opts = Some(Box::new(opts));
        self
    }

    pub fn preferences(mut self, preferences: Preferences) -> Self {
        self.preferences = Some(Box::new(preferences));
        self
    }

    pub fn event_loop_waker(mut self, event_loop_waker: Box<dyn EventLoopWaker>) -> Self {
        self.event_loop_waker = event_loop_waker;
        self
    }

    pub fn protocol_registry(mut self, protocol_registry: ProtocolRegistry) -> Self {
        self.protocol_registry = protocol_registry;
        self
    }

    pub fn wake_lock_delegate(
        mut self,
        wake_lock_delegate: Box<dyn embedder_traits::WakeLockDelegate>,
    ) -> Self {
        self.wake_lock_delegate = Some(wake_lock_delegate);
        self
    }
}

#[cfg(feature = "multiprocess")]
fn register_system_memory_reporter_for_event_loop(
    new_event_loop_info: &NewScriptEventLoopProcessInfo,
) {
    // Register the system memory reporter, which will run on its own thread. It never needs to
    // be unregistered, because as long as the memory profiler is running the system memory
    // reporter can make measurements.
    let callback = GenericCallback::new(|message| {
        if let Ok(request) = message {
            profile::system_reporter::collect_reports(request);
        }
    })
    .expect("Could not create memory reporter callback");
    new_event_loop_info
        .initial_script_state
        .memory_profiler_sender
        .send(ProfilerMsg::RegisterReporter(
            format!("system-content-{}", std::process::id()),
            Reporter(callback),
        ));
}

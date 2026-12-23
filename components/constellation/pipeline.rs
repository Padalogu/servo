/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::collections::HashSet;
use std::rc::Rc;

use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use embedder_traits::{AnimationState, FocusSequenceNumber};
use layout_api::ScriptThreadFactory;
use log::{debug, error, warn};
use paint_api::{CompositionPipeline, PaintMessage, PaintProxy};
use rustc_hash::{FxHashMap, FxHashSet};
use script_traits::{
    DiscardBrowsingContext, DocumentActivity, NewPipelineInfo, ScriptThreadMessage,
};
use servo_base::generic_channel::SendError;
use servo_base::id::{BrowsingContextId, HistoryStateId, PipelineId, WebViewId, WorkerId};
use servo_constellation_traits::{LoadData, LoadOrigin, ServiceWorkerManagerFactory};
use servo_url::{ImmutableOrigin, ServoUrl};

use crate::Constellation;
use crate::event_loop::EventLoop;

/// A `Pipeline` is the constellation's view of a `Window`. Each pipeline has an event loop
/// (executed by a script thread). A script thread may be responsible for many pipelines.
pub struct Pipeline {
    /// The ID of the pipeline.
    pub id: PipelineId,

    /// The ID of the browsing context that contains this Pipeline.
    pub browsing_context_id: BrowsingContextId,

    /// The [`WebViewId`] of the `WebView` that contains this Pipeline.
    pub webview_id: WebViewId,

    pub opener: Option<BrowsingContextId>,

    /// The event loop handling this pipeline.
    pub event_loop: Rc<EventLoop>,

    /// A channel to `Paint`.
    pub paint_proxy: PaintProxy,

    /// The most recently loaded URL in this pipeline.
    /// Note that this URL can change, for example if the page navigates
    /// to a hash URL.
    pub url: ServoUrl,

    /// Whether this pipeline is currently running animations. Pipelines that are running
    /// animations cause composites to be continually scheduled.
    pub animation_state: AnimationState,

    /// Whether the document for this pipeline has active animation frame callbacks.
    pub document_callbacks_active: bool,

    /// Workers in this pipeline with active animation frame callbacks.
    pub worker_callbacks_active: FxHashSet<WorkerId>,

    /// The last aggregate animation-callback state sent to Paint.
    pub last_callbacks_active_sent_to_paint: bool,

    /// The child browsing contexts of this pipeline (these are iframes in the document).
    pub children: Vec<BrowsingContextId>,

    /// The Load Data used to create this pipeline.
    pub load_data: LoadData,

    /// The effective origin of this pipeline's document.
    pub effective_origin: servo_url::ImmutableOrigin,

    /// Whether this pipeline was created with the sandboxed origin browsing context flag.
    pub is_sandboxed_opaque: bool,

    /// Whether an initial opaque `effective_origin` has been latched from the script thread.
    pub(crate) opaque_origin_latched: bool,

    /// The active history state for this pipeline.
    pub history_state_id: Option<HistoryStateId>,

    /// The history states owned by this pipeline.
    pub history_states: HashSet<HistoryStateId>,

    /// Has this pipeline received a notification that it is completely loaded?
    pub completely_loaded: bool,

    /// The title of this pipeline's document.
    pub title: String,

    /// The [`FocusSequenceNumber`] of this [`Pipeline`].
    pub focus_sequence: FocusSequenceNumber,

    /// Whether or not this [`Pipeline`] has an actively loading/loaded document. When there is
    /// no active document, the [`Pipeline`] will never be unthrottled. Throttled pipelines do
    /// not update animations and their timers are slowed.
    has_active_document: bool,

    /// Whether this child `<iframe>` pipeline is currently throttled by its parent's
    /// bidirectional viewport active band.
    pub(crate) viewport_throttled: bool,

    /// Whether this pipeline's document is eligible for Frozen BFCache archival when
    /// navigated away from (`false` on `Cache-Control: no-store`, open WebSockets, or `unload`).
    pub(crate) bfcache_eligible: bool,
}

impl Pipeline {
    /// Resolve the effective origin and sandboxed-opaque flag for a newly created pipeline.
    pub(crate) fn resolve_effective_origin(
        load_data: &LoadData,
        parent_pipeline_id: Option<PipelineId>,
        pipelines: &FxHashMap<PipelineId, Pipeline>,
    ) -> (ImmutableOrigin, bool) {
        let is_sandboxed_opaque = load_data
            .creation_sandboxing_flag_set
            .contains(SandboxingFlagSet::SANDBOXED_ORIGIN_BROWSING_CONTEXT_FLAG);
        let effective_origin = if is_sandboxed_opaque {
            ImmutableOrigin::new_opaque()
        } else if load_data.url.as_str() == "about:blank" || load_data.url.as_str() == "about:srcdoc"
        {
            load_data
                .creator_pipeline_id
                .and_then(|id| pipelines.get(&id))
                .map(|p| p.effective_origin.clone())
                .or_else(|| {
                    if load_data.url.as_str() == "about:srcdoc" {
                        parent_pipeline_id
                            .and_then(|id| pipelines.get(&id))
                            .map(|p| p.effective_origin.clone())
                    } else {
                        None
                    }
                })
                .or_else(|| match &load_data.load_origin {
                    LoadOrigin::Script(snapshot) => Some(snapshot.immutable().clone()),
                    _ => None,
                })
                .unwrap_or_else(|| load_data.url.origin())
        } else {
            load_data.url.origin()
        };
        (effective_origin, is_sandboxed_opaque)
    }

    /// Possibly starts a script thread, in a new process if requested.
    pub(crate) fn spawn<STF: ScriptThreadFactory, SWF: ServiceWorkerManagerFactory>(
        new_pipeline_info: NewPipelineInfo,
        event_loop: Rc<EventLoop>,
        constellation: &Constellation<STF, SWF>,
        webview_hidden: bool,
    ) -> Result<Self, SendError> {
        if let Err(error) = event_loop.send(ScriptThreadMessage::SpawnPipeline(
            new_pipeline_info.clone(),
        )) {
            error!("Could not spawn Pipeline in EventLoop: {error}");
            return Err(error);
        }

        let (effective_origin, is_sandboxed_opaque) = Self::resolve_effective_origin(
            &new_pipeline_info.load_data,
            new_pipeline_info.parent_info,
            &constellation.pipelines,
        );

        Ok(Self::new_already_spawned(
            new_pipeline_info.new_pipeline_id,
            new_pipeline_info.browsing_context_id,
            new_pipeline_info.webview_state.id,
            new_pipeline_info.opener,
            event_loop,
            constellation.paint_proxy.clone(),
            webview_hidden,
            new_pipeline_info.load_data,
            effective_origin,
            is_sandboxed_opaque,
        ))
    }

    /// Creates a new `Pipeline`, after it has been spawned in its [`EventLoop`].
    #[expect(clippy::too_many_arguments)]
    pub fn new_already_spawned(
        id: PipelineId,
        browsing_context_id: BrowsingContextId,
        webview_id: WebViewId,
        opener: Option<BrowsingContextId>,
        event_loop: Rc<EventLoop>,
        paint_proxy: PaintProxy,
        webview_hidden: bool,
        load_data: LoadData,
        effective_origin: ImmutableOrigin,
        is_sandboxed_opaque: bool,
    ) -> Self {
        let pipeline = Self {
            id,
            browsing_context_id,
            webview_id,
            opener,
            event_loop,
            paint_proxy,
            url: load_data.url.clone(),
            children: vec![],
            animation_state: AnimationState::NoAnimationsPresent,
            document_callbacks_active: false,
            worker_callbacks_active: FxHashSet::default(),
            last_callbacks_active_sent_to_paint: false,
            load_data,
            effective_origin,
            is_sandboxed_opaque,
            opaque_origin_latched: false,
            history_state_id: None,
            history_states: HashSet::new(),
            completely_loaded: false,
            title: String::new(),
            focus_sequence: FocusSequenceNumber::default(),
            // Assume that every new Pipeline has an active document until told otherwise.
            has_active_document: true,
            viewport_throttled: false,
            bfcache_eligible: true,
        };

        if webview_hidden {
            pipeline.send_throttle_messages(true);
        }

        pipeline
    }

    /// Let the `ScriptThread` for this [`Pipeline`] know that it has exited. If the `ScriptThread` hasn't
    /// panicked and is still alive, it will send a `PipelineExited` message back to the `Constellation`
    /// when it finishes cleaning up.
    ///
    /// Returns `true` if the channel is still alive or `false` otherwise.
    pub fn send_exit_message_to_script(&self, discard_bc: DiscardBrowsingContext) -> bool {
        debug!("{:?} Sending exit message to script", self.id);

        // Script thread handles shutting down layout, and layout handles shutting down the painter.
        // For now, if the script thread has failed, we give up on clean shutdown.
        let result = self
            .event_loop
            .send(ScriptThreadMessage::ExitPipeline(
                self.webview_id,
                self.id,
                discard_bc,
            ))
            .inspect_err(|error| warn!("Sending script exit message failed ({error})."));
        !matches!(result, Err(SendError::Disconnected))
    }

    /// Notify this pipeline of its activity.
    pub fn set_activity(&self, activity: DocumentActivity) {
        let msg = ScriptThreadMessage::SetDocumentActivity(self.id, activity);
        if let Err(e) = self.event_loop.send(msg) {
            warn!("Sending activity message failed ({}).", e);
        }
    }

    /// `Paint`'s view of a pipeline.
    pub fn to_sendable(&self) -> CompositionPipeline {
        CompositionPipeline {
            id: self.id,
            webview_id: self.webview_id,
        }
    }

    /// Add a new child browsing context.
    pub fn add_child(&mut self, browsing_context_id: BrowsingContextId) {
        self.children.push(browsing_context_id);
    }

    /// Remove a child browsing context.
    pub fn remove_child(&mut self, browsing_context_id: BrowsingContextId) {
        match self
            .children
            .iter()
            .position(|id| *id == browsing_context_id)
        {
            None => {
                warn!(
                    "Pipeline remove child already removed ({:?}).",
                    browsing_context_id
                )
            },
            Some(index) => {
                self.children.remove(index);
            },
        }
    }

    /// Set whether or not this [`Pipeline`] has an active document.
    pub(crate) fn set_has_active_document(&mut self, has_active_document: bool) {
        if self.has_active_document == has_active_document {
            return;
        }

        self.has_active_document = has_active_document;

        // If the active document has gone away, throttle the WebView.
        if !self.has_active_document {
            self.send_throttle_messages(true);
        }
    }

    /// Set whether this [`Pipeline`] is throttled or unthrottled. If the Pipeline
    /// does not have an active Document, it will not be unthrottled until it does.
    pub(crate) fn send_throttle_messages(&self, throttled: bool) {
        // Never unthrottle Pipelines that do not have an active Document.
        let throttled = !self.has_active_document || throttled;

        if let Err(error) = self
            .event_loop
            .send(ScriptThreadMessage::SetThrottled(self.id, throttled))
        {
            warn!("Sending SetThrottled to script failed ({error}).");
        }
        self.paint_proxy.send(PaintMessage::SetThrottled(
            self.webview_id,
            self.id,
            throttled,
        ));
    }

    /// Notify this pipeline's script thread whether its audio output should be muted.
    pub(crate) fn send_muted_message(&self, muted: bool) {
        if let Err(error) = self
            .event_loop
            .send(ScriptThreadMessage::SetDocumentMuted(self.id, muted))
        {
            warn!("Sending SetDocumentMuted to script failed ({error}).");
        }
    }

    /// Notify this pipeline's script thread (and Paint when freezing) of a Page Lifecycle
    /// `Frozen` state transition.
    pub(crate) fn send_frozen_message(&self, frozen: bool) {
        if let Err(error) = self
            .event_loop
            .send(ScriptThreadMessage::SetFrozen(self.id, frozen))
        {
            warn!("Sending SetFrozen to script failed ({error}).");
        }
        if frozen {
            self.paint_proxy.send(PaintMessage::SetThrottled(
                self.webview_id,
                self.id,
                true,
            ));
        }
    }
}

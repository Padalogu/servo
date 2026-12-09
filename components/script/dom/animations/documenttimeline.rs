/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::gc::HandleObject;
use num_traits::ToPrimitive;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::DocumentTimelineBinding::DocumentTimelineOptions;
use script_bindings::reflector::{reflect_dom_object, reflect_dom_object_with_proto};
use script_bindings::root::DomRoot;
use servo_base::cross_process_instant::CrossProcessInstant;
use servo_config::pref;
use time::Duration;

use crate::dom::Document;
use crate::dom::bindings::codegen::Bindings::DocumentTimelineBinding::DocumentTimelineMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::types::{AnimationTimeline, Window};

/// <https://drafts.csswg.org/web-animations-1/#the-documenttimeline-interface>
#[dom_struct]
pub(crate) struct DocumentTimeline {
    animation_timeline: AnimationTimeline,
    document: MutNullableDom<Document>,
    is_default: bool,
    /// An offset from the `Document`'s time origin as a [`Duration`] offset. This is determined by the original
    /// "originTime" specified during construction of the [`AnimationTimeline`] in the options object.
    /// Note that this value might be negative.
    #[no_trace]
    origin_offset: Duration,
}

impl DocumentTimeline {
    fn new_with_duration(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        document: &Document,
        origin_time: Duration,
    ) -> DomRoot<Self> {
        let duration_since_time_origin = document
            .Timeline()
            .current_time_ms()
            .map(|t| Duration::seconds_f64(t / 1000.0) - origin_time)
            .unwrap_or_else(|| CrossProcessInstant::now() - window.navigation_start() - origin_time);
        reflect_dom_object_with_proto(
            cx,
            Box::new(Self {
                animation_timeline: AnimationTimeline::new_inherited(duration_since_time_origin),
                document: MutNullableDom::new(Some(document)),
                is_default: false,
                origin_offset: origin_time,
            }),
            window,
            proto,
        )
    }

    pub(crate) fn new(cx: &mut JSContext, window: &Window) -> DomRoot<DocumentTimeline> {
        let duration = if pref!(layout_animations_test_enabled) {
            Duration::ZERO
        } else {
            CrossProcessInstant::now() - window.navigation_start()
        };
        reflect_dom_object(
            cx,
            Box::new(Self {
                animation_timeline: AnimationTimeline::new_inherited(duration),
                document: Default::default(),
                is_default: true,
                origin_offset: Duration::ZERO,
            }),
            window,
        )
    }

    pub(crate) fn set_document(&self, document: &Document) {
        self.document.set(Some(document));
    }

    pub(crate) fn document(&self) -> Option<DomRoot<Document>> {
        self.document.get()
    }

    pub(crate) fn current_time_ms(&self) -> Option<f64> {
        let doc = self.document.get()?;
        if !doc.has_browsing_context() || !doc.is_active() {
            return None;
        }
        if self.is_default {
            Some(self.animation_timeline.raw_current_time_ms())
        } else {
            doc.Timeline()
                .current_time_ms()
                .map(|t| t - self.origin_offset.as_seconds_f64() * 1000.0)
        }
    }

    /// Updates the value of the `AnimationTimeline` to the current clock time.
    pub(crate) fn update(&self, window: &Window) {
        let duration_since_time_origin =
            CrossProcessInstant::now() - window.navigation_start() - self.origin_offset;
        self.animation_timeline
            .set_current_time(duration_since_time_origin);
    }

    /// Increments the current value of the timeline by a specific number of seconds.
    /// This is used for testing.
    pub(crate) fn advance_specific(&self, by: Duration) {
        self.animation_timeline.advance_specific(by);
    }
}

impl DocumentTimelineMethods<crate::DomTypeHolder> for DocumentTimeline {
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        options: &DocumentTimelineOptions,
    ) -> DomRoot<Self> {
        let document = window.Document();
        Self::new_with_duration(
            cx,
            window,
            proto,
            &document,
            Duration::seconds_f64(options.originTime.to_f64().unwrap_or_default() / 1000.0),
        )
    }
}

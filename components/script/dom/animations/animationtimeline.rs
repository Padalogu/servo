/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use script_bindings::root::DomRoot;
use time::Duration;

use crate::dom::Document;
use crate::dom::animations::documenttimeline::DocumentTimeline;
use crate::dom::bindings::codegen::Bindings::AnimationTimelineBinding::AnimationTimelineMethods;

/// <https://drafts.csswg.org/web-animations-1/#animationtimeline>
#[dom_struct]
pub(crate) struct AnimationTimeline {
    reflector_: Reflector,
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationtimeline-currenttime>
    ///
    /// The current time of this [`AnimationTimeline`] expressed as a [`time::Duration`] since the
    /// Document's "time origin." Note that this Duration may be negative.
    #[no_trace]
    current_time: Cell<Duration>,
}

impl AnimationTimeline {
    pub(crate) fn new_inherited(current_time: Duration) -> Self {
        Self {
            reflector_: Reflector::new(),
            current_time: Cell::new(current_time),
        }
    }

    pub(crate) fn current_time_in_seconds(&self) -> f64 {
        self.current_time.get().as_seconds_f64()
    }

    pub(crate) fn raw_current_time_ms(&self) -> f64 {
        self.current_time.get().as_seconds_f64() * 1000.0
    }

    pub(crate) fn current_time_ms(&self) -> Option<f64> {
        if let Some(dt) = self.downcast::<DocumentTimeline>() {
            dt.current_time_ms()
        } else {
            Some(self.raw_current_time_ms())
        }
    }

    pub(crate) fn associated_document(&self) -> Option<DomRoot<Document>> {
        self.downcast::<DocumentTimeline>()
            .and_then(|dt| dt.document())
    }

    pub(crate) fn set_current_time(&self, duration: Duration) {
        self.current_time.set(duration);
    }

    #[allow(dead_code)]
    pub(crate) fn advance_specific(&self, by: Duration) {
        self.current_time.set(self.current_time.get() + by);
    }
}

impl AnimationTimelineMethods<crate::DomTypeHolder> for AnimationTimeline {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationtimeline-currenttime>
    fn GetCurrentTime(&self) -> Option<Finite<f64>> {
        self.current_time_ms().and_then(Finite::new)
    }

    /// <https://drafts.csswg.org/web-animations-2/#dom-animationtimeline-duration>
    fn GetDuration(&self) -> Option<Finite<f64>> {
        None
    }
}

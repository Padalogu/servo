/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::sync::atomic::{AtomicU64, Ordering};

use dom_struct::dom_struct;
use html5ever::local_name;
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::QueryMsg;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::codegen::GenericBindings::KeyframeEffectBinding::CompositeOperation;
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::inheritance::Castable;
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use servo_arc::Arc;
use style::animation::{
    AnimationSetKey, AnimationState as StyleAnimationState, KeyframesIterationState,
    WebAnimationCommitFilter, WebAnimationEntry,
};
use style::attr::AttrValue;
use style::dom::OpaqueNode;
use style::properties::{
    Importance, PropertyDeclarationBlock, PropertyId, SourcePropertyDeclaration,
    parse_one_declaration_into,
};
use style::selector_parser::PseudoElement;
use style::stylesheets::{CssRuleType, Origin, UrlExtraData};
use style_traits::ParsingMode;
use stylo_atoms::{Atom, atom};

use crate::dom::animationeffect::AnimationEffect;
use crate::dom::animations::keyframeeffect::{KeyframeEffect, pseudo_element_from_selector};
use crate::dom::bindings::codegen::Bindings::AnimationBinding::{
    AnimationMethods, AnimationPlayState, AnimationReplaceState,
};
use crate::dom::bindings::codegen::Bindings::AnimationEffectBinding::OptionalEffectTiming;
use crate::dom::bindings::error::{Error, ErrorResult};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::html::htmlelement::HTMLElement;
use crate::dom::mathmlelement::MathMLElement;
use crate::dom::node::{Node, NodeDamage, NodeTraits};
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::svg::svgelement::SVGElement;
use crate::dom::types::AnimationTimeline;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;
use crate::runtime::job_queue::MicrotaskRunnable;

static NEXT_ANIMATION_SEQUENCE: AtomicU64 = AtomicU64::new(1);

fn next_running_or_finished_css_state(
    existing: &StyleAnimationState,
    play_state: AnimationPlayState,
    is_before_active: bool,
) -> StyleAnimationState {
    if play_state == AnimationPlayState::Finished {
        match existing {
            StyleAnimationState::Running => StyleAnimationState::Running,
            StyleAnimationState::Pending => StyleAnimationState::Pending,
            _ => StyleAnimationState::Finished,
        }
    } else if is_before_active || matches!(existing, StyleAnimationState::Pending) {
        StyleAnimationState::Pending
    } else {
        StyleAnimationState::Running
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, JSTraceable, MallocSizeOf)]
pub(crate) enum CssAnimEventPhase {
    Idle,
    Before,
    Active(u64),
    After,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CssAnimEventKind {
    Start,
    Iteration,
    End,
    Cancel,
}

struct CssEventState {
    phase: CssAnimEventPhase,
    dur_s: f64,
    active_dur_s: f64,
    interval_start_s: f64,
    active_elapsed_s: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, JSTraceable, MallocSizeOf)]
enum PendingTask {
    None,
    Play,
    Pause,
}

#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct FinishNotificationMicrotask {
    animation: Dom<Animation>,
}

impl MicrotaskRunnable for FinishNotificationMicrotask {
    fn handler(&self, cx: &mut JSContext) {
        let mut realm = enter_auto_realm(cx, &*self.animation.global());
        let mut realm = realm.current_realm();
        self.animation.finish_notification_steps(&mut realm);
    }
}

#[derive(Clone, Debug, JSTraceable, MallocSizeOf)]
pub(crate) struct CssAnimationBinding {
    #[no_trace]
    pub(crate) node: OpaqueNode,
    #[no_trace]
    pub(crate) pseudo_element: Option<PseudoElement>,
    pub(crate) is_transition: bool,
    pub(crate) name: String,
    pub(crate) occurrence_or_start_bits: Cell<u64>,
}

/// <https://drafts.csswg.org/web-animations-1/#animation>
#[dom_struct]
pub(crate) struct Animation {
    event_target: EventTarget,

    sequence_number: u64,
    id: DomRefCell<String>,

    /// <https://drafts.csswg.org/web-animations-1/#timeline>
    timeline: MutNullableDom<AnimationTimeline>,

    /// <https://drafts.csswg.org/web-animations-1/#animation-associated-effect>
    associated_effect: MutNullableDom<AnimationEffect>,

    start_time: Cell<Option<f64>>,
    hold_time: Cell<Option<f64>>,
    playback_rate: Cell<f64>,
    pending_playback_rate: Cell<Option<f64>>,
    pending_task: Cell<PendingTask>,
    replace_state: Cell<AnimationReplaceState>,
    ready_promise: DomRefCell<TracedPromise>,
    finished_promise: DomRefCell<TracedPromise>,
    finished_is_resolved: Cell<bool>,
    finish_notification_microtask_queued: Cell<bool>,
    css_binding: DomRefCell<Option<CssAnimationBinding>>,
    syncing_from_css: Cell<bool>,
    css_play_state_overridden: Cell<bool>,
    css_timing_overridden: Cell<bool>,
    css_event_phase: Cell<CssAnimEventPhase>,
    css_last_active_time_s: Cell<f64>,
    css_canceled_by_js: Cell<bool>,
    css_removed_by_css: Cell<bool>,
    css_target: MutNullableDom<Node>,
}

impl Animation {
    pub(crate) fn new_inherited(
        ready_promise: &RootedPromise,
        finished_promise: &RootedPromise,
    ) -> Self {
        Self {
            event_target: EventTarget::new_inherited(),
            sequence_number: NEXT_ANIMATION_SEQUENCE.fetch_add(1, Ordering::Relaxed),
            id: Default::default(),
            timeline: Default::default(),
            associated_effect: Default::default(),
            start_time: Cell::new(None),
            hold_time: Cell::new(None),
            playback_rate: Cell::new(1.0),
            pending_playback_rate: Cell::new(None),
            pending_task: Cell::new(PendingTask::None),
            replace_state: Cell::new(AnimationReplaceState::Active),
            ready_promise: DomRefCell::new(ready_promise.to_traced()),
            finished_promise: DomRefCell::new(finished_promise.to_traced()),
            finished_is_resolved: Cell::new(false),
            finish_notification_microtask_queued: Cell::new(false),
            css_binding: Default::default(),
            syncing_from_css: Cell::new(false),
            css_play_state_overridden: Cell::new(false),
            css_timing_overridden: Cell::new(false),
            css_event_phase: Cell::new(CssAnimEventPhase::Idle),
            css_last_active_time_s: Cell::new(0.0),
            css_canceled_by_js: Cell::new(false),
            css_removed_by_css: Cell::new(false),
            css_target: Default::default(),
        }
    }

    pub(crate) fn is_css_backed(&self) -> bool {
        self.css_binding.borrow().is_some()
    }

    pub(crate) fn is_css_transition(&self) -> bool {
        self.css_binding
            .borrow()
            .as_ref()
            .is_some_and(|binding| binding.is_transition)
    }

    pub(crate) fn is_css_canceled_by_js(&self) -> bool {
        self.css_canceled_by_js.get()
    }

    pub(crate) fn is_css_removed_by_css(&self) -> bool {
        self.css_removed_by_css.get()
    }

    pub(crate) fn is_css_kept_after_js_cancel(&self) -> bool {
        self.css_canceled_by_js.get()
            && !self.css_removed_by_css.get()
            && (self.play_state() != AnimationPlayState::Idle
                || self.needs_css_tick()
                || self.timeline.get().is_none())
    }

    pub(crate) fn css_binding_clone(&self) -> Option<CssAnimationBinding> {
        self.css_binding.borrow().clone()
    }

    pub(crate) fn update_css_binding_occurrence(&self, occurrence_or_start_bits: u64) {
        if let Some(binding) = self.css_binding.borrow().as_ref() {
            binding
                .occurrence_or_start_bits
                .set(occurrence_or_start_bits);
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new_for_css(
        cx: &mut JSContext,
        global: &GlobalScope,
        timeline: &AnimationTimeline,
        effect: &AnimationEffect,
        target: &Node,
        binding: CssAnimationBinding,
        start_time_ms: Option<f64>,
        hold_time_ms: Option<f64>,
        is_pending: bool,
        is_fresh: bool,
        paused_started: bool,
    ) -> DomRoot<Self> {
        let animation = Self::new_with_proto(cx, global, None);
        animation.syncing_from_css.set(true);
        *animation.css_binding.borrow_mut() = Some(binding);
        animation.css_target.set(Some(target));
        animation.set_the_timeline(cx, Some(timeline));
        animation.set_the_associated_effect(cx, Some(effect));
        if is_pending {
            let next_ready = Promise::new(cx, global);
            *animation.ready_promise.borrow_mut() = next_ready.to_traced();
            animation.pending_task.set(PendingTask::Play);
            animation.start_time.set(None);
            animation.hold_time.set(hold_time_ms);
        } else {
            animation.pending_task.set(PendingTask::None);
            animation.start_time.set(start_time_ms);
            animation.hold_time.set(hold_time_ms);
        }
        animation.update_finished_state(cx, false, false);
        if !is_fresh || paused_started {
            let state = animation.current_css_event_state();
            if state.phase != CssAnimEventPhase::Idle {
                animation.css_last_active_time_s.set(state.active_elapsed_s);
            }
            let initial_phase = if paused_started && state.phase == CssAnimEventPhase::After {
                CssAnimEventPhase::Active(0)
            } else {
                state.phase
            };
            animation.css_event_phase.set(initial_phase);
        }
        animation.syncing_from_css.set(false);
        animation
    }

    pub(crate) fn sync_from_css(
        &self,
        cx: &mut JSContext,
        timing: &OptionalEffectTiming,
        start_time_ms: Option<f64>,
        hold_time_ms: Option<f64>,
        is_pending: bool,
        is_paused: bool,
    ) {
        self.syncing_from_css.set(true);
        if let Some(effect) = self.associated_effect.get() {
            let _ = effect.update_the_timing_properties(timing);
        }
        if !self.css_play_state_overridden.get() {
            let cur_state = self.play_state();
            if is_paused {
                if cur_state != AnimationPlayState::Paused
                    && self.pending_task.get() != PendingTask::Pause
                {
                    if self.pending_task.get() == PendingTask::None {
                        let next_ready = Promise::new(cx, &self.global());
                        *self.ready_promise.borrow_mut() = next_ready.to_traced();
                    }
                    self.start_time.set(None);
                    self.hold_time
                        .set(hold_time_ms.or_else(|| self.current_time_ms()));
                    self.pending_task.set(PendingTask::Pause);
                } else if self.pending_task.get() == PendingTask::None
                    && !self.css_timing_overridden.get()
                {
                    self.start_time.set(None);
                    self.hold_time.set(hold_time_ms);
                }
            } else if cur_state == AnimationPlayState::Paused
                && self.pending_task.get() != PendingTask::Play
            {
                if self.pending_task.get() == PendingTask::None {
                    let next_ready = Promise::new(cx, &self.global());
                    *self.ready_promise.borrow_mut() = next_ready.to_traced();
                }
                if self.hold_time.get().is_none() {
                    self.hold_time.set(self.current_time_ms());
                }
                self.start_time.set(None);
                self.pending_task.set(PendingTask::Play);
            } else if self.pending_task.get() == PendingTask::None
                && !is_pending
                && !self.css_timing_overridden.get()
                && self.playback_rate.get() == 1.0
            {
                self.start_time.set(start_time_ms);
                self.hold_time.set(hold_time_ms);
            }
        }
        self.update_finished_state(cx, false, false);
        self.syncing_from_css.set(false);
    }

    pub(crate) fn cancel_from_css(&self, cx: &mut JSContext) {
        self.syncing_from_css.set(true);
        self.Cancel(cx);
        self.syncing_from_css.set(false);
    }

    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        let ready_promise = Promise::new(cx, global);
        let finished_promise = Promise::new(cx, global);
        let animation = reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(&ready_promise, &finished_promise)),
            global,
            proto,
        );
        ready_promise.resolve_native(cx, &*animation);
        animation
    }

    pub(crate) fn sequence_number(&self) -> u64 {
        self.sequence_number
    }

    pub(crate) fn effect_ref(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    pub(crate) fn timeline_ref(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    pub(crate) fn effective_playback_rate(&self) -> f64 {
        self.pending_playback_rate
            .get()
            .unwrap_or_else(|| self.playback_rate.get())
    }

    pub(crate) fn replace_state_value(&self) -> AnimationReplaceState {
        self.replace_state.get()
    }

    pub(crate) fn mark_removed(&self) {
        self.replace_state.set(AnimationReplaceState::Removed);
    }

    pub(crate) fn timeline_current_time_ms(&self) -> Option<f64> {
        self.timeline.get().and_then(|tl| tl.current_time_ms())
    }

    fn associated_effect_end_ms(&self) -> f64 {
        self.associated_effect
            .get()
            .map_or(0.0, |e| e.end_time_ms())
    }

    pub(crate) fn current_time_ms(&self) -> Option<f64> {
        if let Some(ht) = self.hold_time.get() {
            return Some(ht);
        }
        let tl_t = self.timeline_current_time_ms()?;
        let st = self.start_time.get()?;
        Some((tl_t - st) * self.playback_rate.get())
    }

    pub(crate) fn play_state(&self) -> AnimationPlayState {
        let ct = self.current_time_ms();
        let pending = self.pending_task.get();
        if ct.is_none() && self.start_time.get().is_none() && pending == PendingTask::None {
            return AnimationPlayState::Idle;
        }
        if pending == PendingTask::Pause
            || (self.start_time.get().is_none() && pending != PendingTask::Play)
        {
            return AnimationPlayState::Paused;
        }
        if let Some(ct) = ct {
            let rate = self.effective_playback_rate();
            let end = self.associated_effect_end_ms();
            if (rate > 0.0 && ct >= end) || (rate < 0.0 && ct <= 0.0) {
                return AnimationPlayState::Finished;
            }
        }
        AnimationPlayState::Running
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.pending_task.get() != PendingTask::None
    }

    pub(crate) fn has_pending_play_task(&self) -> bool {
        self.pending_task.get() == PendingTask::Play
    }

    pub(crate) fn is_relevant(&self) -> bool {
        if self.replace_state.get() == AnimationReplaceState::Removed {
            return false;
        }
        self.associated_effect
            .get()
            .is_some_and(|e| e.is_current() || e.is_in_effect())
    }

    pub(crate) fn target_key_and_properties(
        &self,
    ) -> Option<(OpaqueNode, Option<String>, Vec<PropertyId>, bool)> {
        let effect = self.associated_effect.get()?;
        let kf = effect.downcast::<KeyframeEffect>()?;
        let target = kf.target_element()?;
        let writing_mode = target.style().map(|s| s.writing_mode);
        let props = kf.animated_physical_property_ids(writing_mode);
        let is_replace = kf.composite_operation() == CompositeOperation::Replace;
        Some((
            target.upcast::<Node>().to_opaque(),
            kf.pseudo_element_selector(),
            props,
            is_replace,
        ))
    }

    pub(crate) fn can_resolve_pending_task(&self) -> bool {
        if self.timeline_current_time_ms().is_none() {
            return false;
        }
        if let Some(effect) = self.associated_effect.get()
            && let Some(kf) = effect.downcast::<KeyframeEffect>()
            && let Some(target) = kf.target_element()
            && !target.owner_document().has_browsing_context()
        {
            return false;
        }
        true
    }

    pub(crate) fn needs_frame_tick(&self) -> bool {
        if self.pending_task.get() != PendingTask::None {
            return self.can_resolve_pending_task();
        }
        self.play_state() == AnimationPlayState::Running
            && self.timeline_current_time_ms().is_some()
            && self.effective_playback_rate() != 0.0
    }

    pub(crate) fn needs_css_tick(&self) -> bool {
        if self.needs_frame_tick() {
            return true;
        }
        self.is_css_backed()
            && !self.is_css_transition()
            && !self.css_removed_by_css.get()
            && self.current_css_event_state().phase != self.css_event_phase.get()
    }

    fn current_css_event_state(&self) -> CssEventState {
        if self.css_removed_by_css.get() || self.play_state() == AnimationPlayState::Idle {
            return CssEventState {
                phase: CssAnimEventPhase::Idle,
                dur_s: 0.0,
                active_dur_s: 0.0,
                interval_start_s: 0.0,
                active_elapsed_s: 0.0,
            };
        }
        let Some(ct_ms) = self.current_time_ms() else {
            return CssEventState {
                phase: CssAnimEventPhase::Idle,
                dur_s: 0.0,
                active_dur_s: 0.0,
                interval_start_s: 0.0,
                active_elapsed_s: 0.0,
            };
        };
        let Some(effect) = self.associated_effect.get() else {
            return CssEventState {
                phase: CssAnimEventPhase::After,
                dur_s: 0.0,
                active_dur_s: 0.0,
                interval_start_s: 0.0,
                active_elapsed_s: 0.0,
            };
        };
        let (delay_ms, dur_ms, iterations) = effect.css_timing_params_ms();
        let delay_s = delay_ms / 1000.0;
        let dur_s = if dur_ms.is_finite() {
            dur_ms.max(0.0) / 1000.0
        } else {
            0.0
        };
        let ct_s = ct_ms / 1000.0;
        let active_dur_s = if dur_s == 0.0 || iterations == 0.0 {
            0.0
        } else if iterations.is_infinite() {
            f64::INFINITY
        } else {
            (dur_s * iterations).max(0.0)
        };
        let end_s = delay_s + active_dur_s;
        let interval_start_s = (-delay_s).max(0.0).min(active_dur_s);
        let active_elapsed_s = (ct_s - delay_s).clamp(0.0, active_dur_s);
        let before_dir = self.effective_playback_rate() < 0.0;

        let phase = if ct_s > end_s || (!before_dir && ct_s >= end_s) {
            CssAnimEventPhase::After
        } else if ct_s < delay_s || (before_dir && ct_s <= delay_s) {
            CssAnimEventPhase::Before
        } else {
            let iter = if dur_s <= 0.0 {
                0
            } else if iterations.is_finite() && ct_s >= end_s {
                (iterations - 1.0).floor().max(0.0) as u64
            } else {
                let raw = (active_elapsed_s / dur_s).floor().max(0.0);
                let capped = if iterations.is_finite() {
                    raw.min((iterations.ceil() - 1.0).max(0.0))
                } else {
                    raw
                };
                capped as u64
            };
            CssAnimEventPhase::Active(iter)
        };

        CssEventState {
            phase,
            dur_s,
            active_dur_s,
            interval_start_s,
            active_elapsed_s,
        }
    }

    fn snapshot_active_time_for_cancel(&self) -> f64 {
        if self.current_time_ms().is_some() {
            self.current_css_event_state().active_elapsed_s
        } else {
            self.css_last_active_time_s.get()
        }
    }

    pub(crate) fn css_target_element(&self) -> Option<DomRoot<Element>> {
        self.css_event_target_node()
            .and_then(DomRoot::downcast::<Element>)
    }

    fn css_event_target_node(&self) -> Option<DomRoot<Node>> {
        self.associated_effect
            .get()
            .and_then(|e| e.downcast::<KeyframeEffect>().and_then(|kf| kf.target_element()))
            .map(DomRoot::upcast::<Node>)
            .or_else(|| self.css_target.get())
    }

    fn queue_css_phase_event(&self, doc: &Document, binding: &CssAnimationBinding, kind: CssAnimEventKind, elapsed: f64) {
        let target = self.css_event_target_node();
        doc.queue_css_animation_event(
            target.as_deref(),
            AnimationSetKey::new(binding.node, binding.pseudo_element.clone()),
            binding.name.clone(),
            kind,
            elapsed,
        );
    }

    pub(crate) fn flush_css_animation_events(&self, doc: &Document) {
        let Some(binding) = self.css_binding.borrow().clone() else {
            return;
        };
        if binding.is_transition || self.css_removed_by_css.get() {
            return;
        }
        let next = self.current_css_event_state();
        if next.phase != CssAnimEventPhase::Idle {
            self.css_last_active_time_s.set(next.active_elapsed_s);
        }
        let prev_phase = self.css_event_phase.replace(next.phase);
        if prev_phase == next.phase {
            return;
        }

        match (prev_phase, next.phase) {
            (CssAnimEventPhase::Idle | CssAnimEventPhase::Before, CssAnimEventPhase::Active(_)) => {
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::Start, next.interval_start_s);
            },
            (CssAnimEventPhase::Idle | CssAnimEventPhase::Before, CssAnimEventPhase::After) => {
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::Start, next.interval_start_s);
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::End, next.active_dur_s);
            },
            (CssAnimEventPhase::Active(old_iter), CssAnimEventPhase::Active(new_iter)) => {
                let boundary = if old_iter < new_iter {
                    new_iter as f64 * next.dur_s
                } else {
                    (new_iter + 1) as f64 * next.dur_s
                };
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::Iteration, boundary);
            },
            (CssAnimEventPhase::Active(_), CssAnimEventPhase::Before) => {
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::End, next.interval_start_s);
            },
            (CssAnimEventPhase::Active(_), CssAnimEventPhase::After) => {
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::End, next.active_dur_s);
            },
            (CssAnimEventPhase::After, CssAnimEventPhase::Active(_)) => {
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::Start, next.active_dur_s);
            },
            (CssAnimEventPhase::After, CssAnimEventPhase::Before) => {
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::Start, next.active_dur_s);
                self.queue_css_phase_event(doc, &binding, CssAnimEventKind::End, next.interval_start_s);
            },
            (CssAnimEventPhase::Before | CssAnimEventPhase::Active(_), CssAnimEventPhase::Idle) => {
                self.queue_css_phase_event(
                    doc,
                    &binding,
                    CssAnimEventKind::Cancel,
                    self.css_last_active_time_s.get(),
                );
            },
            (CssAnimEventPhase::Idle, CssAnimEventPhase::Before)
            | (CssAnimEventPhase::After, CssAnimEventPhase::Idle) => {},
            _ => {},
        }
    }

    fn handle_css_cancel_events(&self) {
        let Some(binding) = self.css_binding.borrow().clone() else {
            return;
        };
        if !binding.is_transition {
            let active_s = self.snapshot_active_time_for_cancel();
            self.css_last_active_time_s.set(active_s);
            let prev_phase = self.css_event_phase.replace(CssAnimEventPhase::Idle);
            if matches!(prev_phase, CssAnimEventPhase::Before | CssAnimEventPhase::Active(_))
                && let Some(doc) = self.event_document()
            {
                self.queue_css_phase_event(&doc, &binding, CssAnimEventKind::Cancel, active_s);
            }
        }
        if self.syncing_from_css.get() {
            self.css_removed_by_css.set(true);
        } else {
            self.css_canceled_by_js.set(true);
            self.css_play_state_overridden.set(true);
        }
    }

    fn event_document(&self) -> Option<DomRoot<Document>> {
        if let Some(target_doc) = self
            .associated_effect
            .get()
            .and_then(|e| e.downcast::<KeyframeEffect>().and_then(|kf| kf.target_element()))
            .map(|el| el.owner_document())
        {
            return Some(target_doc);
        }
        if let Some(target) = self.css_target.get() {
            return Some(target.owner_document());
        }
        if let Some(tl_doc) = self
            .timeline
            .get()
            .and_then(|tl| tl.associated_document())
        {
            return Some(tl_doc);
        }
        self.global().downcast::<Window>().map(|w| w.Document())
    }

    pub(crate) fn register_with_documents(&self) {
        if self.is_css_backed() {
            if self.css_canceled_by_js.get()
                && !self.css_removed_by_css.get()
                && self.play_state() != AnimationPlayState::Idle
                && let Some(binding) = self.css_binding.borrow().as_ref()
                && let Some(doc) = self.event_document()
            {
                doc.ensure_css_animation_tracked(self, binding.node);
            }
            self.sync_to_document_animation_set(None);
            return;
        }
        let mut registered_any = false;
        if let Some(tl) = self.timeline.get()
            && let Some(doc) = tl.associated_document()
        {
            doc.register_web_animation(self);
            registered_any = true;
        }
        if let Some(effect) = self.associated_effect.get()
            && let Some(kf) = effect.downcast::<KeyframeEffect>()
            && let Some(target) = kf.target_element()
        {
            target.owner_document().register_web_animation(self);
            registered_any = true;
        }
        if !registered_any
            && let Some(win) = self.global().downcast::<Window>()
        {
            win.Document().register_web_animation(self);
        }
        self.sync_to_document_animation_set(None);
    }

    pub(crate) fn remove_from_target(
        &self,
        target: &Element,
        pseudo_selector: Option<&str>,
        no_gc: Option<&NoGC>,
    ) {
        let pseudo = match pseudo_selector {
            None => None,
            Some(sel) => match pseudo_element_from_selector(sel) {
                Some(p) => Some(p),
                None => return,
            },
        };
        let doc = target.owner_document();
        let key = AnimationSetKey::new(target.upcast::<Node>().to_opaque(), pseudo);
        doc.animation_manager()
            .sets()
            .remove_web_animation(&key, self.sequence_number);
        if let Some(no_gc) = no_gc {
            target.upcast::<Node>().dirty(no_gc, NodeDamage::Style);
        } else {
            doc.mark_web_animation_target_dirty(target);
        }
    }

    pub(crate) fn remove_from_document_animation_set(&self, no_gc: Option<&NoGC>) {
        let Some(effect) = self.associated_effect.get() else {
            return;
        };
        let Some(kf) = effect.downcast::<KeyframeEffect>() else {
            return;
        };
        let Some(target) = kf.target_element() else {
            return;
        };
        let pseudo = kf.pseudo_element_selector();
        self.remove_from_target(&target, pseudo.as_deref(), no_gc);
    }

    fn build_web_animation_entry(
        &self,
        doc: &Document,
        effect: &AnimationEffect,
        kf: &KeyframeEffect,
    ) -> Option<WebAnimationEntry> {
        let current_time = self.current_time_ms()?;
        let pending = self.pending_task.get();
        let eff_rate = self.effective_playback_rate();
        let hold_time_ms = if pending != PendingTask::None || self.hold_time.get().is_some() {
            Some(current_time)
        } else {
            None
        };
        let start_time_ms = if hold_time_ms.is_some() {
            None
        } else {
            self.start_time.get()
        };
        let tracks_doc = self
            .timeline
            .get()
            .is_some_and(|tl| tl.associated_document().as_deref() == Some(doc));
        let timeline_offset_ms = if tracks_doc {
            self.timeline
                .get()
                .and_then(|tl| tl.current_time_ms())
                .unwrap_or(0.0)
                - doc.current_animation_timeline_value() * 1000.0
        } else {
            0.0
        };
        let fixed_current_time_ms = if !tracks_doc && hold_time_ms.is_none() {
            Some(current_time)
        } else {
            None
        };
        let timing = effect.to_style_timing(
            start_time_ms,
            hold_time_ms,
            fixed_current_time_ms,
            timeline_offset_ms,
            tracks_doc,
            eff_rate,
        );
        Some(WebAnimationEntry {
            sequence_number: self.sequence_number,
            timing,
            composite: kf.to_style_composite(),
            iteration_composite: kf.to_style_iteration_composite(),
            keyframes: kf.to_style_keyframes(doc),
        })
    }

    pub(crate) fn sync_to_document_animation_set(&self, no_gc: Option<&NoGC>) {
        if self.syncing_from_css.get() {
            return;
        }
        if let Some(binding) = self.css_binding.borrow().clone() {
            self.sync_css_binding_state(&binding, no_gc);
            return;
        }
        let Some(effect) = self.associated_effect.get() else {
            return;
        };
        let Some(kf) = effect.downcast::<KeyframeEffect>() else {
            return;
        };
        let Some(target) = kf.target_element() else {
            return;
        };
        let pseudo_selector = kf.pseudo_element_selector();
        let pseudo = match pseudo_selector.as_deref() {
            None => None,
            Some(sel) => match pseudo_element_from_selector(sel) {
                Some(p) => Some(p),
                None => return,
            },
        };
        let doc = target.owner_document();
        let key = AnimationSetKey::new(target.upcast::<Node>().to_opaque(), pseudo);
        let sets = doc.animation_manager().sets();

        if self.replace_state.get() == AnimationReplaceState::Removed
            || self.play_state() == AnimationPlayState::Idle
            || !target.upcast::<Node>().is_connected()
        {
            sets.remove_web_animation(&key, self.sequence_number);
        } else if let Some(entry) = self.build_web_animation_entry(&doc, &effect, &kf) {
            sets.upsert_web_animation(key, entry);
        } else {
            sets.remove_web_animation(&key, self.sequence_number);
        }

        if let Some(no_gc) = no_gc {
            target.upcast::<Node>().dirty(no_gc, NodeDamage::Style);
        } else {
            doc.mark_web_animation_target_dirty(&target);
        }
    }

    fn sync_css_binding_state(&self, binding: &CssAnimationBinding, no_gc: Option<&NoGC>) {
        if self.css_removed_by_css.get() {
            return;
        }
        let Some(target) = self.css_event_target_node() else {
            return;
        };
        let doc = target.owner_document();
        let now_s = doc.current_animation_timeline_value();
        let key = AnimationSetKey::new(binding.node, binding.pseudo_element.clone());
        let play_state = self.play_state();
        let wants_canceled = play_state == AnimationPlayState::Idle
            || self.timeline.get().is_none()
            || self.associated_effect.get().is_none();
        let ct_s = self.current_time_ms().unwrap_or(0.0) / 1000.0;
        let was_js_canceled = self.css_canceled_by_js.get();
        let mut updated_start_bits = None;
        let mut revived_in_stylo = false;

        {
            let sets = doc.animation_manager().sets();
            let mut write_sets = sets.sets.write();
            if let Some(set) = write_sets.get_mut(&key) {
                if binding.is_transition {
                    let target_bits = binding.occurrence_or_start_bits.get();
                    if let Some(tr) = set.transitions.iter_mut().find(|tr| {
                        (tr.state != StyleAnimationState::Canceled || (was_js_canceled && !wants_canceled))
                            && tr.property_animation.property_id().name().as_ref() == binding.name
                            && tr.start_time.to_bits() == target_bits
                    }) {
                        let dur = tr.property_animation.duration;
                        tr.state = if wants_canceled {
                            StyleAnimationState::Canceled
                        } else {
                            revived_in_stylo = true;
                            match play_state {
                                AnimationPlayState::Idle => StyleAnimationState::Canceled,
                                AnimationPlayState::Paused => {
                                    let p = if dur > 0.0 {
                                        (ct_s - tr.delay) / dur
                                    } else {
                                        1.0
                                    };
                                    StyleAnimationState::Paused(p)
                                },
                                AnimationPlayState::Running | AnimationPlayState::Finished => {
                                    tr.start_time = now_s + tr.delay - ct_s;
                                    updated_start_bits = Some(tr.start_time.to_bits());
                                    next_running_or_finished_css_state(
                                        &tr.state,
                                        play_state,
                                        tr.start_time > now_s,
                                    )
                                },
                            }
                        };
                    }
                } else {
                    let target_occ = binding.occurrence_or_start_bits.get();
                    let mut occ = 0u64;
                    let mut matched_idx = None;
                    for (idx, anim) in set.animations.iter().enumerate() {
                        if anim.state == StyleAnimationState::Canceled
                            || AsRef::<str>::as_ref(&anim.name) != binding.name
                        {
                            continue;
                        }
                        if occ == target_occ {
                            matched_idx = Some(idx);
                            break;
                        }
                        occ += 1;
                    }
                    if matched_idx.is_none() && was_js_canceled && !wants_canceled {
                        matched_idx = set.animations.iter().position(|anim| {
                            anim.state == StyleAnimationState::Canceled
                                && AsRef::<str>::as_ref(&anim.name) == binding.name
                        });
                    }
                    if let Some(anim) = matched_idx.and_then(|idx| set.animations.get_mut(idx)) {
                        if wants_canceled {
                            anim.state = StyleAnimationState::Canceled;
                        } else {
                            revived_in_stylo = true;
                            let dur = anim.duration;
                            let active_s = ct_s - anim.delay;
                            let max_iter = match anim.iteration_state {
                                KeyframesIterationState::Finite(_, m) => (m - 1.0).max(0.0),
                                KeyframesIterationState::Infinite(_) => f64::INFINITY,
                            };
                            let (iter, in_iter_s) = if dur > 0.0 && active_s > 0.0 {
                                let total_iters = active_s / dur;
                                let iter = total_iters.floor().min(max_iter);
                                (iter, active_s - iter * dur)
                            } else {
                                (0.0, active_s)
                            };
                            match &mut anim.iteration_state {
                                KeyframesIterationState::Finite(c, _)
                                | KeyframesIterationState::Infinite(c) => *c = iter,
                            }
                            anim.state = match play_state {
                                AnimationPlayState::Idle => StyleAnimationState::Canceled,
                                AnimationPlayState::Paused => {
                                    let p = if dur > 0.0 {
                                        in_iter_s / dur
                                    } else if active_s >= 0.0 {
                                        1.0
                                    } else {
                                        0.0
                                    };
                                    StyleAnimationState::Paused(p)
                                },
                                AnimationPlayState::Running | AnimationPlayState::Finished => {
                                    anim.started_at = now_s - in_iter_s;
                                    next_running_or_finished_css_state(
                                        &anim.state,
                                        play_state,
                                        anim.started_at > now_s
                                            || self.pending_task.get() == PendingTask::Play,
                                    )
                                },
                            };
                        }
                    }
                }
            }
        }

        if wants_canceled {
            self.css_canceled_by_js.set(true);
        } else if revived_in_stylo {
            self.css_canceled_by_js.set(false);
        }

        if let Some(new_bits) = updated_start_bits {
            self.update_css_binding_occurrence(new_bits);
        }

        if let Some(no_gc) = no_gc {
            target.dirty(no_gc, NodeDamage::Style);
        } else if let Some(elem) = target.downcast::<Element>() {
            doc.mark_web_animation_target_dirty(elem);
        }
    }

    pub(crate) fn queue_playback_event(
        &self,
        event_type: Atom,
        current_time: Option<f64>,
        timeline_time: Option<f64>,
    ) {
        if let Some(doc) = self.event_document() {
            doc.queue_web_animation_event(self, event_type, current_time, timeline_time);
        }
    }

    fn apply_pending_playback_rate(&self) {
        if let Some(rate) = self.pending_playback_rate.take() {
            self.playback_rate.set(rate);
        }
    }

    fn reset_pending_tasks(&self, cx: &mut JSContext) {
        if self.pending_task.get() == PendingTask::None {
            return;
        }
        self.pending_task.set(PendingTask::None);
        self.pending_playback_rate.set(None);
        {
            let ready = self.ready_promise.borrow();
            if ready.is_pending() {
                ready.reject_error(cx, Error::Abort(None));
                ready.set_promise_is_handled(cx);
            }
        }
        let next_ready = Promise::new(cx, &self.global());
        next_ready.resolve_native(cx, self);
        *self.ready_promise.borrow_mut() = next_ready.to_traced();
    }

    pub(crate) fn resolve_pending_task(&self, cx: &mut JSContext, ready_time: f64) {
        match self.pending_task.get() {
            PendingTask::None => {},
            PendingTask::Play => {
                if !self.can_resolve_pending_task() {
                    return;
                }
                let prev_ct = self.current_time_ms();
                let had_hold = self.hold_time.get().is_some();
                let prev_hold = self.hold_time.get();
                self.apply_pending_playback_rate();
                let rate = self.playback_rate.get();
                if had_hold {
                    let ht = prev_hold.unwrap_or(0.0);
                    if rate == 0.0 {
                        self.start_time.set(Some(ready_time));
                    } else {
                        self.start_time.set(Some(ready_time - ht / rate));
                        self.hold_time.set(None);
                    }
                } else if let Some(ct) = prev_ct {
                    if rate == 0.0 {
                        self.hold_time.set(Some(ct));
                    } else {
                        self.start_time.set(Some(ready_time - ct / rate));
                    }
                }
                self.pending_task.set(PendingTask::None);
                {
                    let ready = self.ready_promise.borrow();
                    if ready.is_pending() {
                        ready.resolve_native(cx, self);
                    }
                }
                self.update_finished_state(cx, false, false);
                self.sync_to_document_animation_set(Some(cx.no_gc()));
            },
            PendingTask::Pause => {
                if !self.can_resolve_pending_task() {
                    return;
                }
                let ready_ct = if let Some(ht) = self.hold_time.get() {
                    Some(ht)
                } else {
                    self.start_time
                        .get()
                        .map(|st| (ready_time - st) * self.playback_rate.get())
                };
                if let Some(ct) = ready_ct {
                    self.hold_time.set(Some(ct));
                }
                self.start_time.set(None);
                self.apply_pending_playback_rate();
                self.pending_task.set(PendingTask::None);
                {
                    let ready = self.ready_promise.borrow();
                    if ready.is_pending() {
                        ready.resolve_native(cx, self);
                    }
                }
                self.update_finished_state(cx, false, false);
                self.sync_to_document_animation_set(Some(cx.no_gc()));
            },
        }
    }

    pub(crate) fn update_finished_state(
        &self,
        cx: &mut JSContext,
        did_seek: bool,
        synchronously_notify: bool,
    ) {
        let prev_hold = self.hold_time.get();
        let prev_start = self.start_time.get();
        let prev_finished = self.finished_is_resolved.get();
        let end = self.associated_effect_end_ms();
        let rate = self.playback_rate.get();
        let tl_t = self.timeline_current_time_ms();
        let unconstrained_ct = if did_seek {
            self.current_time_ms()
        } else if self.hold_time.get().is_none() {
            tl_t.zip(self.start_time.get()).map(|(t, s)| (t - s) * rate)
        } else {
            self.hold_time.get()
        };

        if let Some(uct) = unconstrained_ct
            && self.start_time.get().is_some()
            && self.pending_task.get() == PendingTask::None
        {
            if rate > 0.0 && uct >= end {
                let target_hold = if did_seek {
                    uct
                } else {
                    self.hold_time.get().map_or(end, |prev| prev.max(end))
                };
                self.hold_time.set(Some(target_hold));
            } else if rate < 0.0 && uct <= 0.0 {
                let target_hold = if did_seek {
                    uct
                } else {
                    self.hold_time.get().map_or(0.0, |prev| prev.min(0.0))
                };
                self.hold_time.set(Some(target_hold));
            } else if rate != 0.0
                && let Some(t) = tl_t
            {
                if did_seek && self.hold_time.get().is_some() {
                    self.start_time.set(Some(t - uct / rate));
                }
                self.hold_time.set(None);
            }
        }

        let currently_finished = self.play_state() == AnimationPlayState::Finished;
        if self.finished_is_resolved.get() && !currently_finished {
            let next_finished = Promise::new(cx, &self.global());
            *self.finished_promise.borrow_mut() = next_finished.to_traced();
            self.finished_is_resolved.set(false);
            self.finish_notification_microtask_queued.set(false);
        }

        if !self.finished_is_resolved.get()
            && currently_finished
            && self.pending_task.get() == PendingTask::None
        {
            if synchronously_notify {
                self.finish_notification_steps(cx);
            } else if !self.finish_notification_microtask_queued.get() {
                self.finish_notification_microtask_queued.set(true);
                self.global().enqueue_microtask(
                    cx,
                    Box::new(FinishNotificationMicrotask {
                        animation: Dom::from_ref(self),
                    }),
                );
            }
        }

        if self.hold_time.get() != prev_hold
            || self.start_time.get() != prev_start
            || self.finished_is_resolved.get() != prev_finished
        {
            self.sync_to_document_animation_set(Some(cx.no_gc()));
        }
    }

    fn finish_notification_steps(&self, cx: &mut JSContext) {
        self.finish_notification_microtask_queued.set(false);
        if self.play_state() != AnimationPlayState::Finished
            || self.pending_task.get() != PendingTask::None
            || self.finished_is_resolved.get()
        {
            return;
        }
        self.finished_is_resolved.set(true);
        {
            let finished = self.finished_promise.borrow();
            if finished.is_pending() {
                finished.resolve_native(cx, self);
            }
        }
        self.queue_playback_event(
            Atom::from("finish"),
            self.current_time_ms(),
            self.timeline_current_time_ms(),
        );
    }

    pub(crate) fn notify_effect_timing_changed(&self, cx: &mut JSContext) {
        self.update_finished_state(cx, false, false);
        self.register_with_documents();
    }

    fn detach_effect(&self, cx: &mut JSContext) {
        self.remove_from_document_animation_set(Some(cx.no_gc()));
        self.associated_effect.set(None);
        self.update_finished_state(cx, false, false);
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-timeline-of-an-animation>
    fn set_the_timeline(&self, cx: &mut JSContext, new_timeline: Option<&AnimationTimeline>) {
        if self.timeline.get().as_deref() == new_timeline {
            return;
        }
        if new_timeline.is_none()
            && self.is_css_backed()
            && !self.is_css_transition()
            && !self.syncing_from_css.get()
        {
            self.css_last_active_time_s
                .set(self.snapshot_active_time_for_cancel());
        }
        self.timeline.set(new_timeline);
        if new_timeline.is_some() && self.start_time.get().is_some() {
            self.hold_time.set(None);
        }
        self.update_finished_state(cx, false, false);
        self.register_with_documents();
    }

    /// <https://drafts.csswg.org/web-animations-1/#animation-set-the-associated-effect-of-an-animation>
    fn set_the_associated_effect(&self, cx: &mut JSContext, effect: Option<&AnimationEffect>) {
        if self.associated_effect.get().as_deref() == effect {
            return;
        }
        if let Some(old_effect) = self.associated_effect.get() {
            self.remove_from_document_animation_set(Some(cx.no_gc()));
            old_effect.set_associated_animation(None);
        }
        if let Some(new_effect) = effect {
            if let Some(prev_anim) = new_effect.associated_animation()
                && &*prev_anim != self
            {
                prev_anim.detach_effect(cx);
            }
            new_effect.set_associated_animation(Some(self));
        }
        self.associated_effect.set(effect);
        self.update_finished_state(cx, false, false);
        self.register_with_documents();
    }

    fn silently_set_current_time(&self, new_ct: Option<f64>) {
        match new_ct {
            None => {
                self.start_time.set(None);
            },
            Some(ct) => {
                let tl_t = self.timeline_current_time_ms();
                let rate = self.playback_rate.get();
                if self.hold_time.get().is_some()
                    || self.start_time.get().is_none()
                    || tl_t.is_none()
                    || rate == 0.0
                {
                    self.hold_time.set(Some(ct));
                } else if let Some(t) = tl_t {
                    self.start_time.set(Some(t - ct / rate));
                }
                if tl_t.is_none() {
                    self.start_time.set(None);
                }
            },
        }
    }

    fn apply_playback_rate_sync(&self, cx: &mut JSContext, rate: f64) {
        self.css_timing_overridden.set(true);
        self.pending_playback_rate.set(None);
        let prev_ct = self.current_time_ms();
        self.playback_rate.set(rate);
        if prev_ct.is_some() {
            self.silently_set_current_time(prev_ct);
        }
        self.update_finished_state(cx, true, false);
        self.register_with_documents();
    }

    fn play_animation(&self, cx: &mut JSContext, auto_rewind: bool) -> ErrorResult {
        let eff_rate = self.effective_playback_rate();
        let end = self.associated_effect_end_ms();
        let ct = self.current_time_ms();

        let seek_time = if eff_rate < 0.0
            && (ct.is_none() || (auto_rewind && (ct <= Some(0.0) || ct > Some(end))))
        {
            if end.is_infinite() {
                return Err(Error::InvalidState(None));
            }
            Some(end)
        } else if eff_rate > 0.0
            && (ct.is_none() || (auto_rewind && (ct < Some(0.0) || ct >= Some(end))))
        {
            Some(0.0)
        } else if eff_rate == 0.0 && ct.is_none() {
            Some(0.0)
        } else {
            None
        };

        self.css_play_state_overridden.set(true);
        if seek_time.is_some() || self.pending_playback_rate.get().is_some() {
            self.css_timing_overridden.set(true);
        }

        let aborted_pause = self.pending_task.get() == PendingTask::Pause;
        let has_pending_ready = self.pending_task.get() != PendingTask::None;

        if self.hold_time.get().is_none()
            && seek_time.is_none()
            && !aborted_pause
            && self.pending_playback_rate.get().is_none()
            && self.start_time.get().is_some()
        {
            self.register_with_documents();
            return Ok(());
        }

        if !has_pending_ready {
            let next_ready = Promise::new(cx, &self.global());
            *self.ready_promise.borrow_mut() = next_ready.to_traced();
        }
        if let Some(st) = seek_time {
            self.hold_time.set(Some(st));
        }
        if self.hold_time.get().is_some() {
            self.start_time.set(None);
        }
        self.pending_task.set(PendingTask::Play);
        self.update_finished_state(cx, false, false);
        self.register_with_documents();
        Ok(())
    }
}

impl AnimationMethods<crate::DomTypeHolder> for Animation {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        effect: Option<&AnimationEffect>,
        timeline: Option<Option<&AnimationTimeline>>,
    ) -> DomRoot<Self> {
        let animation = Self::new_with_proto(cx, window.upcast(), proto);

        let chosen_timeline = match timeline {
            Some(explicit_tl) => explicit_tl.map(DomRoot::from_ref),
            None => {
                let document = window.document_unrooted(cx.no_gc());
                Some(DomRoot::upcast(document.Timeline()))
            },
        };
        animation.set_the_timeline(cx, chosen_timeline.as_deref());
        animation.set_the_associated_effect(cx, effect);

        animation
    }

    fn Id(&self) -> DOMString {
        DOMString::from(self.id.borrow().as_str())
    }

    fn SetId(&self, id: DOMString) {
        *self.id.borrow_mut() = id.to_string();
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn GetEffect(&self) -> Option<DomRoot<AnimationEffect>> {
        self.associated_effect.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-effect>
    fn SetEffect(&self, cx: &mut JSContext, effect: Option<&AnimationEffect>) {
        self.set_the_associated_effect(cx, effect);
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn GetTimeline(&self) -> Option<DomRoot<AnimationTimeline>> {
        self.timeline.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animation-animation-effect-timeline-timeline>
    fn SetTimeline(&self, cx: &mut JSContext, timeline: Option<&AnimationTimeline>) {
        self.set_the_timeline(cx, timeline);
    }

    fn GetStartTime(&self) -> Option<Finite<f64>> {
        self.start_time.get().and_then(Finite::new)
    }

    fn SetStartTime(&self, cx: &mut JSContext, value: Option<Finite<f64>>) {
        self.css_timing_overridden.set(true);
        let prev_ct = self.current_time_ms();
        let new_start = value.map(|v| *v);
        self.start_time.set(new_start);
        let tl_t = self.timeline_current_time_ms();
        if new_start.is_some() && tl_t.is_some() {
            if self.playback_rate.get() != 0.0 {
                self.hold_time.set(None);
            }
        } else {
            self.hold_time.set(prev_ct);
        }
        if self.pending_task.get() != PendingTask::None {
            self.apply_pending_playback_rate();
            self.pending_task.set(PendingTask::None);
            let ready = self.ready_promise.borrow();
            if ready.is_pending() {
                ready.resolve_native(cx, self);
            }
        }
        self.update_finished_state(cx, true, false);
        self.register_with_documents();
    }

    fn GetCurrentTime(&self) -> Option<Finite<f64>> {
        self.current_time_ms().and_then(Finite::new)
    }

    fn SetCurrentTime(&self, cx: &mut JSContext, value: Option<Finite<f64>>) -> ErrorResult {
        if value.is_none() {
            if self.current_time_ms().is_some() {
                return Err(Error::Type(
                    c"Cannot set currentTime to null when it is already resolved".to_owned(),
                ));
            }
            return Ok(());
        }
        self.css_timing_overridden.set(true);
        self.silently_set_current_time(value.map(|v| *v));
        if self.pending_task.get() == PendingTask::Pause {
            self.hold_time.set(value.map(|v| *v));
            self.apply_pending_playback_rate();
            self.start_time.set(None);
            self.pending_task.set(PendingTask::None);
            let ready = self.ready_promise.borrow();
            if ready.is_pending() {
                ready.resolve_native(cx, self);
            }
        }
        self.update_finished_state(cx, true, false);
        self.register_with_documents();
        Ok(())
    }

    fn PlaybackRate(&self) -> Finite<f64> {
        Finite::new(self.playback_rate.get()).unwrap_or_else(|| Finite::wrap(1.0))
    }

    fn SetPlaybackRate(&self, cx: &mut JSContext, value: Finite<f64>) {
        self.apply_playback_rate_sync(cx, *value);
    }

    fn PlayState(&self) -> AnimationPlayState {
        self.play_state()
    }

    fn ReplaceState(&self) -> AnimationReplaceState {
        self.replace_state.get()
    }

    fn Pending(&self) -> bool {
        self.is_pending()
    }

    /// <https://drafts.csswg.org/web-animations-2/#dom-animation-overallprogress>
    fn GetOverallProgress(&self) -> Option<Finite<f64>> {
        self.associated_effect.get()?;
        let ct = self.current_time_ms()?;
        let end = self.associated_effect_end_ms();
        let progress = if end == 0.0 {
            if ct < 0.0 { 0.0 } else { 1.0 }
        } else if end.is_infinite() {
            0.0
        } else {
            (ct / end).clamp(0.0, 1.0)
        };
        Finite::new(progress)
    }

    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        self.ready_promise.borrow().root(cx)
    }

    fn Finished(&self, cx: &mut JSContext) -> RootedPromise {
        self.finished_promise.borrow().root(cx)
    }

    event_handler!(finish, GetOnfinish, SetOnfinish);
    event_handler!(cancel, GetOncancel, SetOncancel);
    event_handler!(remove, GetOnremove, SetOnremove);

    fn Cancel(&self, cx: &mut JSContext) {
        self.handle_css_cancel_events();
        if self.play_state() != AnimationPlayState::Idle {
            self.reset_pending_tasks(cx);
            {
                let finished = self.finished_promise.borrow();
                if !self.finished_is_resolved.get() && finished.is_pending() {
                    finished.reject_error(cx, Error::Abort(None));
                    finished.set_promise_is_handled(cx);
                }
            }
            let next_finished = Promise::new(cx, &self.global());
            *self.finished_promise.borrow_mut() = next_finished.to_traced();
            self.finished_is_resolved.set(false);
            self.finish_notification_microtask_queued.set(false);
            self.queue_playback_event(atom!("cancel"), None, self.timeline_current_time_ms());
        }
        self.start_time.set(None);
        self.hold_time.set(None);
        if !self.syncing_from_css.get() {
            self.sync_to_document_animation_set(Some(cx.no_gc()));
        }
    }

    fn Finish(&self, cx: &mut JSContext) -> ErrorResult {
        let eff_rate = self.effective_playback_rate();
        let end = self.associated_effect_end_ms();
        if eff_rate == 0.0 || (eff_rate > 0.0 && end.is_infinite()) {
            return Err(Error::InvalidState(None));
        }
        self.css_timing_overridden.set(true);

        self.apply_pending_playback_rate();
        let rate = self.playback_rate.get();
        let limit = if rate > 0.0 { end } else { 0.0 };

        let tl_t = self.timeline_current_time_ms();
        self.hold_time.set(Some(limit));
        if let Some(t) = tl_t {
            self.start_time.set(Some(t - limit / rate));
        } else {
            self.start_time.set(None);
        }

        if self.pending_task.get() != PendingTask::None {
            self.pending_task.set(PendingTask::None);
            let ready = self.ready_promise.borrow();
            if ready.is_pending() {
                ready.resolve_native(cx, self);
            }
        }

        self.update_finished_state(cx, true, true);
        self.register_with_documents();
        Ok(())
    }

    fn Play(&self, cx: &mut JSContext) -> ErrorResult {
        self.play_animation(cx, true)
    }

    fn Pause(&self, cx: &mut JSContext) -> ErrorResult {
        let was_idle = self.play_state() == AnimationPlayState::Idle;
        if !was_idle
            && (self.pending_task.get() == PendingTask::Pause
                || (self.start_time.get().is_none() && self.pending_task.get() == PendingTask::None))
        {
            self.css_play_state_overridden.set(true);
            return Ok(());
        }

        if self.current_time_ms().is_none() {
            let eff_rate = self.effective_playback_rate();
            let end = self.associated_effect_end_ms();
            if eff_rate >= 0.0 {
                self.hold_time.set(Some(0.0));
            } else if end.is_infinite() {
                return Err(Error::InvalidState(None));
            } else {
                self.hold_time.set(Some(end));
            }
        }

        self.css_play_state_overridden.set(true);
        let has_pending_ready = self.pending_task.get() != PendingTask::None;
        if !has_pending_ready {
            let next_ready = Promise::new(cx, &self.global());
            *self.ready_promise.borrow_mut() = next_ready.to_traced();
        }
        self.pending_task.set(PendingTask::Pause);
        self.update_finished_state(cx, false, false);
        self.register_with_documents();
        Ok(())
    }

    fn UpdatePlaybackRate(&self, cx: &mut JSContext, playback_rate: Finite<f64>) {
        self.css_timing_overridden.set(true);
        let prev_state = self.play_state();
        if prev_state == AnimationPlayState::Idle || prev_state == AnimationPlayState::Paused {
            if self.pending_task.get() == PendingTask::None {
                self.apply_playback_rate_sync(cx, *playback_rate);
            } else {
                self.pending_playback_rate.set(Some(*playback_rate));
            }
            return;
        }

        self.pending_playback_rate.set(Some(*playback_rate));
        if self.pending_task.get() == PendingTask::None {
            let next_ready = Promise::new(cx, &self.global());
            *self.ready_promise.borrow_mut() = next_ready.to_traced();
        }
        if let Some(ct) = self.current_time_ms() {
            self.hold_time.set(Some(ct));
        }
        self.start_time.set(None);
        self.pending_task.set(PendingTask::Play);
        self.update_finished_state(cx, false, false);
        self.register_with_documents();
    }

    fn Reverse(&self, cx: &mut JSContext) -> ErrorResult {
        if self.timeline_current_time_ms().is_none() {
            return Err(Error::InvalidState(None));
        }
        let original_pending_rate = self.pending_playback_rate.get();
        let eff_rate = self.effective_playback_rate();
        let reversed_rate = if eff_rate == 0.0 { 0.0 } else { -eff_rate };
        self.pending_playback_rate.set(Some(reversed_rate));
        if let Err(err) = self.play_animation(cx, true) {
            self.pending_playback_rate.set(original_pending_rate);
            return Err(err);
        }
        Ok(())
    }

    fn Persist(&self, _cx: &mut JSContext) {
        self.replace_state.set(AnimationReplaceState::Persisted);
        self.register_with_documents();
    }

    fn CommitStyles(&self, cx: &mut JSContext) -> ErrorResult {
        let Some(effect) = self.associated_effect.get() else {
            return Ok(());
        };
        let Some(kf) = effect.downcast::<KeyframeEffect>() else {
            return Ok(());
        };
        let Some(target) = kf.target_element() else {
            return Ok(());
        };

        if kf.pseudo_element_selector().is_some()
            || (!target.is::<HTMLElement>()
                && !target.is::<SVGElement>()
                && !target.is::<MathMLElement>())
        {
            return Err(Error::NoModificationAllowed(None));
        }

        // Step 1: Flush pending style changes before inspecting rendered/target styles so any
        // prior specified style updates dispatch transitions as expected (`style-change-events`).
        self.sync_to_document_animation_set(Some(cx.no_gc()));

        let target_node = target.upcast::<Node>();
        let window = target.owner_window();
        window.layout_reflow_deprecated(QueryMsg::ClientRectQuery);
        if !target_node.is_connected() || !target_node.is_being_rendered_or_delegates_rendering(None)
        {
            return Err(Error::InvalidState(None));
        }

        let target_props =
            kf.animated_physical_property_ids(target.style().map(|s| s.writing_mode));
        if target_props.is_empty() {
            return Ok(());
        }

        let document = target.owner_document();
        let sets = document.animation_manager().sets();
        let key = AnimationSetKey::new_for_non_pseudo(target_node.to_opaque());
        let include_target = self.play_state() != AnimationPlayState::Idle
            && self.current_time_ms().is_some()
            && effect.is_in_effect_with_inclusive_endpoints(true);
        let temp_inserted =
            if include_target && self.replace_state.get() == AnimationReplaceState::Removed {
                if let Some(entry) = self.build_web_animation_entry(&document, &effect, &kf) {
                    sets.upsert_web_animation(key.clone(), entry);
                    true
                } else {
                    false
                }
            } else {
                false
            };
        let needs_filter_query = include_target || sets.has_web_animations(&key);
        if needs_filter_query {
            sets.set_web_animation_commit_filter(
                key.clone(),
                Some(WebAnimationCommitFilter {
                    target_sequence_number: self.sequence_number,
                    include_target_inclusive: include_target,
                }),
            );
            target_node.dirty(cx.no_gc(), NodeDamage::Style);
        }

        let mut resolved_pairs: Vec<(PropertyId, DOMString)> =
            Vec::with_capacity(target_props.len());
        for pid in target_props {
            let value = window.resolved_style_query(&target, None, pid.clone());
            if !value.is_empty() {
                resolved_pairs.push((pid, value));
            }
        }

        if needs_filter_query {
            sets.set_web_animation_commit_filter(key.clone(), None);
            if temp_inserted {
                sets.remove_web_animation(&key, self.sequence_number);
            }
            target_node.dirty(cx.no_gc(), NodeDamage::Style);
        }

        if resolved_pairs.is_empty() {
            return Ok(());
        }

        let shared_lock = document.style_shared_author_lock();
        let base_url = UrlExtraData(document.base_url().get_arc());
        let quirks_mode = document.quirks_mode();

        let mut attribute_pdb = target
            .style_attribute()
            .safe_borrow_mut(cx.no_gc())
            .take();
        if target.needs_preserved_style_attribute_after_change() {
            attribute_pdb = attribute_pdb.map(|pdb| {
                let cloned = pdb.read_with(&shared_lock.read()).clone();
                Arc::new(shared_lock.wrap(cloned))
            });
        }

        let changed;
        let apply_pairs = |pdb: &mut PropertyDeclarationBlock| -> bool {
            let mut any_changed = false;
            for (pid, val) in &resolved_pairs {
                let mut declarations = SourcePropertyDeclaration::default();
                let parsed = parse_one_declaration_into(
                    &mut declarations,
                    pid.clone(),
                    &val.str(),
                    Origin::Author,
                    &base_url,
                    Some(window.css_error_reporter()),
                    ParsingMode::DEFAULT,
                    quirks_mode,
                    CssRuleType::Style,
                );
                if parsed.is_err() {
                    continue;
                }
                let mut updates = Default::default();
                if pdb.prepare_for_update(&declarations, Importance::Normal, &mut updates) {
                    pdb.update(declarations.drain(), Importance::Normal, &mut updates);
                    any_changed = true;
                }
            }
            any_changed
        };

        let attribute_pdb = if let Some(pdb) = attribute_pdb {
            let mut guard = shared_lock.write();
            let writable = pdb.write_with(&mut guard);
            changed = apply_pairs(writable);
            pdb
        } else {
            let mut new_pdb = PropertyDeclarationBlock::new();
            changed = apply_pairs(&mut new_pdb) && !new_pdb.declarations().is_empty();
            if !changed {
                return Ok(());
            }
            Arc::new(shared_lock.wrap(new_pdb))
        };

        if !changed {
            *target.style_attribute().safe_borrow_mut(cx.no_gc()) = Some(attribute_pdb);
            return Ok(());
        }

        target.set_attribute(
            cx,
            &local_name!("style"),
            AttrValue::from_declaration(attribute_pdb, shared_lock.clone()),
        );

        Ok(())
    }
}

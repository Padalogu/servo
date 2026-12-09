/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use cssparser::Parser;
use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::AnimationEffectBinding::{
    AnimationEffectMethods, ComputedEffectTiming, EffectTiming, FillMode, OptionalEffectTiming,
    PlaybackDirection,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::error::{Error, Fallible};
use script_bindings::num::Finite;
use script_bindings::reflector::Reflector;
use script_bindings::root::{Dom, DomRoot};
use script_bindings::str::DOMString;
use style::parser::Parse;
use style::stylesheets::CssRuleType;
use style::values::generics::easing::{BeforeFlag, TimingKeyword};
use style::values::specified::TimingFunction;
use style_traits::{ParsingMode, ToCss};

use crate::css::css::parser_context_for_document;
use crate::dom::animations::animation::Animation;
use crate::dom::bindings::codegen::UnionTypes::UnrestrictedDoubleOrString;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::{Document, Window};

/// Parses a CSS `<easing-function>` string according to the Web Animations specification.
pub(crate) fn parse_easing_function(
    document: &Document,
    input: &str,
) -> Result<TimingFunction, Error> {
    let mut parser = Parser::new(input);
    let urlextradata = document.url().into_url().into();
    let parser_context = parser_context_for_document(
        document,
        CssRuleType::Style,
        ParsingMode::DEFAULT,
        &urlextradata,
    );
    parser
        .parse_entirely(|p| TimingFunction::parse(&parser_context, p))
        .map_err(|_| Error::Type(c"\"easing\" is not a valid timing function".to_owned()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EffectPhase {
    Before,
    Active,
    After,
    Idle,
}

struct ComputedTimingState {
    start_delay: f64,
    end_delay: f64,
    fill_mode: FillMode,
    iteration_start: f64,
    iteration_count: f64,
    computed_duration: f64,
    playback_direction: PlaybackDirection,
    easing_css: DOMString,
    end_time: f64,
    active_duration: f64,
    local_time: Option<f64>,
    phase: EffectPhase,
    active_time: Option<f64>,
    progress: Option<f64>,
    current_iteration: Option<f64>,
}

/// <https://drafts.csswg.org/web-animations-1/#animationeffect>
#[dom_struct]
pub(crate) struct AnimationEffect {
    reflector: Reflector,

    /// The window that this `AnimationEffect` was constructed in.
    window: Dom<Window>,

    /// The `Animation` currently associated with this effect, if any.
    associated_animation: MutNullableDom<Animation>,

    specified_timing_properties: DomRefCell<SpecifiedTimingProperties>,
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
pub(crate) struct SpecifiedTimingProperties {
    /// <https://drafts.csswg.org/web-animations-1/#start-delay>
    start_delay: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#end-delay>
    end_delay: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#fill-mode>
    fill_mode: FillMode,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-count>
    iteration_count: f64,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-start>
    iteration_start: Finite<f64>,

    /// <https://drafts.csswg.org/web-animations-1/#iteration-duration>
    iteration_duration: IterationDurationOrAuto,

    /// <https://drafts.csswg.org/web-animations-1/#playback-direction>
    playback_direction: PlaybackDirection,

    /// <https://drafts.csswg.org/css-easing-2/#easing-function>
    #[no_trace]
    easing_function: TimingFunction,
}

impl AnimationEffect {
    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            reflector: Reflector::new(),
            window: Dom::from_ref(window),
            associated_animation: Default::default(),
            specified_timing_properties: DomRefCell::new(SpecifiedTimingProperties {
                start_delay: Finite::wrap(0.0),
                end_delay: Finite::wrap(0.0),
                fill_mode: FillMode::Auto,
                iteration_count: 1.0,
                iteration_start: Finite::wrap(0.0),
                iteration_duration: IterationDurationOrAuto::Auto,
                playback_direction: PlaybackDirection::Normal,
                easing_function: TimingFunction::Keyword(TimingKeyword::Linear),
            }),
        }
    }

    pub(crate) fn window(&self) -> &Window {
        &self.window
    }

    pub(crate) fn associated_animation(&self) -> Option<DomRoot<Animation>> {
        self.associated_animation.get()
    }

    pub(crate) fn set_associated_animation(&self, animation: Option<&Animation>) {
        self.associated_animation.set(animation);
    }

    pub(crate) fn clone_timing_from(&self, source: &AnimationEffect) {
        let src = source.specified_timing_properties.borrow().clone();
        *self.specified_timing_properties.borrow_mut() = src;
    }

    pub(crate) fn to_style_timing(
        &self,
        start_time_ms: Option<f64>,
        hold_time_ms: Option<f64>,
        fixed_current_time_ms: Option<f64>,
        timeline_offset_ms: f64,
        tracks_document_timeline: bool,
        playback_rate: f64,
    ) -> style::animation::WebAnimationTiming {
        let timing = self.specified_timing_properties.borrow();
        let fill_mode = match timing.fill_mode {
            FillMode::Auto | FillMode::None => style::animation::WebAnimationFillMode::None,
            FillMode::Forwards => style::animation::WebAnimationFillMode::Forwards,
            FillMode::Backwards => style::animation::WebAnimationFillMode::Backwards,
            FillMode::Both => style::animation::WebAnimationFillMode::Both,
        };
        let direction = match timing.playback_direction {
            PlaybackDirection::Normal => style::animation::WebAnimationDirection::Normal,
            PlaybackDirection::Reverse => style::animation::WebAnimationDirection::Reverse,
            PlaybackDirection::Alternate => style::animation::WebAnimationDirection::Alternate,
            PlaybackDirection::Alternate_reverse => {
                style::animation::WebAnimationDirection::AlternateReverse
            },
        };
        style::animation::WebAnimationTiming {
            start_time_ms,
            hold_time_ms,
            fixed_current_time_ms,
            timeline_offset_ms,
            tracks_document_timeline,
            playback_rate,
            delay_ms: *timing.start_delay,
            end_delay_ms: *timing.end_delay,
            fill_mode,
            iteration_start: *timing.iteration_start,
            iteration_count: timing.iteration_count,
            iteration_duration_ms: timing.iteration_duration.computed_value(),
            direction,
            easing: timing.easing_function.to_computed_value_without_context(),
        }
    }

    pub(crate) fn css_timing_params_ms(&self) -> (f64, f64, f64) {
        let timing = self.specified_timing_properties.borrow();
        let delay_ms = *timing.start_delay;
        let iter_dur_ms = timing.iteration_duration.computed_value();
        let iterations = timing.iteration_count;
        (delay_ms, iter_dur_ms, iterations)
    }

    pub(crate) fn end_time_ms(&self) -> f64 {
        let timing = self.specified_timing_properties.borrow();
        let iter_dur = timing.iteration_duration.computed_value();
        let active_dur = if timing.iteration_count == 0.0 || iter_dur == 0.0 {
            0.0
        } else {
            iter_dur * timing.iteration_count
        };
        if active_dur.is_infinite() {
            f64::INFINITY
        } else {
            (*timing.start_delay + active_dur + *timing.end_delay).max(0.0)
        }
    }

    fn compute_timing_state(&self) -> ComputedTimingState {
        self.compute_timing_state_with_inclusive_endpoints(false)
    }

    fn compute_timing_state_with_inclusive_endpoints(
        &self,
        inclusive_endpoints: bool,
    ) -> ComputedTimingState {
        let timing = self.specified_timing_properties.borrow();
        let start_delay = *timing.start_delay;
        let end_delay = *timing.end_delay;
        let fill_mode = if timing.fill_mode == FillMode::Auto {
            FillMode::None
        } else {
            timing.fill_mode
        };
        let iteration_start = *timing.iteration_start;
        let iteration_count = timing.iteration_count;
        let computed_duration = timing.iteration_duration.computed_value();
        let playback_direction = timing.playback_direction;
        let easing_css: DOMString = timing.easing_function.to_css_string().into();

        let active_duration = if iteration_count == 0.0 || computed_duration == 0.0 {
            0.0
        } else {
            computed_duration * iteration_count
        };
        let end_time = if active_duration.is_infinite() {
            f64::INFINITY
        } else {
            (start_delay + active_duration + end_delay).max(0.0)
        };

        let anim = self.associated_animation.get();
        let local_time = anim.as_ref().and_then(|a| a.current_time_ms());
        let anim_backwards = anim
            .as_ref()
            .is_some_and(|a| a.effective_playback_rate() < 0.0);

        let before_active = start_delay.min(end_time).max(0.0);
        let active_after = if active_duration.is_infinite() {
            f64::INFINITY
        } else {
            (start_delay + active_duration).min(end_time).max(0.0)
        };

        let phase = match local_time {
            None => EffectPhase::Idle,
            Some(lt)
                if lt < before_active
                    || (!inclusive_endpoints && anim_backwards && lt == before_active) =>
            {
                EffectPhase::Before
            },
            Some(lt)
                if lt > active_after
                    || (!inclusive_endpoints && !anim_backwards && lt == active_after) =>
            {
                EffectPhase::After
            },
            Some(_) => EffectPhase::Active,
        };

        let active_time = match (phase, local_time) {
            (EffectPhase::Idle, _) | (_, None) => None,
            (EffectPhase::Before, Some(lt)) => {
                if matches!(fill_mode, FillMode::Backwards | FillMode::Both) {
                    Some((lt - start_delay).max(0.0))
                } else {
                    None
                }
            },
            (EffectPhase::Active, Some(lt)) => Some(lt - start_delay),
            (EffectPhase::After, Some(lt)) => {
                if matches!(fill_mode, FillMode::Forwards | FillMode::Both) {
                    let uncapped = (lt - start_delay).max(0.0);
                    Some(if active_duration.is_infinite() {
                        uncapped
                    } else {
                        uncapped.min(active_duration)
                    })
                } else {
                    None
                }
            },
        };

        let (progress, current_iteration) = if let Some(at) = active_time {
            let base_progress = if computed_duration == 0.0 {
                if phase == EffectPhase::Before {
                    0.0
                } else {
                    iteration_count
                }
            } else {
                at / computed_duration
            };
            let overall_progress = base_progress + iteration_start;

            let mut simple_iter_progress = if overall_progress.is_infinite() {
                iteration_start % 1.0
            } else {
                overall_progress % 1.0
            };
            if simple_iter_progress == 0.0
                && matches!(phase, EffectPhase::Active | EffectPhase::After)
                && at == active_duration
                && iteration_count != 0.0
            {
                simple_iter_progress = 1.0;
            }

            let cur_iter = if phase == EffectPhase::After && iteration_count.is_infinite() {
                f64::INFINITY
            } else if simple_iter_progress == 1.0 {
                overall_progress.floor() - 1.0
            } else {
                overall_progress.floor()
            };

            let is_reversed = match playback_direction {
                PlaybackDirection::Normal => false,
                PlaybackDirection::Reverse => true,
                PlaybackDirection::Alternate => {
                    !cur_iter.is_infinite() && (cur_iter.rem_euclid(2.0) == 1.0)
                },
                PlaybackDirection::Alternate_reverse => {
                    cur_iter.is_infinite() || (cur_iter.rem_euclid(2.0) == 0.0)
                },
            };

            let directed_progress = if is_reversed {
                1.0 - simple_iter_progress
            } else {
                simple_iter_progress
            };

            let before_flag = if (phase == EffectPhase::Before && !is_reversed)
                || (phase == EffectPhase::After && is_reversed)
            {
                BeforeFlag::Set
            } else {
                BeforeFlag::Unset
            };

            let computed_tf = timing.easing_function.to_computed_value_without_context();
            let epsilon = if computed_duration > 0.0 && computed_duration.is_finite() {
                (1.0 / (200.0 * (computed_duration / 1000.0))).min(1e-6)
            } else {
                1e-6
            };
            let transformed = computed_tf.calculate_output(directed_progress, before_flag, epsilon);

            (Some(transformed), Some(cur_iter))
        } else {
            (None, None)
        };

        ComputedTimingState {
            start_delay,
            end_delay,
            fill_mode,
            iteration_start,
            iteration_count,
            computed_duration,
            playback_direction,
            easing_css,
            end_time,
            active_duration,
            local_time,
            phase,
            active_time,
            progress,
            current_iteration,
        }
    }

    pub(crate) fn is_in_effect(&self) -> bool {
        self.is_in_effect_with_inclusive_endpoints(false)
    }

    pub(crate) fn is_in_effect_with_inclusive_endpoints(&self, inclusive_endpoints: bool) -> bool {
        self.compute_timing_state_with_inclusive_endpoints(inclusive_endpoints)
            .active_time
            .is_some()
    }

    pub(crate) fn is_current(&self) -> bool {
        let Some(anim) = self.associated_animation.get() else {
            return false;
        };
        let state = self.compute_timing_state();
        if state.local_time.is_none() {
            return false;
        }
        let rate = anim.effective_playback_rate();
        state.phase == EffectPhase::Active
            || (state.phase == EffectPhase::Before && rate > 0.0)
            || (state.phase == EffectPhase::After && rate < 0.0)
    }

    /// <https://drafts.csswg.org/web-animations-1/#update-the-timing-properties-of-an-animation-effect>
    pub(crate) fn update_the_timing_properties(
        &self,
        input: &OptionalEffectTiming,
    ) -> Fallible<()> {
        // Step 1. If the iterationStart member of input exists and is less than zero,
        // throw a TypeError and abort this procedure.
        if input
            .iterationStart
            .is_some_and(|iteration_start| *iteration_start < 0.0)
        {
            return Err(Error::Type(
                c"Negative values for iterationStart are not allowed".to_owned(),
            ));
        }

        // Step 2. If the iterations member of input exists, and is less than zero or is the value NaN,
        // throw a TypeError and abort this procedure.
        if input
            .iterations
            .is_some_and(|iterations| iterations < 0.0 || iterations.is_nan())
        {
            return Err(Error::Type(
                c"\"iterations\" must be a positive number".to_owned(),
            ));
        }

        // Step 3. If the duration member of input exists, and is less than zero, is the value NaN,
        // or is a string other than the lowercase auto, throw a TypeError and abort this procedure.
        let Ok(duration) = input
            .duration
            .as_ref()
            .map(|duration| match duration {
                UnrestrictedDoubleOrString::UnrestrictedDouble(double) => {
                    if *double < 0.0 || double.is_nan() {
                        Err(())
                    } else {
                        Ok(IterationDurationOrAuto::Duration(*double))
                    }
                },
                UnrestrictedDoubleOrString::String(string) => {
                    if string == "auto" {
                        Ok(IterationDurationOrAuto::Auto)
                    } else {
                        Err(())
                    }
                },
            })
            .transpose()
        else {
            return Err(Error::Type(
                c"\"duration\" must be a positive number".to_owned(),
            ));
        };

        // Step 4. If the easing member of input exists but cannot be parsed using the <easing-function> production,
        // throw a TypeError and abort this procedure.
        let easing = input
            .easing
            .as_ref()
            .map(|easing| {
                let document = self.window.Document();
                parse_easing_function(&document, &easing.str())
            })
            .transpose()?;

        // Step 5. Assign each member that exists in input to the corresponding timing property of effect.
        let mut specified_timing_properties = self.specified_timing_properties.borrow_mut();
        if let Some(start_delay) = input.delay {
            specified_timing_properties.start_delay = start_delay;
        }
        if let Some(end_delay) = input.endDelay {
            specified_timing_properties.end_delay = end_delay;
        }
        if let Some(fill) = input.fill {
            specified_timing_properties.fill_mode = fill;
        }
        if let Some(iteration_start) = input.iterationStart {
            specified_timing_properties.iteration_start = iteration_start;
        }
        if let Some(iterations) = input.iterations {
            specified_timing_properties.iteration_count = iterations;
        }
        if let Some(duration) = duration {
            specified_timing_properties.iteration_duration = duration;
        }
        if let Some(direction) = input.direction {
            specified_timing_properties.playback_direction = direction;
        }
        if let Some(easing) = easing {
            specified_timing_properties.easing_function = easing;
        }
        Ok(())
    }
}

impl AnimationEffectMethods<crate::DomTypeHolder> for AnimationEffect {
    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-gettiming>
    fn GetTiming(&self) -> EffectTiming {
        let specified_timing_properties = self.specified_timing_properties.borrow();
        EffectTiming {
            delay: specified_timing_properties.start_delay,
            direction: specified_timing_properties.playback_direction,
            duration: specified_timing_properties.iteration_duration.into(),
            easing: specified_timing_properties
                .easing_function
                .to_css_string()
                .into(),
            endDelay: specified_timing_properties.end_delay,
            fill: specified_timing_properties.fill_mode,
            iterationStart: specified_timing_properties.iteration_start,
            iterations: specified_timing_properties.iteration_count,
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-getcomputedtiming>
    fn GetComputedTiming(&self) -> ComputedEffectTiming {
        let state = self.compute_timing_state();
        ComputedEffectTiming {
            parent: EffectTiming {
                delay: Finite::wrap(state.start_delay),
                direction: state.playback_direction,
                duration: UnrestrictedDoubleOrString::UnrestrictedDouble(state.computed_duration),
                easing: state.easing_css,
                endDelay: Finite::wrap(state.end_delay),
                fill: state.fill_mode,
                iterationStart: Finite::wrap(state.iteration_start),
                iterations: state.iteration_count,
            },
            startTime: Some(Finite::wrap(0.0)),
            endTime: Some(state.end_time),
            activeDuration: Some(state.active_duration),
            localTime: Some(state.local_time.and_then(Finite::new)),
            progress: Some(state.progress.and_then(Finite::new)),
            currentIteration: Some(state.current_iteration),
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-animationeffect-updatetiming>
    fn UpdateTiming(&self, cx: &mut JSContext, timing: &OptionalEffectTiming) -> Fallible<()> {
        self.update_the_timing_properties(timing)?;
        if let Some(anim) = self.associated_animation.get() {
            anim.notify_effect_timing_changed(cx);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, JSTraceable, MallocSizeOf)]
enum IterationDurationOrAuto {
    Duration(f64),
    Auto,
}

impl IterationDurationOrAuto {
    fn computed_value(&self) -> f64 {
        match self {
            IterationDurationOrAuto::Auto => 0.0,
            IterationDurationOrAuto::Duration(double) => *double,
        }
    }
}

impl From<IterationDurationOrAuto> for UnrestrictedDoubleOrString {
    fn from(value: IterationDurationOrAuto) -> Self {
        match value {
            IterationDurationOrAuto::Auto => {
                UnrestrictedDoubleOrString::String(DOMString::from_static("auto"))
            },
            IterationDurationOrAuto::Duration(double) => {
                UnrestrictedDoubleOrString::UnrestrictedDouble(double)
            },
        }
    }
}

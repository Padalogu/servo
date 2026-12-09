/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use embedder_traits::EventLoopWaker;
use paint_api::display_list::{CompositorOpacityAnimation, CompositorTransformAnimation};
use rustc_hash::FxHashMap;
use servo_base::id::WebViewId;
use servo_config::prefs;
use webrender_api::units::LayoutTransform;
use webrender_api::{ColorF, PropertyBindingKey, PropertyValue};

use crate::painter::Painter;
use crate::refresh_driver::{RefreshDriverObserver, TimerRefreshDriver};
use crate::webview_renderer::WebViewRenderer;

/// The amount of the time the caret blinks before ceasing, in order to preserve power. User
/// activity (a new display list) will reset this.
///
/// TODO: This should be controlled by system settings.
pub(crate) const CARET_BLINK_TIMEOUT: Duration = Duration::from_secs(30);

/// A struct responsible for managing paint-side animations. Currently this only handles text caret
/// blinking, but the idea is that in the future this would handle other types of paint-side
/// animations as well.
///
/// Note: This does not control animations requiring layout (all CSS transitions and animations
/// currently) nor animations due to touch events such as fling.
pub(crate) struct WebContentAnimator {
    event_loop_waker: Box<dyn EventLoopWaker>,
    timer_refresh_driver: Rc<TimerRefreshDriver>,
    caret_visible: Cell<bool>,
    timer_scheduled: Cell<bool>,
    need_update: Arc<AtomicBool>,
    compositor_observer_active: Cell<bool>,
    compositor_frame_advance_pending: Cell<bool>,
}

impl WebContentAnimator {
    pub(crate) fn new(
        event_loop_waker: Box<dyn EventLoopWaker>,
        timer_refresh_driver: Rc<TimerRefreshDriver>,
    ) -> Self {
        Self {
            event_loop_waker,
            timer_refresh_driver,
            caret_visible: Cell::new(true),
            timer_scheduled: Default::default(),
            need_update: Default::default(),
            compositor_observer_active: Cell::new(false),
            compositor_frame_advance_pending: Cell::new(false),
        }
    }

    pub(crate) fn is_compositor_observer_active(&self) -> bool {
        self.compositor_observer_active.get()
    }

    pub(crate) fn set_compositor_observer_active(&self, active: bool) {
        self.compositor_observer_active.set(active);
    }

    pub(crate) fn set_compositor_frame_advance_pending(&self, pending: bool) {
        self.compositor_frame_advance_pending.set(pending);
    }

    pub(crate) fn take_compositor_frame_advance_pending(&self) -> bool {
        self.compositor_frame_advance_pending.replace(false)
    }

    pub(crate) fn schedule_timer_if_necessary(&self) {
        if self.timer_scheduled.get() {
            return;
        }

        let Some(caret_blink_time) = prefs::get().editing_caret_blink_time() else {
            return;
        };

        let event_loop_waker = self.event_loop_waker.clone();
        let need_update = self.need_update.clone();
        self.timer_refresh_driver.queue_timer(
            caret_blink_time,
            Box::new(move || {
                need_update.store(true, Ordering::Relaxed);
                event_loop_waker.wake();
            }),
        );
        self.timer_scheduled.set(true);
    }

    /// Trigger a potential update to this [`WebContentAnimator`], returning `true` if
    /// anything was updated and `false` otherwise.
    pub(crate) fn update(&self, webview_renderers: &FxHashMap<WebViewId, WebViewRenderer>) -> bool {
        if !self.need_update.load(Ordering::Relaxed) {
            return false;
        }

        let mut anything_updated = false;
        for renderer in webview_renderers.values() {
            renderer.for_each_connected_pipeline(&mut |pipeline_details| {
                anything_updated = pipeline_details.animations.update() || anything_updated;
            });
        }

        self.timer_scheduled.set(false);
        self.need_update.store(false, Ordering::Relaxed);

        if !anything_updated {
            // All animations have stopped. When a new blinking caret is activated we want
            // it to start in the visible state, so we set `caret_visible` to true here.
            self.caret_visible.set(true);
            return false;
        }

        self.caret_visible.set(!self.caret_visible.get());
        self.schedule_timer_if_necessary();
        true
    }

    pub(crate) fn values(
        &self,
        webview_renderers: &FxHashMap<WebViewId, WebViewRenderer>,
    ) -> Vec<PropertyValue<ColorF>> {
        let mut colors = Vec::new();
        for renderer in webview_renderers.values() {
            renderer.for_each_connected_pipeline(&mut |pipeline_details| {
                if let Some(property_value) =
                    pipeline_details.animations.values(self.caret_visible.get())
                {
                    colors.push(property_value);
                }
            });
        }
        colors
    }

    /// Advance all active compositor-driven `opacity` and `transform` animations in visible,
    /// unthrottled pipelines to `now`. Returns `(any_changed, any_still_active)`.
    pub(crate) fn update_compositor(
        &self,
        webview_renderers: &FxHashMap<WebViewId, WebViewRenderer>,
        now: Instant,
    ) -> (bool, bool) {
        let mut any_changed = false;
        let mut any_active = false;
        for renderer in webview_renderers.values() {
            if renderer.hidden() {
                continue;
            }
            renderer.for_each_connected_pipeline(&mut |pipeline_details| {
                if pipeline_details.throttled {
                    return;
                }
                let (changed, active) = pipeline_details.animations.update_compositor(now);
                any_changed |= changed;
                any_active |= active;
            });
        }
        if !any_active {
            self.compositor_observer_active.set(false);
        }
        (any_changed, any_active)
    }

    pub(crate) fn has_active_compositor_animations(
        &self,
        webview_renderers: &FxHashMap<WebViewId, WebViewRenderer>,
    ) -> bool {
        let mut any_active = false;
        for renderer in webview_renderers.values() {
            if renderer.hidden() {
                continue;
            }
            renderer.for_each_connected_pipeline(&mut |pipeline_details| {
                if !pipeline_details.throttled
                    && pipeline_details
                        .animations
                        .has_active_compositor_animations()
                {
                    any_active = true;
                }
            });
            if any_active {
                break;
            }
        }
        any_active
    }

    pub(crate) fn compositor_values(
        &self,
        webview_renderers: &FxHashMap<WebViewId, WebViewRenderer>,
    ) -> (Vec<PropertyValue<f32>>, Vec<PropertyValue<LayoutTransform>>) {
        let mut floats = Vec::new();
        let mut transforms = Vec::new();
        for renderer in webview_renderers.values() {
            if renderer.hidden() {
                continue;
            }
            renderer.for_each_connected_pipeline(&mut |pipeline_details| {
                pipeline_details
                    .animations
                    .compositor_values(&mut floats, &mut transforms);
            });
        }
        (floats, transforms)
    }
}

/// A [`RefreshDriverObserver`] that advances compositor-driven `opacity` and `transform`
/// animations on every `BaseRefreshDriver` frame tick without waiting on `ScriptThread`.
pub(crate) struct CompositorAnimationRefreshDriverObserver;

impl RefreshDriverObserver for CompositorAnimationRefreshDriverObserver {
    fn frame_started(&self, painter: &mut Painter) -> bool {
        painter.update_compositor_animations_on_frame_start()
    }
}

/// This structure tracks the animations active for a given pipeline (text caret blinking
/// and off-main-thread compositor `opacity` / `transform` animations).
#[derive(Default)]
pub(crate) struct PipelineAnimations {
    caret: RefCell<Option<CaretAnimation>>,
    compositor: RefCell<CompositorPipelineState>,
}

#[derive(Default)]
struct CompositorPipelineState {
    base_instant: Option<Instant>,
    opacities: Vec<CompositorOpacityRuntime>,
    transforms: Vec<CompositorTransformRuntime>,
}

struct CompositorOpacityRuntime {
    descriptor: CompositorOpacityAnimation,
    current_value: f32,
    finished_emitted: bool,
}

struct CompositorTransformRuntime {
    descriptor: CompositorTransformAnimation,
    current_value: LayoutTransform,
    finished_emitted: bool,
}

fn transform_approx_eq(a: &LayoutTransform, b: &LayoutTransform) -> bool {
    let a = a.to_array();
    let b = b.to_array();
    a.iter().zip(b.iter()).all(|(x, y)| (x - y).abs() <= 1e-5)
}

impl PipelineAnimations {
    /// Update this [`PipelineAnimations`], returning `true` if anything updated and
    /// `false` otherwise.
    pub(crate) fn update(&self) -> bool {
        let mut maybe_caret = self.caret.borrow_mut();
        let Some(caret) = maybe_caret.as_mut() else {
            return false;
        };
        caret.update();
        if caret.done() {
            *maybe_caret = None;
        }
        true
    }

    pub(crate) fn update_compositor(&self, now: Instant) -> (bool, bool) {
        let mut state = self.compositor.borrow_mut();
        let Some(base_instant) = state.base_instant else {
            return (false, false);
        };
        let delta_secs = now.saturating_duration_since(base_instant).as_secs_f64();
        let mut changed = false;
        let mut any_active = false;

        for runtime in &mut state.opacities {
            if runtime.finished_emitted {
                continue;
            }
            let (next_val, finished) = runtime.descriptor.evaluate(delta_secs);
            if (next_val - runtime.current_value).abs() > 1e-5 {
                runtime.current_value = next_val;
                changed = true;
            }
            if finished {
                runtime.finished_emitted = true;
            } else {
                any_active = true;
            }
        }

        for runtime in &mut state.transforms {
            if runtime.finished_emitted {
                continue;
            }
            let (next_val, finished) = runtime.descriptor.evaluate(delta_secs);
            if !transform_approx_eq(&next_val, &runtime.current_value) {
                runtime.current_value = next_val;
                changed = true;
            }
            if finished {
                runtime.finished_emitted = true;
            } else {
                any_active = true;
            }
        }

        (changed, any_active)
    }

    pub(crate) fn has_active_compositor_animations(&self) -> bool {
        let state = self.compositor.borrow();
        state.opacities.iter().any(|r| !r.finished_emitted)
            || state.transforms.iter().any(|r| !r.finished_emitted)
    }

    pub(crate) fn compositor_values(
        &self,
        floats: &mut Vec<PropertyValue<f32>>,
        transforms: &mut Vec<PropertyValue<LayoutTransform>>,
    ) {
        let state = self.compositor.borrow();
        for runtime in &state.opacities {
            floats.push(PropertyValue {
                key: runtime.descriptor.key,
                value: runtime.current_value,
            });
        }
        for runtime in &state.transforms {
            transforms.push(PropertyValue {
                key: runtime.descriptor.key,
                value: runtime.current_value,
            });
        }
    }

    pub(crate) fn values(&self, caret_visible: bool) -> Option<PropertyValue<ColorF>> {
        let maybe_caret = self.caret.borrow();
        Some(maybe_caret.as_ref()?.value(caret_visible))
    }

    pub(crate) fn handle_new_display_list(
        &self,
        caret_property_binding: Option<(PropertyBindingKey<ColorF>, ColorF)>,
        compositor_opacity_animations: Vec<CompositorOpacityAnimation>,
        compositor_transform_animations: Vec<CompositorTransformAnimation>,
        web_content_animator: &WebContentAnimator,
    ) {
        {
            let mut state = self.compositor.borrow_mut();
            if compositor_opacity_animations.is_empty() && compositor_transform_animations.is_empty()
            {
                state.base_instant = None;
                state.opacities.clear();
                state.transforms.clear();
            } else {
                state.base_instant = Some(Instant::now());
                state.opacities = compositor_opacity_animations
                    .into_iter()
                    .map(|descriptor| {
                        let current_value = descriptor.initial_value;
                        CompositorOpacityRuntime {
                            descriptor,
                            current_value,
                            finished_emitted: false,
                        }
                    })
                    .collect();
                state.transforms = compositor_transform_animations
                    .into_iter()
                    .map(|descriptor| {
                        let current_value = descriptor.initial_value;
                        CompositorTransformRuntime {
                            descriptor,
                            current_value,
                            finished_emitted: false,
                        }
                    })
                    .collect();
                web_content_animator.set_compositor_frame_advance_pending(true);
            }
        }

        let Some(caret_blink_time) = prefs::get().editing_caret_blink_time() else {
            *self.caret.borrow_mut() = None;
            return;
        };

        *self.caret.borrow_mut() = match caret_property_binding {
            Some((caret_property_key, original_caret_color)) => {
                web_content_animator.schedule_timer_if_necessary();
                Some(CaretAnimation {
                    caret_property_key,
                    original_caret_color,
                    remaining_blink_count: (CARET_BLINK_TIMEOUT.as_millis() /
                        caret_blink_time.as_millis())
                        as usize,
                })
            },
            None => None,
        }
    }
}

/// Tracks the state of an ongoing caret blinking animation.
struct CaretAnimation {
    pub caret_property_key: PropertyBindingKey<ColorF>,
    pub original_caret_color: ColorF,
    pub remaining_blink_count: usize,
}

impl CaretAnimation {
    pub(crate) fn done(&self) -> bool {
        self.remaining_blink_count == 0
    }

    pub(crate) fn update(&mut self) {
        self.remaining_blink_count = self.remaining_blink_count.saturating_sub(1);
    }

    pub(crate) fn value(&self, caret_visible: bool) -> PropertyValue<ColorF> {
        debug_assert!(self.remaining_blink_count != 0);
        let value = if caret_visible {
            self.original_caret_color
        } else {
            ColorF::TRANSPARENT
        };
        PropertyValue {
            key: self.caret_property_key,
            value,
        }
    }
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::ffi::{CStr, CString};
use std::ops::ControlFlow;
use std::ptr::NonNull;
use std::sync::LazyLock;

use cssparser::Parser;
use dom_struct::dom_struct;
use js::context::JSContext;
use js::conversions::{
    ConversionResult, FromJSValConvertible, ToJSValConvertible, jsstr_to_string,
};
use js::gc::{HandleValue, RootedVec};
use js::jsapi::{Heap, JS_GetPropertyById, JSITER_OWNONLY, JSObject};
use js::jsval::{ObjectValue, UndefinedValue};
use js::rust::{
    ForOfIterationFailure, HandleObject, IdVector, IntoHandle, IntoMutableHandle, for_of,
};
use rustc_hash::FxHashMap;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::KeyframeEffectBinding::{
    BaseComputedKeyframe, CompositeOperation, CompositeOperationOrAuto,
    IterationCompositeOperation, KeyframeEffectMethods,
};
use script_bindings::codegen::GenericBindings::WindowBinding::WindowMethods;
use script_bindings::codegen::GenericUnionTypes::UnrestrictedDoubleOrKeyframeEffectOptions;
use script_bindings::conversions::StringificationBehavior;
use script_bindings::error::{Error, ErrorResult, Fallible};
use script_bindings::inheritance::Castable;
use script_bindings::js::{
    GetPropertyKeys, JS_DefineProperty, JS_GetProperty, JS_IdToValue, JS_NewObject, PropertyFlags,
};
use script_bindings::num::Finite;
use script_bindings::reflector::reflect_dom_object_with_proto;
use script_bindings::root::DomRoot;
use script_bindings::str::DOMString;
use servo_arc::Arc;
use style::animation::{
    WebAnimationComposite, WebAnimationIterationComposite, WebAnimationKeyframe,
    WebAnimationKeyframeComposite,
};
use style::logical_geometry::WritingMode;
use style::parser::Parse;
use style::properties::{
    Importance, LonghandId, NonCustomPropertyId, PropertyDeclarationBlock, PropertyId,
    SourcePropertyDeclaration, parse_one_declaration_into,
};
use style::selector_parser::PseudoElement;
use style::stylesheets::{CssRuleType, Origin};
use style::values::generics::easing::TimingKeyword;
use style::values::specified::{Number as CssNumber, TimingFunction};
use style_traits::{CssWriter, ParsingMode, ToCss};

use crate::css::css::parser_context_for_document;
use crate::dom::Document;
use crate::dom::animationeffect::{AnimationEffect, parse_easing_function};
use crate::dom::bindings::codegen::Bindings::AnimationEffectBinding::OptionalEffectTiming;
use crate::dom::bindings::codegen::UnionTypes::UnrestrictedDoubleOrString;
use crate::dom::bindings::root::MutNullableDom;
use crate::dom::element::Element;
use crate::dom::node::NodeTraits;
use crate::dom::window::Window;

/// Parses and canonicalizes a CSS pseudo-element selector string for `KeyframeEffect.pseudoElement`
/// and `Element.getAnimations({ pseudoElement })`.
pub(crate) fn parse_pseudo_element_selector(input: &str) -> Fallible<String> {
    if !input.starts_with(':') {
        return Err(Error::Syntax(None));
    }

    let lower = input.to_ascii_lowercase();
    match lower.as_str() {
        ":before" | "::before" => return Ok("::before".to_owned()),
        ":after" | "::after" => return Ok("::after".to_owned()),
        ":first-line" | "::first-line" => return Ok("::first-line".to_owned()),
        ":first-letter" | "::first-letter" => return Ok("::first-letter".to_owned()),
        "::marker"
        | "::backdrop"
        | "::placeholder"
        | "::selection"
        | "::file-selector-button"
        | "::cue"
        | "::target-text"
        | "::grammar-error"
        | "::spelling-error"
        | "::view-transition" => return Ok(lower),
        _ => {},
    }

    if let Some(rest) = lower.strip_prefix("::")
        && let Some((func, args_and_paren)) = rest.split_once('(')
    {
        let is_vt_pseudo = matches!(
            func,
            "view-transition-group"
                | "view-transition-image-pair"
                | "view-transition-old"
                | "view-transition-new"
        );
        let maybe_args = if is_vt_pseudo {
            Some(args_and_paren.strip_suffix(')').unwrap_or(args_and_paren))
        } else {
            args_and_paren.strip_suffix(')')
        };
        if let Some(args) = maybe_args
            && !args.trim().is_empty()
            && !args.contains('(')
            && !args.contains(')')
            && (is_vt_pseudo || matches!(func, "part" | "slotted" | "highlight" | "cue" | "cue-region"))
        {
            return Ok(format!("::{func}({})", args.trim()));
        }
    }

    Err(Error::Syntax(None))
}

/// <https://drafts.csswg.org/web-animations-1/#keyframeeffect>
#[dom_struct]
pub(crate) struct KeyframeEffect {
    animationeffect: AnimationEffect,

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-element>
    target_element: MutNullableDom<Element>,

    /// <https://drafts.csswg.org/web-animations-1/#effect-target-target-pseudo-selector>
    pseudo_element: DomRefCell<Option<String>>,

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-composite>
    composite: Cell<CompositeOperation>,

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-iterationcomposite>
    iteration_composite: Cell<IterationCompositeOperation>,

    /// <https://drafts.csswg.org/web-animations-1/#keyframe>
    keyframes: DomRefCell<Vec<Keyframe>>,
}

impl KeyframeEffect {
    pub(crate) fn new_inherited(window: &Window) -> Self {
        Self {
            animationeffect: AnimationEffect::new_inherited(window),
            target_element: Default::default(),
            pseudo_element: DomRefCell::new(None),
            composite: Cell::new(CompositeOperation::Replace),
            iteration_composite: Cell::new(IterationCompositeOperation::Replace),
            keyframes: Default::default(),
        }
    }

    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        reflect_dom_object_with_proto(cx, Box::new(Self::new_inherited(window)), window, proto)
    }

    pub(crate) fn new_for_css(
        cx: &mut JSContext,
        window: &Window,
        target: &Element,
        pseudo_selector: Option<String>,
        timing: &OptionalEffectTiming,
    ) -> DomRoot<Self> {
        let effect = Self::new_with_proto(cx, window, None);
        effect.target_element.set(Some(target));
        *effect.pseudo_element.borrow_mut() = pseudo_selector;
        let _ = effect
            .upcast::<AnimationEffect>()
            .update_the_timing_properties(timing);
        effect
    }

    pub(crate) fn target_element(&self) -> Option<DomRoot<Element>> {
        self.target_element.get()
    }

    pub(crate) fn pseudo_element_selector(&self) -> Option<String> {
        self.pseudo_element.borrow().clone()
    }

    pub(crate) fn composite_operation(&self) -> CompositeOperation {
        self.composite.get()
    }

    pub(crate) fn to_style_composite(&self) -> WebAnimationComposite {
        match self.composite.get() {
            CompositeOperation::Replace => WebAnimationComposite::Replace,
            CompositeOperation::Add => WebAnimationComposite::Add,
            CompositeOperation::Accumulate => WebAnimationComposite::Accumulate,
        }
    }

    pub(crate) fn to_style_iteration_composite(&self) -> WebAnimationIterationComposite {
        match self.iteration_composite.get() {
            IterationCompositeOperation::Replace => WebAnimationIterationComposite::Replace,
            IterationCompositeOperation::Accumulate => WebAnimationIterationComposite::Accumulate,
        }
    }

    pub(crate) fn to_style_keyframes(&self, document: &Document) -> Vec<WebAnimationKeyframe> {
        let keyframes = self.keyframes.borrow();
        let computed_offsets = compute_missing_keyframe_offsets(&keyframes);
        let shared_lock = document.style_shared_author_lock();
        let mut out = Vec::with_capacity(keyframes.len());

        for (kf, offset) in keyframes.iter().zip(computed_offsets) {
            let mut block = PropertyDeclarationBlock::new();
            for pair in &kf.declarations {
                for (decl, importance) in pair.block.declaration_importance_iter() {
                    block.push(decl.clone(), importance);
                }
            }
            let easing = parse_easing_function(document, &kf.easing_function.str())
                .unwrap_or(TimingFunction::Keyword(TimingKeyword::Linear))
                .to_computed_value_without_context();
            let composite = match kf.composite {
                CompositeOperationOrAuto::Auto => WebAnimationKeyframeComposite::Auto,
                CompositeOperationOrAuto::Replace => WebAnimationKeyframeComposite::Replace,
                CompositeOperationOrAuto::Add => WebAnimationKeyframeComposite::Add,
                CompositeOperationOrAuto::Accumulate => WebAnimationKeyframeComposite::Accumulate,
            };
            out.push(WebAnimationKeyframe {
                computed_offset: offset,
                easing,
                composite,
                declarations: Arc::new(shared_lock.wrap(block)),
            });
        }

        out
    }

    pub(crate) fn animated_physical_property_ids(
        &self,
        writing_mode: Option<WritingMode>,
    ) -> Vec<PropertyId> {
        fn push_unique_prop(props: &mut Vec<PropertyId>, pid: PropertyId) {
            if !props.contains(&pid) {
                props.push(pid);
            }
        }
        fn push_longhand(
            props: &mut Vec<PropertyId>,
            longhand: LonghandId,
            writing_mode: Option<WritingMode>,
        ) {
            if !longhand.is_animatable() {
                return;
            }
            let phys = writing_mode.map_or(longhand, |wm| longhand.to_physical(wm));
            push_unique_prop(props, PropertyId::NonCustom(phys.into()));
        }

        let mut props = Vec::new();
        let keyframes = self.keyframes.borrow();
        for kf in keyframes.iter() {
            for decl in &kf.declarations {
                match &decl.property_id {
                    PropertyId::NonCustom(non_custom) => match non_custom.longhand_or_shorthand() {
                        Ok(longhand) => push_longhand(&mut props, longhand, writing_mode),
                        Err(shorthand) => {
                            for longhand in shorthand.longhands() {
                                push_longhand(&mut props, longhand, writing_mode);
                            }
                        },
                    },
                    PropertyId::Custom(name) => {
                        push_unique_prop(&mut props, PropertyId::Custom(name.clone()));
                    },
                }
            }
        }
        props
    }
}

impl KeyframeEffectMethods<crate::DomTypeHolder> for KeyframeEffect {
    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-keyframeeffect>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        target: Option<&Element>,
        keyframes: *mut JSObject,
        options: UnrestrictedDoubleOrKeyframeEffectOptions,
    ) -> Fallible<DomRoot<KeyframeEffect>> {
        // Step 1. Create a new KeyframeEffect object, effect.
        let effect = KeyframeEffect::new_with_proto(cx, window, proto);

        // Step 2. Set the target element of effect to target.
        effect.target_element.set(target);

        // Step 3-4. Set the target pseudo-selector and extract timing + composite options.
        let timing_input = match options {
            UnrestrictedDoubleOrKeyframeEffectOptions::UnrestrictedDouble(duration) => {
                OptionalEffectTiming {
                    duration: Some(UnrestrictedDoubleOrString::UnrestrictedDouble(duration)),
                    direction: None,
                    easing: None,
                    delay: None,
                    endDelay: None,
                    fill: None,
                    iterationStart: None,
                    iterations: None,
                }
            },
            UnrestrictedDoubleOrKeyframeEffectOptions::KeyframeEffectOptions(opts) => {
                if let Some(pseudo) = opts.pseudoElement {
                    effect.SetPseudoElement(Some(pseudo))?;
                }
                effect.composite.set(opts.composite);
                effect.iteration_composite.set(opts.iterationComposite);
                OptionalEffectTiming {
                    delay: Some(opts.parent.delay),
                    direction: Some(opts.parent.direction),
                    duration: Some(opts.parent.duration),
                    easing: Some(opts.parent.easing),
                    endDelay: Some(opts.parent.endDelay),
                    fill: Some(opts.parent.fill),
                    iterationStart: Some(opts.parent.iterationStart),
                    iterations: Some(opts.parent.iterations),
                }
            },
        };

        // Step 5. Update the timing properties of effect from timing input.
        effect
            .upcast::<AnimationEffect>()
            .update_the_timing_properties(&timing_input)?;

        // Step 7. Initialize the set of keyframes via setKeyframes().
        effect.SetKeyframes(cx, keyframes)?;

        Ok(effect)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-keyframeeffect-source>
    fn Constructor_(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        source: &KeyframeEffect,
    ) -> Fallible<DomRoot<KeyframeEffect>> {
        let effect = KeyframeEffect::new_with_proto(cx, window, proto);
        effect
            .target_element
            .set(source.target_element.get().as_deref());
        *effect.pseudo_element.borrow_mut() = source.pseudo_element.borrow().clone();
        effect.composite.set(source.composite.get());
        effect
            .iteration_composite
            .set(source.iteration_composite.get());
        effect
            .upcast::<AnimationEffect>()
            .clone_timing_from(source.upcast::<AnimationEffect>());
        *effect.keyframes.safe_borrow_mut(cx.no_gc()) = source.keyframes.borrow().clone();
        Ok(effect)
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-target>
    fn GetTarget(&self) -> Option<DomRoot<Element>> {
        self.target_element.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-target>
    fn SetTarget(&self, target: Option<&Element>) {
        let old_target = self.target_element.get();
        if old_target.as_deref() == target {
            return;
        }
        let pseudo = self.pseudo_element.borrow().clone();
        if let Some(anim) = self.upcast::<AnimationEffect>().associated_animation()
            && let Some(ref old_el) = old_target
        {
            anim.remove_from_target(old_el, pseudo.as_deref(), None);
        }
        self.target_element.set(target);
        if let Some(anim) = self.upcast::<AnimationEffect>().associated_animation() {
            if let Some(el) = target {
                el.owner_document().register_web_animation(&anim);
            }
            anim.sync_to_document_animation_set(None);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-pseudoelement>
    fn GetPseudoElement(&self) -> Option<DOMString> {
        self.pseudo_element
            .borrow()
            .as_ref()
            .map(|s| DOMString::from(s.as_str()))
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-pseudoelement>
    fn SetPseudoElement(&self, pseudo_element: Option<DOMString>) -> ErrorResult {
        let next = match pseudo_element {
            None => None,
            Some(s) => Some(parse_pseudo_element_selector(&s.str())?),
        };
        let old_pseudo = self.pseudo_element.borrow().clone();
        if old_pseudo == next {
            return Ok(());
        }
        *self.pseudo_element.borrow_mut() = next;
        if let Some(anim) = self.upcast::<AnimationEffect>().associated_animation() {
            if let Some(el) = self.target_element.get() {
                anim.remove_from_target(&el, old_pseudo.as_deref(), None);
            }
            anim.sync_to_document_animation_set(None);
        }
        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-composite>
    fn Composite(&self) -> CompositeOperation {
        self.composite.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-composite>
    fn SetComposite(&self, composite: CompositeOperation) {
        self.composite.set(composite);
        if let Some(anim) = self.upcast::<AnimationEffect>().associated_animation() {
            anim.sync_to_document_animation_set(None);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-iterationcomposite>
    fn IterationComposite(&self) -> IterationCompositeOperation {
        self.iteration_composite.get()
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-iterationcomposite>
    fn SetIterationComposite(&self, iteration_composite: IterationCompositeOperation) {
        self.iteration_composite.set(iteration_composite);
        if let Some(anim) = self.upcast::<AnimationEffect>().associated_animation() {
            anim.sync_to_document_animation_set(None);
        }
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-getkeyframes>
    fn GetKeyframes(
        &self,
        cx: &mut JSContext,
        result: &mut RootedVec<'_, Box<Heap<*mut JSObject>>>,
    ) -> Fallible<()> {
        let window = self.upcast::<AnimationEffect>().window();
        debug_assert!(result.is_empty());

        let keyframes = self.keyframes.borrow();
        let computed_offsets = compute_missing_keyframe_offsets(&keyframes);

        for (keyframe, computed_offset) in keyframes.iter().zip(computed_offsets) {
            let base_keyframe = BaseComputedKeyframe {
                composite: keyframe.composite,
                offset: keyframe.offset,
                computedOffset: Some(Finite::wrap(computed_offset)),
                easing: keyframe.easing_function.clone(),
            };
            rooted!(&in(cx) let mut output_keyframe = JS_NewObject(cx, None));
            base_keyframe.to_jsobject(cx, output_keyframe.handle_mut());

            for property_value_pair in &keyframe.declarations {
                debug_assert!(property_value_pair.property_id.is_animatable());

                let mut property_name = String::new();
                let mut writer = CssWriter::new(&mut property_name);
                if property_value_pair.property_id.to_css(&mut writer).is_err() {
                    continue;
                }
                let property_name = animation_property_name_to_idl_attribute_name(&property_name);

                let mut value_string = String::new();
                let is_single_value_value_to_css = {
                    let mut layout = window.layout_mut();
                    property_value_pair.block.single_value_to_css(
                        &property_value_pair.property_id,
                        &mut value_string,
                        None,
                        layout.stylist_mut(),
                    )
                };
                if is_single_value_value_to_css.is_err() {
                    continue;
                }

                rooted!(&in(cx) let mut value = UndefinedValue());
                value_string.to_jsval(cx, value.handle_mut());

                let Ok(property_name) = CString::new(property_name) else {
                    continue;
                };

                let success = JS_DefineProperty(
                    cx,
                    output_keyframe.handle(),
                    &property_name,
                    value.handle(),
                    PropertyFlags::ENUMERABLE |
                        PropertyFlags::WRITABLE |
                        PropertyFlags::CONFIGURABLE,
                );
                if !success {
                    if cfg!(debug_assertions) {
                        unreachable!("Setting a property on output_keyframe should never fail");
                    }
                    return Err(Error::Operation(None));
                }
            }

            result.push(Heap::boxed(output_keyframe.get()))
        }

        Ok(())
    }

    /// <https://drafts.csswg.org/web-animations-1/#dom-keyframeeffect-setkeyframes>
    fn SetKeyframes(&self, cx: &mut JSContext, keyframes: *mut JSObject) -> Fallible<()> {
        let document = self.upcast::<AnimationEffect>().window().Document();
        let processed = process_a_keyframes_argument(cx, &document, keyframes)?;
        *self.keyframes.safe_borrow_mut(cx.no_gc()) = processed;
        if let Some(anim) = self.upcast::<AnimationEffect>().associated_animation() {
            anim.sync_to_document_animation_set(Some(cx.no_gc()));
        }
        Ok(())
    }
}

pub(crate) fn pseudo_element_from_selector(selector: &str) -> Option<PseudoElement> {
    match selector {
        "::before" => Some(PseudoElement::Before),
        "::after" => Some(PseudoElement::After),
        "::backdrop" => Some(PseudoElement::Backdrop),
        "::selection" => Some(PseudoElement::Selection),
        "::file-selector-button" => Some(PseudoElement::FileSelectorButton),
        "::first-letter" => Some(PseudoElement::FirstLetter),
        "::first-line" => Some(PseudoElement::FirstLine),
        "::marker" => Some(PseudoElement::Marker),
        "::placeholder" => Some(PseudoElement::Placeholder),
        _ => None,
    }
}

pub(crate) fn pseudo_element_selector_from_style(pseudo: &PseudoElement) -> String {
    cssparser::ToCss::to_css_string(pseudo)
}

/// <https://drafts.csswg.org/web-animations-1/#compute-missing-keyframe-offsets>
fn compute_missing_keyframe_offsets(keyframes: &[Keyframe]) -> Vec<f64> {
    if keyframes.is_empty() {
        return Vec::new();
    }

    let len = keyframes.len();
    let mut offsets: Vec<Option<f64>> = keyframes
        .iter()
        .map(|k| k.offset.map(|o| *o))
        .collect();

    if len > 1 && offsets[0].is_none() {
        offsets[0] = Some(0.0);
    }
    if offsets[len - 1].is_none() {
        offsets[len - 1] = Some(1.0);
    }

    let mut prev = 0usize;
    while prev < len {
        let Some(prev_val) = offsets[prev] else {
            prev += 1;
            continue;
        };
        let mut next = prev + 1;
        while next < len && offsets[next].is_none() {
            next += 1;
        }
        if next < len
            && next > prev + 1
            && let Some(next_val) = offsets[next]
        {
            let span = (next - prev) as f64;
            for step in 1..(next - prev) {
                offsets[prev + step] = Some(prev_val + (next_val - prev_val) * (step as f64) / span);
            }
        }
        prev = next;
    }

    offsets.into_iter().map(|o| o.unwrap_or(1.0)).collect()
}

struct PendingRawKeyframe {
    offset: Option<Finite<f64>>,
    raw_easing: DOMString,
    composite: CompositeOperationOrAuto,
    declarations: Vec<KeyframePropertyDeclaration>,
}

/// <https://drafts.csswg.org/web-animations-1/#process-a-keyframes-argument>
fn process_a_keyframes_argument(
    cx: &mut JSContext,
    document: &Document,
    keyframes: *mut JSObject,
) -> Fallible<Vec<Keyframe>> {
    // Step 1. If object is null, return an empty sequence of keyframes.
    if keyframes.is_null() {
        return Ok(Vec::new());
    }

    // Step 3-5. Try iterating via @@iterator; fall back to property-indexed keyframe if not iterable.
    rooted!(&in(cx) let iterable = ObjectValue(keyframes));
    let mut raw_keyframes = Vec::new();
    let result = for_of(cx, iterable.handle(), |cx, iterator_element| {
        if !iterator_element.is_null_or_undefined() && !iterator_element.is_object() {
            return Err(ForOfIterationFailure::Other(Error::Type(
                c"Keyframe must be an object, null or undefined".to_owned(),
            )));
        }

        let raw_kf = read_sequenced_keyframe(cx, document, iterator_element)
            .map_err(ForOfIterationFailure::Other)?;
        raw_keyframes.push(raw_kf);
        Ok(ControlFlow::Continue(()))
    });

    let finalized = match result {
        Ok(()) => {
            let mut out = Vec::with_capacity(raw_keyframes.len());
            for kf in raw_keyframes {
                let parsed_easing = parse_easing_function(document, &kf.raw_easing.str())?;
                out.push(Keyframe {
                    offset: kf.offset,
                    easing_function: DOMString::from(parsed_easing.to_css_string()),
                    composite: kf.composite,
                    declarations: kf.declarations,
                });
            }
            out
        },
        Err(ForOfIterationFailure::ValueIsNotIterable) => {
            rooted!(&in(cx) let object = keyframes);
            process_property_indexed_keyframes(cx, document, object.handle())?
        },
        Err(ForOfIterationFailure::JSFailed) => return Err(Error::JSFailed),
        Err(ForOfIterationFailure::Other(error)) => return Err(error),
    };

    validate_keyframe_offsets(&finalized)?;
    Ok(finalized)
}

fn validate_keyframe_offsets(keyframes: &[Keyframe]) -> Fallible<()> {
    let mut prev_offset: Option<f64> = None;
    for kf in keyframes {
        if let Some(offset) = kf.offset {
            let o = *offset;
            if !(0.0..=1.0).contains(&o) {
                return Err(Error::Type(
                    c"Keyframe offset must be between 0 and 1".to_owned(),
                ));
            }
            if let Some(prev) = prev_offset
                && o < prev
            {
                return Err(Error::Type(
                    c"Keyframes with specified offsets must be in loosely ascending order"
                        .to_owned(),
                ));
            }
            prev_offset = Some(o);
        }
    }
    Ok(())
}

/// <https://drafts.csswg.org/web-animations-1/#keyframe>
#[derive(Clone, JSTraceable, MallocSizeOf)]
struct Keyframe {
    offset: Option<Finite<f64>>,
    easing_function: DOMString,
    composite: CompositeOperationOrAuto,
    declarations: Vec<KeyframePropertyDeclaration>,
}

#[derive(Clone, JSTraceable, MallocSizeOf)]
struct KeyframePropertyDeclaration {
    #[no_trace]
    property_id: PropertyId,
    /// The block is known to only contain declarations for `property_id`. There might
    /// be more than one value if `property_id` is a shorthand.
    #[no_trace]
    block: PropertyDeclarationBlock,
}

fn jsval_to_domstring(cx: &mut JSContext, value: HandleValue) -> Fallible<DOMString> {
    match DOMString::from_jsval(cx, value, StringificationBehavior::Default) {
        Ok(ConversionResult::Success(s)) => Ok(s),
        Ok(ConversionResult::Failure(msg)) => {
            Err(Error::Type(msg.into_owned()))
        },
        Err(()) => Err(Error::JSFailed),
    }
}

fn parse_composite_operation_or_auto(
    cx: &mut JSContext,
    value: HandleValue,
) -> Fallible<CompositeOperationOrAuto> {
    match CompositeOperationOrAuto::from_jsval(cx, value, ()) {
        Ok(ConversionResult::Success(c)) => Ok(c),
        Ok(ConversionResult::Failure(msg)) => Err(Error::Type(msg.into_owned())),
        Err(()) => Err(Error::JSFailed),
    }
}

fn parse_keyframe_offset(
    cx: &mut JSContext,
    document: &Document,
    value: HandleValue,
) -> Fallible<Option<Finite<f64>>> {
    if value.is_null_or_undefined() {
        return Ok(None);
    }

    if value.is_string() {
        let s = jsval_to_domstring(cx, value)?;
        let s_ref = s.str();
        let trimmed = s_ref.trim();
        if trimmed
            .get(..5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("calc("))
        {
            let urlextradata = document.url().into_url().into();
            let parser_context = parser_context_for_document(
                document,
                CssRuleType::Style,
                ParsingMode::DEFAULT,
                &urlextradata,
            );
            let mut parser = Parser::new(trimmed);
            if let Ok(num) = parser.parse_entirely(|p| CssNumber::parse(&parser_context, p))
                && let Some(resolved) = num.resolve()
                && let Some(finite) = Finite::new(resolved as f64)
            {
                return Ok(Some(finite));
            }
            return Err(Error::Type(
                c"Invalid calc() offset value in keyframe".to_owned(),
            ));
        }
    }

    match Finite::<f64>::from_jsval(cx, value, ()) {
        Ok(ConversionResult::Success(f)) => Ok(Some(f)),
        Ok(ConversionResult::Failure(msg)) => Err(Error::Type(msg.into_owned())),
        Err(()) => Err(Error::JSFailed),
    }
}

fn get_js_property(
    cx: &mut JSContext,
    object: HandleObject,
    name: &CStr,
    rval: js::gc::MutableHandleValue,
) -> Fallible<()> {
    if !JS_GetProperty(cx, object, name, rval) {
        return Err(Error::JSFailed);
    }
    Ok(())
}

/// Collects own enumerable animatable CSS property entries sorted by ascending UTF-16 code unit order.
#[expect(unsafe_code)]
fn collect_sorted_animatable_properties(
    cx: &mut JSContext,
    object: HandleObject,
) -> Fallible<Vec<(String, js::jsapi::jsid, PropertyId)>> {
    let mut ids = IdVector::new(cx);
    if !GetPropertyKeys(cx, object, JSITER_OWNONLY, ids.handle_mut()) {
        return Err(Error::JSFailed);
    }

    let mut entries = Vec::with_capacity(ids.len());
    for id in ids.iter() {
        rooted!(&in(cx) let id = *id);
        if !id.is_string() {
            continue;
        }
        rooted!(&in(cx) let mut key_value = UndefinedValue());
        if !JS_IdToValue(cx, id.handle().get(), key_value.handle_mut()) {
            return Err(Error::JSFailed);
        }
        rooted!(&in(cx) let js_string = key_value.to_string());
        let Some(js_string) = NonNull::new(js_string.get()) else {
            return Err(Error::JSFailed);
        };
        let property_name = unsafe { jsstr_to_string(cx, js_string) };
        let Some(property_id) = lookup_css_property_by_idl_attribute_name(&property_name) else {
            continue;
        };
        debug_assert!(property_id.is_animatable());
        entries.push((property_name, id.get(), property_id));
    }

    entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
    Ok(entries)
}

#[expect(unsafe_code)]
fn read_sequenced_keyframe(
    cx: &mut JSContext,
    document: &Document,
    keyframe_input: HandleValue,
) -> Fallible<PendingRawKeyframe> {
    if keyframe_input.is_null_or_undefined() {
        return Ok(PendingRawKeyframe {
            offset: None,
            raw_easing: DOMString::from_static("linear"),
            composite: CompositeOperationOrAuto::Auto,
            declarations: Vec::new(),
        });
    }

    rooted!(&in(cx) let object = keyframe_input.to_object());

    // Read BaseKeyframe members in exact WebIDL dictionary order: composite, easing, offset.
    rooted!(&in(cx) let mut prop_val = UndefinedValue());

    get_js_property(cx, object.handle(), c"composite", prop_val.handle_mut())?;
    let composite = if prop_val.is_undefined() {
        CompositeOperationOrAuto::Auto
    } else {
        parse_composite_operation_or_auto(cx, prop_val.handle())?
    };

    get_js_property(cx, object.handle(), c"easing", prop_val.handle_mut())?;
    let raw_easing = if prop_val.is_undefined() {
        DOMString::from_static("linear")
    } else {
        jsval_to_domstring(cx, prop_val.handle())?
    };

    get_js_property(cx, object.handle(), c"offset", prop_val.handle_mut())?;
    let offset = parse_keyframe_offset(cx, document, prop_val.handle())?;

    // Collect and sort animatable properties before reading them.
    let props = collect_sorted_animatable_properties(cx, object.handle())?;
    let mut declarations = Vec::with_capacity(props.len());
    for (_, raw_id, property_id) in props {
        rooted!(&in(cx) let id = raw_id);
        rooted!(&in(cx) let mut value = UndefinedValue());
        if !unsafe {
            JS_GetPropertyById(
                cx.raw_cx(),
                object.handle().into_handle(),
                id.handle().into_handle(),
                value.handle_mut().into_handle_mut(),
            )
        } {
            return Err(Error::JSFailed);
        }
        let value_str = jsval_to_domstring(cx, value.handle())?;
        if let Some(decl) =
            parse_single_property_declaration(document, &property_id, &value_str.str())
        {
            declarations.push(decl);
        }
    }

    Ok(PendingRawKeyframe {
        offset,
        raw_easing,
        composite,
        declarations,
    })
}

fn read_iterable_or_single<T>(
    cx: &mut JSContext,
    value: HandleValue,
    mut convert: impl FnMut(&mut JSContext, HandleValue) -> Fallible<T>,
) -> Fallible<Vec<T>> {
    if !value.is_object() {
        return Ok(vec![convert(cx, value)?]);
    }
    let mut items = Vec::new();
    let res = for_of(cx, value, |cx, elem| {
        let converted = convert(cx, elem).map_err(ForOfIterationFailure::Other)?;
        items.push(converted);
        Ok(ControlFlow::Continue(()))
    });
    match res {
        Ok(()) => Ok(items),
        Err(ForOfIterationFailure::ValueIsNotIterable) => Ok(vec![convert(cx, value)?]),
        Err(ForOfIterationFailure::JSFailed) => Err(Error::JSFailed),
        Err(ForOfIterationFailure::Other(e)) => Err(e),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RationalOffset {
    num: usize,
    den: usize,
}

impl RationalOffset {
    fn from_index(index: usize, len: usize) -> Self {
        if len <= 1 {
            return Self { num: 1, den: 1 };
        }
        let mut a = index;
        let mut b = len - 1;
        while b != 0 {
            let r = a % b;
            a = b;
            b = r;
        }
        let g = a.max(1);
        Self {
            num: index / g,
            den: (len - 1) / g,
        }
    }

    fn as_f64(self) -> f64 {
        (self.num as f64) / (self.den as f64)
    }
}

impl Ord for RationalOffset {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let lhs = (self.num as u128) * (other.den as u128);
        let rhs = (other.num as u128) * (self.den as u128);
        lhs.cmp(&rhs)
    }
}

impl PartialOrd for RationalOffset {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

#[expect(unsafe_code)]
fn process_property_indexed_keyframes(
    cx: &mut JSContext,
    document: &Document,
    object: HandleObject,
) -> Fallible<Vec<Keyframe>> {
    rooted!(&in(cx) let mut prop_val = UndefinedValue());

    // BasePropertyIndexedKeyframe dictionary conversion: composite, easing, offset.
    get_js_property(cx, object, c"composite", prop_val.handle_mut())?;
    let composites = if prop_val.is_undefined() {
        Vec::new()
    } else {
        read_iterable_or_single(cx, prop_val.handle(), parse_composite_operation_or_auto)?
    };

    get_js_property(cx, object, c"easing", prop_val.handle_mut())?;
    let raw_easings = if prop_val.is_undefined() {
        Vec::new()
    } else {
        read_iterable_or_single(cx, prop_val.handle(), jsval_to_domstring)?
    };

    get_js_property(cx, object, c"offset", prop_val.handle_mut())?;
    let offsets = if prop_val.is_undefined() {
        Vec::new()
    } else {
        read_iterable_or_single(cx, prop_val.handle(), |cx, v| {
            parse_keyframe_offset(cx, document, v)
        })?
    };

    // Read own enumerable animatable properties in UTF-16 codepoint order.
    let props = collect_sorted_animatable_properties(cx, object)?;
    let mut property_values: Vec<(PropertyId, Vec<DOMString>)> = Vec::with_capacity(props.len());
    for (_, raw_id, property_id) in props {
        rooted!(&in(cx) let id = raw_id);
        rooted!(&in(cx) let mut value = UndefinedValue());
        if !unsafe {
            JS_GetPropertyById(
                cx.raw_cx(),
                object.into_handle(),
                id.handle().into_handle(),
                value.handle_mut().into_handle_mut(),
            )
        } {
            return Err(Error::JSFailed);
        }
        let vals = read_iterable_or_single(cx, value.handle(), jsval_to_domstring)?;
        property_values.push((property_id, vals));
    }

    // Validate all easing strings AFTER all properties have been read.
    let mut parsed_easings = Vec::with_capacity(raw_easings.len());
    for raw_easing in &raw_easings {
        let parsed = parse_easing_function(document, &raw_easing.str())?;
        parsed_easings.push(DOMString::from(parsed.to_css_string()));
    }

    let mut entries: Vec<(RationalOffset, PropertyId, DOMString)> = Vec::new();
    for (prop_id, vals) in property_values {
        let len = vals.len();
        for (idx, val) in vals.into_iter().enumerate() {
            entries.push((RationalOffset::from_index(idx, len), prop_id.clone(), val));
        }
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut frames: Vec<Keyframe> = Vec::new();
    let mut idx = 0usize;
    while idx < entries.len() {
        let group_offset = entries[idx].0;
        let _ = group_offset.as_f64();
        let mut declarations = Vec::new();
        while idx < entries.len() && entries[idx].0 == group_offset {
            if let Some(decl) = parse_single_property_declaration(
                document,
                &entries[idx].1,
                &entries[idx].2.str(),
            ) {
                declarations.push(decl);
            }
            idx += 1;
        }
        let frame_idx = frames.len();
        let offset = offsets.get(frame_idx).copied().flatten();
        let easing_function = if parsed_easings.is_empty() {
            DOMString::from_static("linear")
        } else {
            parsed_easings[frame_idx % parsed_easings.len()].clone()
        };
        let composite = if composites.is_empty() {
            CompositeOperationOrAuto::Auto
        } else {
            composites[frame_idx % composites.len()]
        };
        frames.push(Keyframe {
            offset,
            easing_function,
            composite,
            declarations,
        });
    }

    Ok(frames)
}

/// Parses `input` as a value for `property_id`, returning `None` on failure.
fn parse_single_property_declaration(
    document: &Document,
    property_id: &PropertyId,
    input: &str,
) -> Option<KeyframePropertyDeclaration> {
    let mut declarations = SourcePropertyDeclaration::default();
    let urlextradata = document.url().into_url().into();
    parse_one_declaration_into(
        &mut declarations,
        property_id.clone(),
        input,
        Origin::Author,
        &urlextradata,
        None,
        ParsingMode::DEFAULT,
        document.quirks_mode(),
        CssRuleType::Style,
    )
    .ok()?;

    let mut block = PropertyDeclarationBlock::new();
    block.extend(declarations.drain(), Importance::Normal);

    Some(KeyframePropertyDeclaration {
        property_id: property_id.clone(),
        block,
    })
}

/// This is the inverse of <https://drafts.csswg.org/web-animations-1/#animation-property-name-to-idl-attribute-name>.
fn lookup_css_property_by_idl_attribute_name(attribute_name: &str) -> Option<PropertyId> {
    // Step 1. If property follows the <custom-property-name> production, return property.
    if attribute_name.starts_with("--") {
        return PropertyId::parse_enabled_for_all_content(attribute_name).ok();
    }

    // Reject physical "float" (must use "cssFloat") and "offset" (must use "cssOffset").
    if attribute_name == "float" || attribute_name == "offset" {
        return None;
    }

    // Step 2. If property refers to the CSS float property, use "cssFloat".
    if attribute_name == "cssFloat" {
        return Some(PropertyId::NonCustom(LonghandId::Float.into()));
    }

    // Step 4. Map camelCase IDL attribute names to animatable non-custom properties.
    static IDL_ATTRIBUTE_TO_ANIMATED_PROPERTY_LOOKUP_TABLE: LazyLock<
        FxHashMap<String, NonCustomPropertyId>,
    > = LazyLock::new(|| {
        log::debug!("Initializing map from IDL attribute names to CSS properties");

        NonCustomPropertyId::iter()
            .filter(|non_custom_property| non_custom_property.is_animatable())
            .filter(|non_custom_property| {
                non_custom_property
                    .to_property_id()
                    .enabled_for_all_content()
            })
            .filter(|non_custom_property| non_custom_property.name() != "float")
            .map(|non_custom_property| {
                let idl_attribute_name =
                    animation_property_name_to_idl_attribute_name(non_custom_property.name());
                (idl_attribute_name, non_custom_property)
            })
            .collect()
    });
    IDL_ATTRIBUTE_TO_ANIMATED_PROPERTY_LOOKUP_TABLE
        .get(attribute_name)
        .copied()
        .map(PropertyId::NonCustom)
}

/// <https://drafts.csswg.org/web-animations-1/#animation-property-name-to-idl-attribute-name>
fn animation_property_name_to_idl_attribute_name(property_name: &str) -> String {
    if property_name.starts_with("--") {
        return property_name.to_owned();
    }
    if property_name == "float" {
        return "cssFloat".to_owned();
    }
    if property_name == "offset" {
        return "cssOffset".to_owned();
    }

    let mut idl_attribute_name = String::with_capacity(property_name.len());

    let mut chunks = property_name.split('-');
    let Some(first_chunk) = chunks.next() else {
        unreachable!("CSS property name should not consist only of dashes");
    };
    idl_attribute_name.push_str(first_chunk);
    for chunk in chunks {
        let mut characters = chunk.chars();
        let Some(to_capitalize) = characters.next() else {
            continue;
        };
        idl_attribute_name.push(to_capitalize.to_ascii_uppercase());
        idl_attribute_name.push_str(characters.as_str());
    }

    idl_attribute_name
}

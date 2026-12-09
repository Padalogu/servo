/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use app_units::Au;
use cssparser::Parser;
use dom_struct::dom_struct;
use fonts::{FontDescriptor, FontFaceRuleInfo, FontTemplateDescriptor};
use js::context::JSContext;
use js::gc::Handle;
use js::jsapi::Value;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use layout_api::{QueryMsg, ReflowGoal};
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::FontFaceBinding::{
    FontFaceLoadStatus, FontFaceMethods,
};
use script_bindings::like::Setlike;
use script_bindings::reflector::reflect_dom_object_with_proto;
use servo_arc::Arc as ServoArc;
use style::computed_values::font_optical_sizing::T as FontOpticalSizing;
use style::context::QuirksMode;
use style::font_face::FamilyName;
use style::parser::ParserContext;
use style::properties::longhands::font_variant_caps::computed_value::T as FontVariantCaps;
use style::properties::shorthands::font;
use style::stylesheets::{CssRuleType, Origin, UrlExtraData};
use style::values::computed::font::{
    self as computed_font, FontFamilyList, FontSynthesis, FontWeight, SingleFontFamily,
};
use style::values::specified::font as specified_font;
use style_traits::ParsingMode;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::FontFaceSetBinding::{
    FontFaceSetLoadStatus, FontFaceSetMethods,
};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::css::fontface::FontFace;
use crate::dom::css::fontfacesetloadevent::FontFaceSetLoadEvent;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::promisenativehandler::Callback;
use crate::dom::types::PromiseNativeHandler;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;

/// <https://drafts.csswg.org/css-font-loading/#FontFaceSet-interface>
#[dom_struct]
pub(crate) struct FontFaceSet {
    target: EventTarget,

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-readypromise-slot>
    promise: DomRefCell<TracedPromise>,

    set_entries: DomRefCell<Vec<Dom<FontFace>>>,

    status: Cell<FontFaceSetLoadStatus>,

    loading_fonts: DomRefCell<Vec<Dom<FontFace>>>,
    loaded_fonts: DomRefCell<Vec<Dom<FontFace>>>,
    failed_fonts: DomRefCell<Vec<Dom<FontFace>>>,
}

impl FontFaceSet {
    fn new_inherited(promise: &RootedPromise) -> Self {
        FontFaceSet {
            target: EventTarget::new_inherited(),
            promise: DomRefCell::new(promise.to_traced()),
            set_entries: Default::default(),
            status: Cell::new(FontFaceSetLoadStatus::Loaded),
            loading_fonts: Default::default(),
            loaded_fonts: Default::default(),
            failed_fonts: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
    ) -> DomRoot<Self> {
        let promise = Promise::new(cx, global);
        reflect_dom_object_with_proto(
            cx,
            Box::new(FontFaceSet::new_inherited(&promise)),
            global,
            proto,
        )
    }

    fn push_unique_face(list: &DomRefCell<Vec<Dom<FontFace>>>, face: &FontFace) {
        let mut borrowed = list.borrow_mut();
        if !borrowed.iter().any(|existing| &**existing == face) {
            borrowed.push(Dom::from_ref(face));
        }
    }

    fn remove_from_list(list: &DomRefCell<Vec<Dom<FontFace>>>, face: &FontFace) -> bool {
        let mut borrowed = list.borrow_mut();
        let Some(idx) = borrowed.iter().position(|existing| &**existing == face) else {
            return false;
        };
        borrowed.remove(idx);
        true
    }

    fn remove_from_tracking_lists(&self, face: &FontFace) {
        Self::remove_from_list(&self.loading_fonts, face);
        Self::remove_from_list(&self.loaded_fonts, face);
        Self::remove_from_list(&self.failed_fonts, face);
    }

    fn no_pending_css_fonts_loading(&self) -> bool {
        self.global().font_context().web_fonts_still_loading() == 0
    }

    pub(super) fn handle_font_face_status_changed(&self, cx: &mut JSContext, font_face: &FontFace) {
        match font_face.Status() {
            FontFaceLoadStatus::Loading => {
                Self::remove_from_list(&self.loaded_fonts, font_face);
                Self::remove_from_list(&self.failed_fonts, font_face);
                Self::push_unique_face(&self.loading_fonts, font_face);
                self.switch_to_loading(cx);
            },
            FontFaceLoadStatus::Loaded => {
                let (family_name, template) = font_face
                    .template()
                    .expect("A loaded web font should have a template");
                let global = self.global();
                global
                    .font_context()
                    .add_template_to_font_context(family_name, template);
                if let Some(window) = DomRoot::downcast::<Window>(global) {
                    let document = window.Document();
                    document.dirty_all_nodes(cx.no_gc());
                    document.invalidate_svgs_for_font_change(cx.no_gc());
                }

                Self::remove_from_list(&self.loading_fonts, font_face);
                Self::remove_from_list(&self.failed_fonts, font_face);
                Self::push_unique_face(&self.loaded_fonts, font_face);
                if self.loading_fonts.borrow().is_empty() && self.no_pending_css_fonts_loading() {
                    self.switch_to_loaded(cx);
                }
            },
            FontFaceLoadStatus::Error => {
                Self::remove_from_list(&self.loading_fonts, font_face);
                Self::remove_from_list(&self.loaded_fonts, font_face);
                Self::push_unique_face(&self.failed_fonts, font_face);
                if self.loading_fonts.borrow().is_empty() && self.no_pending_css_fonts_loading() {
                    self.switch_to_loaded(cx);
                }
            },
            FontFaceLoadStatus::Unloaded => {},
        }
    }

    pub(super) fn handle_font_face_descriptors_changed(
        &self,
        no_gc: &js::context::NoGC,
        font_face: &FontFace,
        old_family_name: &fonts::LowercaseFontFamilyName,
        css_descriptors: &fonts::CSSFontFaceDescriptors,
        updated_template: Option<(fonts::LowercaseFontFamilyName, fonts::FontTemplate)>,
    ) {
        if font_face.is_css_connected() {
            return;
        }
        let global = self.global();
        let font_context = global.font_context();
        if let Some((new_family_name, template)) = updated_template {
            font_context.update_template_for_script_font_face(
                font_face.script_id(),
                old_family_name,
                new_family_name,
                template,
            );
        } else if font_face.Status() == FontFaceLoadStatus::Unloaded {
            font_context
                .register_or_update_unloaded_script_font(font_face.script_id(), css_descriptors);
        }

        if let Some(window) = DomRoot::downcast::<Window>(global) {
            let document = window.Document();
            document.dirty_all_nodes(no_gc);
            document.invalidate_svgs_for_font_change(no_gc);
        }
    }

    pub(crate) fn load_script_font_by_id(&self, cx: &mut JSContext, id: u64) {
        let target = self
            .set_entries
            .borrow()
            .iter()
            .find(|face| face.script_id() == id)
            .map(|face| face.as_rooted());
        if let Some(face) = target {
            let _ = face.Load(cx);
        }
    }

    /// Fulfill the font ready promise, returning true if it was not already fulfilled beforehand.
    pub(crate) fn fulfill_ready_promise_if_needed(&self, cx: &mut JSContext) -> bool {
        if !self.loading_fonts.borrow().is_empty() || !self.no_pending_css_fonts_loading() {
            return false;
        }
        if self.status.get() == FontFaceSetLoadStatus::Loading {
            self.switch_to_loaded(cx);
        }
        let promise = self.promise.borrow();
        if promise.is_fulfilled() {
            return false;
        }
        promise.resolve_native(cx, self);
        true
    }

    pub(crate) fn waiting_to_fullfill_promise(&self) -> bool {
        !self.promise.borrow().is_fulfilled()
    }

    fn contains_face(&self, target: &FontFace) -> bool {
        self.set_entries
            .borrow()
            .iter()
            .any(|face| &**face == target)
    }

    /// Removes a face from the set's set entries.
    fn delete_face(&self, target: &FontFace) -> bool {
        let mut set_entries = self.set_entries.borrow_mut();
        let Some(index) = set_entries.iter().position(|face| &**face == target) else {
            return false;
        };
        set_entries.remove(index);
        true
    }

    fn queue_load_events(
        &self,
        events: Vec<(Atom, Vec<DomRoot<FontFace>>)>,
        fulfill_ready_for_worker: bool,
    ) {
        let trusted_this = Trusted::new(self);
        let trusted_events: Vec<(Atom, Vec<Trusted<FontFace>>)> = events
            .into_iter()
            .map(|(name, faces)| {
                (
                    name,
                    faces.into_iter().map(|face| Trusted::new(&*face)).collect(),
                )
            })
            .collect();
        self.global()
            .task_manager()
            .font_loading_task_source()
            .queue(task!(dispatch_font_face_set_load_events_task: move |cx| {
                let this = trusted_this.root();
                let global = this.global();
                for (name, trusted_faces) in trusted_events {
                    let faces = trusted_faces.into_iter().map(|face| face.root()).collect();
                    let event = FontFaceSetLoadEvent::new(
                        cx,
                        &global,
                        name,
                        EventBubbles::DoesNotBubble,
                        EventCancelable::NotCancelable,
                        faces,
                    );
                    event.upcast::<Event>().fire(cx, this.upcast::<EventTarget>());
                }
                if fulfill_ready_for_worker && !global.is::<Window>() {
                    this.fulfill_ready_promise_if_needed(cx);
                }
            }));
    }

    /// <https://drafts.csswg.org/css-font-loading/#switch-the-fontfaceset-to-loading>
    pub(crate) fn switch_to_loading(&self, cx: &mut JSContext) {
        // Step 1. Let font face set be the given FontFaceSet.
        let was_loading = self.status.get() == FontFaceSetLoadStatus::Loading;

        // Step 2. Set the status attribute of font face set to "loading".
        self.status.set(FontFaceSetLoadStatus::Loading);

        // Step 3. If font face set’s [[ReadyPromise]] slot currently holds a fulfilled
        // promise, replace it with a fresh pending promise.
        if self.promise.borrow().is_fulfilled() {
            let promise = Promise::new(cx, &self.global());
            *self.promise.borrow_mut() = promise.to_traced()
        }

        // Step 4. Queue a task to fire a font load event named loading at font face set.
        if !was_loading {
            self.queue_load_events(vec![(Atom::from("loading"), Vec::new())], false);
        }
    }

    /// <https://drafts.csswg.org/css-font-loading/#switch-the-fontfaceset-to-loaded>
    fn switch_to_loaded(&self, _cx: &mut JSContext) {
        if self.status.get() == FontFaceSetLoadStatus::Loaded {
            return;
        }
        self.status.set(FontFaceSetLoadStatus::Loaded);

        let loaded_fonts: Vec<DomRoot<FontFace>> = self
            .loaded_fonts
            .borrow_mut()
            .drain(..)
            .map(|face| face.as_rooted())
            .collect();
        let failed_fonts: Vec<DomRoot<FontFace>> = self
            .failed_fonts
            .borrow_mut()
            .drain(..)
            .map(|face| face.as_rooted())
            .collect();

        let mut events = vec![(Atom::from("loadingdone"), loaded_fonts)];
        if !failed_fonts.is_empty() {
            events.push((Atom::from("loadingerror"), failed_fonts));
        }
        self.queue_load_events(events, true);
    }

    fn has_unloaded_faces(&self) -> bool {
        self.set_entries
            .borrow()
            .iter()
            .any(|face| face.Status() == FontFaceLoadStatus::Unloaded)
    }

    /// Runs the CSS cascade to ensure that new `@font-face` rules have
    /// an entry in this set.
    fn flush_author_font_set(&self, cx: &mut JSContext) {
        // FIXME: Use a new sort of ReflowGoal that only runs the CSS cascade without
        //        building a new box tree or running any sort of layout really.
        //        We query for the box area here, but we're not interested in the result.
        if let Some(window) = DomRoot::downcast::<Window>(self.global()) {
            let document = window.Document();
            if document.stylesheets_changed_since_last_reflow() {
                window.reflow(cx, ReflowGoal::LayoutQuery(QueryMsg::BoxArea));
            }
        }
    }

    fn flush_for_ready_promise(&self, cx: &mut JSContext) {
        if let Some(window) = DomRoot::downcast::<Window>(self.global()) {
            let document = window.Document();
            if document.stylesheets_changed_since_last_reflow() ||
                (self.has_unloaded_faces() && !document.restyle_reason(cx.no_gc()).is_empty())
            {
                window.reflow(cx, ReflowGoal::LayoutQuery(QueryMsg::BoxArea));
            }
        }
    }

    /// Removes the entries corresponding to removed `@font-face` rules and marks them as not [css-connected].
    ///
    /// [css-connected]: https://drafts.csswg.org/css-font-loading/#css-connected
    pub(crate) fn notify_font_face_rules_removed(
        &self,
        removed_font_face_rules: &[ServoArc<FontFaceRuleInfo>],
    ) {
        let mut removed_faces = Vec::new();
        self.set_entries.borrow_mut().retain(|entry| {
            if removed_font_face_rules
                .iter()
                .any(|rule| entry.is_connected_to_font_face_rule(rule))
            {
                // https://drafts.csswg.org/css-font-loading/#font-face-css-connection:
                // > If a @font-face rule is removed from the document, its corresponding FontFace object is no longer CSS-connected.
                // > The connection is not restorable by any means.
                entry.disconnect_from_css();
                removed_faces.push(entry.as_rooted());
                false
            } else {
                true
            }
        });

        for face in &removed_faces {
            face.set_associated_font_face_set(None);
            self.remove_from_tracking_lists(face);
        }
    }

    fn delete_non_css_connected(&self, cx: &mut JSContext, to_delete: &FontFace) -> bool {
        // Step 1. If font is CSS-connected, return false and exit this algorithm immediately.
        if to_delete.is_css_connected() {
            return false;
        }

        // Step 2. Let deleted be the result of removing font from the FontFaceSet’s set entries.
        if !self.delete_face(to_delete) {
            return false;
        }
        to_delete.set_associated_font_face_set(None);

        let global = self.global();
        let font_context = global.font_context();
        font_context.unregister_unloaded_script_font(to_delete.script_id());
        if font_context.remove_template_for_script_font_face(
            to_delete.script_id(),
            &to_delete.raw_family_name_lowercase(),
        ) {
            if let Some(window) = DomRoot::downcast::<Window>(global) {
                let document = window.Document();
                document.dirty_all_nodes(cx.no_gc());
                document.invalidate_svgs_for_font_change(cx.no_gc());
            }
        }

        // Step 3. If font is present in [[LoadedFonts]] or [[FailedFonts]], remove it.
        Self::remove_from_list(&self.loaded_fonts, to_delete);
        Self::remove_from_list(&self.failed_fonts, to_delete);

        // Step 4. If font is present in [[LoadingFonts]], remove it; if empty, switch to loaded.
        let was_loading = Self::remove_from_list(&self.loading_fonts, to_delete);
        if was_loading &&
            self.loading_fonts.borrow().is_empty() &&
            self.no_pending_css_fonts_loading()
        {
            self.switch_to_loaded(cx);
        }

        true
    }

    fn clear_non_css_connected(&self, cx: &mut JSContext) {
        let mut removed_faces = Vec::new();
        self.set_entries.borrow_mut().retain(|entry| {
            if entry.is_css_connected() {
                true
            } else {
                removed_faces.push(entry.as_rooted());
                false
            }
        });

        let global = self.global();
        let font_context = global.font_context();
        let mut removed_any_template = false;
        for face in &removed_faces {
            face.set_associated_font_face_set(None);
            font_context.unregister_unloaded_script_font(face.script_id());
            if font_context.remove_template_for_script_font_face(
                face.script_id(),
                &face.raw_family_name_lowercase(),
            ) {
                removed_any_template = true;
            }
        }
        if removed_any_template {
            if let Some(window) = DomRoot::downcast::<Window>(global) {
                let document = window.Document();
                document.dirty_all_nodes(cx.no_gc());
                document.invalidate_svgs_for_font_change(cx.no_gc());
            }
        }

        // Step 1. Remove all non-CSS-connected items from [[LoadedFonts]] and [[FailedFonts]].
        self.loaded_fonts
            .borrow_mut()
            .retain(|face| face.is_css_connected());
        self.failed_fonts
            .borrow_mut()
            .retain(|face| face.is_css_connected());

        // Step 2. If [[LoadingFonts]] is non-empty, remove all items from it, then switch to loaded.
        let had_loading = !self.loading_fonts.borrow().is_empty();
        if had_loading {
            self.loading_fonts.borrow_mut().clear();
            if self.no_pending_css_fonts_loading() {
                self.switch_to_loaded(cx);
            }
        }
    }

    /// Uses the font matching rules to select font faces within `self` that can be used to
    /// render the provided text.
    ///
    /// This is used to implement Step 6 of
    /// <https://drafts.csswg.org/css-font-loading/#find-the-matching-font-faces>.
    fn query_fonts(
        &self,
        target_family: &FamilyName,
        descriptor: &FontDescriptor,
        sample_text: &str,
    ) -> (Vec<DomRoot<FontFace>>, bool) {
        let mut best_distance = f32::MAX;
        let mut candidates = Vec::new();
        for font in self.set_entries.borrow().iter() {
            if !font.matches_family_name(target_family) {
                continue;
            }
            let distance = font
                .css_descriptors()
                .map(|css| {
                    let mut template_descriptor = FontTemplateDescriptor::default();
                    template_descriptor.override_values_with_css_font_template_descriptors(&css);
                    template_descriptor.descriptor_distance_public(descriptor)
                })
                .unwrap_or(0.0);
            if distance < best_distance {
                best_distance = distance;
                candidates.clear();
                candidates.push(font.as_rooted());
            } else if distance == best_distance {
                candidates.push(font.as_rooted());
            }
        }

        let found_faces = !candidates.is_empty();
        candidates.retain(|font| font.matches_unicode_range(sample_text));
        (candidates, found_faces)
    }

    /// <https://drafts.csswg.org/css-font-loading/#find-the-matching-font-faces>
    fn find_the_matching_font_faces(
        &self,
        global: &GlobalScope,
        font: &str,
        sample_text: &str,
    ) -> Result<(Vec<DomRoot<FontFace>>, bool), FontQuerySyntaxError> {
        // Step 1. (Parse "font") and Step 3. (Unpack font shorthand) are implemented
        // in FontQueryParameters::parse.
        let parameters = FontQueryParameters::parse(global, font)?;

        // Step 5. Let matched font faces initially be an empty list.
        let mut matched_faces = vec![];
        let mut found_faces = false;

        // Step 6-8.
        for family in parameters.families.list.iter() {
            let SingleFontFamily::FamilyName(target_family) = family else {
                continue; // Skip generic font faces
            };

            let (family_matches, family_found) =
                self.query_fonts(target_family, &parameters.descriptor, sample_text);
            found_faces = found_faces || family_found;
            matched_faces.extend(family_matches);
        }

        // Step 9. Return matched font faces and the found faces flag.
        Ok((matched_faces, found_faces))
    }
}

impl FontFaceSetMethods<crate::DomTypeHolder> for FontFaceSet {
    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-ready>
    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        if self.promise.borrow().is_fulfilled() {
            // There may be pending style or font changes that cause new web fonts to start loading,
            // re-initializing document.fonts.ready.
            self.flush_for_ready_promise(cx);
        }
        self.promise.borrow().root(cx)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-status>
    fn Status(&self) -> FontFaceSetLoadStatus {
        self.status.get()
    }

    // https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-onloading
    event_handler!(loading, GetOnloading, SetOnloading);

    // https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-onloadingdone
    event_handler!(loadingdone, GetOnloadingdone, SetOnloadingdone);

    // https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-onloadingerror
    event_handler!(loadingerror, GetOnloadingerror, SetOnloadingerror);

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-add>
    fn Add(&self, cx: &mut JSContext, font_face: &FontFace) -> Fallible<DomRoot<FontFaceSet>> {
        // Step 1. If font is already in the FontFaceSet’s set entries,
        // skip to the last step of this algorithm immediately.
        if self.contains_face(font_face) {
            return Ok(DomRoot::from_ref(self));
        }

        // Step 2. If font is CSS-connected, throw an InvalidModificationError
        // exception and exit this algorithm immediately.
        if font_face.is_css_connected() {
            return Err(Error::InvalidModification(Some(
                "Cannot add CSS-connected FontFace to FontFaceSet".to_owned(),
            )));
        }

        // Step 3. Add the font argument to the FontFaceSet’s set entries.
        self.set_entries.borrow_mut().push(Dom::from_ref(font_face));
        font_face.set_associated_font_face_set(Some(self));

        if font_face.Status() == FontFaceLoadStatus::Unloaded {
            if let Some(css_descriptors) = font_face.css_descriptors() {
                self.global()
                    .font_context()
                    .register_or_update_unloaded_script_font(
                        font_face.script_id(),
                        &css_descriptors,
                    );
            }
            if let Some(window) = DomRoot::downcast::<Window>(self.global()) {
                let document = window.Document();
                document.dirty_all_nodes(cx.no_gc());
                document.invalidate_svgs_for_font_change(cx.no_gc());
            }
        } else {
            // Step 4.
            self.handle_font_face_status_changed(cx, font_face);
        }

        // Step 5. Return the FontFaceSet.
        Ok(DomRoot::from_ref(self))
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-delete>
    fn Delete(&self, cx: &mut JSContext, to_delete: &FontFace) -> bool {
        self.flush_author_font_set(cx);
        self.delete_non_css_connected(cx, to_delete)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-clear>
    fn Clear(&self, cx: &mut JSContext) {
        self.flush_author_font_set(cx);
        self.clear_non_css_connected(cx);
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-check>
    fn Check(&self, cx: &mut JSContext, font: DOMString, text: DOMString) -> Fallible<bool> {
        self.flush_author_font_set(cx);
        let Ok((matching_faces, found_faces)) =
            self.find_the_matching_font_faces(&self.global(), &font.str(), &text.str())
        else {
            return Err(Error::Syntax(Some("Failed to parse font query".into())));
        };
        if !found_faces {
            return Ok(true);
        }
        Ok(matching_faces
            .iter()
            .all(|face| face.Status() == FontFaceLoadStatus::Loaded))
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-load>
    fn Load(&self, cx: &mut JSContext, font: DOMString, text: DOMString) -> RootedPromise {
        // Step 1. Let font face set be the FontFaceSet object this method was called on. Let
        // promise be a newly-created promise object.
        let load_promise = Promise::new(cx, &self.global());

        #[derive(MallocSizeOf, JSTraceable)]
        #[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
        struct LoadFulfillHandler {
            font_face_objects: Vec<Dom<FontFace>>,
            load_promise: TracedPromise,
        }
        impl Callback for LoadFulfillHandler {
            fn callback(&self, cx: &mut CurrentRealm, _: Handle<Value>) {
                let font_face_objects: Vec<DomRoot<FontFace>> = self
                    .font_face_objects
                    .iter()
                    .map(|font_face| font_face.as_rooted())
                    .collect();
                self.load_promise.resolve_native(cx, &font_face_objects);
            }
        }

        #[derive(MallocSizeOf, JSTraceable)]
        #[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
        struct LoadRejectHandler {
            load_promise: TracedPromise,
        }
        impl Callback for LoadRejectHandler {
            fn callback(&self, cx: &mut CurrentRealm, value: Handle<Value>) {
                let rooted_load_promise = self.load_promise.root(cx);
                let mut realm = enter_auto_realm(cx, &*rooted_load_promise);
                rooted_load_promise.reject(&mut realm.current_realm(), value);
            }
        }

        #[derive(MallocSizeOf, JSTraceable)]
        #[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
        struct LoadChainHandler {
            index: usize,
            script_faces: Vec<Dom<FontFace>>,
            all_font_faces: Vec<Dom<FontFace>>,
            font_face_set: Option<Dom<FontFaceSet>>,
            load_promise: TracedPromise,
        }
        impl Callback for LoadChainHandler {
            fn callback(&self, cx: &mut CurrentRealm, _: Handle<Value>) {
                let next_index = self.index + 1;
                if next_index < self.script_faces.len() {
                    let next_face = self.script_faces[next_index].as_rooted();
                    let next_promise = next_face.Loaded(cx);
                    let global = next_face.global();
                    let load_promise = self.load_promise.root(cx);
                    let handler = PromiseNativeHandler::new(
                        cx,
                        &global,
                        Some(Box::new(LoadChainHandler {
                            index: next_index,
                            script_faces: self
                                .script_faces
                                .iter()
                                .map(|f| Dom::from_ref(&**f))
                                .collect(),
                            all_font_faces: self
                                .all_font_faces
                                .iter()
                                .map(|f| Dom::from_ref(&**f))
                                .collect(),
                            font_face_set: self
                                .font_face_set
                                .as_ref()
                                .map(|set| Dom::from_ref(&**set)),
                            load_promise: load_promise.to_traced(),
                        })),
                        Some(Box::new(LoadRejectHandler {
                            load_promise: load_promise.to_traced(),
                        })),
                    );
                    let mut realm = enter_auto_realm(cx, &*global);
                    next_promise.append_native_handler(&mut realm.current_realm(), &handler);
                    return;
                }

                if let Some(font_face_set) = self.font_face_set.as_ref().map(|set| set.as_rooted())
                {
                    let global = font_face_set.global();
                    let load_promise = self.load_promise.root(cx);
                    let handler = PromiseNativeHandler::new(
                        cx,
                        &global,
                        Some(Box::new(LoadFulfillHandler {
                            font_face_objects: self
                                .all_font_faces
                                .iter()
                                .map(|f| Dom::from_ref(&**f))
                                .collect(),
                            load_promise: load_promise.to_traced(),
                        })),
                        Some(Box::new(LoadRejectHandler {
                            load_promise: load_promise.to_traced(),
                        })),
                    );
                    let ready_promise = font_face_set.Ready(cx);
                    let mut realm = enter_auto_realm(cx, &*global);
                    ready_promise.append_native_handler(&mut realm.current_realm(), &handler);
                } else {
                    let font_face_objects: Vec<DomRoot<FontFace>> = self
                        .all_font_faces
                        .iter()
                        .map(|font_face| font_face.as_rooted())
                        .collect();
                    self.load_promise.resolve_native(cx, &font_face_objects);
                }
            }
        }

        // Step 4. Queue a task to run the following steps synchronously:
        let trusted_this = Trusted::new(self);
        let trusted_load_promise = TrustedPromise::from(&load_promise);
        let font = font.to_string();
        let text = text.to_string();
        self.global()
            .task_manager()
            .font_loading_task_source()
            .queue(task!(resolve_font_face_set_load_task: move |cx| {
                let load_promise = trusted_load_promise.root(cx);
                let this = trusted_this.root();
                let global = this.global();

                this.flush_author_font_set(cx);

                // Step 3. Find the matching font faces from font face set using the font and text
                // arguments passed to the function, and let font face list be the return value (ignoring
                // the found faces flag). If a syntax error was returned, reject promise with a SyntaxError
                // exception and terminate these steps.
                let Ok((font_face_objects, _found_faces)) =
                    this.find_the_matching_font_faces(&global, &font, &text)
                else {
                    load_promise.reject_error(cx, Error::Syntax(Some("Failed to parse font query".into())));
                    return;
                };

                if font_face_objects.is_empty() {
                    load_promise.resolve_native(cx, &font_face_objects);
                    return;
                }

                // Step 4.1. For all of the font faces in the font face list, call their load() method.
                let mut script_faces = Vec::new();
                let mut has_css_connected = false;
                for font_face in &font_face_objects {
                    if font_face.is_css_connected() {
                        has_css_connected = true;
                    } else {
                        let _ = font_face.Load(cx);
                        script_faces.push(font_face.as_traced());
                    }
                }

                let all_font_faces: Vec<Dom<FontFace>> = font_face_objects
                    .iter()
                    .map(|font_face| font_face.as_traced())
                    .collect();

                // Step 4.2. Wait for all [[FontStatusPromise]]s of each font face in the list.
                if let Some(first_script_face) = script_faces.first() {
                    let first_promise = first_script_face.Loaded(cx);
                    let handler = PromiseNativeHandler::new(
                        cx,
                        &global,
                        Some(Box::new(LoadChainHandler {
                            index: 0,
                            script_faces,
                            all_font_faces,
                            font_face_set: has_css_connected.then(|| this.as_traced()),
                            load_promise: load_promise.to_traced(),
                        })),
                        Some(Box::new(LoadRejectHandler {
                            load_promise: load_promise.to_traced(),
                        })),
                    );
                    let mut realm = enter_auto_realm(cx, &*global);
                    first_promise.append_native_handler(&mut realm.current_realm(), &handler);
                } else {
                    let handler = PromiseNativeHandler::new(
                        cx,
                        &global,
                        Some(Box::new(LoadFulfillHandler {
                            font_face_objects: all_font_faces,
                            load_promise: load_promise.to_traced(),
                        })),
                        None,
                    );
                    let ready_promise = this.Ready(cx);
                    let mut realm = enter_auto_realm(cx, &*global);
                    ready_promise.append_native_handler(&mut realm.current_realm(), &handler);
                }
            }));

        // Step 2. Return promise. Complete the rest of these steps asynchronously.
        load_promise
    }

    /// <https://html.spec.whatwg.org/multipage/#customstateset>
    fn Size(&self, cx: &mut JSContext) -> u32 {
        self.size(cx)
    }
}

impl Setlike for FontFaceSet {
    type Key = DomRoot<FontFace>;

    #[inline(always)]
    fn get_index(&self, cx: &mut JSContext, index: u32) -> Option<Self::Key> {
        self.flush_author_font_set(cx);
        self.set_entries
            .borrow()
            .get(index as usize)
            .map(|face| face.as_rooted())
    }

    #[inline(always)]
    fn size(&self, cx: &mut JSContext) -> u32 {
        self.flush_author_font_set(cx);
        self.set_entries.borrow().len() as u32
    }

    #[inline(always)]
    fn add(&self, _cx: &mut JSContext, face: Self::Key) {
        face.set_associated_font_face_set(Some(self));
        self.set_entries.borrow_mut().push(face.as_traced());
    }

    #[inline(always)]
    fn has(&self, cx: &mut JSContext, target: Self::Key) -> bool {
        self.flush_author_font_set(cx);
        self.contains_face(&target)
    }

    #[inline(always)]
    fn clear(&self, cx: &mut JSContext) {
        self.flush_author_font_set(cx);
        self.clear_non_css_connected(cx);
    }

    #[inline(always)]
    fn delete(&self, cx: &mut JSContext, to_delete: Self::Key) -> bool {
        self.flush_author_font_set(cx);
        self.delete_non_css_connected(cx, &to_delete)
    }
}

/// Represents a parsed query for [`FontFaceSet::load`] and [`FontFaceSet::check`].
///
/// [`FontFaceSet::load`]: https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-load
/// [`FontFaceSet::check`]: https://drafts.csswg.org/css-font-loading/#dom-fontfaceset-check
struct FontQueryParameters {
    families: FontFamilyList,
    descriptor: FontDescriptor,
}

/// Returned from <https://drafts.csswg.org/css-font-loading/#find-the-matching-font-faces> to indicate failure.
struct FontQuerySyntaxError;

impl FontQueryParameters {
    /// Implements Steps 1 and 3 of <https://drafts.csswg.org/css-font-loading/#find-the-matching-font-faces>.
    fn parse(global: &GlobalScope, font: &str) -> Result<Self, FontQuerySyntaxError> {
        // Step 1. Parse font using the CSS value syntax of the font property.
        // If a syntax error occurs, return a syntax error.
        // If the parsed value is a CSS-wide keyword, return a syntax error.
        // Absolutize all relative lengths against the initial values of the corresponding properties.
        // (For example, a relative font weight like bolder is evaluated against the initial value normal.)
        // Step 3. Let font family list be the list of font families parsed from font,
        // and font style be the other font style attributes parsed from font.
        let url_data = UrlExtraData(global.api_base_url().get_arc());
        let quirks_mode = global
            .downcast::<Window>()
            .map_or(QuirksMode::NoQuirks, |window| {
                window.Document().quirks_mode()
            });
        let parser_context = ParserContext::new(
            Origin::Author,
            &url_data,
            Some(CssRuleType::FontFace),
            ParsingMode::DEFAULT,
            quirks_mode,
            Default::default(),
            None,
            None,
            Default::default(),
        );

        let mut parser = Parser::new(font);
        let Ok(font_shorthand) =
            parser.parse_entirely(|parser| font::parse_value(&parser_context, parser))
        else {
            return Err(FontQuerySyntaxError);
        };

        let families = match font_shorthand.font_family {
            specified_font::FontFamily::Values(family_list) => family_list,
            specified_font::FontFamily::System(_) => return Err(FontQuerySyntaxError),
        };

        let weight = match font_shorthand.font_weight {
            specified_font::FontWeight::Absolute(abs) => {
                abs.compute().unwrap_or(FontWeight::NORMAL)
            },
            specified_font::FontWeight::Bolder => FontWeight::BOLD,
            specified_font::FontWeight::Lighter => FontWeight::from_float(100.0),
            specified_font::FontWeight::System(_) => FontWeight::NORMAL,
        };
        let width = match font_shorthand.font_width {
            specified_font::FontWidth::Keyword(kw) => kw.compute(),
            specified_font::FontWidth::Width(pct) => {
                computed_font::FontWidth::from_percentage(pct.compute().map_or(1.0, |p| p.0))
            },
            specified_font::FontWidth::System(_) => computed_font::FontWidth::NORMAL,
        };
        let style = match font_shorthand.font_style {
            specified_font::FontStyle::Specified(specified_font::SpecifiedFontStyle::Italic) => {
                computed_font::FontStyle::ITALIC
            },
            specified_font::FontStyle::Specified(specified_font::SpecifiedFontStyle::Oblique(
                angle,
            )) => computed_font::FontStyle::oblique(
                angle.degrees().map_or(0.0, |d| d.clamp(-90.0, 90.0)),
            ),
            specified_font::FontStyle::System(_) => computed_font::FontStyle::NORMAL,
        };

        Ok(Self {
            families,
            descriptor: FontDescriptor {
                weight,
                width,
                style,
                variant: FontVariantCaps::Normal,
                pt_size: Au::from_px(16),
                variation_settings: vec![],
                synthesis_weight: FontSynthesis::Auto,
                optical_sizing: FontOpticalSizing::Auto,
            },
        })
    }
}

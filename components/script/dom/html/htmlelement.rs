/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::default::Default;

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, QualName, local_name, ns};
use js::context::{JSContext, NoGC};
use js::rust::HandleObject;
use layout_api::{QueryMsg, ScrollContainerQueryFlags, ScrollContainerResponse};
use rustc_hash::FxHashSet;
use script_bindings::callback::RootedCallback;
use script_bindings::cell::DomRefCell;
use script_bindings::codegen::GenericBindings::DocumentBinding::DocumentMethods;
use script_bindings::dom::UnrootedDom;
use style::attr::AttrValue;
use stylo_dom::ElementState;

use crate::dom::activation::Activatable;
use crate::dom::bindings::codegen::Bindings::CharacterDataBinding::CharacterData_Binding::CharacterDataMethods;
use crate::dom::bindings::codegen::Bindings::EventHandlerBinding::{
    EventHandlerNonNull, OnErrorEventHandlerNonNull,
};
use crate::dom::bindings::codegen::Bindings::HTMLElementBinding::{
    HTMLElementMethods, ShowPopoverOptions,
};
use crate::dom::bindings::codegen::Bindings::HTMLLabelElementBinding::HTMLLabelElementMethods;
use crate::dom::bindings::codegen::Bindings::HTMLOrSVGOrMathMLElementBinding::FocusOptions;
use crate::dom::bindings::codegen::Bindings::NodeBinding::Node_Binding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::ShadowRootBinding::ShadowRoot_Binding::ShadowRootMethods;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::codegen::UnionTypes::TogglePopoverOptionsOrBoolean;
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::{Castable, ElementTypeId, HTMLElementTypeId, NodeTypeId};
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::characterdata::CharacterData;
use crate::dom::css::cssstyledeclaration::{
    CSSModificationAccess, CSSStyleDeclaration, CSSStyleOwner,
};
use crate::dom::customelementregistry::{
    CallbackReaction, CustomElementRegistry, CustomElementState,
};
use crate::dom::document::Document;
use crate::dom::document::focus::FocusableArea;
use crate::dom::document_event_handler::character_to_code;
use crate::dom::documentfragment::DocumentFragment;
use crate::dom::domstringmap::DOMStringMap;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{
    AttributeMutation, CustomElementCreationMode, Element, ElementCreator,
    is_element_affected_by_legacy_background_presentational_hint,
};
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::eventtarget::EventTarget;
use crate::dom::html::form_controls::htmlbuttonelement::{CommandState, HTMLButtonElement};
use crate::dom::html::form_controls::htmlinputelement::HTMLInputElement;
use crate::dom::html::form_controls::input_type::InputType;
use crate::dom::html::htmlbodyelement::HTMLBodyElement;
use crate::dom::html::htmldetailselement::HTMLDetailsElement;
use crate::dom::html::htmlformelement::{FormControl, HTMLFormElement};
use crate::dom::html::htmlframesetelement::HTMLFrameSetElement;
use crate::dom::html::htmlhtmlelement::HTMLHtmlElement;
use crate::dom::html::htmllabelelement::HTMLLabelElement;
use crate::dom::html::htmltextareaelement::HTMLTextAreaElement;
use crate::dom::html::interactive::htmldialogelement::HTMLDialogElement;
use crate::dom::html::internals::elementinternals::ElementInternals;
use crate::dom::htmlformelement::FormControlElementHelpers;
use crate::dom::iterators::ShadowIncluding;
use crate::dom::medialist::MediaList;
use crate::dom::node::focus::{FocusOutcome, FocusTrigger};
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{
    BindContext, MoveContext, Node, NodeDamage, NodeTraits, UnbindContext,
    from_untrusted_node_address,
};
use crate::dom::shadowroot::shadowroot::ShadowRoot;
use crate::dom::text::Text;
use crate::dom::toggleevent::ToggleEvent;
use crate::event_loop::script_thread::ScriptThread;

#[derive(Clone, Copy, Debug, Default, Eq, JSTraceable, MallocSizeOf, PartialEq)]
pub(crate) enum PopoverState {
    #[default]
    None,
    Auto,
    Manual,
}

#[derive(Clone, Copy, Debug, Eq, JSTraceable, MallocSizeOf, PartialEq)]
enum PopoverToggleState {
    Closed,
    Open,
}

impl PopoverToggleState {
    fn as_str(self) -> &'static str {
        match self {
            PopoverToggleState::Closed => "closed",
            PopoverToggleState::Open => "open",
        }
    }
}

#[derive(Default, JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
struct PopoverData {
    showing_state: PopoverState,
    invoker: MutNullableDom<HTMLElement>,
    toggle_task_generation: u64,
    toggle_task_old_state: Option<PopoverToggleState>,
}

#[dom_struct]
pub(crate) struct HTMLElement {
    element: Element,
    style_decl: MutNullableDom<CSSStyleDeclaration>,
    dataset: MutNullableDom<DOMStringMap>,
    popover_data: DomRefCell<Option<Box<PopoverData>>>,
}

impl HTMLElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLElement {
        HTMLElement::new_inherited_with_state(ElementState::empty(), tag_name, prefix, document)
    }

    pub(crate) fn new_inherited_with_state(
        state: ElementState,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> HTMLElement {
        HTMLElement {
            element: Element::new_inherited_with_state(
                state,
                tag_name,
                ns!(html),
                prefix,
                document,
            ),
            style_decl: Default::default(),
            dataset: Default::default(),
            popover_data: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut js::context::JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<HTMLElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(HTMLElement::new_inherited(local_name, prefix, document)),
            document,
            proto,
        )
    }

    fn is_body_or_frameset(&self) -> bool {
        let eventtarget = self.upcast::<EventTarget>();
        eventtarget.is::<HTMLBodyElement>() || eventtarget.is::<HTMLFrameSetElement>()
    }

    /// Forward `Window`-owned event handler content attributes on `<body>` and `<frameset>`
    /// elements to the document's `Window`, returning `false` if handled here.
    pub(crate) fn forward_window_event_handler_attribute(
        &self,
        cx: &mut JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) -> bool {
        let name = attr.local_name();
        if !name.starts_with("on") {
            return true;
        }
        // https://html.spec.whatwg.org/multipage/
        // #event-handlers-on-elements,-document-objects,-and-window-objects:event-handlers-6
        let is_window_forwarded = matches!(
            name,
            &local_name!("onafterprint") |
                &local_name!("onbeforeprint") |
                &local_name!("onbeforeunload") |
                &local_name!("onblur") |
                &local_name!("onerror") |
                &local_name!("onfocus") |
                &local_name!("onhashchange") |
                &local_name!("onload") |
                &local_name!("onlanguagechange") |
                &local_name!("onmessage") |
                &local_name!("onmessageerror") |
                &local_name!("onoffline") |
                &local_name!("ononline") |
                &local_name!("onpagehide") |
                &local_name!("onpagereveal") |
                &local_name!("onpageshow") |
                &local_name!("onpageswap") |
                &local_name!("onpopstate") |
                &local_name!("onrejectionhandled") |
                &local_name!("onresize") |
                &local_name!("onscroll") |
                &local_name!("onstorage") |
                &local_name!("onunhandledrejection") |
                &local_name!("onunload")
        );
        if !is_window_forwarded {
            return true;
        }
        let document = self.owner_document();
        if document.has_browsing_context() {
            // https://html.spec.whatwg.org/multipage/webappapis.html
            // #event-handler-attributes%3Aevent-handler-content-attributes-3
            // This matches the `has_browsing_context()` check done by the
            // `window_event_handlers!(ForwardToWindow)` macro for WebIDL attributes.
            let window = document.window();
            let evtarget = window.upcast::<EventTarget>(); // forwarded event
            let event_name = &name[2..];
            match mutation {
                AttributeMutation::Set(_) => {
                    let source = &**attr.value();
                    let source_line = 1; // TODO(#9604) obtain current JS execution line
                    evtarget.set_event_handler_uncompiled(
                        cx,
                        window.get_url(),
                        source_line,
                        event_name,
                        source,
                    );
                },
                AttributeMutation::Removed => {
                    evtarget.set_event_handler_common::<EventHandlerNonNull>(cx, event_name, None);
                },
            }
        }
        false
    }

    /// Calls into the layout engine to generate a plain text representation
    /// of a [`HTMLElement`] as specified when getting the `.innerText` or
    /// `.outerText` in JavaScript.`
    ///
    /// <https://html.spec.whatwg.org/multipage/#get-the-text-steps>
    pub(crate) fn get_inner_outer_text(&self, cx: &mut JSContext) -> DOMString {
        let node = self.upcast::<Node>();
        let window = node.owner_window();
        let element = self.as_element();

        // Step 1.
        let element_not_rendered = !node.is_connected() || !element.has_css_layout_box();
        if element_not_rendered {
            return node.GetTextContent().unwrap();
        }

        window.layout_reflow(cx, QueryMsg::ElementInnerOuterTextQuery);
        let text = window
            .layout()
            .query_element_inner_outer_text(node.to_trusted_node_address());

        DOMString::from(text)
    }

    /// <https://html.spec.whatwg.org/multipage/#set-the-inner-text-steps>
    pub(crate) fn set_inner_text(&self, cx: &mut JSContext, input: DOMString) {
        // Step 1: Let fragment be the rendered text fragment for value given element's node
        // document.
        let fragment = self.rendered_text_fragment(cx, input);

        // Step 2: Replace all with fragment within element.
        Node::replace_all(cx, Some(fragment.upcast()), self.upcast::<Node>());
    }

    /// <https://html.spec.whatwg.org/multipage/#matches-the-environment>
    pub(crate) fn media_attribute_matches_media_environment(&self) -> bool {
        // A string matches the environment of the user if it is the empty string,
        // a string consisting of only ASCII whitespace, or is a media query list that
        // matches the user's environment according to the definitions given in Media Queries. [MQ]
        self.element
            .get_attribute_string_ref(&local_name!("media"))
            .is_none_or(|media| {
                let media = media.as_attr_ref();
                MediaList::matches_environment(&self.owner_document(), &media.value())
            })
    }

    /// <https://html.spec.whatwg.org/multipage/#editing-host>
    pub(crate) fn is_editing_host(&self) -> bool {
        // > An editing host is either an HTML element with its contenteditable attribute in the true state or plaintext-only state,
        matches!(&*self.ContentEditable().str(), "true" | "plaintext-only")
        // > or a child HTML element of a Document whose design mode enabled is true.
        // TODO
    }

    pub(crate) fn previously_focused_element(&self, no_gc: &NoGC) -> Option<DomRoot<Element>> {
        self.upcast::<Element>()
            .ensure_rare_data(no_gc)
            .previously_focused_element
            .get()
    }

    pub(crate) fn set_previously_focused_element(&self, element: Option<&Element>, no_gc: &NoGC) {
        self.upcast::<Element>()
            .ensure_rare_data(no_gc)
            .previously_focused_element
            .set(element);
    }

    pub(crate) fn ensure_element_internals(&self, cx: &mut JSContext) -> DomRoot<ElementInternals> {
        let element = self.upcast::<Element>();
        let Some(element_internals) = element.get_element_internals() else {
            let internals = ElementInternals::new(cx, self);
            element.ensure_rare_data(cx.no_gc()).element_internals =
                Some(Dom::from_ref(&*internals));
            return internals;
        };
        element_internals
    }

    pub(crate) fn is_disableable_form_control(&self) -> bool {
        match self.upcast::<Node>().type_id() {
            NodeTypeId::Element(ElementTypeId::HTMLElement(
                HTMLElementTypeId::HTMLButtonElement |
                HTMLElementTypeId::HTMLInputElement |
                HTMLElementTypeId::HTMLSelectElement |
                HTMLElementTypeId::HTMLTextAreaElement,
            )) => true,
            NodeTypeId::Element(ElementTypeId::HTMLElement(HTMLElementTypeId::HTMLElement)) => {
                self.is_form_associated_custom_element()
            },
            _ => false,
        }
    }

    /// Update the disabled state of this disableable form control to the given `disabled` value
    /// and enqueue callback reactions for it, if it's a form-associated custom element.
    pub(crate) fn set_disabled_state_and_notify(&self, cx: &mut JSContext, disabled: bool) {
        debug_assert!(self.is_disableable_form_control());
        let element = self.as_element();
        if disabled == element.disabled_state() {
            return;
        }

        element.set_disabled_state(cx.no_gc(), disabled);
        element.set_enabled_state(cx.no_gc(), !disabled);

        if self.is_form_associated_custom_element() {
            ScriptThread::enqueue_callback_reaction(
                cx,
                element,
                CallbackReaction::FormDisabled(disabled),
                None,
            );
        }
    }

    /// If this is a disableable form control, determine if it is disabled by an attribute or by an
    /// ancestor fieldset and update its disabled state.
    pub(crate) fn maybe_update_form_control_disabled(&self, cx: &mut JSContext) {
        if !self.is_disableable_form_control() {
            return;
        }
        let element = self.as_element();
        let disabled = element.has_attribute(&local_name!("disabled")) ||
            element.is_disabled_by_ancestor_fieldset(cx.no_gc());
        self.set_disabled_state_and_notify(cx, disabled);
    }

    /// Collapses or restores an embedded element (`<img>`, `<iframe>`, `<object>`) whose fetch
    /// was explicitly blocked by the embedder's content filter, avoiding empty boxes or broken icons.
    pub(crate) fn set_collapsed_by_content_filter(&self, cx: &mut JSContext, collapsed: bool) {
        use crate::dom::bindings::codegen::Bindings::CSSStyleDeclarationBinding::CSSStyleDeclarationMethods;
        let style = self.Style(cx);
        if collapsed {
            let _ = style.SetProperty(
                cx,
                DOMString::from("display"),
                DOMString::from("none"),
                DOMString::from("important"),
            );
        } else {
            let _ = style.RemoveProperty(cx, DOMString::from("display"));
        }
    }
}

impl HTMLElementMethods<crate::DomTypeHolder> for HTMLElement {
    /// <https://html.spec.whatwg.org/multipage/#the-style-attribute>
    fn Style(&self, cx: &mut JSContext) -> DomRoot<CSSStyleDeclaration> {
        self.style_decl.or_init(|| {
            let global = self.owner_window();
            CSSStyleDeclaration::new(
                cx,
                &global,
                CSSStyleOwner::Element(Dom::from_ref(self.upcast())),
                None,
                CSSModificationAccess::ReadWrite,
            )
        })
    }

    // https://html.spec.whatwg.org/multipage/#attr-title
    make_getter!(Title, "title");
    // https://html.spec.whatwg.org/multipage/#attr-title
    make_setter!(SetTitle, "title");

    // https://html.spec.whatwg.org/multipage/#attr-lang
    make_getter!(Lang, "lang");
    // https://html.spec.whatwg.org/multipage/#attr-lang
    make_setter!(SetLang, "lang");

    // https://html.spec.whatwg.org/multipage/#the-dir-attribute
    make_enumerated_getter!(
        Dir,
        "dir",
        "ltr" | "rtl" | "auto",
        missing => "",
        invalid => ""
    );

    // https://html.spec.whatwg.org/multipage/#the-dir-attribute
    make_setter!(SetDir, "dir");

    // https://html.spec.whatwg.org/multipage/#dom-hidden
    make_bool_getter!(Hidden, "hidden");
    // https://html.spec.whatwg.org/multipage/#dom-hidden
    make_bool_setter!(SetHidden, "hidden");

    // https://html.spec.whatwg.org/multipage/#the-inert-attribute
    make_bool_getter!(Inert, "inert");
    make_bool_setter!(SetInert, "inert");

    // https://html.spec.whatwg.org/multipage/#globaleventhandlers
    global_event_handlers!(NoOnload);

    /// <https://html.spec.whatwg.org/multipage/#dom-dataset>
    fn Dataset(&self, cx: &mut JSContext) -> DomRoot<DOMStringMap> {
        self.dataset
            .or_init(|| DOMStringMap::new(cx, self.as_element()))
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onerror>
    fn GetOnerror(&self, cx: &mut JSContext) -> Option<RootedCallback<OnErrorEventHandlerNonNull>> {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().GetOnerror(cx)
            } else {
                None
            }
        } else {
            self.upcast::<EventTarget>()
                .get_event_handler_common(cx, "error")
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onerror>
    fn SetOnerror(
        &self,
        cx: &mut JSContext,
        listener: Option<RootedCallback<OnErrorEventHandlerNonNull>>,
    ) {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().SetOnerror(cx, listener)
            }
        } else {
            // special setter for error
            self.upcast::<EventTarget>()
                .set_error_event_handler(cx, "error", listener)
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onload>
    fn GetOnload(&self, cx: &mut JSContext) -> Option<RootedCallback<EventHandlerNonNull>> {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().GetOnload(cx)
            } else {
                None
            }
        } else {
            self.upcast::<EventTarget>()
                .get_event_handler_common(cx, "load")
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onload>
    fn SetOnload(&self, cx: &mut JSContext, listener: Option<RootedCallback<EventHandlerNonNull>>) {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().SetOnload(cx, listener)
            }
        } else {
            self.upcast::<EventTarget>()
                .set_event_handler_common(cx, "load", listener)
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onblur>
    fn GetOnblur(&self, cx: &mut JSContext) -> Option<RootedCallback<EventHandlerNonNull>> {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().GetOnblur(cx)
            } else {
                None
            }
        } else {
            self.upcast::<EventTarget>()
                .get_event_handler_common(cx, "blur")
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onblur>
    fn SetOnblur(&self, cx: &mut JSContext, listener: Option<RootedCallback<EventHandlerNonNull>>) {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().SetOnblur(cx, listener)
            }
        } else {
            self.upcast::<EventTarget>()
                .set_event_handler_common(cx, "blur", listener)
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onfocus>
    fn GetOnfocus(&self, cx: &mut JSContext) -> Option<RootedCallback<EventHandlerNonNull>> {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().GetOnfocus(cx)
            } else {
                None
            }
        } else {
            self.upcast::<EventTarget>()
                .get_event_handler_common(cx, "focus")
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onfocus>
    fn SetOnfocus(
        &self,
        cx: &mut JSContext,
        listener: Option<RootedCallback<EventHandlerNonNull>>,
    ) {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().SetOnfocus(cx, listener)
            }
        } else {
            self.upcast::<EventTarget>()
                .set_event_handler_common(cx, "focus", listener)
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onresize>
    fn GetOnresize(&self, cx: &mut JSContext) -> Option<RootedCallback<EventHandlerNonNull>> {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().GetOnresize(cx)
            } else {
                None
            }
        } else {
            self.upcast::<EventTarget>()
                .get_event_handler_common(cx, "resize")
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onresize>
    fn SetOnresize(
        &self,
        cx: &mut JSContext,
        listener: Option<RootedCallback<EventHandlerNonNull>>,
    ) {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().SetOnresize(cx, listener)
            }
        } else {
            self.upcast::<EventTarget>()
                .set_event_handler_common(cx, "resize", listener)
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onscroll>
    fn GetOnscroll(&self, cx: &mut JSContext) -> Option<RootedCallback<EventHandlerNonNull>> {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().GetOnscroll(cx)
            } else {
                None
            }
        } else {
            self.upcast::<EventTarget>()
                .get_event_handler_common(cx, "scroll")
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#handler-onscroll>
    fn SetOnscroll(
        &self,
        cx: &mut JSContext,
        listener: Option<RootedCallback<EventHandlerNonNull>>,
    ) {
        if self.is_body_or_frameset() {
            let document = self.owner_document();
            if document.has_browsing_context() {
                document.window().SetOnscroll(cx, listener)
            }
        } else {
            self.upcast::<EventTarget>()
                .set_event_handler_common(cx, "scroll", listener)
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#attr-itemtype>
    fn Itemtypes(&self) -> Option<Vec<DOMString>> {
        let atoms = self
            .element
            .get_tokenlist_attribute(&local_name!("itemtype"));

        if atoms.is_empty() {
            return None;
        }

        Some(
            FxHashSet::from_iter(
                atoms
                    .iter()
                    .map(|attr_value| DOMString::from(String::from(attr_value.trim()))),
            )
            .into_iter()
            .collect(),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#names:-the-itemprop-attribute>
    fn PropertyNames(&self) -> Option<Vec<DOMString>> {
        let atoms = self
            .element
            .get_tokenlist_attribute(&local_name!("itemprop"));

        if atoms.is_empty() {
            return None;
        }

        Some(
            FxHashSet::from_iter(
                atoms
                    .iter()
                    .map(|attr_value| DOMString::from(String::from(attr_value.trim()))),
            )
            .into_iter()
            .collect(),
        )
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-click>
    fn Click(&self, cx: &mut JSContext) {
        let element = self.as_element();
        if element.disabled_state() {
            return;
        }
        if element.click_in_progress() {
            return;
        }
        element.set_click_in_progress(true);

        self.upcast::<Node>()
            .fire_synthetic_pointer_event_not_trusted(cx, atom!("click"));
        element.set_click_in_progress(false);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-focus>
    fn Focus(&self, cx: &mut JSContext, options: &FocusOptions) {
        // 1. If the allow focus steps given this's node document return false, then return.
        // TODO: Implement this.

        // 2. Run the focusing steps for this.
        let outcome = self.upcast::<Node>().run_the_focusing_steps_with_outcome(
            cx,
            None,
            FocusTrigger::Script,
        );
        if outcome == FocusOutcome::NotFocusable {
            // The specification seems to imply we should scroll into view even if this element
            // is not a focusable area. No browser does this, so we return early in that case.
            // See https://github.com/whatwg/html/issues/12231.
            return;
        }

        // > 3. If options["focusVisible"] is true, or does not exist but in an
        // >    implementation-defined  way the user agent determines it would be best to do so,
        // >    then indicate focus. TODO: Implement this.

        // > 4. If options["preventScroll"] is false, then scroll a target into view given this,
        // >    "auto", "center", and "center".
        if !options.preventScroll {
            self.owner_document()
                .focus_handler()
                .scroll_element_into_view_if_needed(cx, self.upcast::<Element>(), outcome);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-blur>
    fn Blur(&self, cx: &mut JSContext) {
        // TODO: Run the unfocusing steps. Focus the top-level document, not
        //       the current document.
        if !self.as_element().focus_state() {
            return;
        }
        // <https://html.spec.whatwg.org/multipage/#unfocusing-steps>
        self.owner_document().focus_handler().focus(
            cx,
            &FocusableArea::Viewport,
            FocusTrigger::Script,
        );
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-htmlelement-scrollparent>
    #[expect(unsafe_code)]
    fn ScrollParent(&self) -> Option<DomRoot<Element>> {
        self.owner_window()
            .scroll_container_query(
                Some(self.upcast()),
                ScrollContainerQueryFlags::ForScrollParent,
            )
            .and_then(|response| match response {
                ScrollContainerResponse::Viewport(_) => self.owner_document().GetScrollingElement(),
                ScrollContainerResponse::Element(parent_node_address, _) => {
                    let node = unsafe { from_untrusted_node_address(parent_node_address) };
                    DomRoot::downcast(node)
                },
            })
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetparent>
    fn GetOffsetParent(&self) -> Option<DomRoot<Element>> {
        if self.is::<HTMLBodyElement>() || self.element.is_root() {
            return None;
        }

        let node = self.upcast::<Node>();
        let window = self.owner_window();
        let (element, _) = window.offset_parent_query(node);

        element
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsettop>
    fn OffsetTop(&self) -> i32 {
        if self.is_body_element() {
            return 0;
        }

        let node = self.upcast::<Node>();
        let window = self.owner_window();
        let (_, rect) = window.offset_parent_query(node);

        rect.origin.y.to_nearest_px()
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetleft>
    fn OffsetLeft(&self) -> i32 {
        if self.is_body_element() {
            return 0;
        }

        let node = self.upcast::<Node>();
        let window = self.owner_window();
        let (_, rect) = window.offset_parent_query(node);

        rect.origin.x.to_nearest_px()
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetwidth>
    fn OffsetWidth(&self) -> i32 {
        let node = self.upcast::<Node>();
        let window = self.owner_window();
        let (_, rect) = window.offset_parent_query(node);

        rect.size.width.to_nearest_px()
    }

    /// <https://drafts.csswg.org/cssom-view/#dom-htmlelement-offsetheight>
    fn OffsetHeight(&self) -> i32 {
        let node = self.upcast::<Node>();
        let window = self.owner_window();
        let (_, rect) = window.offset_parent_query(node);

        rect.size.height.to_nearest_px()
    }

    /// <https://html.spec.whatwg.org/multipage/#the-innertext-idl-attribute>
    fn InnerText(&self, cx: &mut JSContext) -> DOMString {
        self.get_inner_outer_text(cx)
    }

    /// <https://html.spec.whatwg.org/multipage/#set-the-inner-text-steps>
    fn SetInnerText(&self, cx: &mut JSContext, input: DOMString) {
        self.set_inner_text(cx, input)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-outertext>
    fn GetOuterText(&self, cx: &mut JSContext) -> Fallible<DOMString> {
        Ok(self.get_inner_outer_text(cx))
    }

    /// <https://html.spec.whatwg.org/multipage/#the-innertext-idl-attribute:dom-outertext-2>
    fn SetOuterText(&self, cx: &mut JSContext, input: DOMString) -> Fallible<()> {
        // Step 1: If this's parent is null, then throw a "NoModificationAllowedError" DOMException.
        let Some(parent) = self.upcast::<Node>().GetParentNode() else {
            return Err(Error::NoModificationAllowed(Some(
                "Cannot modify HTML element as its parent element is null".into(),
            )));
        };

        let node = self.upcast::<Node>();
        let document = self.owner_document();

        // Step 2: Let next be this's next sibling.
        let next = node.GetNextSibling();

        // Step 3: Let previous be this's previous sibling.
        let previous = node.GetPreviousSibling();

        // Step 4: Let fragment be the rendered text fragment for the given value given this's node
        // document.
        let fragment = self.rendered_text_fragment(cx, input);

        // Step 5: If fragment has no children, then append a new Text node whose data is the empty
        // string and node document is this's node document to fragment.
        if fragment.upcast::<Node>().children_count() == 0 {
            let text_node = Text::new(cx, DOMString::new(), &document);

            fragment
                .upcast::<Node>()
                .AppendChild(cx, text_node.upcast())?;
        }

        // Step 6: Replace this with fragment within this's parent.
        parent.ReplaceChild(cx, fragment.upcast(), node)?;

        // Step 7: If next is non-null and next's previous sibling is a Text node, then merge with
        // the next text node given next's previous sibling.
        if let Some(next_sibling) = next &&
            let Some(node) = next_sibling.GetPreviousSibling()
        {
            Self::merge_with_the_next_text_node(cx, &node);
        }

        // Step 8: If previous is a Text node, then merge with the next text node given previous.
        if let Some(previous) = previous {
            Self::merge_with_the_next_text_node(cx, &previous)
        }

        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-translate>
    fn Translate(&self) -> bool {
        self.as_element().is_translate_enabled()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-translate>
    fn SetTranslate(&self, cx: &mut JSContext, yesno: bool) {
        self.as_element().set_string_attribute(
            cx,
            &html5ever::local_name!("translate"),
            match yesno {
                true => DOMString::from_static("yes"),
                false => DOMString::from_static("no"),
            },
        );
    }

    // https://html.spec.whatwg.org/multipage/#dom-contenteditable
    make_enumerated_getter!(
        ContentEditable,
        "contenteditable",
        "true" | "false" | "plaintext-only",
        missing => "inherit",
        invalid => "inherit",
        empty => "true"
    );

    /// <https://html.spec.whatwg.org/multipage/#dom-contenteditable>
    fn SetContentEditable(&self, cx: &mut JSContext, value: DOMString) -> ErrorResult {
        let attr_name = &local_name!("contenteditable");
        if value.eq_ignore_ascii_case("inherit") {
            // > On setting, if the new value is an ASCII case-insensitive match for the string "inherit", then the content attribute must be removed,
            self.element.remove_attribute_by_name(cx, attr_name);
        } else if value.eq_ignore_ascii_case("true") ||
            value.eq_ignore_ascii_case("false") ||
            value.eq_ignore_ascii_case("plaintext-only")
        {
            // > if the new value is an ASCII case-insensitive match for the string "true", then the content attribute must be set to the string "true",
            // > if the new value is an ASCII case-insensitive match for the string "plaintext-only", then the content attribute must be set to the string "plaintext-only",
            // > if the new value is an ASCII case-insensitive match for the string "false", then the content attribute must be set to the string "false",
            let lower_value = value.to_ascii_lowercase();
            self.element
                .set_attribute(cx, attr_name, AttrValue::String(lower_value));
        } else {
            // > and otherwise the attribute setter must throw a "SyntaxError" DOMException.
            return Err(Error::Syntax(Some(
                "Invalid attribute for HTML element".into(),
            )));
        };
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-iscontenteditable>
    fn IsContentEditable(&self) -> bool {
        // > The isContentEditable IDL attribute, on getting, must return true if the element is either an editing host or editable, and false otherwise.
        self.upcast::<Node>().is_editable_or_editing_host()
    }

    /// <https://html.spec.whatwg.org/multipage#dom-attachinternals>
    fn AttachInternals(&self, cx: &mut JSContext) -> Fallible<DomRoot<ElementInternals>> {
        // Step 1: If this's is value is not null, then throw a "NotSupportedError" DOMException
        if self.element.get_is().is_some() {
            return Err(Error::NotSupported(Some(
                "Local name of HTML element must not be set".into(),
            )));
        }

        // Step 2: Let definition be the result of looking up a custom element definition
        let lookup_registry = {
            // TODO: Remove this fallback when Node::adopt is aligned according to specs.
            //       Currently elements carry stale global registry from another document.
            let registry = self.as_element().custom_element_registry();
            if registry
                .as_ref()
                .is_some_and(|registry| registry.is_scoped())
            {
                registry
            } else {
                self.upcast::<Node>().owner_doc().custom_element_registry()
            }
        };
        let definition = CustomElementRegistry::lookup_custom_element_definition(
            lookup_registry.as_deref(),
            self.upcast::<Element>().namespace(),
            self.as_element().local_name(),
            None,
        );

        // Step 3: If definition is null, then throw an "NotSupportedError" DOMException
        let definition = match definition {
            Some(definition) => definition,
            None => {
                return Err(Error::NotSupported(Some(
                    "Custom element definition is missing".into(),
                )));
            },
        };

        // Step 4: If definition's disable internals is true, then throw a "NotSupportedError" DOMException
        if definition.disable_internals {
            return Err(Error::NotSupported(Some(
                "Custom element definition's `disabledFeatures` must not include \"internals\""
                    .into(),
            )));
        }

        // Step 5: If this's attached internals is non-null, then throw an "NotSupportedError" DOMException
        let internals = self.ensure_element_internals(cx);
        if internals.attached() {
            return Err(Error::NotSupported(Some(
                "HTML element's internals are already attached".into(),
            )));
        }

        // Step 6: If this's custom element state is not "precustomized" or "custom",
        // then throw a "NotSupportedError" DOMException.
        if !matches!(
            self.element.get_custom_element_state(),
            CustomElementState::Precustomized | CustomElementState::Custom
        ) {
            return Err(Error::NotSupported(Some(
                "HTML element is not yet upgraded".into(),
            )));
        }

        if self.is_form_associated_custom_element() {
            self.element.init_state_for_internals(cx.no_gc());
        }

        // Step 6-7: Set this's attached internals to a new ElementInternals instance
        internals.set_attached();
        Ok(internals)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-noncedelement-nonce>
    fn Nonce(&self) -> DOMString {
        self.as_element().nonce_value().into()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-noncedelement-nonce>
    fn SetNonce(&self, cx: &mut JSContext, value: DOMString) {
        self.as_element()
            .update_nonce_internal_slot(String::from(value), cx.no_gc())
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-fe-autofocus>
    fn Autofocus(&self) -> bool {
        self.element.has_attribute(&local_name!("autofocus"))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-fe-autofocus>
    fn SetAutofocus(&self, cx: &mut JSContext, autofocus: bool) {
        self.element
            .set_bool_attribute(cx, &local_name!("autofocus"), autofocus);
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-tabindex>
    fn TabIndex(&self) -> i32 {
        self.element.tab_index()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-tabindex>
    fn SetTabIndex(&self, cx: &mut JSContext, tab_index: i32) {
        self.element
            .set_attribute(cx, &local_name!("tabindex"), tab_index.into());
    }

    // https://html.spec.whatwg.org/multipage/#dom-accesskey
    make_getter!(AccessKey, "accesskey");

    // https://html.spec.whatwg.org/multipage/#dom-accesskey
    make_setter!(SetAccessKey, "accesskey");

    /// <https://html.spec.whatwg.org/multipage/#dom-accesskeylabel>
    fn AccessKeyLabel(&self) -> DOMString {
        // The accessKeyLabel IDL attribute must return a string that represents the element's
        // assigned access key, if any. If the element does not have one, then the IDL attribute
        // must return the empty string.
        if !self.element.has_attribute(&local_name!("accesskey")) {
            return Default::default();
        }

        let access_key_string =
            String::from(self.element.get_string_attribute(&local_name!("accesskey")));

        #[cfg(target_os = "macos")]
        let access_key_label = format!("⌃⌥{access_key_string}");
        #[cfg(not(target_os = "macos"))]
        let access_key_label = format!("Alt+Shift+{access_key_string}");

        access_key_label.into()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-popover>
    fn GetPopover(&self) -> Option<DOMString> {
        match self.popover_state() {
            PopoverState::None => None,
            PopoverState::Auto => Some(DOMString::from_static("auto")),
            PopoverState::Manual => Some(DOMString::from_static("manual")),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-popover>
    fn SetPopover(&self, cx: &mut JSContext, value: Option<DOMString>) {
        let attr_name = LocalName::from("popover");
        match value {
            Some(val) => self.element.set_string_attribute(cx, &attr_name, val),
            None => {
                self.element.remove_attribute(cx, &ns!(), &attr_name);
            },
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-showpopover>
    fn ShowPopover(&self, cx: &mut JSContext, options: &ShowPopoverOptions) -> ErrorResult {
        self.show_popover(cx, options.source.as_deref(), true)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-hidepopover>
    fn HidePopover(&self, cx: &mut JSContext) -> ErrorResult {
        self.hide_popover(cx, true, true, true)
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-togglepopover>
    fn TogglePopover(
        &self,
        cx: &mut JSContext,
        options: TogglePopoverOptionsOrBoolean,
    ) -> Fallible<bool> {
        let (force, source) = match options {
            TogglePopoverOptionsOrBoolean::Boolean(b) => (Some(b), None),
            TogglePopoverOptionsOrBoolean::TogglePopoverOptions(opts) => {
                (opts.force, opts.parent.source)
            },
        };

        let is_open = self.is_popover_open();
        match (is_open, force) {
            (true, Some(true)) | (false, None) | (false, Some(true)) => {
                self.show_popover(cx, source.as_deref(), true)?;
            },
            (false, Some(false)) | (true, None) | (true, Some(false)) => {
                self.hide_popover(cx, true, true, true)?;
            },
        }
        Ok(self.is_popover_open())
    }
}

fn append_text_node_to_fragment(
    cx: &mut JSContext,
    document: &Document,
    fragment: &DocumentFragment,
    text: String,
) {
    let text = Text::new(cx, DOMString::from(text), document);
    fragment
        .upcast::<Node>()
        .AppendChild(cx, text.upcast())
        .unwrap();
}

impl HTMLElement {
    /// <https://html.spec.whatwg.org/multipage/#category-label>
    pub(crate) fn is_labelable_element(&self) -> bool {
        match self.upcast::<Node>().type_id() {
            NodeTypeId::Element(ElementTypeId::HTMLElement(type_id)) => match type_id {
                HTMLElementTypeId::HTMLInputElement => !matches!(
                    *self.downcast::<HTMLInputElement>().unwrap().input_type(),
                    InputType::Hidden(_)
                ),
                HTMLElementTypeId::HTMLButtonElement |
                HTMLElementTypeId::HTMLMeterElement |
                HTMLElementTypeId::HTMLOutputElement |
                HTMLElementTypeId::HTMLProgressElement |
                HTMLElementTypeId::HTMLSelectElement |
                HTMLElementTypeId::HTMLTextAreaElement => true,
                _ => self.is_form_associated_custom_element(),
            },
            _ => false,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#form-associated-custom-element>
    pub(crate) fn is_form_associated_custom_element(&self) -> bool {
        if let Some(definition) = self.as_element().get_custom_element_definition() {
            definition.is_autonomous() && definition.form_associated
        } else {
            false
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#category-listed>
    pub(crate) fn is_listed_element(&self) -> bool {
        match self.upcast::<Node>().type_id() {
            NodeTypeId::Element(ElementTypeId::HTMLElement(type_id)) => match type_id {
                HTMLElementTypeId::HTMLButtonElement |
                HTMLElementTypeId::HTMLFieldSetElement |
                HTMLElementTypeId::HTMLInputElement |
                HTMLElementTypeId::HTMLObjectElement |
                HTMLElementTypeId::HTMLOutputElement |
                HTMLElementTypeId::HTMLSelectElement |
                HTMLElementTypeId::HTMLTextAreaElement => true,
                _ => self.is_form_associated_custom_element(),
            },
            _ => false,
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#the-body-element-2>
    pub(crate) fn is_body_element(&self) -> bool {
        let self_node = self.upcast::<Node>();
        self_node.GetParentNode().is_some_and(|parent| {
            let parent_node = parent.upcast::<Node>();
            (self_node.is::<HTMLBodyElement>() || self_node.is::<HTMLFrameSetElement>()) &&
                parent_node.is::<HTMLHtmlElement>() &&
                self_node
                    .preceding_siblings()
                    .all(|n| !n.is::<HTMLBodyElement>() && !n.is::<HTMLFrameSetElement>())
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#category-submit>
    pub(crate) fn is_submittable_element(&self) -> bool {
        match self.upcast::<Node>().type_id() {
            NodeTypeId::Element(ElementTypeId::HTMLElement(type_id)) => match type_id {
                HTMLElementTypeId::HTMLButtonElement |
                HTMLElementTypeId::HTMLInputElement |
                HTMLElementTypeId::HTMLSelectElement |
                HTMLElementTypeId::HTMLTextAreaElement => true,
                _ => self.is_form_associated_custom_element(),
            },
            _ => false,
        }
    }

    // https://html.spec.whatwg.org/multipage/#dom-lfe-labels
    // This gets the nth label in tree order.
    pub(crate) fn label_at<'a>(
        &self,
        no_gc: &'a NoGC,
        index: u32,
    ) -> Option<UnrootedDom<'a, Node>> {
        let element = self.as_element();

        // Traverse entire tree for <label> elements that have
        // this as their control.
        // There is room for performance optimization, as we don't need
        // the actual result of GetControl, only whether the result
        // would match self.
        // (Even more room for performance optimization: do what
        // nodelist ChildrenList does and keep a mutation-aware cursor
        // around; this may be hard since labels need to keep working
        // even as they get detached into a subtree and reattached to
        // a document.)
        let root_element = element.root_element();
        let root_node = root_element.upcast::<Node>();
        root_node
            .traverse_preorder_unrooted(no_gc, ShadowIncluding::No)
            .filter_map(UnrootedDom::downcast::<HTMLLabelElement>)
            .filter(|elem| match elem.GetControl(no_gc) {
                Some(control) => &*control == self,
                _ => false,
            })
            .nth(index as usize)
            .map(UnrootedDom::upcast)
    }

    // https://html.spec.whatwg.org/multipage/#dom-lfe-labels
    // This counts the labels of the element, to support NodeList::Length
    pub(crate) fn labels_count(&self, no_gc: &NoGC) -> u32 {
        // see label_at comments about performance
        let element = self.as_element();
        let root_element = element.root_element();
        let root_node = root_element.upcast::<Node>();
        root_node
            .traverse_preorder_unrooted(no_gc, ShadowIncluding::No)
            .filter_map(UnrootedDom::downcast::<HTMLLabelElement>)
            .filter(|elem| match elem.GetControl(no_gc) {
                Some(control) => &*control == self,
                _ => false,
            })
            .count() as u32
    }

    // https://html.spec.whatwg.org/multipage/#the-directionality.
    // returns Some if can infer direction by itself or from child nodes
    // returns None if requires to go up to parent
    pub(crate) fn directionality(&self) -> Option<String> {
        let element_direction = &self.Dir();

        if element_direction == "ltr" {
            return Some("ltr".to_owned());
        }

        if element_direction == "rtl" {
            return Some("rtl".to_owned());
        }

        if let Some(input) = self.downcast::<HTMLInputElement>() &&
            matches!(*input.input_type(), InputType::Tel(_))
        {
            return Some("ltr".to_owned());
        }

        if element_direction == "auto" {
            if let Some(directionality) = self
                .downcast::<HTMLInputElement>()
                .and_then(|input| input.auto_directionality())
            {
                return Some(directionality);
            }

            if let Some(area) = self.downcast::<HTMLTextAreaElement>() {
                return Some(area.auto_directionality());
            }
        }

        // TODO(NeverHappened): Implement condition
        // If the element's dir attribute is in the auto state OR
        // If the element is a bdi element and the dir attribute is not in a defined state
        // (i.e. it is not present or has an invalid value)
        // Requires bdi element implementation (https://html.spec.whatwg.org/multipage/#the-bdi-element)

        None
    }

    /// <https://html.spec.whatwg.org/multipage/#the-summary-element:activation-behaviour>
    pub(crate) fn summary_activation_behavior(&self, cx: &mut js::context::JSContext) {
        debug_assert!(self.as_element().local_name() == &local_name!("summary"));

        // Step 1. If this summary element is not the summary for its parent details, then return.
        let is_implicit_summary_element = self.is_implicit_summary_element();
        if !is_implicit_summary_element && !self.is_a_summary_for_its_parent_details() {
            return;
        }

        // Step 2. Let parent be this summary element's parent.
        let parent = if is_implicit_summary_element {
            DomRoot::downcast::<HTMLDetailsElement>(self.containing_shadow_root().unwrap().Host())
                .unwrap()
        } else {
            self.upcast::<Node>()
                .GetParentNode()
                .and_then(DomRoot::downcast::<HTMLDetailsElement>)
                .unwrap()
        };

        // Step 3. If the open attribute is present on parent, then remove it.
        // Otherwise, set parent's open attribute to the empty string.
        parent.toggle(cx);
    }

    /// <https://html.spec.whatwg.org/multipage/#summary-for-its-parent-details>
    pub(crate) fn is_a_summary_for_its_parent_details(&self) -> bool {
        // Step 1. If this summary element has no parent, then return false.
        // Step 2. Let parent be this summary element's parent.
        let Some(parent) = self.upcast::<Node>().GetParentNode() else {
            return false;
        };

        // Step 3. If parent is not a details element, then return false.
        let Some(details) = parent.downcast::<HTMLDetailsElement>() else {
            return false;
        };

        // Step 4. If parent's first summary element child is not this summary
        // element, then return false.
        // Step 5. Return true.
        details
            .find_corresponding_summary_element()
            .is_some_and(|summary| &*summary == self.upcast())
    }

    /// Whether or not this is an implicitly generated `<summary>`
    /// element for a UA `<details>` shadow tree
    fn is_implicit_summary_element(&self) -> bool {
        // Note that non-implicit summary elements are not actually inside
        // the UA shadow tree, they're only assigned to a slot inside it.
        // Therefore they don't cause false positives here
        self.containing_shadow_root()
            .as_deref()
            .map(ShadowRoot::Host)
            .is_some_and(|host| host.is::<HTMLDetailsElement>())
    }

    /// <https://html.spec.whatwg.org/multipage/#rendered-text-fragment>
    fn rendered_text_fragment(
        &self,
        cx: &mut JSContext,
        input: DOMString,
    ) -> DomRoot<DocumentFragment> {
        // Step 1: Let fragment be a new DocumentFragment whose node document is document.
        let document = self.owner_document();
        let fragment = DocumentFragment::new(cx, &document);

        // Step 2: Let position be a position variable for input, initially pointing at the start
        // of input.
        let input = input.str();
        let mut position = input.chars().peekable();

        // Step 3: Let text be the empty string.
        let mut text = String::new();

        // Step 4
        while let Some(ch) = position.next() {
            match ch {
                // While position is not past the end of input, and the code point at position is
                // either U+000A LF or U+000D CR:
                '\u{000A}' | '\u{000D}' => {
                    if ch == '\u{000D}' && position.peek() == Some(&'\u{000A}') {
                        // a \r\n pair should only generate one <br>,
                        // so just skip the \r.
                        position.next();
                    }

                    if !text.is_empty() {
                        append_text_node_to_fragment(cx, &document, &fragment, text);
                        text = String::new();
                    }

                    let br = Element::create(
                        cx,
                        QualName::new(None, ns!(html), local_name!("br")),
                        None,
                        &document,
                        ElementCreator::ScriptCreated,
                        CustomElementCreationMode::Asynchronous,
                        None,
                    );
                    fragment
                        .upcast::<Node>()
                        .AppendChild(cx, br.upcast())
                        .unwrap();
                },
                _ => {
                    // Collect a sequence of code points that are not U+000A LF or U+000D CR from
                    // input given position, and set text to the result.
                    text.push(ch);
                },
            }
        }

        // If text is not the empty string, then append a new Text node whose data is text and node
        // document is document to fragment.
        if !text.is_empty() {
            append_text_node_to_fragment(cx, &document, &fragment, text);
        }

        fragment
    }

    /// Checks whether a given [`DomRoot<Node>`] and its next sibling are
    /// of type [`Text`], and if so merges them into a single [`Text`]
    /// node.
    ///
    /// <https://html.spec.whatwg.org/multipage/#merge-with-the-next-text-node>
    fn merge_with_the_next_text_node(cx: &mut JSContext, node: &Node) {
        // Make sure node is a Text node
        if !node.is::<Text>() {
            return;
        }

        // Step 1: Let next be node's next sibling.
        let next = match node.GetNextSibling() {
            Some(next) => next,
            None => return,
        };

        // Step 2: If next is not a Text node, then return.
        if !next.is::<Text>() {
            return;
        }
        // Step 3: Replace data with node, node's data's length, 0, and next's data.
        let node_chars = node.downcast::<CharacterData>().expect("Node is Text");
        let next_chars = next.downcast::<CharacterData>().expect("Next node is Text");
        node_chars
            .ReplaceData(cx, node_chars.Length(), 0, next_chars.Data())
            .expect("Got chars from Text");

        // Step 4:Remove next.
        next.remove_self(cx);
    }

    /// <https://html.spec.whatwg.org/multipage/#keyboard-shortcuts-processing-model>
    /// > Whenever an element's accesskey attribute is set, changed, or removed, the user agent must
    /// > update the element's assigned access key by running the following steps:
    fn update_assigned_access_key(&self) {
        // 1. If the element has no accesskey attribute, then skip to the fallback step below.
        if !self.element.has_attribute(&local_name!("accesskey")) {
            // This is the same as steps 4 and 5 below.
            self.owner_document()
                .event_handler()
                .unassign_access_key(self);
        }

        // 2. Otherwise, split the attribute's value on ASCII whitespace, and let keys be the resulting tokens.
        let attribute_value = self.element.get_string_attribute(&local_name!("accesskey"));
        let string_view = attribute_value.str();
        let values = string_view.split_html_space_characters();

        // 3. For each value in keys in turn, in the order the tokens appeared in the attribute's
        //    value, run the following substeps:
        for value in values {
            // 1. If the value is not a string exactly one code point in length, then skip the
            //    remainder of these steps for this value.
            let mut characters = value.chars();
            let Some(character) = characters.next() else {
                continue;
            };
            if characters.count() > 0 {
                continue;
            }

            // 2. If the value does not correspond to a key on the system's keyboard, then skip the
            //    remainder of these steps for this value.
            let Some(code) = character_to_code(character) else {
                continue;
            };

            // 3. If the user agent can find a mix of zero or more modifier keys that, combined with
            //    the key that corresponds to the value given in the attribute, can be used as the
            //    access key, then the user agent may assign that combination of keys as the element's
            //    assigned access key and return.
            self.owner_document()
                .event_handler()
                .assign_access_key(self, code);
            return;
        }

        // 4. Fallback: Optionally, the user agent may assign a key combination of its choosing as
        //    the element's assigned access key and then return.
        // We do not do this.

        // 5. If this step is reached, the element has no assigned access key.
        self.owner_document()
            .event_handler()
            .unassign_access_key(self);
    }

    /// <https://html.spec.whatwg.org/multipage/#attr-popover>
    pub(crate) fn popover_state(&self) -> PopoverState {
        let Some(value) = self
            .element
            .get_attribute_string_ref(&LocalName::from("popover"))
        else {
            return PopoverState::None;
        };
        if value.is_empty() || value.eq_ignore_ascii_case("auto") {
            PopoverState::Auto
        } else {
            PopoverState::Manual
        }
    }

    pub(crate) fn is_popover_open(&self) -> bool {
        self.showing_popover_state() != PopoverState::None
    }

    fn showing_popover_state(&self) -> PopoverState {
        self.popover_data
            .borrow()
            .as_ref()
            .map_or(PopoverState::None, |data| data.showing_state)
    }

    fn set_popover_showing_state(
        &self,
        no_gc: &NoGC,
        state: PopoverState,
        invoker: Option<&HTMLElement>,
    ) {
        let mut guard = self.popover_data.safe_borrow_mut(no_gc);
        let data = guard.get_or_insert_with(Default::default);
        data.showing_state = state;
        data.invoker.set(invoker);
    }

    /// <https://html.spec.whatwg.org/multipage/#check-popover-validity>
    fn check_popover_validity(
        &self,
        expected_to_be_showing: bool,
        throw_exceptions: bool,
    ) -> Fallible<bool> {
        // Step 1. If element's popover attribute is in the No Popover state, then:
        if self.popover_state() == PopoverState::None {
            if throw_exceptions {
                return Err(Error::NotSupported(Some(
                    "Element does not have a popover attribute.".into(),
                )));
            }
            return Ok(false);
        }

        // Step 2 & 3. Check expected visibility state.
        let is_showing = self.is_popover_open();
        if !expected_to_be_showing && is_showing {
            return Ok(false);
        }
        if expected_to_be_showing && !is_showing {
            return Ok(false);
        }

        // Step 4. If element is not connected, then:
        if !self.element.is_connected() {
            if throw_exceptions {
                return Err(Error::InvalidState(Some(
                    "Cannot show or hide a disconnected popover element.".into(),
                )));
            }
            return Ok(false);
        }

        // Step 5. If element's node document is not fully active, then:
        let document = self.owner_document();
        if !document.is_fully_active() {
            if throw_exceptions {
                return Err(Error::InvalidState(Some(
                    "Cannot show or hide a popover in an inactive document.".into(),
                )));
            }
            return Ok(false);
        }

        // Step 6. If expectedToBeShowing is false:
        if !expected_to_be_showing {
            if self.is::<HTMLDialogElement>() && self.element.has_attribute(&local_name!("open")) {
                if throw_exceptions {
                    return Err(Error::InvalidState(Some(
                        "Cannot show an open dialog element as a popover.".into(),
                    )));
                }
                return Ok(false);
            }
            if document
                .fullscreen_element()
                .is_some_and(|fs| &*fs == self.as_element())
            {
                if throw_exceptions {
                    return Err(Error::InvalidState(Some(
                        "Cannot show a fullscreen element as a popover.".into(),
                    )));
                }
                return Ok(false);
            }
        }

        Ok(true)
    }

    /// <https://html.spec.whatwg.org/multipage/#show-popover>
    pub(crate) fn show_popover(
        &self,
        cx: &mut JSContext,
        invoker: Option<&HTMLElement>,
        throw_exceptions: bool,
    ) -> ErrorResult {
        // Step 1. Check popover validity.
        if !self.check_popover_validity(false, throw_exceptions)? {
            return Ok(());
        }

        let document = self.owner_document();
        let invoker = invoker.filter(|inv| {
            inv.upcast::<Node>().is_connected() && inv.owner_document() == document
        });

        // Step 2-5. Fire cancelable beforetoggle event.
        let original_type = self.popover_state();
        let event = ToggleEvent::new(
            cx,
            &self.owner_window(),
            atom!("beforetoggle"),
            EventBubbles::DoesNotBubble,
            EventCancelable::Cancelable,
            DOMString::from_static("closed"),
            DOMString::from_static("open"),
            invoker.map(Castable::upcast::<Element>),
        );
        if !event.upcast::<Event>().fire(cx, self.upcast::<EventTarget>()) {
            return Ok(());
        }

        // Step 6. Re-check popover validity after event dispatch.
        if !self.check_popover_validity(false, false)? {
            return Ok(());
        }

        // Step 7-11. Hide conflicting auto popovers if this is an auto popover.
        if original_type == PopoverState::Auto {
            let ancestor =
                document.topmost_popover_ancestor(self.upcast::<Node>(), invoker, true);
            document.hide_all_popovers_until(cx, ancestor.as_deref(), false, true);

            if !self.check_popover_validity(false, false)? || self.popover_state() != original_type
            {
                return Ok(());
            }
            document.push_showing_auto_popover(self);
        }

        // Step 12. Save previously focused element.
        self.set_previously_focused_element(
            document.focus_handler().focused_area().element(),
            cx.no_gc(),
        );

        // Step 13-16. Transition to showing state, set :popover-open, and add to top layer.
        self.set_popover_showing_state(cx.no_gc(), original_type, invoker);
        self.element
            .set_state(cx.no_gc(), ElementState::POPOVER_OPEN, true);
        document.add_to_top_layer(self.as_element());

        // Step 17. Run popover focusing steps.
        self.run_popover_focusing_steps(cx);

        // Step 18. Queue a popover toggle event task.
        self.queue_popover_toggle_event_task(
            cx.no_gc(),
            PopoverToggleState::Closed,
            PopoverToggleState::Open,
            invoker.map(Castable::upcast::<Element>),
        );
        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#hide-popover>
    pub(crate) fn hide_popover(
        &self,
        cx: &mut JSContext,
        focus_previous_element: bool,
        fire_events: bool,
        throw_exceptions: bool,
    ) -> ErrorResult {
        self.hide_popover_inner(
            cx,
            focus_previous_element,
            fire_events,
            true,
            true,
            throw_exceptions,
        )
    }

    pub(crate) fn hide_popover_without_stack_unwind(
        &self,
        cx: &mut JSContext,
        focus_previous_element: bool,
        fire_events: bool,
        throw_exceptions: bool,
    ) -> ErrorResult {
        self.hide_popover_inner(
            cx,
            focus_previous_element,
            fire_events,
            true,
            false,
            throw_exceptions,
        )
    }

    fn hide_popover_inner(
        &self,
        cx: &mut JSContext,
        focus_previous_element: bool,
        fire_events: bool,
        check_validity: bool,
        unwind_auto_stack: bool,
        throw_exceptions: bool,
    ) -> ErrorResult {
        if check_validity {
            if !self.check_popover_validity(true, throw_exceptions)? {
                return Ok(());
            }
        } else if !self.is_popover_open() {
            return Ok(());
        }

        let document = self.owner_document();
        if unwind_auto_stack && self.showing_popover_state() == PopoverState::Auto {
            document.hide_all_popovers_until(cx, Some(self), focus_previous_element, fire_events);
            if check_validity {
                if !self.check_popover_validity(true, false)? {
                    return Ok(());
                }
            } else if !self.is_popover_open() {
                return Ok(());
            }
        }

        let previously_focused = self.previously_focused_element(cx.no_gc());
        self.set_previously_focused_element(None, cx.no_gc());

        if fire_events {
            let event = ToggleEvent::new(
                cx,
                &self.owner_window(),
                atom!("beforetoggle"),
                EventBubbles::DoesNotBubble,
                EventCancelable::NotCancelable,
                DOMString::from_static("open"),
                DOMString::from_static("closed"),
                None,
            );
            event.upcast::<Event>().fire(cx, self.upcast::<EventTarget>());

            if check_validity {
                if !self.check_popover_validity(true, false)? {
                    return Ok(());
                }
            } else if !self.is_popover_open() {
                return Ok(());
            }
        }

        document.remove_showing_auto_popover(self);
        document.remove_from_top_layer(self.as_element());
        self.element
            .set_state(cx.no_gc(), ElementState::POPOVER_OPEN, false);
        self.set_popover_showing_state(cx.no_gc(), PopoverState::None, None);

        if fire_events {
            self.queue_popover_toggle_event_task(
                cx.no_gc(),
                PopoverToggleState::Open,
                PopoverToggleState::Closed,
                None,
            );
        }

        if focus_previous_element && let Some(prev) = previously_focused {
            let subject_node = self.upcast::<Node>();
            if document
                .focus_handler()
                .focused_area()
                .dom_anchor(&document)
                .inclusive_ancestors(ShadowIncluding::Yes)
                .any(|node| &*node == subject_node)
            {
                prev.upcast::<Node>()
                    .run_the_focusing_steps(cx, None, FocusTrigger::Script);
            }
        }

        Ok(())
    }

    /// <https://html.spec.whatwg.org/multipage/#popover-focusing-steps>
    fn run_popover_focusing_steps(&self, cx: &mut JSContext) {
        rooted!(&in(cx) let control = if self.Autofocus() {
            self.upcast::<Node>()
                .get_the_focusable_area(cx, FocusTrigger::Script)
        } else {
            self.upcast::<Node>()
                .traverse_preorder(ShadowIncluding::No)
                .skip(1)
                .filter_map(|descendant| {
                    let el = descendant.downcast::<Element>()?;
                    if !el.has_attribute(&local_name!("autofocus")) {
                        return None;
                    }
                    descendant.get_the_focusable_area(cx, FocusTrigger::Script)
                })
                .next()
        });

        if let Some(area) = &*control {
            self.owner_document()
                .focus_handler()
                .focus(cx, area, FocusTrigger::Script);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#queue-a-popover-toggle-event-task>
    fn queue_popover_toggle_event_task(
        &self,
        no_gc: &NoGC,
        old_state: PopoverToggleState,
        new_state: PopoverToggleState,
        source: Option<&Element>,
    ) {
        let (effective_old_state, generation) = {
            let mut guard = self.popover_data.safe_borrow_mut(no_gc);
            let data = guard.get_or_insert_with(Default::default);
            let effective_old = data.toggle_task_old_state.unwrap_or(old_state);
            data.toggle_task_old_state = Some(effective_old);
            data.toggle_task_generation = data.toggle_task_generation.wrapping_add(1);
            (effective_old, data.toggle_task_generation)
        };

        let this = Trusted::new(self);
        let trusted_source = source.map(Trusted::new);
        self.owner_global()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(task!(fire_popover_toggle_event: move |cx| {
                let this = this.root();
                {
                    let mut guard = this.popover_data.safe_borrow_mut(cx.no_gc());
                    let Some(data) = guard.as_mut() else {
                        return;
                    };
                    if data.toggle_task_generation != generation {
                        return;
                    }
                    data.toggle_task_old_state = None;
                }

                let source = trusted_source.map(|s| s.root());
                let event = ToggleEvent::new(
                    cx,
                    &this.owner_window(),
                    atom!("toggle"),
                    EventBubbles::DoesNotBubble,
                    EventCancelable::NotCancelable,
                    DOMString::from_static(effective_old_state.as_str()),
                    DOMString::from_static(new_state.as_str()),
                    source.as_deref(),
                );
                event.upcast::<Event>().fire(cx, this.upcast::<EventTarget>());
            }));
    }
}

impl VirtualMethods for HTMLElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.as_element() as &dyn VirtualMethods)
    }

    fn attribute_mutated(
        &self,
        cx: &mut JSContext,
        attr: AttrRef<'_>,
        mutation: AttributeMutation,
    ) {
        self.super_type()
            .unwrap()
            .attribute_mutated(cx, attr, mutation);
        let element = self.as_element();
        match (attr.local_name(), mutation) {
            (&local_name!("accesskey"), ..) => {
                self.update_assigned_access_key();
            },
            // <https://html.spec.whatwg.org/multipage/#the-inert-attribute>
            (&local_name!("inert"), mutation) => {
                element.set_state(
                    cx.no_gc(),
                    ElementState::INERT,
                    !matches!(mutation, AttributeMutation::Removed),
                );
            },
            (&local_name!("form"), mutation) if self.is_form_associated_custom_element() => {
                self.form_attribute_mutated(cx, mutation);
            },
            // Adding or removing a "disabled" attribute may disable or enable a disableable
            // form control.
            (&local_name!("disabled"), _) => {
                self.maybe_update_form_control_disabled(cx);
            },
            (&local_name!("readonly"), mutation) if self.is_form_associated_custom_element() => {
                match mutation {
                    AttributeMutation::Set(_) => {
                        element.set_read_write_state(cx.no_gc(), true);
                    },
                    AttributeMutation::Removed => {
                        element.set_read_write_state(cx.no_gc(), false);
                    },
                }
            },
            (&local_name!("nonce"), mutation) => match mutation {
                AttributeMutation::Set(_) => {
                    let nonce = &**attr.value();
                    element.update_nonce_internal_slot(nonce.to_owned(), cx.no_gc());
                },
                AttributeMutation::Removed => {
                    element.update_nonce_internal_slot(String::new(), cx.no_gc());
                },
            },
            // containertiming is not in html5ever, so for now we check manually
            // Layout records these attributes as fragment flags when it builds this element's
            // boxes, so the boxes have to be rebuilt when they change.
            (name, _) if &**name == "containertiming" || &**name == "containertimingignore" => {
                self.upcast::<Node>().dirty(cx.no_gc(), NodeDamage::Other);
            },
            (name, _) if *attr.namespace() == ns!() && &**name == "popover" => {
                let showing_state = self.showing_popover_state();
                if showing_state != PopoverState::None && self.popover_state() != showing_state {
                    let _ = self.hide_popover_inner(cx, false, true, false, true, false);
                }
            },
            _ => {},
        }
    }

    fn bind_to_tree(&self, cx: &mut JSContext, context: &BindContext) {
        if let Some(super_type) = self.super_type() {
            super_type.bind_to_tree(cx, context);
        }
        self.maybe_update_form_control_disabled(cx);
        if self.element.has_attribute(&local_name!("accesskey")) {
            self.update_assigned_access_key();
        }
    }

    /// <https://html.spec.whatwg.org/multipage#dom-trees:concept-node-remove-ext>
    ///
    /// TODO: These are the node removal steps, so this should be done for all Nodes.
    fn unbind_from_tree(&self, cx: &mut js::context::JSContext, context: &UnbindContext) {
        // 1. Let document be removedNode's node document.
        let document = self.owner_document_unrooted(cx.no_gc());

        // 2. If document's focused area is removedNode, then set document's focused area to
        // document's viewport, and set document's relevant global object's navigation API's focus
        // changed during ongoing navigation to false.
        //
        // We are not calling the focusing steps on purpose here. There is a note about this in
        // the specification that reads:
        //
        // > This does not perform the unfocusing steps, focusing steps, or focus update steps, and
        // > thus no blur or change events are fired.
        let element = self.as_element();
        if document
            .focus_handler()
            .focused_area()
            .element()
            .is_some_and(|focused_element| focused_element == element)
        {
            document
                .focus_handler()
                .set_focused_area(cx.no_gc(), FocusableArea::Viewport);
        }

        // 3. If removedNode is an element whose namespace is the HTML namespace, and this standard
        // defines HTML element removing steps for removedNode's local name, then run the
        // corresponding HTML element removing steps given removedNode, isSubtreeRoot, and
        // oldAncestor.
        if self.is_popover_open() {
            let _ = self.hide_popover_inner(cx, false, false, false, true, false);
        }
        if let Some(super_type) = self.super_type() {
            super_type.unbind_from_tree(cx, context);
        }

        // 4. If removedNode is a form-associated element with a non-null form owner and removedNode
        // and its form owner are no longer in the same tree, then reset the form owner of
        // removedNode.
        //
        // Unbinding from a tree might enable a form control, if a
        // fieldset ancestor is the only reason it was disabled.
        // (The fact that it's enabled doesn't do much while it's
        // disconnected, but it is an observable fact to keep track of.)
        //
        // TODO: This should likely just call reset on form owner.
        self.maybe_update_form_control_disabled(cx);

        if element.has_attribute(&local_name!("accesskey")) {
            self.owner_document()
                .event_handler()
                .unassign_access_key(self);
        }
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        if is_element_affected_by_legacy_background_presentational_hint(
            self.element.namespace(),
            self.element.local_name(),
        ) && attr.local_name() == &local_name!("background")
        {
            return true;
        }

        self.super_type()
            .unwrap()
            .attribute_affects_presentational_hints(attr)
    }

    fn parse_plain_attribute(&self, name: &LocalName, value: DOMString) -> AttrValue {
        match *name {
            local_name!("itemprop") => AttrValue::from_serialized_tokenlist(value.into()),
            local_name!("itemtype") => AttrValue::from_serialized_tokenlist(value.into()),
            local_name!("background")
                if is_element_affected_by_legacy_background_presentational_hint(
                    self.element.namespace(),
                    self.element.local_name(),
                ) =>
            {
                AttrValue::from_resolved_url(
                    &self.owner_document().base_url().get_arc(),
                    value.into(),
                )
            },
            _ => self
                .super_type()
                .unwrap()
                .parse_plain_attribute(name, value),
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-trees:html-element-moving-steps>
    fn moving_steps(&self, cx: &mut JSContext, context: &MoveContext) {
        // Step 1. If movedNode is an element whose namespace is the HTML namespace, and this
        // standard defines HTML element moving steps for movedNode's local name, then run the
        // corresponding HTML element moving steps given movedNode.
        if let Some(super_type) = self.super_type() {
            super_type.moving_steps(cx, context);
        }

        // Step 2. If movedNode is a form-associated element with a non-null form owner and
        // movedNode and its form owner are no longer in the same tree, then reset the form owner of
        // movedNode.
        if let Some(form_control) = self.element.as_maybe_form_control() {
            form_control.moving_steps(cx);

            // This isn't a part of the steps, but disabledness is specified in relation to
            // an element's ancestry which is changing here.
            self.maybe_update_form_control_disabled(cx);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#the-popover-attribute:is-valid-command-steps>
    fn is_valid_command_steps(&self, command: CommandState) -> bool {
        if matches!(
            command,
            CommandState::TogglePopover | CommandState::ShowPopover | CommandState::HidePopover
        ) {
            return true;
        }
        self.super_type()
            .is_some_and(|super_type| super_type.is_valid_command_steps(command))
    }

    /// <https://html.spec.whatwg.org/multipage/#the-popover-attribute:command-steps>
    fn command_steps(
        &self,
        cx: &mut JSContext,
        source: DomRoot<HTMLButtonElement>,
        command: CommandState,
    ) -> bool {
        if self
            .super_type()
            .is_some_and(|super_type| super_type.command_steps(cx, source.clone(), command))
        {
            return true;
        }

        if self.popover_state() == PopoverState::None {
            return false;
        }

        match command {
            CommandState::TogglePopover => {
                if self.is_popover_open() {
                    let _ = self.hide_popover(cx, true, true, false);
                } else {
                    let _ = self.show_popover(cx, Some(source.upcast()), false);
                }
                true
            },
            CommandState::ShowPopover => {
                if !self.is_popover_open() {
                    let _ = self.show_popover(cx, Some(source.upcast()), false);
                }
                true
            },
            CommandState::HidePopover => {
                if self.is_popover_open() {
                    let _ = self.hide_popover(cx, true, true, false);
                }
                true
            },
            _ => false,
        }
    }
}

impl Activatable for HTMLElement {
    fn as_element(&self) -> &Element {
        &self.element
    }

    fn is_instance_activatable(&self) -> bool {
        self.element.local_name() == &local_name!("summary")
    }

    // Basically used to make the HTMLSummaryElement activatable (which has no IDL definition)
    fn activation_behavior(
        &self,
        cx: &mut js::context::JSContext,
        _event: &Event,
        _target: &EventTarget,
    ) {
        self.summary_activation_behavior(cx);
    }
}

// Form-associated custom elements are the same interface type as
// normal HTMLElements, so HTMLElement needs to have the FormControl trait
// even though it's usually more specific trait implementations, like the
// HTMLInputElement one, that we really want. (Alternately we could put
// the FormControl trait on ElementInternals, but that raises lifetime issues.)
impl FormControl for HTMLElement {
    fn form_owner(&self) -> Option<DomRoot<HTMLFormElement>> {
        debug_assert!(self.is_form_associated_custom_element());
        self.element
            .get_element_internals()
            .and_then(|e| e.form_owner())
    }

    fn set_form_owner(&self, cx: &mut JSContext, form: Option<&HTMLFormElement>) {
        debug_assert!(self.is_form_associated_custom_element());
        self.ensure_element_internals(cx).set_form_owner(form);
    }

    fn to_html_element(&self) -> &HTMLElement {
        self
    }
}

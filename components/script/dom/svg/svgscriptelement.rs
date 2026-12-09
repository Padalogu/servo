/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::ffi::CStr;

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::str::DOMString;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::SVGScriptElementBinding::SVGScriptElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, MutNullableDom};
use crate::dom::document::Document;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{
    AttributeMutation, Element, ElementCreator, reflect_cross_origin_attribute,
    reflect_referrer_policy_attribute, set_cross_origin_attribute,
};
use crate::dom::html::htmlscriptelement::{ScriptElement, ScriptState};
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{ChildrenMutation, CloneChildrenFlag, Node, NodeTraits, UnbindContext};
use crate::dom::svg::svganimatedstring::SVGAnimatedString;
use crate::dom::svg::svgelement::SVGElement;
use crate::runtime::script_runtime::IntroductionType;

#[dom_struct]
pub(crate) struct SVGScriptElement {
    svgelement: SVGElement,
    script_state: ScriptState,
    href: MutNullableDom<SVGAnimatedString>,
}

impl SVGScriptElement {
    fn new_inherited(
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        creator: ElementCreator,
    ) -> SVGScriptElement {
        SVGScriptElement {
            svgelement: SVGElement::new_inherited_with_state(
                ElementState::empty(),
                local_name,
                prefix,
                document,
            ),
            script_state: ScriptState::new(document, creator),
            href: Default::default(),
        }
    }

    #[cfg_attr(crown, allow(crown::unrooted_must_root))]
    pub(crate) fn new(
        cx: &mut JSContext,
        local_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
        creator: ElementCreator,
    ) -> DomRoot<SVGScriptElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(SVGScriptElement::new_inherited(
                local_name, prefix, document, creator,
            )),
            document,
            proto,
        )
    }

    pub(crate) fn script_state(&self) -> &ScriptState {
        &self.script_state
    }

    pub(crate) fn prepare(
        &self,
        cx: &mut JSContext,
        introduction_type_override: Option<&'static CStr>,
    ) {
        ScriptElement::Svg(self).prepare(cx, introduction_type_override);
    }
}

impl VirtualMethods for SVGScriptElement {
    fn super_type(&self) -> Option<&dyn VirtualMethods> {
        Some(self.upcast::<SVGElement>() as &dyn VirtualMethods)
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
        if *attr.local_name() == local_name!("href") &&
            matches!(attr.namespace(), &ns!() | &ns!(xlink)) &&
            let AttributeMutation::Set(_) = mutation &&
            !self.script_state.parser_inserted() &&
            self.upcast::<Node>().is_connected()
        {
            self.prepare(cx, Some(IntroductionType::INJECTED_SCRIPT));
        }
    }

    fn children_changed(&self, cx: &mut JSContext, mutation: &ChildrenMutation) {
        if let Some(s) = self.super_type() {
            s.children_changed(cx, mutation);
        }

        if self.upcast::<Node>().is_connected() && !self.script_state.parser_inserted() {
            let script = DomRoot::from_ref(self);
            self.owner_document().add_delayed_task(
                task!(SvgScriptPrepare: |cx, script: DomRoot<SVGScriptElement>| {
                    script.prepare(cx, Some(IntroductionType::INJECTED_SCRIPT));
                }),
            );
        }
    }

    fn post_connection_steps(&self, cx: &mut JSContext) {
        if let Some(s) = self.super_type() {
            s.post_connection_steps(cx);
        }

        if self.upcast::<Node>().is_connected() && !self.script_state.parser_inserted() {
            self.prepare(cx, Some(IntroductionType::INJECTED_SCRIPT));
        }
    }

    fn cloning_steps(
        &self,
        cx: &mut JSContext,
        copy: &Node,
        maybe_doc: Option<&Document>,
        clone_children: CloneChildrenFlag,
    ) {
        if let Some(s) = self.super_type() {
            s.cloning_steps(cx, copy, maybe_doc, clone_children);
        }

        if self.script_state.already_started() {
            copy.downcast::<SVGScriptElement>()
                .unwrap()
                .script_state
                .set_already_started(true);
        }
    }

    fn unbind_from_tree(&self, cx: &mut JSContext, context: &UnbindContext) {
        self.super_type().unwrap().unbind_from_tree(cx, context);
        self.script_state
            .clear_render_blocking(&self.owner_document());
    }
}

impl SVGScriptElementMethods<crate::DomTypeHolder> for SVGScriptElement {
    // https://svgwg.org/svg2-draft/interact.html#__svg__SVGScriptElement__type
    make_getter!(Type, "type");
    // https://svgwg.org/svg2-draft/interact.html#__svg__SVGScriptElement__type
    make_setter!(SetType, "type");

    /// <https://svgwg.org/svg2-draft/interact.html#__svg__SVGScriptElement__crossOrigin>
    fn GetCrossOrigin(&self) -> Option<DOMString> {
        reflect_cross_origin_attribute(self.upcast::<Element>())
    }

    /// <https://svgwg.org/svg2-draft/interact.html#__svg__SVGScriptElement__crossOrigin>
    fn SetCrossOrigin(&self, cx: &mut JSContext, value: Option<DOMString>) {
        set_cross_origin_attribute(cx, self.upcast::<Element>(), value);
    }

    /// <https://svgwg.org/svg2-draft/interact.html#__svg__SVGScriptElement__referrerPolicy>
    fn ReferrerPolicy(&self) -> DOMString {
        reflect_referrer_policy_attribute(self.upcast::<Element>())
    }

    // https://svgwg.org/svg2-draft/interact.html#__svg__SVGScriptElement__referrerPolicy
    make_setter!(SetReferrerPolicy, "referrerpolicy");

    /// <https://svgwg.org/svg2-draft/types.html#InterfaceSVGURIReference>
    fn Href(&self, cx: &mut JSContext) -> DomRoot<SVGAnimatedString> {
        self.href
            .or_init(|| SVGAnimatedString::new_href(cx, self.upcast()))
    }
}

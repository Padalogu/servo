/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{LocalName, Prefix, local_name, ns};
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::str::DOMString;
use style::parser::ParserContext;
use style::properties::{PropertyDeclaration, longhands};
use style::stylesheets::{CssRuleType, Origin, UrlExtraData};
use style::values::specified::FontSize;
use style_traits::ParsingMode;
use stylo_dom::ElementState;

use crate::dom::bindings::codegen::Bindings::HTMLOrSVGOrMathMLElementBinding::FocusOptions;
use crate::dom::bindings::codegen::Bindings::MathMLElementBinding::MathMLElementMethods;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{DomRoot, LayoutDom, MutNullableDom};
use crate::dom::document::Document;
use crate::dom::document::focus::FocusableArea;
use crate::dom::domstringmap::DOMStringMap;
use crate::dom::element::attributes::storage::AttrRef;
use crate::dom::element::{AttributeMutation, Element};
use crate::dom::node::focus::{FocusOutcome, FocusTrigger};
use crate::dom::node::virtualmethods::VirtualMethods;
use crate::dom::node::{Node, NodeDamage, NodeTraits};

#[dom_struct]
pub(crate) struct MathMLElement {
    element: Element,
    dataset: MutNullableDom<DOMStringMap>,
}

/// <https://w3c.github.io/mathml-core/#dom-mathmlelement>
impl MathMLElement {
    pub(crate) fn new_inherited(
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
    ) -> MathMLElement {
        MathMLElement {
            element: Element::new_inherited_with_state(
                ElementState::empty(),
                tag_name,
                ns!(mathml),
                prefix,
                document,
            ),
            dataset: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        tag_name: LocalName,
        prefix: Option<Prefix>,
        document: &Document,
        proto: Option<HandleObject>,
    ) -> DomRoot<MathMLElement> {
        Node::reflect_node_with_proto(
            cx,
            Box::new(MathMLElement::new_inherited(tag_name, prefix, document)),
            document,
            proto,
        )
    }

    fn as_element(&self) -> &Element {
        self.upcast::<Element>()
    }
}

impl VirtualMethods for MathMLElement {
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
        if let (&local_name!("nonce"), mutation) = (attr.local_name(), mutation) {
            match mutation {
                AttributeMutation::Set(..) => {
                    let nonce = &**attr.value();
                    element.update_nonce_internal_slot(nonce.to_owned(), cx.no_gc());
                },
                AttributeMutation::Removed => {
                    element.update_nonce_internal_slot(String::new(), cx.no_gc());
                },
            }
        }
        if element.local_name() == &local_name!("mtd") &&
            matches!(
                attr.local_name(),
                &local_name!("columnspan") | &local_name!("rowspan")
            )
        {
            self.upcast::<Node>().dirty(cx.no_gc(), NodeDamage::Other);
        }
    }

    fn attribute_affects_presentational_hints(&self, attr: AttrRef<'_>) -> bool {
        match attr.local_name() {
            &local_name!("mathcolor") |
            &local_name!("mathbackground") |
            &local_name!("mathsize") |
            &local_name!("dir") |
            &local_name!("displaystyle") |
            &local_name!("scriptlevel") |
            &local_name!("width") |
            &local_name!("height") |
            &local_name!("depth") |
            &local_name!("lspace") => true,
            _ => self
                .super_type()
                .unwrap()
                .attribute_affects_presentational_hints(attr),
        }
    }
}

impl<'dom> LayoutDom<'dom, MathMLElement> {
    /// Synthesizes presentational hints for MathML attributes that map directly to CSS properties.
    /// <https://w3c.github.io/mathml-core/#css-styling>
    /// <https://w3c.github.io/mathml-core/#global-attributes>
    pub(crate) fn synthesize_presentational_hints(
        self,
        document: LayoutDom<'dom, Document>,
        push: &mut impl FnMut(PropertyDeclaration),
    ) {
        let url_data = UrlExtraData(document.url_for_layout().get_arc());
        let parsing_mode =
            ParsingMode::ALLOW_UNITLESS_LENGTH | ParsingMode::ALLOW_ALL_NUMERIC_VALUES;

        let parser_context = ParserContext::new(
            Origin::Author,
            &url_data,
            Some(CssRuleType::Style),
            parsing_mode,
            document.quirks_mode(),
            Default::default(),
            None,
            None,
            Default::default(),
        );

        // Standard MathML Core presentational hints
        // TODO(tannal) Add `displaystyle` and `scriptlevel`.
        // https://w3c.github.io/mathml-core/#dfn-mathcolor
        // https://w3c.github.io/mathml-core/#dfn-mathbackground
        // > In that case, the user agent is expected to treat
        // > these attributes as a presentational hint setting the element's
        // > color and background-color properties to the corresponding values.
        self.parse_mathml_attribute(
            &parser_context,
            "mathcolor",
            longhands::color::parse_declared,
            push,
        );
        self.parse_mathml_attribute(
            &parser_context,
            "mathbackground",
            longhands::background_color::parse_declared,
            push,
        );

        // https://w3c.github.io/mathml-core/#dfn-mathsize
        // > In that case, the user agent is expected to treat
        // > the attribute as a presentational hint setting the element's
        // > font-size property to the corresponding value.
        // We should only accept <length-percentage> value.
        self.parse_mathml_attribute_matching(
            &parser_context,
            "mathsize",
            |decl| {
                matches!(
                    decl,
                    PropertyDeclaration::FontSize(size)
                        if matches!(size, FontSize::Length(..))
                )
            },
            longhands::font_size::parse_declared,
            push,
        );
        // https://w3c.github.io/mathml-core/#dfn-dir
        // > if present, must be an ASCII case-insensitive match to ltr or rtl.
        // > In that case, the user agent is expected to treat
        // > the attribute as a presentational hint setting the element's
        // > direction property to the corresponding value.
        self.parse_mathml_attribute(
            &parser_context,
            "dir",
            longhands::direction::parse_declared,
            push,
        );

        let element = self.upcast::<Element>();

        // https://w3c.github.io/mathml-core/#dfn-displaystyle
        if let Some(value) = element.get_attr_val_for_layout(&ns!(), &local_name!("displaystyle")) {
            let css_value = if value.eq_ignore_ascii_case("true") {
                Some("normal")
            } else if value.eq_ignore_ascii_case("false") {
                Some("compact")
            } else {
                None
            };
            if let Some(css_value) = css_value {
                Self::parse_css_value(
                    &parser_context,
                    css_value,
                    longhands::math_style::parse_declared,
                    push,
                );
            }
        }

        // https://w3c.github.io/mathml-core/#dfn-scriptlevel
        if let Some(value) = element.get_attr_val_for_layout(&ns!(), &local_name!("scriptlevel")) {
            let trimmed = value.trim();
            if let Some(rest) = trimmed.strip_prefix('+') {
                if let Ok(delta) = rest.parse::<i32>() {
                    Self::parse_css_value(
                        &parser_context,
                        &format!("add({delta})"),
                        longhands::math_depth::parse_declared,
                        push,
                    );
                }
            } else if let Some(rest) = trimmed.strip_prefix('-') {
                if let Ok(delta) = rest.parse::<i32>() {
                    Self::parse_css_value(
                        &parser_context,
                        &format!("add(-{delta})"),
                        longhands::math_depth::parse_declared,
                        push,
                    );
                }
            } else if let Ok(level) = trimmed.parse::<i32>() {
                Self::parse_css_value(
                    &parser_context,
                    &level.to_string(),
                    longhands::math_depth::parse_declared,
                    push,
                );
            }
        }

        // Presentational hints for <mspace> and <mpadded> geometry attributes.
        // Per MathML Core, percentage lengths on <mspace> / <mpadded> do not resolve against the
        // CSS containing block, so ignore attributes containing '%'.
        let local_name = element.local_name();
        if matches!(local_name, &local_name!("mspace") | &local_name!("mpadded")) {
            if let Some(w) = element
                .get_attr_val_for_layout(&ns!(), &local_name!("width"))
                .filter(|v| !v.contains('%'))
            {
                Self::parse_css_value(&parser_context, w, longhands::width::parse_declared, push);
            }
            let height_attr = element
                .get_attr_val_for_layout(&ns!(), &local_name!("height"))
                .filter(|v| !v.contains('%'));
            let depth_attr = element
                .get_attr_val_for_layout(&ns!(), &local_name!("depth"))
                .filter(|v| !v.contains('%'));
            match (height_attr, depth_attr) {
                (Some(h), Some(d)) => {
                    let combined = format!("calc({} + {})", h.trim(), d.trim());
                    Self::parse_css_value(
                        &parser_context,
                        &combined,
                        longhands::height::parse_declared,
                        push,
                    );
                },
                (Some(h), None) => {
                    Self::parse_css_value(
                        &parser_context,
                        h,
                        longhands::height::parse_declared,
                        push,
                    );
                },
                (None, Some(d)) => {
                    Self::parse_css_value(
                        &parser_context,
                        d,
                        longhands::height::parse_declared,
                        push,
                    );
                },
                (None, None) => {},
            }
            if local_name == &local_name!("mpadded") &&
                let Some(lspace) = element
                    .get_attr_val_for_layout(&ns!(), &local_name!("lspace"))
                    .filter(|v| !v.contains('%'))
            {
                Self::parse_css_value(
                    &parser_context,
                    lspace,
                    longhands::padding_left::parse_declared,
                    push,
                );
            }
        }
    }

    pub(crate) fn get_columnspan(self) -> Option<u32> {
        let element = self.upcast::<Element>();
        if element.local_name() != &local_name!("mtd") {
            return None;
        }
        let raw = element.get_attr_val_for_layout(&ns!(), &local_name!("columnspan"))?;
        let trimmed = raw.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '));
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value = trimmed.parse::<u32>().unwrap_or(1000);
        if value == 0 {
            return None;
        }
        Some(value.clamp(1, 1000))
    }

    pub(crate) fn get_rowspan(self) -> Option<u32> {
        let element = self.upcast::<Element>();
        if element.local_name() != &local_name!("mtd") {
            return None;
        }
        let raw = element.get_attr_val_for_layout(&ns!(), &local_name!("rowspan"))?;
        let trimmed = raw.trim_matches(|c: char| matches!(c, '\t' | '\n' | '\x0C' | '\r' | ' '));
        if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let value = trimmed.parse::<u32>().unwrap_or(65534);
        Some(value.clamp(0, 65534))
    }

    fn parse_css_value<F>(
        parser_context: &ParserContext,
        value: &str,
        parse: F,
        push: &mut impl FnMut(PropertyDeclaration),
    ) where
        F: for<'i> FnOnce(
            &ParserContext,
            &mut cssparser::Parser<'i>,
        ) -> Result<PropertyDeclaration, style_traits::ParseError>,
    {
        let mut parser = cssparser::Parser::new(value);
        if let Ok(property) =
            parser.parse_entirely(|parse_input| parse(parser_context, parse_input))
        {
            push(property);
        }
    }

    fn parse_mathml_attribute<F>(
        self,
        parser_context: &ParserContext,
        attr_name: &str,
        parse: F,
        push: &mut impl FnMut(PropertyDeclaration),
    ) where
        F: for<'i> FnOnce(
            &ParserContext,
            &mut cssparser::Parser<'i>,
        ) -> Result<PropertyDeclaration, style_traits::ParseError>,
    {
        self.parse_mathml_attribute_matching(parser_context, attr_name, |_| true, parse, push)
    }

    fn parse_mathml_attribute_matching<P, F>(
        self,
        parser_context: &ParserContext,
        attr_name: &str,
        predicate: P,
        parse: F,
        push: &mut impl FnMut(PropertyDeclaration),
    ) where
        P: FnOnce(&PropertyDeclaration) -> bool,
        F: for<'i> FnOnce(
            &ParserContext,
            &mut cssparser::Parser<'i>,
        ) -> Result<PropertyDeclaration, style_traits::ParseError>,
    {
        let element = self.upcast::<Element>();
        if let Some(value) = element.get_attr_val_for_layout(&ns!(), &LocalName::from(attr_name)) {
            let mut parser = cssparser::Parser::new(value);
            if let Ok(property) =
                parser.parse_entirely(|parse_input| parse(parser_context, parse_input)) &&
                predicate(&property)
            {
                push(property);
            }
        }
    }
}

impl MathMLElementMethods<crate::DomTypeHolder> for MathMLElement {
    global_event_handlers!();

    /// <https://html.spec.whatwg.org/multipage/#dom-dataset>
    fn Dataset(&self, cx: &mut JSContext) -> DomRoot<DOMStringMap> {
        self.dataset
            .or_init(|| DOMStringMap::new(cx, self.as_element()))
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-noncedelement-nonce>
    fn Nonce(&self) -> DOMString {
        self.as_element().nonce_value().into()
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-noncedelement-nonce>
    fn SetNonce(&self, cx: &mut JSContext, value: DOMString) {
        self.as_element()
            .update_nonce_internal_slot(String::from(value), cx.no_gc());
    }

    // <https://html.spec.whatwg.org/multipage/#dom-fe-autofocus>
    make_bool_getter!(Autofocus, "autofocus");

    // <https://html.spec.whatwg.org/multipage/#dom-fe-autofocus>
    make_bool_setter!(SetAutofocus, "autofocus");

    /// <https://html.spec.whatwg.org/multipage/#dom-focus>
    fn Focus(&self, cx: &mut JSContext, options: &FocusOptions) {
        let outcome = self.upcast::<Node>().run_the_focusing_steps_with_outcome(
            cx,
            None,
            FocusTrigger::Script,
        );
        if outcome == FocusOutcome::NotFocusable {
            return;
        }

        if !options.preventScroll {
            self.owner_document()
                .focus_handler()
                .scroll_element_into_view_if_needed(cx, self.upcast::<Element>(), outcome);
        }
    }

    /// <https://html.spec.whatwg.org/multipage/#dom-blur>
    fn Blur(&self, cx: &mut JSContext) {
        if !self.as_element().focus_state() {
            return;
        }
        self.owner_document().focus_handler().focus(
            cx,
            &FocusableArea::Viewport,
            FocusTrigger::Script,
        );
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
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::{local_name, ns};
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::SVGAnimatedStringBinding::SVGAnimatedStringMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::node::NodeTraits;

#[derive(Clone, Copy, JSTraceable, MallocSizeOf)]
enum AnimatedStringAttr {
    Class,
    Href,
}

#[dom_struct]
pub(crate) struct SVGAnimatedString {
    reflector_: Reflector,
    element: Dom<Element>,
    attr: AnimatedStringAttr,
}

impl SVGAnimatedString {
    fn new_inherited(element: &Element, attr: AnimatedStringAttr) -> SVGAnimatedString {
        SVGAnimatedString {
            reflector_: Reflector::new(),
            element: Dom::from_ref(element),
            attr,
        }
    }

    pub(crate) fn new(cx: &mut JSContext, element: &Element) -> DomRoot<SVGAnimatedString> {
        reflect_dom_object(
            cx,
            Box::new(SVGAnimatedString::new_inherited(
                element,
                AnimatedStringAttr::Class,
            )),
            &*element.owner_window(),
        )
    }

    pub(crate) fn new_href(cx: &mut JSContext, element: &Element) -> DomRoot<SVGAnimatedString> {
        reflect_dom_object(
            cx,
            Box::new(SVGAnimatedString::new_inherited(
                element,
                AnimatedStringAttr::Href,
            )),
            &*element.owner_window(),
        )
    }
}

impl SVGAnimatedStringMethods<crate::DomTypeHolder> for SVGAnimatedString {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedString__baseVal>
    fn BaseVal(&self) -> DOMString {
        match self.attr {
            AnimatedStringAttr::Class => self.element.get_string_attribute(&local_name!("class")),
            AnimatedStringAttr::Href => self
                .element
                .get_attribute_string_value_with_namespace(&ns!(), &local_name!("href"))
                .or_else(|| {
                    self.element
                        .get_attribute_string_value_with_namespace(&ns!(xlink), &local_name!("href"))
                })
                .map(DOMString::from)
                .unwrap_or_default(),
        }
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedString__baseVal>
    fn SetBaseVal(&self, cx: &mut JSContext, value: DOMString) {
        match self.attr {
            AnimatedStringAttr::Class => {
                self.element
                    .set_tokenlist_attribute(cx, &local_name!("class"), value);
            },
            AnimatedStringAttr::Href => {
                self.element
                    .set_string_attribute(cx, &local_name!("href"), value);
            },
        }
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedString__animVal>
    fn AnimVal(&self) -> DOMString {
        self.BaseVal()
    }
}

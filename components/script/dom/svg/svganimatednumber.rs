/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use html5ever::local_name;
use js::context::JSContext;
use script_bindings::num::Finite;
use script_bindings::reflector::{Reflector, reflect_dom_object};

use crate::dom::bindings::codegen::Bindings::SVGAnimatedNumberBinding::SVGAnimatedNumberMethods;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::element::Element;
use crate::dom::node::NodeTraits;
use crate::dom::svg::svggeometryelement::parse_svg_path_length_attr;

#[dom_struct]
pub(crate) struct SVGAnimatedNumber {
    reflector_: Reflector,
    element: Dom<Element>,
}

impl SVGAnimatedNumber {
    fn new_inherited(element: &Element) -> SVGAnimatedNumber {
        SVGAnimatedNumber {
            reflector_: Reflector::new(),
            element: Dom::from_ref(element),
        }
    }

    pub(crate) fn new(cx: &mut JSContext, element: &Element) -> DomRoot<SVGAnimatedNumber> {
        reflect_dom_object(
            cx,
            Box::new(SVGAnimatedNumber::new_inherited(element)),
            &*element.owner_window(),
        )
    }
}

impl SVGAnimatedNumberMethods<crate::DomTypeHolder> for SVGAnimatedNumber {
    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedNumber__baseVal>
    fn BaseVal(&self) -> Finite<f32> {
        let val = parse_svg_path_length_attr(&self.element)
            .map(|v| v as f32)
            .filter(|v| v.is_finite() && *v >= 0.0)
            .map(|v| if v == 0.0 { 0.0 } else { v })
            .unwrap_or(0.0);
        Finite::wrap(val)
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedNumber__baseVal>
    fn SetBaseVal(&self, cx: &mut JSContext, value: Finite<f32>) {
        let normalized = if *value == 0.0 { 0.0 } else { *value };
        self.element.set_string_attribute(
            cx,
            &local_name!("pathLength"),
            DOMString::from(normalized.to_string()),
        );
    }

    /// <https://svgwg.org/svg2-draft/types.html#__svg__SVGAnimatedNumber__animVal>
    fn AnimVal(&self) -> Finite<f32> {
        self.BaseVal()
    }
}

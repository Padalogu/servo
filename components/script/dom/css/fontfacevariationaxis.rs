/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use script_bindings::reflector::Reflector;

use crate::dom::bindings::codegen::Bindings::FontFaceBinding::FontFaceVariationAxisMethods;
use crate::dom::bindings::num::Finite;
use crate::dom::bindings::str::DOMString;

/// <https://drafts.csswg.org/css-font-loading/#fontfacevariationaxis>
#[dom_struct]
pub(crate) struct FontFaceVariationAxis {
    reflector: Reflector,
    name: String,
    axis_tag: String,
    minimum_value: f64,
    maximum_value: f64,
    default_value: f64,
}

impl FontFaceVariationAxisMethods<crate::DomTypeHolder> for FontFaceVariationAxis {
    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacevariationaxis-name>
    fn Name(&self) -> DOMString {
        DOMString::from(&*self.name)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacevariationaxis-axistag>
    fn AxisTag(&self) -> DOMString {
        DOMString::from(&*self.axis_tag)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacevariationaxis-minimumvalue>
    fn MinimumValue(&self) -> Finite<f64> {
        Finite::wrap(self.minimum_value)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacevariationaxis-maximumvalue>
    fn MaximumValue(&self) -> Finite<f64> {
        Finite::wrap(self.maximum_value)
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacevariationaxis-defaultvalue>
    fn DefaultValue(&self) -> Finite<f64> {
        Finite::wrap(self.default_value)
    }
}

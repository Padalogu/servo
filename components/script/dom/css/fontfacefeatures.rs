/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::DomRoot;

use crate::dom::bindings::codegen::Bindings::FontFaceBinding::FontFaceFeaturesMethods;
use crate::dom::globalscope::GlobalScope;

/// <https://drafts.csswg.org/css-font-loading/#fontfacefeatures>
#[dom_struct]
pub(crate) struct FontFaceFeatures {
    reflector: Reflector,
}

impl FontFaceFeatures {
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector: Reflector::new(),
            }),
            global,
        )
    }
}

impl FontFaceFeaturesMethods<crate::DomTypeHolder> for FontFaceFeatures {}

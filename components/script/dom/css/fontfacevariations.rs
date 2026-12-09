/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::like::Setlike;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};

use crate::dom::bindings::codegen::Bindings::FontFaceBinding::FontFaceVariationsMethods;
use crate::dom::css::fontfacevariationaxis::FontFaceVariationAxis;
use crate::dom::globalscope::GlobalScope;

/// <https://drafts.csswg.org/css-font-loading/#fontfacevariations>
#[dom_struct]
pub(crate) struct FontFaceVariations {
    reflector: Reflector,
    axes: Vec<Dom<FontFaceVariationAxis>>,
}

impl FontFaceVariations {
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector: Reflector::new(),
                axes: Vec::new(),
            }),
            global,
        )
    }
}

impl FontFaceVariationsMethods<crate::DomTypeHolder> for FontFaceVariations {
    fn Size(&self) -> u32 {
        self.axes.len() as u32
    }
}

impl Setlike for FontFaceVariations {
    type Key = DomRoot<FontFaceVariationAxis>;

    #[inline(always)]
    fn get_index(&self, _cx: &mut JSContext, index: u32) -> Option<Self::Key> {
        self.axes.get(index as usize).map(Dom::as_rooted)
    }

    #[inline(always)]
    fn size(&self, _cx: &mut JSContext) -> u32 {
        self.axes.len() as u32
    }

    #[inline(always)]
    fn add(&self, _cx: &mut JSContext, _key: Self::Key) {
        unreachable!("readonly");
    }

    #[inline(always)]
    fn has(&self, _cx: &mut JSContext, key: Self::Key) -> bool {
        self.axes.iter().any(|axis| &**axis == &*key)
    }

    #[inline(always)]
    fn clear(&self, _cx: &mut JSContext) {
        unreachable!("readonly");
    }

    #[inline(always)]
    fn delete(&self, _cx: &mut JSContext, _key: Self::Key) -> bool {
        unreachable!("readonly");
    }
}

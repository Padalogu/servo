/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use script_bindings::root::{Dom, DomRoot};

use crate::dom::bindings::codegen::Bindings::FontFacePalettesBinding::FontFacePalettesMethods;
use crate::dom::css::fontfacepalette::FontFacePalette;
use crate::dom::globalscope::GlobalScope;

/// <https://drafts.csswg.org/css-font-loading/#fontfacepalettes>
#[dom_struct]
pub(crate) struct FontFacePalettes {
    reflector: Reflector,
    palettes: Vec<Dom<FontFacePalette>>,
}

impl FontFacePalettes {
    pub(crate) fn new(cx: &mut JSContext, global: &GlobalScope) -> DomRoot<Self> {
        reflect_dom_object(
            cx,
            Box::new(Self {
                reflector: Reflector::new(),
                palettes: Vec::new(),
            }),
            global,
        )
    }
}

impl FontFacePalettesMethods<crate::DomTypeHolder> for FontFacePalettes {
    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacepalettes-length>
    fn Length(&self) -> u32 {
        self.palettes.len() as u32
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacepalettes-getter>
    fn IndexedGetter(&self, index: u32) -> Option<DomRoot<FontFacePalette>> {
        self.palettes.get(index as usize).map(Dom::as_rooted)
    }
}

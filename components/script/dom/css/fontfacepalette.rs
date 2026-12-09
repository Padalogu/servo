/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use script_bindings::reflector::Reflector;

use crate::dom::bindings::codegen::Bindings::FontFacePaletteBinding::FontFacePaletteMethods;
use crate::dom::bindings::str::DOMString;

/// <https://drafts.csswg.org/css-font-loading/#fontfacepalette>
#[dom_struct]
pub(crate) struct FontFacePalette {
    reflector: Reflector,
    colors: Vec<String>,
    usable_with_light_background: bool,
    usable_with_dark_background: bool,
}

impl FontFacePaletteMethods<crate::DomTypeHolder> for FontFacePalette {
    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacepalette-length>
    fn Length(&self) -> u32 {
        self.colors.len() as u32
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacepalette-getter>
    fn IndexedGetter(&self, index: u32) -> Option<DOMString> {
        self.colors
            .get(index as usize)
            .map(|color| DOMString::from(&**color))
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacepalette-usablewithlightbackground>
    fn UsableWithLightBackground(&self) -> bool {
        self.usable_with_light_background
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacepalette-usablewithdarkbackground>
    fn UsableWithDarkBackground(&self) -> bool {
        self.usable_with_dark_background
    }
}

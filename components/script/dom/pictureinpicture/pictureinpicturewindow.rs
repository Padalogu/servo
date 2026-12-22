/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use script_bindings::reflector::reflect_dom_object;

use crate::dom::bindings::codegen::Bindings::PictureInPictureWindowBinding::PictureInPictureWindowMethods;
use crate::dom::bindings::root::DomRoot;
use crate::dom::eventtarget::EventTarget;
use crate::dom::globalscope::GlobalScope;

/// <https://w3c.github.io/picture-in-picture/#pictureinpicturewindow>
#[dom_struct]
pub(crate) struct PictureInPictureWindow {
    eventtarget: EventTarget,
    width: Cell<i32>,
    height: Cell<i32>,
}

impl PictureInPictureWindow {
    fn new_inherited(width: i32, height: i32) -> Self {
        Self {
            eventtarget: EventTarget::new_inherited(),
            width: Cell::new(width.max(0)),
            height: Cell::new(height.max(0)),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        width: i32,
        height: i32,
    ) -> DomRoot<Self> {
        reflect_dom_object(cx, Box::new(Self::new_inherited(width, height)), global)
    }
}

impl PictureInPictureWindowMethods<crate::DomTypeHolder> for PictureInPictureWindow {
    /// <https://w3c.github.io/picture-in-picture/#dom-pictureinpicturewindow-width>
    fn Width(&self) -> i32 {
        self.width.get()
    }

    /// <https://w3c.github.io/picture-in-picture/#dom-pictureinpicturewindow-height>
    fn Height(&self) -> i32 {
        self.height.get()
    }

    // <https://w3c.github.io/picture-in-picture/#dom-pictureinpicturewindow-onresize>
    event_handler!(resize, GetOnresize, SetOnresize);
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::{HandleObject, MutableHandleValue};
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::FontFaceSetBinding::{
    FontFaceSetLoadEventInit, FontFaceSetLoadEventMethods,
};
use crate::dom::bindings::frozenarray::CachedFrozenArray;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::css::fontface::FontFace;
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::globalscope::GlobalScope;

/// <https://drafts.csswg.org/css-font-loading/#fontfacesetloadevent>
#[dom_struct]
pub(crate) struct FontFaceSetLoadEvent {
    event: Event,
    fontfaces: Vec<Dom<FontFace>>,
    #[ignore_malloc_size_of = "mozjs"]
    frozen_fontfaces: CachedFrozenArray,
}

impl FontFaceSetLoadEvent {
    fn new_inherited(fontfaces: Vec<DomRoot<FontFace>>) -> Self {
        Self {
            event: Event::new_inherited(),
            fontfaces: fontfaces
                .into_iter()
                .map(|face| Dom::from_ref(&*face))
                .collect(),
            frozen_fontfaces: CachedFrozenArray::new(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        global: &GlobalScope,
        type_: Atom,
        bubbles: EventBubbles,
        cancelable: EventCancelable,
        fontfaces: Vec<DomRoot<FontFace>>,
    ) -> DomRoot<Self> {
        Self::new_with_proto(cx, global, None, type_, bubbles, cancelable, fontfaces)
    }

    fn new_with_proto(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: EventBubbles,
        cancelable: EventCancelable,
        fontfaces: Vec<DomRoot<FontFace>>,
    ) -> DomRoot<Self> {
        let event = Box::new(Self::new_inherited(fontfaces));
        let ev = reflect_dom_object_with_proto(cx, event, global, proto);
        {
            let event = ev.upcast::<Event>();
            event.init_event(type_, bool::from(bubbles), bool::from(cancelable));
        }
        ev
    }
}

impl FontFaceSetLoadEventMethods<crate::DomTypeHolder> for FontFaceSetLoadEvent {
    /// <https://drafts.csswg.org/css-font-loading/#fontfacesetloadevent>
    fn Constructor(
        cx: &mut JSContext,
        global: &GlobalScope,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &FontFaceSetLoadEventInit,
    ) -> DomRoot<FontFaceSetLoadEvent> {
        let bubbles = EventBubbles::from(init.parent.bubbles);
        let cancelable = EventCancelable::from(init.parent.cancelable);
        let fontfaces = init
            .fontfaces
            .iter()
            .map(|face| DomRoot::from_ref(&**face))
            .collect();
        FontFaceSetLoadEvent::new_with_proto(
            cx,
            global,
            proto,
            Atom::from(type_),
            bubbles,
            cancelable,
            fontfaces,
        )
    }

    /// <https://drafts.csswg.org/css-font-loading/#dom-fontfacesetloadevent-fontfaces>
    fn Fontfaces(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        self.frozen_fontfaces.get_or_init(
            cx,
            || {
                self.fontfaces
                    .iter()
                    .map(|face| DomRoot::from_ref(&**face))
                    .collect()
            },
            retval,
        );
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}

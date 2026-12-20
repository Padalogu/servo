/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::{HandleObject, MutableHandleValue};
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::CookieChangeEventBinding::{
    CookieChangeEventInit, CookieChangeEventMethods,
};
use crate::dom::bindings::codegen::Bindings::CookieStoreBinding::CookieListItem;
use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::frozenarray::CachedFrozenArray;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::{DOMString, USVString};
use crate::dom::event::{Event, EventBubbles, EventCancelable};
use crate::dom::window::Window;

/// <https://cookiestore.spec.whatwg.org/#CookieChangeEvent>
#[dom_struct]
pub(crate) struct CookieChangeEvent {
    event: Event,
    changed: Vec<(Option<String>, Option<String>)>,
    deleted: Vec<(Option<String>, Option<String>)>,
    #[ignore_malloc_size_of = "mozjs"]
    frozen_changed: CachedFrozenArray,
    #[ignore_malloc_size_of = "mozjs"]
    frozen_deleted: CachedFrozenArray,
}

impl CookieChangeEvent {
    fn new_inherited(
        changed: Vec<(Option<String>, Option<String>)>,
        deleted: Vec<(Option<String>, Option<String>)>,
    ) -> Self {
        Self {
            event: Event::new_inherited(),
            changed,
            deleted,
            frozen_changed: CachedFrozenArray::new(),
            frozen_deleted: CachedFrozenArray::new(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        window: &Window,
        type_: Atom,
        bubbles: EventBubbles,
        cancelable: EventCancelable,
        changed: &[CookieListItem],
        deleted: &[CookieListItem],
    ) -> DomRoot<Self> {
        Self::new_with_proto(
            cx, window, None, type_, bubbles, cancelable, changed, deleted,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn new_with_proto(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: EventBubbles,
        cancelable: EventCancelable,
        changed: &[CookieListItem],
        deleted: &[CookieListItem],
    ) -> DomRoot<Self> {
        let changed = changed
            .iter()
            .map(|item| {
                (
                    item.name.as_ref().map(|s| s.0.clone()),
                    item.value.as_ref().map(|s| s.0.clone()),
                )
            })
            .collect();
        let deleted = deleted
            .iter()
            .map(|item| {
                (
                    item.name.as_ref().map(|s| s.0.clone()),
                    item.value.as_ref().map(|s| s.0.clone()),
                )
            })
            .collect();
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(Self::new_inherited(changed, deleted)),
            window,
            proto,
        );
        {
            let event = ev.upcast::<Event>();
            event.init_event(type_, bool::from(bubbles), bool::from(cancelable));
        }
        ev
    }
}

fn to_cookie_list_items(entries: &[(Option<String>, Option<String>)]) -> Vec<CookieListItem> {
    entries
        .iter()
        .map(|(name, value)| CookieListItem {
            name: name.as_ref().map(|s| USVString(s.clone())),
            value: value.as_ref().map(|s| USVString(s.clone())),
        })
        .collect()
}

impl CookieChangeEventMethods<crate::DomTypeHolder> for CookieChangeEvent {
    /// <https://cookiestore.spec.whatwg.org/#dom-cookiechangeevent-cookiechangeevent>
    fn Constructor(
        cx: &mut JSContext,
        window: &Window,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &CookieChangeEventInit,
    ) -> DomRoot<CookieChangeEvent> {
        let bubbles = EventBubbles::from(init.parent.bubbles);
        let cancelable = EventCancelable::from(init.parent.cancelable);
        CookieChangeEvent::new_with_proto(
            cx,
            window,
            proto,
            Atom::from(type_),
            bubbles,
            cancelable,
            &init.changed,
            &init.deleted,
        )
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-cookiechangeevent-changed>
    fn Changed(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        self.frozen_changed
            .get_or_init(cx, || to_cookie_list_items(&self.changed), retval);
    }

    /// <https://cookiestore.spec.whatwg.org/#dom-cookiechangeevent-deleted>
    fn Deleted(&self, cx: &mut JSContext, retval: MutableHandleValue) {
        self.frozen_deleted
            .get_or_init(cx, || to_cookie_list_items(&self.deleted), retval);
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}

/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::ExtendableEventBinding::{
    ExtendableEventInit, ExtendableEventMethods,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::DomRoot;
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::promise::Promise;
use crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope;
use crate::dom::{RootedPromise, TracedPromise};

// https://w3c.github.io/ServiceWorker/#extendable-event
#[dom_struct]
pub(crate) struct ExtendableEvent {
    event: Event,
    extensions_allowed: Cell<bool>,
    extend_lifetime_promises: DomRefCell<Vec<TracedPromise>>,
}

impl ExtendableEvent {
    pub(crate) fn new_inherited() -> ExtendableEvent {
        ExtendableEvent {
            event: Event::new_inherited(),
            extensions_allowed: Cell::new(true),
            extend_lifetime_promises: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
    ) -> DomRoot<ExtendableEvent> {
        Self::new_with_proto(cx, worker, None, type_, bubbles, cancelable)
    }

    fn new_with_proto(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
    ) -> DomRoot<ExtendableEvent> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(ExtendableEvent::new_inherited()),
            worker,
            proto,
        );
        {
            let event = ev.upcast::<Event>();
            event.init_event(type_, bubbles, cancelable);
        }
        ev
    }

    pub(crate) fn extensions_allowed(&self) -> bool {
        self.extensions_allowed.get()
    }

    pub(crate) fn set_extensions_allowed(&self, allowed: bool) {
        self.extensions_allowed.set(allowed);
    }

    pub(crate) fn add_lifetime_promise(&self, promise: TracedPromise) {
        self.extend_lifetime_promises.borrow_mut().push(promise);
    }

    pub(crate) fn take_extend_lifetime_promises(&self, cx: &JSContext) -> Vec<RootedPromise> {
        self.extend_lifetime_promises
            .borrow_mut()
            .drain(..)
            .map(|p| p.root(cx))
            .collect()
    }
}

impl ExtendableEventMethods<crate::DomTypeHolder> for ExtendableEvent {
    /// <https://w3c.github.io/ServiceWorker/#dom-extendableevent-extendableevent>
    fn Constructor(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &ExtendableEventInit,
    ) -> Fallible<DomRoot<ExtendableEvent>> {
        let ev = ExtendableEvent::new_with_proto(
            cx,
            worker,
            proto,
            Atom::from(type_),
            init.parent.bubbles,
            init.parent.cancelable,
        );
        ev.set_extensions_allowed(false);
        Ok(ev)
    }

    /// <https://w3c.github.io/ServiceWorker/#wait-until-method>
    fn WaitUntil(&self, cx: &mut JSContext, f: &Promise) -> ErrorResult {
        // Step 1: If the isTrusted attribute is false, throw an "InvalidStateError" DOMException.
        // Step 2: If this's extensions allowed is false, throw an "InvalidStateError" DOMException.
        if !self.extensions_allowed.get() {
            return Err(Error::InvalidState(None));
        }
        self.extend_lifetime_promises
            .borrow_mut()
            .push(f.duplicate(cx).to_traced());
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.event.IsTrusted()
    }
}

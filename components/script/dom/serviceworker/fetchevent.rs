/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::realm::CurrentRealm;
use js::rust::HandleObject;
use script_bindings::cell::DomRefCell;
use script_bindings::domstring::TracedDOMString;
use script_bindings::reflector::reflect_dom_object_with_proto;
use stylo_atoms::Atom;

use crate::dom::bindings::codegen::Bindings::EventBinding::EventMethods;
use crate::dom::bindings::codegen::Bindings::FetchEventBinding::{
    FetchEventInit, FetchEventMethods,
};
use crate::dom::bindings::error::{Error, ErrorResult, Fallible};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::root::{Dom, DomRoot};
use crate::dom::bindings::str::DOMString;
use crate::dom::event::Event;
use crate::dom::extendableevent::ExtendableEvent;
use crate::dom::fetch::request::Request;
use crate::dom::promise::Promise;
use crate::dom::serviceworkerglobalscope::ServiceWorkerGlobalScope;
use crate::dom::{RootedPromise, TracedPromise};

/// <https://w3c.github.io/ServiceWorker/#fetchevent-interface>
#[dom_struct]
pub(crate) struct FetchEvent {
    event: ExtendableEvent,
    request: Dom<Request>,
    client_id: TracedDOMString,
    resulting_client_id: TracedDOMString,
    respond_with_entered: Cell<bool>,
    response_promise: DomRefCell<Option<TracedPromise>>,
}

impl FetchEvent {
    fn new_inherited(
        request: &Request,
        client_id: DOMString,
        resulting_client_id: DOMString,
    ) -> FetchEvent {
        FetchEvent {
            event: ExtendableEvent::new_inherited(),
            request: Dom::from_ref(request),
            client_id: client_id.traced(),
            resulting_client_id: resulting_client_id.traced(),
            respond_with_entered: Cell::new(false),
            response_promise: Default::default(),
        }
    }

    pub(crate) fn new(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        request: &Request,
        client_id: DOMString,
        resulting_client_id: DOMString,
    ) -> DomRoot<FetchEvent> {
        Self::new_with_proto(
            cx,
            worker,
            None,
            type_,
            bubbles,
            cancelable,
            request,
            client_id,
            resulting_client_id,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_proto(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: Atom,
        bubbles: bool,
        cancelable: bool,
        request: &Request,
        client_id: DOMString,
        resulting_client_id: DOMString,
    ) -> DomRoot<FetchEvent> {
        let ev = reflect_dom_object_with_proto(
            cx,
            Box::new(FetchEvent::new_inherited(
                request,
                client_id,
                resulting_client_id,
            )),
            worker,
            proto,
        );
        {
            let event = ev.upcast::<Event>();
            event.init_event(type_, bubbles, cancelable);
        }
        ev
    }

    pub(crate) fn take_response_promise(&self, cx: &JSContext) -> Option<RootedPromise> {
        self.response_promise
            .borrow_mut()
            .take()
            .map(|p| p.root(cx))
    }
}

impl FetchEventMethods<crate::DomTypeHolder> for FetchEvent {
    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-fetchevent>
    fn Constructor(
        cx: &mut JSContext,
        worker: &ServiceWorkerGlobalScope,
        proto: Option<HandleObject>,
        type_: DOMString,
        init: &FetchEventInit,
    ) -> Fallible<DomRoot<FetchEvent>> {
        let ev = FetchEvent::new_with_proto(
            cx,
            worker,
            proto,
            Atom::from(type_),
            init.parent.parent.bubbles,
            init.parent.parent.cancelable,
            &init.request,
            init.clientId.clone(),
            init.resultingClientId.clone(),
        );
        ev.upcast::<ExtendableEvent>().set_extensions_allowed(false);
        Ok(ev)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-request>
    fn Request(&self) -> DomRoot<Request> {
        DomRoot::from_ref(&*self.request)
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-clientid>
    fn ClientId(&self) -> DOMString {
        self.client_id.clone().root()
    }

    /// <https://w3c.github.io/ServiceWorker/#dom-fetchevent-resultingclientid>
    fn ResultingClientId(&self) -> DOMString {
        self.resulting_client_id.clone().root()
    }

    /// <https://w3c.github.io/ServiceWorker/#fetch-event-respondwith>
    fn RespondWith(&self, cx: &mut CurrentRealm, r: &Promise) -> ErrorResult {
        if !self.event.extensions_allowed() {
            return Err(Error::InvalidState(None));
        }
        if self.respond_with_entered.replace(true) {
            return Err(Error::InvalidState(None));
        }
        let traced = r.duplicate(cx).to_traced();
        *self.response_promise.borrow_mut() = Some(traced);
        self.event.add_lifetime_promise(r.duplicate(cx).to_traced());
        Ok(())
    }

    /// <https://dom.spec.whatwg.org/#dom-event-istrusted>
    fn IsTrusted(&self) -> bool {
        self.upcast::<Event>().IsTrusted()
    }
}

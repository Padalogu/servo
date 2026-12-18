/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;
use std::collections::HashSet;

use dom_struct::dom_struct;
use js::context::JSContext;
use js::jsval::UndefinedValue;
use js::realm::CurrentRealm;
use js::rust::HandleValue;
use js::rust::wrappers2::{JS_ClearPendingException, JS_GetPendingException};
use malloc_size_of_derive::MallocSizeOf;
use script_bindings::cell::DomRefCell;
use script_bindings::reflector::{Reflector, reflect_dom_object};
use style::properties::{LonghandId, PropertyId};

use crate::dom::bindings::callback::{ExceptionHandling, TracedCallback};
use crate::dom::bindings::codegen::Bindings::DocumentBinding::{
    DocumentMethods, DocumentVisibilityState,
};
use crate::dom::bindings::codegen::Bindings::NodeBinding::NodeMethods;
use crate::dom::bindings::codegen::Bindings::ViewTransitionBinding::{
    ViewTransitionMethods, ViewTransitionUpdateCallback,
};
use crate::dom::bindings::codegen::UnionTypes::ViewTransitionUpdateCallbackOrStartViewTransitionOptions;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::inheritance::Castable;
use crate::dom::bindings::refcounted::Trusted;
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::{Dom, DomRoot, MutNullableDom};
use crate::dom::bindings::str::DOMString;
use crate::dom::document::Document;
use crate::dom::element::Element;
use crate::dom::node::Node;
use crate::dom::promise::{Promise, RootedPromise, TracedPromise};
use crate::dom::promisenativehandler::{Callback, PromiseNativeHandler};
use crate::dom::viewtransitiontypeset::ViewTransitionTypeSet;
use crate::realms::enter_auto_realm;
use crate::runtime::job_queue::MicrotaskRunnable;

#[derive(Clone, Copy, Debug, PartialEq, Eq, MallocSizeOf)]
enum ViewTransitionPhase {
    PendingCapture,
    UpdateCallbackCalled,
    Animating,
    Done,
}

#[derive(JSTraceable, MallocSizeOf)]
struct StartViewTransitionMicrotask {
    transition: Dom<ViewTransition>,
}

impl MicrotaskRunnable for StartViewTransitionMicrotask {
    fn handler(&self, cx: &mut JSContext) {
        let mut realm = enter_auto_realm(cx, &*self.transition.global());
        let mut realm = realm.current_realm();
        self.transition.invoke_update_callback(&mut realm);
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct UpdateCallbackResolveHandler {
    transition: Dom<ViewTransition>,
}

impl Callback for UpdateCallbackResolveHandler {
    fn callback(&self, cx: &mut CurrentRealm, _v: HandleValue) {
        self.transition.on_update_callback_resolved(cx);
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct UpdateCallbackRejectHandler {
    transition: Dom<ViewTransition>,
}

impl Callback for UpdateCallbackRejectHandler {
    fn callback(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        self.transition
            .on_update_callback_rejected_jsval(cx, reason);
    }
}

#[derive(JSTraceable, MallocSizeOf)]
struct WaitUntilSettledHandler {
    transition: Dom<ViewTransition>,
}

impl Callback for WaitUntilSettledHandler {
    fn callback(&self, cx: &mut CurrentRealm, _v: HandleValue) {
        self.transition.on_wait_until_settled(cx);
    }
}

/// Same-document CSS View Transition (<https://drafts.csswg.org/css-view-transitions-1/#viewtransition>).
#[dom_struct]
pub(crate) struct ViewTransition {
    reflector_: Reflector,
    document: Dom<Document>,
    transition_root: MutNullableDom<Element>,
    is_scoped: bool,
    update_callback: DomRefCell<Option<TracedCallback<ViewTransitionUpdateCallback>>>,
    update_callback_done: TracedPromise,
    ready: TracedPromise,
    finished: TracedPromise,
    types: Dom<ViewTransitionTypeSet>,
    #[no_trace]
    phase: Cell<ViewTransitionPhase>,
    skipped: Cell<bool>,
    callback_invoked: Cell<bool>,
    callback_done_settled: Cell<bool>,
    ready_settled: Cell<bool>,
    finished_settled: Cell<bool>,
    animating_done: Cell<bool>,
    wait_until_pending: Cell<u32>,
}

impl ViewTransition {
    pub(crate) fn start(
        cx: &mut JSContext,
        document: &Document,
        scope_element: Option<&Element>,
        callback_options: ViewTransitionUpdateCallbackOrStartViewTransitionOptions,
    ) -> DomRoot<Self> {
        let (update_callback, initial_types): (
            Option<TracedCallback<ViewTransitionUpdateCallback>>,
            Option<Vec<DOMString>>,
        ) = match callback_options {
            ViewTransitionUpdateCallbackOrStartViewTransitionOptions::ViewTransitionUpdateCallback(
                cb,
            ) => (Some(cb.to_traced()), None),
            ViewTransitionUpdateCallbackOrStartViewTransitionOptions::StartViewTransitionOptions(
                opts,
            ) => (opts.update.clone(), opts.types.clone()),
        };

        let window = document.window();
        let global = window.as_global_scope();
        let update_callback_done = Promise::new(cx, global);
        let ready = Promise::new(cx, global);
        let finished = Promise::new(cx, global);
        let types = ViewTransitionTypeSet::new(cx, window, initial_types);

        let root_element = scope_element
            .map(DomRoot::from_ref)
            .or_else(|| document.GetDocumentElement());

        let vt = reflect_dom_object(
            cx,
            Box::new(Self {
                reflector_: Reflector::new(),
                document: Dom::from_ref(document),
                transition_root: MutNullableDom::new(root_element.as_deref()),
                is_scoped: scope_element.is_some(),
                update_callback: DomRefCell::new(update_callback),
                update_callback_done: update_callback_done.to_traced(),
                ready: ready.to_traced(),
                finished: finished.to_traced(),
                types: Dom::from_ref(&types),
                phase: Cell::new(ViewTransitionPhase::PendingCapture),
                skipped: Cell::new(false),
                callback_invoked: Cell::new(false),
                callback_done_settled: Cell::new(false),
                ready_settled: Cell::new(false),
                finished_settled: Cell::new(false),
                animating_done: Cell::new(false),
                wait_until_pending: Cell::new(0),
            }),
            window,
        );

        // If the document is not fully active or is hidden, or if a scoped element is
        // disconnected, or if duplicate non-`none` `view-transition-name` values exist in the
        // old DOM, skip the visual transition immediately while still invoking the update callback
        // per CSS View Transitions §4.2.
        let scope_disconnected =
            scope_element.is_some_and(|el| !el.upcast::<Node>().is_connected());
        let inactive_or_hidden = !document.is_fully_active() ||
            !document.has_browsing_context() ||
            document.VisibilityState() == DocumentVisibilityState::Hidden;

        if scope_disconnected ||
            inactive_or_hidden ||
            Self::has_duplicate_view_transition_name(document, scope_element)
        {
            vt.skip_with_error(cx, Error::InvalidState(None));
        } else {
            // Abort any previously active transition on this document or scope element.
            if let Some(el) = scope_element {
                if let Some(prev) = el.active_view_transition() {
                    prev.skip_with_error(cx, Error::Abort(None));
                }
                el.set_active_view_transition(Some(&vt));
            } else {
                if let Some(prev) = document.active_view_transition() {
                    prev.skip_with_error(cx, Error::Abort(None));
                }
                document.set_active_view_transition(Some(&vt));
            }
        }

        // Schedule an implementation-defined update-callback timeout so transitions whose
        // callback promise never settles reject `ready` with `TimeoutError` per CSS VT §4.2.
        let trusted_timeout = Trusted::new(&*vt);
        global.run_steps_after_a_timeout(
            DOMString::from("view-transition-callback-timeout"),
            2000,
            move |cx, _| {
                let vt = trusted_timeout.root();
                if !vt.callback_done_settled.get() {
                    vt.skip_with_error(cx, Error::Timeout(None));
                }
            },
        );

        // Schedule invoking the update callback in FIFO microtask order so synchronous
        // back-to-back `startViewTransition` calls run callbacks in exact call order.
        global.enqueue_microtask(
            cx,
            Box::new(StartViewTransitionMicrotask {
                transition: Dom::from_ref(&vt),
            }),
        );

        vt
    }

    fn has_duplicate_view_transition_name(
        document: &Document,
        scope_element: Option<&Element>,
    ) -> bool {
        let Some(root_el) = scope_element
            .map(DomRoot::from_ref)
            .or_else(|| document.GetDocumentElement())
        else {
            return false;
        };
        let window = document.window();
        let prop = PropertyId::NonCustom(LonghandId::ViewTransitionName.into());
        let _ = window.resolved_style_query(&root_el, None, prop.clone());

        let mut seen = HashSet::new();
        let mut stack: Vec<DomRoot<Node>> = vec![DomRoot::from_ref(root_el.upcast::<Node>())];
        while let Some(node) = stack.pop() {
            if let Some(el) = node.downcast::<Element>() {
                // Do not traverse into a descendant that establishes its own active scoped
                // view transition (its names belong to that inner scope, not this outer scope).
                if el != &*root_el && el.active_view_transition().is_some() {
                    continue;
                }
                let val = window.resolved_style_query_without_reflow(el, None, prop.clone());
                let trimmed = val.trim();
                if !trimmed.is_empty() &&
                    trimmed != "none" &&
                    trimmed != "match-element" &&
                    !seen.insert(trimmed.to_owned())
                {
                    return true;
                }
            }
            let mut child = node.GetLastChild();
            while let Some(c) = child {
                child = c.GetPreviousSibling();
                stack.push(c);
            }
        }
        false
    }

    fn clear_active_if_self(&self) {
        if self.is_scoped {
            if let Some(el) = self.transition_root.get() &&
                el.active_view_transition().as_deref() == Some(self)
            {
                el.set_active_view_transition(None);
            }
        } else if self.document.active_view_transition().as_deref() == Some(self) {
            self.document.set_active_view_transition(None);
        }
    }

    fn invoke_update_callback(&self, cx: &mut CurrentRealm) {
        if self.callback_invoked.replace(true) {
            return;
        }
        if self.phase.get() == ViewTransitionPhase::PendingCapture {
            self.phase.set(ViewTransitionPhase::UpdateCallbackCalled);
        }

        let callback = self.update_callback.borrow_mut().take();
        let Some(callback) = callback else {
            self.on_update_callback_resolved(cx);
            return;
        };

        let rooted_cb = callback.root(cx);
        match rooted_cb.Call__(cx, ExceptionHandling::Rethrow) {
            Ok(cb_promise) => {
                let global = self.global();
                let handler = PromiseNativeHandler::new(
                    cx,
                    &global,
                    Some(Box::new(UpdateCallbackResolveHandler {
                        transition: Dom::from_ref(self),
                    })),
                    Some(Box::new(UpdateCallbackRejectHandler {
                        transition: Dom::from_ref(self),
                    })),
                );
                cb_promise.append_native_handler(cx, &handler);
            },
            Err(err) => {
                rooted!(&in(cx) let mut exn = UndefinedValue());
                #[expect(unsafe_code)]
                let has_pending_exn = unsafe {
                    let ok = JS_GetPendingException(cx, exn.handle_mut());
                    if ok {
                        JS_ClearPendingException(cx);
                    }
                    ok
                };
                if has_pending_exn {
                    self.on_update_callback_rejected_jsval(cx, exn.handle());
                } else {
                    self.on_update_callback_rejected_error(cx, err);
                }
            },
        }
    }

    fn on_update_callback_resolved(&self, cx: &mut CurrentRealm) {
        if self.callback_done_settled.replace(true) {
            return;
        }
        let update_done = self.update_callback_done.root(cx);
        update_done.resolve_native(cx, &());

        if self.skipped.get() {
            self.clear_active_if_self();
            self.animating_done.set(true);
            self.maybe_finish(cx);
            return;
        }

        // Document may have become hidden or inactive while awaiting the async callback.
        if !self.document.is_fully_active() ||
            !self.document.has_browsing_context() ||
            self.document.VisibilityState() == DocumentVisibilityState::Hidden
        {
            self.skip_with_error(cx, Error::InvalidState(None));
            return;
        }

        self.phase.set(ViewTransitionPhase::Animating);
        if !self.ready_settled.replace(true) {
            let ready = self.ready.root(cx);
            ready.resolve_native(cx, &());
        }

        // Schedule completion on the next DOM manipulation task turn so callers awaiting
        // `ready` can inspect `activeViewTransition` or invoke `skipTransition()` / `waitUntil()`
        // before `finished` settles, while settling deterministically even in headless mode.
        let trusted = Trusted::new(self);
        self.global()
            .task_manager()
            .dom_manipulation_task_source()
            .queue(task!(finish_view_transition: move |cx| {
                let vt = trusted.root();
                let mut realm = enter_auto_realm(cx, &*vt.global());
                let mut realm = realm.current_realm();
                vt.complete_animation(&mut realm);
            }));
    }

    fn on_update_callback_rejected_jsval(&self, cx: &mut CurrentRealm, reason: HandleValue) {
        if self.callback_done_settled.replace(true) {
            return;
        }
        let update_done = self.update_callback_done.root(cx);
        update_done.reject_native(cx, &reason);

        self.clear_active_if_self();
        self.skipped.set(true);
        self.animating_done.set(true);
        self.phase.set(ViewTransitionPhase::Done);

        if !self.ready_settled.replace(true) {
            let ready = self.ready.root(cx);
            ready.reject_native(cx, &reason);
        }
        if !self.finished_settled.replace(true) {
            let finished = self.finished.root(cx);
            finished.reject_native(cx, &reason);
        }
    }

    fn on_update_callback_rejected_error(&self, cx: &mut CurrentRealm, error: Error) {
        if self.callback_done_settled.replace(true) {
            return;
        }
        let update_done = self.update_callback_done.root(cx);
        update_done.reject_error(cx, error.clone());

        self.clear_active_if_self();
        self.skipped.set(true);
        self.animating_done.set(true);
        self.phase.set(ViewTransitionPhase::Done);

        if !self.ready_settled.replace(true) {
            let ready = self.ready.root(cx);
            ready.reject_error(cx, error.clone());
        }
        if !self.finished_settled.replace(true) {
            let finished = self.finished.root(cx);
            finished.reject_error(cx, error);
        }
    }

    fn complete_animation(&self, cx: &mut CurrentRealm) {
        self.animating_done.set(true);
        self.maybe_finish(cx);
    }

    fn on_wait_until_settled(&self, cx: &mut CurrentRealm) {
        let pending = self.wait_until_pending.get();
        if pending > 0 {
            self.wait_until_pending.set(pending - 1);
        }
        self.maybe_finish(cx);
    }

    fn maybe_finish(&self, cx: &mut CurrentRealm) {
        if !self.callback_done_settled.get() ||
            !self.animating_done.get() ||
            self.wait_until_pending.get() > 0
        {
            return;
        }
        self.clear_active_if_self();
        self.phase.set(ViewTransitionPhase::Done);
        if !self.finished_settled.replace(true) {
            let finished = self.finished.root(cx);
            finished.resolve_native(cx, &());
        }
    }

    pub(crate) fn skip_with_error(&self, cx: &mut JSContext, error: Error) {
        self.clear_active_if_self();
        if self.phase.get() == ViewTransitionPhase::Done {
            return;
        }
        self.skipped.set(true);
        if !self.ready_settled.replace(true) {
            let ready = self.ready.root(cx);
            ready.reject_error(cx, error);
        }
        self.animating_done.set(true);
        if self.callback_done_settled.get() {
            let mut realm = enter_auto_realm(cx, &*self.global());
            let mut realm = realm.current_realm();
            self.maybe_finish(&mut realm);
        }
    }
}

impl ViewTransitionMethods<crate::DomTypeHolder> for ViewTransition {
    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-updatecallbackdone>
    fn UpdateCallbackDone(&self, cx: &mut JSContext) -> RootedPromise {
        self.update_callback_done.root(cx)
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-ready>
    fn Ready(&self, cx: &mut JSContext) -> RootedPromise {
        self.ready.root(cx)
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-finished>
    fn Finished(&self, cx: &mut JSContext) -> RootedPromise {
        self.finished.root(cx)
    }

    /// <https://drafts.csswg.org/css-view-transitions-1/#dom-viewtransition-skiptransition>
    fn SkipTransition(&self, cx: &mut JSContext) {
        self.skip_with_error(cx, Error::Abort(None));
    }

    /// <https://drafts.csswg.org/css-view-transitions-2/#dom-viewtransition-types>
    fn Types(&self) -> DomRoot<ViewTransitionTypeSet> {
        DomRoot::from_ref(&self.types)
    }

    /// <https://drafts.csswg.org/css-view-transitions-2/#dom-viewtransition-transitionroot>
    fn GetTransitionRoot(&self) -> Option<DomRoot<Element>> {
        self.transition_root
            .get()
            .or_else(|| self.document.GetDocumentElement())
    }

    /// <https://drafts.csswg.org/css-view-transitions-2/#dom-viewtransition-waituntil>
    fn WaitUntil(&self, cx: &mut JSContext, promise: &Promise) {
        if self.phase.get() == ViewTransitionPhase::Done {
            return;
        }
        self.wait_until_pending
            .set(self.wait_until_pending.get().saturating_add(1));
        let global = self.global();
        let mut realm = enter_auto_realm(cx, &*global);
        let mut realm = realm.current_realm();
        let handler = PromiseNativeHandler::new(
            &mut realm,
            &global,
            Some(Box::new(WaitUntilSettledHandler {
                transition: Dom::from_ref(self),
            })),
            Some(Box::new(WaitUntilSettledHandler {
                transition: Dom::from_ref(self),
            })),
        );
        promise.append_native_handler(&mut realm, &handler);
    }
}

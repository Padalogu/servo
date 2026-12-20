/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::cell::Cell;

use dom_struct::dom_struct;
use embedder_traits::AllowOrDeny;
use js::context::JSContext;
use js::realm::CurrentRealm;
use script_bindings::codegen::GenericBindings::PermissionStatusBinding::{
    PermissionName, PermissionState,
};
use script_bindings::reflector::{Reflector, reflect_dom_object};
use servo_base::generic_channel::GenericCallback;
use servo_constellation_traits::ScriptToConstellationMessage;

use crate::conversions::Convert;
use crate::dom::bindings::codegen::Bindings::DocumentBinding::{
    DocumentMethods, DocumentVisibilityState,
};
use crate::dom::bindings::codegen::Bindings::WakeLockBinding::{WakeLockMethods, WakeLockType};
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::Error;
use crate::dom::bindings::refcounted::{Trusted, TrustedPromise};
use crate::dom::bindings::reflector::DomGlobal;
use crate::dom::bindings::root::DomRoot;
use crate::dom::globalscope::GlobalScope;
use crate::dom::permissions::{
    AsyncPermissionRequest, record_permission_request_result, request_permission_to_use_async,
};
use crate::dom::promise::{Promise, RootedPromise};
use crate::dom::wakelock::wakelocksentinel::WakeLockSentinel;

/// <https://w3c.github.io/screen-wake-lock/#the-wakelock-interface>
#[dom_struct]
pub(crate) struct WakeLock {
    reflector_: Reflector,
    type_: Cell<WakeLockType>,
}

impl WakeLock {
    pub(crate) fn new_inherited() -> Self {
        Self {
            reflector_: Reflector::new(),
            type_: Cell::new(WakeLockType::Screen),
        }
    }

    pub(crate) fn new(cx: &mut js::context::JSContext, global: &GlobalScope) -> DomRoot<Self> {
        reflect_dom_object(cx, Box::new(Self::new_inherited()), global)
    }

    fn finish_request(
        &self,
        cx: &mut JSContext,
        state: PermissionState,
        lock_type: WakeLockType,
        promise: &Promise,
    ) {
        if state != PermissionState::Granted {
            promise.reject_error(
                cx,
                Error::NotAllowed(Some(
                    "Failed to execute 'request' on 'WakeLock': Permission denied.".to_string(),
                )),
            );
            return;
        }

        let global = self.global();
        let document = global.as_window().Document();
        // Re-check active/visibility/feature-policy after async permission resolution (Step 7).
        if !document.is_fully_active() ||
            document.VisibilityState() == DocumentVisibilityState::Hidden ||
            !document.allowed_to_use_feature(PermissionName::Screen_wake_lock)
        {
            promise.reject_error(
                cx,
                Error::NotAllowed(Some(
                    "Failed to execute 'request' on 'WakeLock': The requesting page is not active or visible."
                        .to_string(),
                )),
            );
            return;
        }

        global
            .as_window()
            .send_to_constellation(ScriptToConstellationMessage::AcquireWakeLock(
                lock_type.convert(),
            ));

        let sentinel = WakeLockSentinel::new(cx, &global, lock_type);
        document.register_wake_lock(&sentinel);
        promise.resolve_native(cx, &sentinel);
    }
}

impl WakeLockMethods<crate::DomTypeHolder> for WakeLock {
    /// <https://w3c.github.io/screen-wake-lock/#the-request-method>
    fn Request(&self, cx: &mut CurrentRealm, type_: WakeLockType) -> RootedPromise {
        let global = GlobalScope::from_current_realm(cx);
        let promise = Promise::new_in_realm(cx);

        // Step 1. Let document be this's relevant global object's associated Document.
        let document = global.as_window().Document();

        // Step 2. If document is not allowed to use the "screen-wake-lock" policy-controlled feature,
        // reject with NotAllowedError.
        if !document.allowed_to_use_feature(PermissionName::Screen_wake_lock) {
            promise.reject_error(
                cx,
                Error::NotAllowed(Some(
                    "Failed to execute 'request' on 'WakeLock': Access to the feature \"screen-wake-lock\" is disallowed by permissions policy."
                        .to_string(),
                )),
            );
            return promise;
        }

        // Step 3. If document is not fully active, reject with NotAllowedError.
        if !document.is_fully_active() {
            promise.reject_error(cx, Error::NotAllowed(Some(
                        "Failed to execute 'request' on 'WakeLock': The requesting page is not fully active."
                        .to_string())));
            return promise;
        }

        // Step 4. If document's visibility state is "hidden", reject with NotAllowedError.
        if document.VisibilityState() == DocumentVisibilityState::Hidden {
            promise.reject_error(cx, Error::NotAllowed(Some(
                        "Failed to execute 'request' on 'WakeLock': The requesting page is not visible."
                        .to_string()
                        )));
            return promise;
        }

        // Step 5. Obtain permission for "screen-wake-lock".
        // <https://w3c.github.io/screen-wake-lock/#dfn-obtain-permission>
        self.type_.set(type_);
        let this = Trusted::new(self);
        let mut trusted_promise: Option<TrustedPromise> = Some(TrustedPromise::from(&promise));
        let task_source = global
            .task_manager()
            .dom_manipulation_task_source()
            .to_sendable();
        let callback = GenericCallback::new(move |response: Result<AllowOrDeny, _>| {
            let Some(trusted_promise) = trusted_promise.take() else {
                return;
            };
            let this = this.clone();
            task_source.queue(task!(wakelock_permission_response: move |cx| {
                let this = this.root();
                let promise = trusted_promise.root(cx);
                let state = match response {
                    Ok(response) => record_permission_request_result(
                        PermissionName::Screen_wake_lock,
                        &this.global(),
                        response,
                    ),
                    Err(_) => PermissionState::Denied,
                };
                this.finish_request(cx, state, type_, &promise);
            }));
        })
        .expect("Could not create wake lock permission callback");

        match request_permission_to_use_async(PermissionName::Screen_wake_lock, &global, callback) {
            AsyncPermissionRequest::Settled(state) => {
                self.finish_request(cx, state, type_, &promise);
            },
            AsyncPermissionRequest::Prompting => {},
        }

        promise
    }
}

impl Convert<embedder_traits::WakeLockType> for WakeLockType {
    fn convert(self) -> embedder_traits::WakeLockType {
        match self {
            WakeLockType::Screen => embedder_traits::WakeLockType::Screen,
        }
    }
}

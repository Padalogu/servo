/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::CStr;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use bitflags::bitflags;
use content_security_policy::sandboxing_directive::SandboxingFlagSet;
use js::context::JSContext;
use js::gc::Handle;
use js::jsapi::{
    ExceptionStackBehavior, HadFrontendErrors, Heap, InstantiateOptions, JSObject, JSScript,
    ModuleErrorBehaviour, SetScriptPrivate,
};
use js::jsval::{JSVal, PrivateValue, UndefinedValue};
use js::offthread::CompilationResult;
use js::panic::maybe_resume_unwind;
use js::rust::wrappers2::{
    Compile1, CompileGlobalScriptToStencil, ConvertFrontendErrorsToRuntimeErrors,
    InstantiateGlobalStencil, JS_ClearPendingException, JS_ExecuteScript, JS_GetScriptPrivate,
    ModuleEvaluate, ThrowOnModuleEvaluationFailure,
};
use js::rust::{
    CompileOptionsWrapper, HandleValue, MutableHandleValue, Stencil, transform_str_to_source_text,
};
use script_bindings::cformat;
use script_bindings::js::{JS_IsExceptionPending, JS_SetPendingException};
use script_bindings::settings_stack::run_a_script;
use script_bindings::trace::RootedTraceableBox;
use servo_url::ServoUrl;

use crate::DomTypeHolder;
use crate::dom::bindings::codegen::Bindings::WindowBinding::WindowMethods;
use crate::dom::bindings::error::{Error, ErrorInfo, ErrorResult, report_pending_exception};
use crate::dom::bindings::inheritance::Castable;
use crate::dom::globalscope::GlobalScope;
use crate::dom::window::Window;
use crate::realms::enter_auto_realm;
use crate::scripting::fetching_options::{BaseScript, ScriptFetchOptions};
use crate::scripting::script_module::{ModuleTree, RethrowError};
use crate::unminify::{ScriptSource, unminify_js};

/// Minimum classic script source length (32 KiB) eligible for in-memory Stencil caching.
const STENCIL_CACHE_MIN_SOURCE_BYTES: usize = 32 * 1024;
/// Maximum estimated memory budget (16 MiB) for the per-ScriptThread in-memory Stencil LRU cache.
const STENCIL_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;

#[derive(Clone, Eq, Hash, PartialEq)]
struct StencilCacheKey {
    url: String,
    source_len: usize,
    hash_a: u64,
    hash_b: u64,
    options_bits: u8,
    line_number: u32,
}

impl StencilCacheKey {
    fn new(url: &ServoUrl, source: &str, options: ScriptOptions, line_number: u32) -> Self {
        let mut h1 = std::collections::hash_map::DefaultHasher::new();
        source.hash(&mut h1);
        let hash_a = h1.finish();

        // Secondary independent FNV-1a 64-bit hash to minimize collision probability.
        let mut hash_b: u64 = 0xcbf29ce484222325;
        for &b in source.as_bytes() {
            hash_b ^= u64::from(b);
            hash_b = hash_b.wrapping_mul(0x100000001b3);
        }

        Self {
            url: url.as_str().to_owned(),
            source_len: source.len(),
            hash_a,
            hash_b,
            options_bits: options.bits(),
            line_number,
        }
    }
}

struct CachedStencilEntry {
    stencil: Stencil,
    estimated_bytes: usize,
    last_used_seq: u64,
}

#[derive(Default)]
struct StencilLruCache {
    entries: HashMap<StencilCacheKey, CachedStencilEntry>,
    total_bytes: usize,
    seq: u64,
}

impl StencilLruCache {
    fn get_ptr(&mut self, key: &StencilCacheKey) -> Option<*mut js::jsapi::Stencil> {
        let entry = self.entries.get_mut(key)?;
        self.seq = self.seq.wrapping_add(1);
        entry.last_used_seq = self.seq;
        Some(*entry.stencil)
    }

    fn insert(&mut self, key: StencilCacheKey, stencil: Stencil, estimated_bytes: usize) {
        if estimated_bytes > STENCIL_CACHE_MAX_BYTES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.estimated_bytes);
        }
        while self.total_bytes.saturating_add(estimated_bytes) > STENCIL_CACHE_MAX_BYTES {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used_seq)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(removed) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.estimated_bytes);
            }
        }
        self.seq = self.seq.wrapping_add(1);
        let seq = self.seq;
        self.total_bytes = self.total_bytes.saturating_add(estimated_bytes);
        self.entries.insert(
            key,
            CachedStencilEntry {
                stencil,
                estimated_bytes,
                last_used_seq: seq,
            },
        );
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

thread_local! {
    static CLASSIC_STENCIL_CACHE: RefCell<StencilLruCache> = RefCell::new(StencilLruCache::default());
}

/// Releases all cached SpiderMonkey `Stencil` entries on the current thread before
/// the thread's `JSRuntime` is torn down.
pub(crate) fn clear_stencil_cache() {
    CLASSIC_STENCIL_CACHE.with(|cache| cache.borrow_mut().clear());
}

#[expect(unsafe_code)]
fn instantiate_options_from_compile_options(
    compile_options: &CompileOptionsWrapper,
) -> InstantiateOptions {
    let options = unsafe { &*compile_options.ptr };
    InstantiateOptions {
        skipFilenameValidation: options._base.skipFilenameValidation_,
        hideScriptFromDebugger: options._base.hideScriptFromDebugger_,
        deferDebugMetadata: options._base.deferDebugMetadata_,
        eagerDelazificationStrategy_: options._base.eagerDelazificationStrategy_,
        eagerBaselineStrategy_: options._base.eagerBaselineStrategy_,
    }
}

/// Options that were used when creating a script.
#[derive(Clone, Copy, JSTraceable, MallocSizeOf)]
pub(crate) struct ScriptOptions(u8);

bitflags! {
    impl ScriptOptions: u8 {
        /// <https://html.spec.whatwg.org/multipage/#muted-errors>
        const MutedErrors = 1 << 0;
        /// Whether or not this script was compiled to return a value.
        const ReturnsAValue = 1 << 1;
        /// Whether or not this script was external.
        const External = 1 << 2;
    }
}

/// <https://html.spec.whatwg.org/multipage/#classic-script>
#[derive(JSTraceable, MallocSizeOf)]
#[cfg_attr(crown, crown::unrooted_must_root_lint::must_root)]
pub(crate) struct ClassicScript {
    #[ignore_malloc_size_of = "mozjs"]
    /// <https://html.spec.whatwg.org/multipage/#concept-script-record>
    record: Option<Heap<*mut JSScript>>,
    #[ignore_malloc_size_of = "mozjs"]
    /// <https://html.spec.whatwg.org/multipage/#concept-script-error-to-rethrow>
    /// For classic scripts the error to rethrow is always the parse error
    error_to_rethrow: Option<Heap<JSVal>>,
    /// The options that were used when compiling this script.
    options: ScriptOptions,
}

impl ClassicScript {
    #[expect(unsafe_code)]
    fn record<'a>(&'a self) -> Option<Handle<'a, *mut JSScript>> {
        self.record
            .as_ref()
            .map(|value| unsafe { Handle::from_raw(value.handle()) })
    }

    #[expect(unsafe_code)]
    fn error_to_rethrow<'a>(&'a self) -> Option<HandleValue<'a>> {
        self.error_to_rethrow
            .as_ref()
            .map(|value| unsafe { Handle::from_raw(value.handle()) })
    }

    pub(crate) fn has_rethrow_error(&self) -> bool {
        self.error_to_rethrow.is_some()
    }

    #[expect(unsafe_code)]
    pub(crate) fn from_stencil(
        cx: &mut JSContext,
        compilation_result: CompilationResult,
        url: ServoUrl,
        script_options: ScriptOptions,
        fetch_options: ScriptFetchOptions,
    ) -> RootedTraceableBox<ClassicScript> {
        let mut classic_script = RootedTraceableBox::new(ClassicScript {
            record: None,
            error_to_rethrow: None,
            options: script_options,
        });

        let CompilationResult {
            stencil,
            mut storage,
            fc,
            compile_options,
        } = compilation_result;

        match stencil {
            Some(stencil) => {
                debug_assert!(!stencil.is_null());
                let instantiate_options = (&compile_options).into();

                rooted!(&in(cx) let script = unsafe { InstantiateGlobalStencil(
                    cx,
                    &instantiate_options,
                    *stencil,
                    storage.as_mut_ptr(),
                )});
                maybe_associate_with_script(cx, script.handle(), url, fetch_options);

                classic_script.record = Some(Heap::default());
                classic_script.record.as_ref().unwrap().set(script.get());
            },
            None => {
                debug_assert!(unsafe { HadFrontendErrors(*fc) });

                let options = compile_options.read_only();
                unsafe { ConvertFrontendErrorsToRuntimeErrors(cx, *fc, options) };

                let error = RethrowError::from_pending_exception(cx);

                classic_script.error_to_rethrow = Some(Heap::default());
                classic_script
                    .error_to_rethrow
                    .as_ref()
                    .unwrap()
                    .set(error.handle().get());
            },
        }

        classic_script
    }
}

pub(crate) enum RethrowErrors {
    Yes,
    No,
}

impl GlobalScope {
    /// <https://html.spec.whatwg.org/multipage/#creating-a-classic-script>
    #[expect(clippy::too_many_arguments)]
    #[expect(unsafe_code)]
    pub(crate) fn create_a_classic_script(
        &self,
        cx: &mut JSContext,
        source: Cow<'_, str>,
        url: ServoUrl,
        options: ScriptOptions,
        fetch_options: ScriptFetchOptions,
        introduction_type: Option<&'static CStr>,
        line_number: u32,
    ) -> RootedTraceableBox<ClassicScript> {
        let mut script_source = ScriptSource {
            source,
            external: options.contains(ScriptOptions::External),
            url: &url,
        };
        if let Some(unminified_js_dir) = self.unminified_js_dir() {
            unminify_js(&mut script_source, unminified_js_dir);
        }
        let mut source = transform_str_to_source_text(&script_source.source);

        // TODO Step 1. If mutedErrors is true, then set baseURL to about:blank.

        // TODO Step 2. If scripting is disabled for settings, then set source to the empty string.

        // Step 3. Let script be a new classic script that this algorithm will subsequently initialize.
        // Step 7. Set script's muted errors to mutedErrors.
        // Step 8. Set script's parse error and error to rethrow to null.
        let mut script = RootedTraceableBox::new(ClassicScript {
            record: None,
            error_to_rethrow: None,
            options,
        });

        // TODO Step 4. Set script's settings object to settings.

        // TODO Step 9. Record classic script creation time given script and sourceURLForWindowScripts.

        let mut compilation_options =
            fill_compile_options(cx, url.as_str(), options, introduction_type, line_number);

        // Step 10. Let result be ParseScript(source, settings's realm, script).
        // For larger classic scripts (>= 32 KiB), reuse compiled SpiderMonkey Stencils
        // across reloads/same-process navigations via a bounded in-memory LRU cache (<= 16 MiB).
        let use_stencil_cache = script_source.source.len() >= STENCIL_CACHE_MIN_SOURCE_BYTES &&
            !options.contains(ScriptOptions::ReturnsAValue);
        rooted!(&in(cx) let result = if use_stencil_cache {
            compilation_options.set_is_run_once(false);
            let instantiate_options = instantiate_options_from_compile_options(&compilation_options);
            let cache_key = StencilCacheKey::new(&url, &script_source.source, options, line_number);
            let cached_ptr = CLASSIC_STENCIL_CACHE.with(|cache| cache.borrow_mut().get_ptr(&cache_key));
            if let Some(stencil_ptr) = cached_ptr {
                unsafe {
                    InstantiateGlobalStencil(
                        cx,
                        &instantiate_options,
                        stencil_ptr,
                        std::ptr::null_mut(),
                    )
                }
            } else {
                let raw_stencil = unsafe {
                    CompileGlobalScriptToStencil(cx, compilation_options.ptr, &mut source)
                };
                let stencil = unsafe { Stencil::from_raw(raw_stencil) };
                if stencil.is_null() {
                    std::ptr::null_mut()
                } else {
                    let compiled = unsafe {
                        InstantiateGlobalStencil(
                            cx,
                            &instantiate_options,
                            *stencil,
                            std::ptr::null_mut(),
                        )
                    };
                    if !compiled.is_null() {
                        let estimated_bytes = script_source.source.len().saturating_mul(2);
                        CLASSIC_STENCIL_CACHE.with(|cache| {
                            cache.borrow_mut().insert(cache_key, stencil, estimated_bytes);
                        });
                    }
                    compiled
                }
            }
        } else {
            unsafe { Compile1(cx, compilation_options.ptr, &mut source) }
        });

        // Step 11. If result is a list of errors, then:
        if result.is_null() {
            let error = RethrowError::from_pending_exception(cx);

            // Step 11.1. Set script's parse error and its error to rethrow to result[0].
            script.error_to_rethrow = Some(Heap::default());
            script
                .error_to_rethrow
                .as_ref()
                .unwrap()
                .set(error.handle().get());

            // Step 11.2. Return script.
            return script;
        }

        // Step 5. Set script's base URL to baseURL.
        // Step 6. Set script's fetch options to options.
        maybe_associate_with_script(cx, result.handle(), url, fetch_options);

        // Step 12. Set script's record to result.
        script.record = Some(Heap::default());
        script.record.as_ref().unwrap().set(result.get());

        // Step 13. Return script.
        script
    }

    /// <https://html.spec.whatwg.org/multipage/#run-a-classic-script>
    #[expect(unsafe_code)]
    pub(crate) fn run_a_classic_script(
        &self,
        cx: &mut JSContext,
        script: RootedTraceableBox<ClassicScript>,
        rethrow_errors: RethrowErrors,
        return_value: Option<MutableHandleValue>,
    ) -> ErrorResult {
        assert_eq!(
            return_value.is_some(),
            script.options.contains(ScriptOptions::ReturnsAValue),
            "Classic script returns a value option does not match `return_value` argument"
        );

        // TODO Step 1. Let settings be the settings object of script.

        // Step 2. Check if we can run script with settings. If this returns "do not run", then
        // return NormalCompletion(empty).
        if !self.can_run_script() {
            return Ok(());
        }

        // TODO Step 3. Record classic script execution start time given script.

        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();

        // Step 4. Prepare to run script given settings.
        // Once dropped this will run "Step 9. Clean up after running script" steps
        run_a_script::<DomTypeHolder, _, _>(cx, self, |cx| {
            // Step 5. Let evaluationStatus be null.
            let mut result = false;

            // Step 6. If script's error to rethrow is not null, then set evaluationStatus
            // to ThrowCompletion(script's error to rethrow).
            if let Some(error) = script.error_to_rethrow() {
                JS_SetPendingException(cx, error, ExceptionStackBehavior::Capture);
            } else if let Some(record) = script.record() {
                // Step 7. Otherwise, set evaluationStatus to ScriptEvaluation(script's record).
                rooted!(&in(cx) let mut fallback_value = UndefinedValue());
                let return_value = return_value.unwrap_or_else(|| fallback_value.handle_mut());
                result = unsafe { JS_ExecuteScript(cx, record, return_value) };
            }

            // Step 8. If evaluationStatus is an abrupt completion, then:
            if JS_IsExceptionPending(cx) {
                warn!("Error evaluating script");

                match (
                    rethrow_errors,
                    script.options.contains(ScriptOptions::MutedErrors),
                ) {
                    (RethrowErrors::Yes, false) => {
                        // Step 8.1. If rethrow errors is true and script's muted errors is false, then:
                        // Rethrow evaluationStatus.[[Value]].
                        return Err(Error::JSFailed);
                    },
                    (RethrowErrors::Yes, true) => {
                        // Step 8.2. If rethrow errors is true and script's muted errors is true, then:
                        unsafe { JS_ClearPendingException(cx) };
                        // Throw a "NetworkError" DOMException.
                        return Err(Error::Network(None));
                    },
                    // Step 8.3. Otherwise, rethrow errors is false. Perform the following steps:
                    // Report an exception given by evaluationStatus.[[Value]] for script's
                    // settings object's global object.
                    (RethrowErrors::No, false) => {
                        report_pending_exception(cx);
                        return Err(Error::JSFailed);
                    },
                    (RethrowErrors::No, true) => {
                        unsafe { JS_ClearPendingException(cx) };
                        self.report_an_error(
                            cx,
                            ErrorInfo {
                                message: String::from("Script error."),
                                ..Default::default()
                            },
                            HandleValue::null(),
                        );
                        return Err(Error::JSFailed);
                    },
                }
            }

            maybe_resume_unwind();

            // Step 10. If evaluationStatus is a normal completion, then return evaluationStatus.
            if result {
                return Ok(());
            }

            // Step 11. If we've reached this point, evaluationStatus was left as null because the script
            // was aborted prematurely during evaluation. Return ThrowCompletion(a new QuotaExceededError).
            Err(Error::QuotaExceeded {
                quota: None,
                requested: None,
            })
        })
    }

    /// <https://html.spec.whatwg.org/multipage/#run-a-module-script>
    #[expect(unsafe_code)]
    pub(crate) fn run_a_module_script(
        &self,
        cx: &mut JSContext,
        module_tree: RootedTraceableBox<Rc<ModuleTree>>,
        rethrow_errors: bool,
    ) {
        // Step 1. Let settings be the settings object of script.
        // NOTE(pylbrecht): "settings" is `self` here.

        // Step 2. Check if we can run script with settings. If this returns "do not run", then
        // return a promise resolved with undefined.
        if !self.can_run_script() {
            return;
        }

        // Step 3. Record module script execution start time given script.
        // TODO

        let mut realm = enter_auto_realm(cx, self);
        let cx = &mut realm.current_realm();

        // Step 4. Prepare to run script given settings.
        run_a_script::<DomTypeHolder, _, _>(cx, self, |cx| {
            // Step 6. If script's error to rethrow is not null, then set evaluationPromise to a
            // promise rejected with script's error to rethrow.
            if let Some(exception) = module_tree.rethrow_error() {
                JS_SetPendingException(cx, exception.handle(), ExceptionStackBehavior::Capture);
                report_pending_exception(cx);
                return;
            }

            // Step 7.1. Otherwise: Let record be script's record.
            let record = module_tree.record().unwrap();

            // Step 7.2. Set evaluationPromise to record.Evaluate().
            rooted!(&in(cx) let mut rval = UndefinedValue());
            let ok = unsafe { ModuleEvaluate(cx, record.handle(), rval.handle_mut()) };
            assert!(ok, "module evaluation failed");

            rooted!(&in(cx) let mut evaluation_promise = std::ptr::null_mut::<JSObject>());
            if rval.is_object() {
                evaluation_promise.set(rval.to_object());
            }

            // Step 8. If preventErrorReporting is false, then upon rejection of evaluationPromise
            // with reason, report an exception given by reason for script's settings object's
            // global object.
            let error_behaviour = if rethrow_errors {
                ModuleErrorBehaviour::ThrowModuleErrorsSync
            } else {
                ModuleErrorBehaviour::ReportModuleErrorsAsync
            };
            let throw_result = unsafe {
                ThrowOnModuleEvaluationFailure(
                    cx,
                    evaluation_promise.handle(),
                    error_behaviour,
                )
            };

            if !throw_result {
                report_pending_exception(cx);
            }
        });
    }

    /// <https://html.spec.whatwg.org/multipage/#check-if-we-can-run-script>
    pub(crate) fn can_run_script(&self) -> bool {
        // Step 1 If the global object specified by settings is a Window object
        // whose Document object is not fully active, then return "do not run".
        //
        // Step 2 If scripting is disabled for settings, then return "do not run".
        //
        // An user agent can also disable scripting
        //
        // Either settings's global object is not a Window object,
        // or settings's global object's associated Document's active sandboxing flag set
        // does not have its sandboxed scripts browsing context flag set.
        if let Some(window) = self.downcast::<Window>() {
            let doc = window.Document();
            doc.is_fully_active() &&
                !doc.has_active_sandboxing_flag(
                    SandboxingFlagSet::SANDBOXED_SCRIPTS_BROWSING_CONTEXT_FLAG,
                )
        } else {
            true
        }
    }
}

pub(crate) fn fill_compile_options(
    cx: &mut JSContext,
    filename: &str,
    script_options: ScriptOptions,
    introduction_type: Option<&'static CStr>,
    line_number: u32,
) -> CompileOptionsWrapper {
    // TODO: pass filename as CString to avoid allocation
    // See https://github.com/servo/servo/issues/42126
    let mut options = CompileOptionsWrapper::new(cx, cformat!("{filename}"), line_number);
    if let Some(introduction_type) = introduction_type {
        options.set_introduction_type(introduction_type);
    }

    // https://searchfox.org/firefox-main/rev/46fa95cd7f10222996ec267947ab94c5107b1475/js/public/CompileOptions.h#284
    options.set_muted_errors(script_options.contains(ScriptOptions::MutedErrors));

    // https://searchfox.org/firefox-main/rev/46fa95cd7f10222996ec267947ab94c5107b1475/js/public/CompileOptions.h#518
    options.set_is_run_once(true);
    options.set_no_script_rval(!script_options.contains(ScriptOptions::ReturnsAValue));

    options
}

#[expect(unsafe_code)]
pub(crate) fn maybe_associate_with_script(
    cx: &JSContext,
    script: Handle<*mut JSScript>,
    url: ServoUrl,
    fetch_options: ScriptFetchOptions,
) {
    rooted!(&in(cx) let mut script_private = UndefinedValue());
    unsafe { JS_GetScriptPrivate(script.get(), script_private.handle_mut()) };

    // When `ScriptPrivate` for the compiled script is undefined,
    // we need to set it so that it can be used in dynamic import context.
    if script_private.is_undefined() {
        let module_script_data = Rc::new(BaseScript::new(url, fetch_options));

        unsafe {
            SetScriptPrivate(
                script.get(),
                &PrivateValue(Rc::into_raw(module_script_data) as *const _),
            );
        }
    }
}

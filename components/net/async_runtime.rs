/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */
use std::sync::RwLock;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use futures::Future;
use log::warn;
use net_traits::AsyncRuntime;
use tokio::runtime::{Builder, Handle, Runtime};

static NEXT_RUNTIME_GENERATION: AtomicU64 = AtomicU64::new(1);

/// The actual runtime,
/// to be used as part of shut-down.
pub struct AsyncRuntimeHolder {
    generation: u64,
    runtime: Option<Runtime>,
}

impl AsyncRuntimeHolder {
    pub(crate) fn new(generation: u64, runtime: Runtime) -> Self {
        Self {
            generation,
            runtime: Some(runtime),
        }
    }

    fn clear_global_handle_if_current(&self) {
        let mut guard = ASYNC_RUNTIME_HANDLE
            .write()
            .unwrap_or_else(|e| e.into_inner());
        if guard
            .as_ref()
            .is_some_and(|(current_gen, _)| *current_gen == self.generation)
        {
            *guard = None;
        }
    }
}

impl AsyncRuntime for AsyncRuntimeHolder {
    fn shutdown(&mut self) {
        self.clear_global_handle_if_current();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(Duration::from_millis(100));
        }
    }
}

impl Drop for AsyncRuntimeHolder {
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            self.clear_global_handle_if_current();
            runtime.shutdown_timeout(Duration::from_millis(100));
        }
    }
}

/// A shared handle to the active Tokio runtime, replaced cleanly across
/// idle engine teardown and re-initialization cycles.
static ASYNC_RUNTIME_HANDLE: RwLock<Option<(u64, Handle)>> = RwLock::new(None);

fn current_runtime_handle() -> Option<Handle> {
    ASYNC_RUNTIME_HANDLE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .map(|(_, handle)| handle.clone())
}

pub fn init_async_runtime() -> Box<dyn AsyncRuntime> {
    // Initialize a tokio runtime.
    let runtime = Builder::new_multi_thread()
        .thread_name_fn(|| {
            static ATOMIC_ID: AtomicUsize = AtomicUsize::new(0);
            let id = ATOMIC_ID.fetch_add(1, Ordering::Relaxed);
            format!("tokio-runtime-{}", id)
        })
        .worker_threads(
            thread::available_parallelism()
                .map(|i| i.get())
                .unwrap_or(servo_config::pref!(thread_pool_fallback_workers) as usize)
                .min(servo_config::pref!(thread_pool_async_runtime_workers_max).max(1) as usize),
        )
        .enable_io()
        .enable_time()
        .build()
        .expect("Unable to build tokio-runtime runtime");

    let generation = NEXT_RUNTIME_GENERATION.fetch_add(1, Ordering::AcqRel);

    // Make the runtime available to users inside this crate.
    {
        let mut guard = ASYNC_RUNTIME_HANDLE
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = Some((generation, runtime.handle().clone()));
    }

    // Return an async runtime for use in shutdown.
    Box::new(AsyncRuntimeHolder::new(generation, runtime))
}

pub fn async_runtime_initialized() -> bool {
    ASYNC_RUNTIME_HANDLE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .is_some()
}

/// Spawn a task using the handle to the runtime.
pub fn spawn_task<F>(task: F)
where
    F: Future + 'static + std::marker::Send,
    F::Output: Send + 'static,
{
    if let Some(handle) = current_runtime_handle() {
        handle.spawn(task);
    } else {
        warn!("Dropping async task spawned while Tokio async runtime is shut down");
    }
}

/// Spawn a blocking task using the handle to the runtime.
pub fn spawn_blocking_task<F>(task: F) -> F::Output
where
    F: Future,
{
    let handle =
        current_runtime_handle().expect("Runtime handle should be initialized on start-up");
    handle.block_on(task)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn async_runtime_can_shutdown_and_reinitialize() {
        let mut rt1 = init_async_runtime();
        assert!(async_runtime_initialized());
        let val1 = spawn_blocking_task(async { 41 + 1 });
        assert_eq!(val1, 42);
        rt1.shutdown();
        assert!(!async_runtime_initialized());

        let mut rt2 = init_async_runtime();
        assert!(async_runtime_initialized());
        let val2 = spawn_blocking_task(async { 99 + 1 });
        assert_eq!(val2, 100);
        rt2.shutdown();
        assert!(!async_runtime_initialized());
    }
}

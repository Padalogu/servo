/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process::{Child, ExitStatus};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Select};
use ipc_channel::ipc::IpcSender;
use log::{debug, warn};
use profile_traits::mem::{ProfilerChan, ProfilerMsg};
use servo_base::generic_channel::SendError;
use servo_base::id::ScriptEventLoopId;
use servo_config::{opts, pref, prefs};

use crate::sandboxing::WarmSpareAssignment;

pub enum Process {
    Unsandboxed(Child),
    Sandboxed(u32),
}

impl Process {
    fn pid(&self) -> u32 {
        match self {
            Self::Unsandboxed(child) => child.id(),
            Self::Sandboxed(pid) => *pid,
        }
    }

    fn try_wait(&mut self) -> Option<ExitStatus> {
        match self {
            Self::Unsandboxed(child) => child.try_wait().ok().flatten(),
            Self::Sandboxed(_pid) => None,
        }
    }

    pub(crate) fn kill_and_wait(&mut self) -> Option<ExitStatus> {
        match self {
            Self::Unsandboxed(child) => {
                let _ = child.kill();
                child.wait().ok()
            },
            Self::Sandboxed(_pid) => {
                warn!("kill_and_wait() is not yet implemented for sandboxed processes.");
                None
            },
        }
    }

    fn wait(&mut self) -> Option<ExitStatus> {
        match self {
            Self::Unsandboxed(child) => child.wait().ok(),
            Self::Sandboxed(_pid) => {
                // TODO: use nix::waitpid() on supported platforms.
                warn!("wait() is not yet implemented for sandboxed processes.");
                None
            },
        }
    }
}

type ProcessReceiver = Receiver<Result<(), SendError>>;

struct WarmSpareEntry {
    process: Process,
    assignment_sender: IpcSender<WarmSpareAssignment>,
    handshake: Option<JoinHandle<Result<(), ipc_channel::IpcError>>>,
}

pub(crate) struct ProcessManager {
    processes: Vec<(Process, ProcessReceiver, Option<ScriptEventLoopId>)>,
    warm_spare: Option<WarmSpareEntry>,
    mem_profiler_chan: ProfilerChan,
}

impl ProcessManager {
    pub fn new(mem_profiler_chan: ProfilerChan) -> Self {
        Self {
            processes: vec![],
            warm_spare: None,
            mem_profiler_chan,
        }
    }

    fn finish_warm_spare_handshake(entry: &mut WarmSpareEntry) -> bool {
        let Some(handle) = entry.handshake.take() else {
            return true;
        };
        match handle.join() {
            Ok(Ok(())) => true,
            Ok(Err(err)) => {
                warn!("Warm spare content process IPC handshake failed: {err}");
                false
            },
            Err(_) => {
                warn!("Warm spare handshake thread panicked");
                false
            },
        }
    }

    /// Claim the parked warm spare `--content-process` if it is alive.
    pub fn take_warm_spare(&mut self) -> Option<(Process, IpcSender<WarmSpareAssignment>)> {
        let mut entry = self.warm_spare.take()?;
        if !Self::finish_warm_spare_handshake(&mut entry) {
            let _ = entry.process.kill_and_wait();
            return None;
        }
        if entry.process.try_wait().is_some() {
            debug!(
                "Warm spare content process pid={} already exited before claim",
                entry.process.pid()
            );
            return None;
        }
        debug!(
            "Claiming warm spare content process pid={}",
            entry.process.pid()
        );
        Some((entry.process, entry.assignment_sender))
    }

    /// Pre-warm a single sandboxed spare `--content-process` when enabled.
    ///
    /// The OS child is spawned directly on the long-lived Constellation thread (so Linux
    /// `PR_SET_PDEATHSIG` binds to Constellation, never a short-lived helper thread), while
    /// the blocking `IpcOneShotServer::accept()` handshake runs asynchronously on a helper thread.
    pub fn maybe_spawn_warm_spare(&mut self) {
        if self.warm_spare.is_some() ||
            !opts::get().multiprocess ||
            !pref!(multiprocess_warm_spare_enabled)
        {
            return;
        }
        let cloned_opts = (*opts::get()).clone();
        let cloned_prefs = Box::new(prefs::get().clone());
        let (mut process, assignment_sender, pending_handshake) =
            match crate::sandboxing::spawn_warm_spare_process(cloned_opts, cloned_prefs) {
                Ok(spawned) => spawned,
                Err(err) => {
                    warn!("Could not spawn warm spare content process: {err}");
                    return;
                },
            };
        let pid = process.pid();
        match std::thread::Builder::new()
            .name("WarmSpareHandshake".to_owned())
            .spawn(move || pending_handshake.complete())
        {
            Ok(handle) => {
                debug!("Spawned warm spare content process pid={pid}");
                self.warm_spare = Some(WarmSpareEntry {
                    process,
                    assignment_sender,
                    handshake: Some(handle),
                });
            },
            Err(err) => {
                warn!("Could not spawn WarmSpareHandshake thread for pid={pid}: {err}");
                let _ = process.kill_and_wait();
            },
        }
    }

    /// Synchronously shut down and reap any parked (or mid-handshake) warm spare `--content-process`.
    pub fn reap_warm_spare(&mut self) {
        let Some(mut entry) = self.warm_spare.take() else {
            return;
        };
        let pid = entry.process.pid();
        let handshake_ok = Self::finish_warm_spare_handshake(&mut entry);
        if handshake_ok {
            let _ = entry.assignment_sender.send(WarmSpareAssignment::Shutdown);
        }
        drop(entry.assignment_sender);

        let deadline = Instant::now() + Duration::from_millis(200);
        while entry.process.try_wait().is_none() {
            if Instant::now() >= deadline {
                debug!("Force-terminating slow warm spare content process pid={pid}");
                let _ = entry.process.kill_and_wait();
                return;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        debug!("Reaped warm spare content process pid={pid}");
    }

    pub fn add(
        &mut self,
        receiver: ProcessReceiver,
        process: Process,
        event_loop_id: Option<ScriptEventLoopId>,
    ) {
        debug!("Adding process pid={}", process.pid());
        self.processes.push((process, receiver, event_loop_id));
    }

    /// Returns the OS process ID (PID) hosting `id`, if a live content process owns that event loop.
    pub fn pid_for_event_loop(&self, id: ScriptEventLoopId) -> Option<u32> {
        self.processes.iter().find_map(|(process, _, event_loop_id)| {
            (*event_loop_id == Some(id)).then(|| process.pid())
        })
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for (_, receiver, _) in &self.processes {
            select.recv(receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        let (_, receiver, _) = &self.processes[index];
        receiver
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn remove(&mut self, index: usize) -> (Option<ScriptEventLoopId>, u32, Option<ExitStatus>) {
        let (mut process, _, event_loop_id) = self.processes.swap_remove(index);
        let pid = process.pid();
        debug!("Removing process pid={pid}");
        // Unregister this process system memory profiler
        let _ = self
            .mem_profiler_chan
            .0
            .send(ProfilerMsg::UnregisterReporter(format!(
                "system-content-{pid}"
            )));
        let exit_status = process.wait();
        (event_loop_id, pid, exit_status)
    }

    /// Wait up to `timeout` for all remaining child processes to exit cleanly, then force-kill
    /// and reap any stragglers so no zombie `--content-process` children survive shutdown.
    pub fn shutdown_and_reap(&mut self, timeout: Duration) {
        self.reap_warm_spare();
        if self.processes.is_empty() {
            return;
        }
        let mut remaining = std::mem::take(&mut self.processes);
        let deadline = Instant::now() + timeout;

        loop {
            remaining.retain_mut(|(process, _receiver, _)| {
                if process.try_wait().is_some() {
                    let pid = process.pid();
                    debug!("Reaped exited content process pid={pid} during shutdown");
                    let _ = self
                        .mem_profiler_chan
                        .0
                        .send(ProfilerMsg::UnregisterReporter(format!(
                            "system-content-{pid}"
                        )));
                    false
                } else {
                    true
                }
            });

            if remaining.is_empty() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }

        for (mut process, _receiver, _) in remaining {
            let pid = process.pid();
            let _ = self
                .mem_profiler_chan
                .0
                .send(ProfilerMsg::UnregisterReporter(format!(
                    "system-content-{pid}"
                )));
            if process.try_wait().is_none() {
                debug!("Force-terminating slow content process pid={pid} during shutdown");
                let _ = process.kill_and_wait();
            }
        }
    }
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        self.shutdown_and_reap(Duration::from_millis(250));
    }
}

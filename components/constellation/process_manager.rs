/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Select};
use log::{debug, warn};
use profile_traits::mem::{ProfilerChan, ProfilerMsg};
use servo_base::generic_channel::SendError;
use servo_base::id::ScriptEventLoopId;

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

    fn kill_and_wait(&mut self) -> Option<ExitStatus> {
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

pub(crate) struct ProcessManager {
    processes: Vec<(Process, ProcessReceiver, Option<ScriptEventLoopId>)>,
    mem_profiler_chan: ProfilerChan,
}

impl ProcessManager {
    pub fn new(mem_profiler_chan: ProfilerChan) -> Self {
        Self {
            processes: vec![],
            mem_profiler_chan,
        }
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

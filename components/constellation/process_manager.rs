/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::process::Child;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Select};
use log::{debug, warn};
use profile_traits::mem::{ProfilerChan, ProfilerMsg};
use servo_base::generic_channel::SendError;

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

    /// Wait for the process to exit until `deadline`, then kill it and reap it.
    #[allow(unsafe_code)]
    fn reap(&mut self, deadline: Instant) {
        loop {
            let exited = match self {
                Self::Unsandboxed(child) => !matches!(child.try_wait(), Ok(None)),
                #[cfg(unix)]
                Self::Sandboxed(pid) => unsafe {
                    libc::waitpid(*pid as i32, std::ptr::null_mut(), libc::WNOHANG) != 0
                },
                // Only gaol (Linux) creates sandboxed processes.
                #[cfg(not(unix))]
                Self::Sandboxed(_) => true,
            };
            if exited {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        warn!("Content process pid={} did not exit; killing it.", self.pid());
        match self {
            Self::Unsandboxed(child) => {
                let _ = child.kill();
                let _ = child.wait();
            },
            #[cfg(unix)]
            Self::Sandboxed(pid) => unsafe {
                libc::kill(*pid as i32, libc::SIGKILL);
                libc::waitpid(*pid as i32, std::ptr::null_mut(), 0);
            },
            #[cfg(not(unix))]
            Self::Sandboxed(_) => {},
        }
    }

    fn wait(&mut self) {
        match self {
            Self::Unsandboxed(child) => {
                let _ = child.wait();
            },
            Self::Sandboxed(_pid) => {
                // TODO: use nix::waitpid() on supported platforms.
                warn!("wait() is not yet implemented for sandboxed processes.");
            },
        }
    }
}

type ProcessReceiver = Receiver<Result<(), SendError>>;

pub(crate) struct ProcessManager {
    processes: Vec<(Process, ProcessReceiver)>,
    mem_profiler_chan: ProfilerChan,
}

impl ProcessManager {
    pub fn new(mem_profiler_chan: ProfilerChan) -> Self {
        Self {
            processes: vec![],
            mem_profiler_chan,
        }
    }

    pub fn add(&mut self, receiver: ProcessReceiver, process: Process) {
        debug!("Adding process pid={}", process.pid());
        self.processes.push((process, receiver));
    }

    pub fn register<'a>(&'a self, select: &mut Select<'a>) {
        for (_, receiver) in &self.processes {
            select.recv(receiver);
        }
    }

    pub fn receiver_at(&self, index: usize) -> &ProcessReceiver {
        let (_, receiver) = &self.processes[index];
        receiver
    }

    /// At shutdown: give every content process until `timeout` to exit on its own, then kill
    /// and reap the rest, so that none outlives the main process.
    pub fn shutdown(&mut self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        for (mut process, _) in self.processes.drain(..) {
            process.reap(deadline);
        }
    }

    #[servo_tracing::instrument(skip_all)]
    pub fn remove(&mut self, index: usize) {
        let (mut process, _) = self.processes.swap_remove(index);
        debug!("Removing process pid={}", process.pid());
        // Unregister this process system memory profiler
        self.mem_profiler_chan
            .send(ProfilerMsg::UnregisterReporter(format!(
                "system-content-{}",
                process.pid()
            )));
        process.wait();
    }
}

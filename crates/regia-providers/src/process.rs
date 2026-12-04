//! Bounded process-group termination followed by direct-child reaping.

use crate::ProviderError;
use tokio::process::Child;

/// Serializes group signals with the final reap, preventing stale PGID use.
#[derive(Debug)]
pub(crate) struct ProcessGroup {
    pid: u32,
    active: std::sync::Mutex<bool>,
}

impl ProcessGroup {
    pub(crate) fn new(pid: u32) -> Self {
        Self {
            pid,
            active: std::sync::Mutex::new(true),
        }
    }

    pub(crate) fn kill(&self) -> Result<(), ProviderError> {
        let active = self.active.lock().expect("process group poisoned");
        if !*active {
            return Ok(());
        }
        #[cfg(unix)]
        {
            let pid = i32::try_from(self.pid)
                .ok()
                .and_then(rustix::process::Pid::from_raw)
                .ok_or_else(|| ProviderError::internal("invalid process group"))?;
            if let Err(error) = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL)
                && error != rustix::io::Errno::SRCH
            {
                return Err(ProviderError::internal(format!(
                    "cannot kill provider process group: {error}"
                )));
            }
        }
        Ok(())
    }
}

/// Observe exit without reaping, which keeps the process-group ID reserved.
pub(crate) async fn leader_exited(pid: u32) -> Result<(), ProviderError> {
    #[cfg(target_os = "linux")]
    {
        use rustix::process::{Pid, WaitId, WaitIdOptions, waitid};
        let pid = i32::try_from(pid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| ProviderError::internal("invalid provider pid"))?;
        let mut ticks = tokio::time::interval(std::time::Duration::from_millis(50));
        loop {
            ticks.tick().await;
            match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT,
            ) {
                Ok(Some(_)) => return Ok(()),
                Ok(None) => {}
                Err(error) => {
                    return Err(ProviderError::internal(format!(
                        "cannot observe provider exit: {error}"
                    )));
                }
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Outside Linux, exit detection still relies on EOF or explicit close.
        let _ = pid;
        std::future::pending().await
    }
}

pub(crate) async fn terminate(
    child: &mut Child,
    pgid: u32,
    owner: &ProcessGroup,
) -> Result<std::process::ExitStatus, ProviderError> {
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        // Never signal a saved numeric PGID after the leader was reaped: it may be reused.
        if child.id() != Some(pgid) {
            return Err(ProviderError::internal(
                "provider leader already reaped; refusing process group signal",
            ));
        }
        let group = i32::try_from(pgid)
            .ok()
            .and_then(Pid::from_raw)
            .ok_or_else(|| ProviderError::internal("invalid child process group"))?;
        #[cfg(target_os = "linux")]
        rustix::process::waitid(
            rustix::process::WaitId::Pid(group),
            rustix::process::WaitIdOptions::EXITED
                | rustix::process::WaitIdOptions::NOHANG
                | rustix::process::WaitIdOptions::NOWAIT,
        )
        .map_err(|error| {
            ProviderError::internal(format!("cannot verify provider leader before group signal: {error}"))
        })?;
        let term = kill_process_group(group, Signal::TERM);
        // Keep the leader unreaped during the grace period so that the process-group
        // id cannot be reused before the final signal reaches surviving descendants.
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        let kill = {
            let mut active = owner.active.lock().expect("process group poisoned");
            let kill = kill_process_group(group, Signal::KILL);
            *active = false;
            kill
        };
        // SIGKILL cannot be handled by a normally schedulable process. wait only
        // remains unbounded for exceptional kernel states such as uninterruptible I/O.
        let status = child
            .wait()
            .await
            .map_err(|e| ProviderError::internal(format!("cannot reap provider child: {e}")))?;
        for result in [term, kill] {
            if let Err(error) = result
                && error != rustix::io::Errno::SRCH
            {
                return Err(ProviderError::internal(format!(
                    "cannot signal provider process group: {error}"
                )));
            }
        }
        Ok(status)
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        let _ = child.start_kill();
        child
            .wait()
            .await
            .map_err(|error| ProviderError::internal(format!("cannot reap provider child: {error}")))
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    #[tokio::test]
    async fn refuses_to_signal_a_reaped_leaders_reusable_group_id() {
        let mut command = tokio::process::Command::new("/bin/true");
        command.process_group(0);
        let mut child = command.spawn().unwrap();
        let pgid = child.id().unwrap();
        child.wait().await.unwrap();
        let error = super::terminate(&mut child, pgid, &super::ProcessGroup::new(pgid))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("already reaped"));
    }
}

/// Owns provider processes from spawn until their direct child has been reaped.
#[derive(Debug, Default)]
pub(crate) struct ProcessRegistry {
    state: std::sync::Mutex<RegistryState>,
}

type Cleanup =
    std::sync::Arc<dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Default)]
pub(crate) struct RegistryState {
    closed: bool,
    entries: std::collections::HashMap<u32, (u64, Cleanup)>,
    next_token: u64,
}

impl std::fmt::Debug for RegistryState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RegistryState")
            .field("closed", &self.closed)
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl ProcessRegistry {
    pub(crate) fn spawn<T>(
        &self,
        f: impl FnOnce(u64) -> Result<(u32, Cleanup, T), ProviderError>,
    ) -> Result<T, ProviderError> {
        let mut state = self.state.lock().expect("process registry poisoned");
        if state.closed {
            return Err(ProviderError::unavailable("provider is shutting down"));
        }
        state.next_token = state
            .next_token
            .checked_add(1)
            .expect("process registration token exhausted");
        let token = state.next_token;
        let (pid, cleanup, value) = f(token)?;
        state.entries.insert(pid, (token, cleanup));
        Ok(value)
    }

    pub(crate) fn remove(&self, pid: u32, token: u64) {
        let mut state = self.state.lock().expect("process registry poisoned");
        if state.entries.get(&pid).is_some_and(|(current, _)| *current == token) {
            state.entries.remove(&pid);
        }
    }

    pub(crate) async fn shutdown(&self) {
        let entries = {
            let mut state = self.state.lock().expect("process registry poisoned");
            state.closed = true;
            state
                .entries
                .values()
                .map(|(_, cleanup)| cleanup.clone())
                .collect::<Vec<_>>()
        };
        let tasks: Vec<_> = entries.into_iter().map(|cleanup| tokio::spawn(cleanup())).collect();
        for task in tasks {
            let _ = task.await;
        }
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    #[test]
    fn stale_registration_cannot_remove_reused_pid() {
        let registry = ProcessRegistry::default();
        let register = || {
            registry
                .spawn(|token| {
                    let cleanup: Cleanup = std::sync::Arc::new(|| Box::pin(async {}));
                    Ok((42, cleanup, token))
                })
                .unwrap()
        };
        let old = register();
        let new = register();
        registry.remove(42, old);
        assert_eq!(registry.state.lock().unwrap().entries.get(&42).unwrap().0, new);
        registry.remove(42, new);
        assert!(registry.state.lock().unwrap().entries.is_empty());
    }
}

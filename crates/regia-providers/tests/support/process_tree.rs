use std::path::{Path, PathBuf};
use std::time::Duration;

pub fn wrapper() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/process_tree_wrapper.py")
}

pub fn read_pids(path: &Path) -> (u32, u32) {
    let data = std::fs::read_to_string(path).expect("ready wrapper wrote PIDs");
    let mut ids = data.split_whitespace().map(|value| value.parse::<u32>().unwrap());
    (ids.next().unwrap(), ids.next().unwrap())
}

pub struct TreeGuard(pub u32, pub u32);

pub struct PidFileGuard(pub PathBuf);

impl Drop for PidFileGuard {
    fn drop(&mut self) {
        if let Ok(data) = std::fs::read_to_string(&self.0) {
            let mut ids = data.split_whitespace().filter_map(|value| value.parse::<u32>().ok());
            if let (Some(parent), Some(descendant)) = (ids.next(), ids.next()) {
                drop(TreeGuard(parent, descendant));
            }
        }
    }
}

impl Drop for TreeGuard {
    fn drop(&mut self) {
        // Only signal a group while our known descendant still belongs to it.
        let group = std::fs::read_to_string(format!("/proc/{}/stat", self.1))
            .ok()
            .and_then(|stat| stat.rsplit_once(") ").map(|(_, rest)| rest.to_owned()))
            .and_then(|rest| rest.split_whitespace().nth(2)?.parse::<u32>().ok());
        if group == Some(self.0)
            && let Some(pid) = i32::try_from(self.0).ok().and_then(rustix::process::Pid::from_raw)
        {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
    }
}

pub async fn assert_stopped_and_reaped(parent: u32, descendant: u32) {
    assert!(
        !Path::new(&format!("/proc/{parent}")).exists(),
        "direct child not reaped"
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match std::fs::read_to_string(format!("/proc/{descendant}/stat")) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound || error.raw_os_error() == Some(3) => break,
                Ok(stat)
                    if stat
                        .rsplit_once(") ")
                        .is_some_and(|(_, fields)| fields.starts_with("Z ")) =>
                {
                    break;
                }
                Ok(_) => tokio::task::yield_now().await,
                Err(error) => panic!("cannot inspect descendant: {error}"),
            }
        }
    })
    .await
    .expect("descendant still running");
}

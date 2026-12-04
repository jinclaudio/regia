use std::fs::{File, OpenOptions};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use tokio::net::{UnixListener, UnixStream};
use tokio::process::Command;

fn socket_path(runtime_dir: &Path) -> Result<PathBuf> {
    let path = runtime_dir.join("regia/regiad.sock");
    // Linux sockaddr_un.sun_path has 108 bytes including the trailing NUL.
    if path.as_os_str().as_bytes().len() >= 108 {
        return Err(std::io::Error::from_raw_os_error(36)).context("socket_path_too_long");
    }
    Ok(path)
}

pub struct ServerSocket {
    pub listener: UnixListener,
    path: PathBuf,
    _lock: File,
}

impl ServerSocket {
    pub fn bind(runtime_dir: &Path) -> Result<Self> {
        let path = socket_path(runtime_dir)?;
        let dir = runtime_dir.join("regia");
        std::fs::create_dir_all(&dir)?;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(dir.join("regiad.lock"))?;
        lock.try_lock().context("daemon already running")?;
        match std::fs::symlink_metadata(&path) {
            Ok(metadata) if metadata.file_type().is_socket() => std::fs::remove_file(&path)?,
            Ok(_) => return Err(anyhow!("socket path is occupied by a non-socket file")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        Ok(Self {
            listener,
            path,
            _lock: lock,
        })
    }
}

impl Drop for ServerSocket {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

pub fn runtime_dir() -> Result<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .ok_or_else(|| anyhow!("XDG_RUNTIME_DIR is not set"))
}

pub fn lock_state(path: &Path) -> Result<File> {
    let parent = path.parent().ok_or_else(|| anyhow!("invalid data path"))?;
    std::fs::create_dir_all(parent)?;
    std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(parent.join("state.lock"))?;
    lock.try_lock().context("daemon already running for state directory")?;
    Ok(lock)
}

pub fn data_path() -> Result<PathBuf> {
    let dir = match std::env::var_os("XDG_STATE_HOME") {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME").ok_or_else(|| anyhow!("HOME is not set"))?).join(".local/state"),
    };
    Ok(dir.join("regia/regia.sqlite3"))
}

pub async fn connect(runtime_dir: &Path) -> Result<UnixStream> {
    let path = socket_path(runtime_dir)?;
    if let Ok(stream) = UnixStream::connect(&path).await {
        return Ok(stream);
    }
    Command::new(std::env::current_exe()?)
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("start daemon")?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match UnixStream::connect(&path).await {
            Ok(stream) => return Ok(stream),
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(error).context("connect to started daemon");
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
}

pub async fn bridge(mut stream: UnixStream) -> Result<()> {
    use std::io::Read;
    use tokio::io::AsyncWriteExt;

    let (mut read, mut write) = stream.split();
    let (sender, mut input) = tokio::sync::mpsc::channel::<std::io::Result<Vec<u8>>>(16);
    std::thread::Builder::new().name("regia-stdin".into()).spawn(move || {
        let mut stdin = std::io::stdin().lock();
        loop {
            let mut buffer = vec![0; 8192];
            match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    buffer.truncate(n);
                    if sender.blocking_send(Ok(buffer)).is_err() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    let _ = sender.blocking_send(Err(error));
                    break;
                }
            }
        }
    })?;
    let send = async {
        while let Some(bytes) = input.recv().await {
            write.write_all(&bytes?).await?;
        }
        write.shutdown().await
    };
    let receive = async {
        let mut output = tokio::io::stdout();
        tokio::io::copy(&mut read, &mut output).await?;
        output.flush().await
    };
    tokio::pin!(send, receive);
    tokio::select! {
        result = &mut receive => result?,
        result = &mut send => { result?; receive.await?; }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn socket_path_too_long_is_reported_before_bind_or_connect() {
        let root = PathBuf::from("/tmp").join("x".repeat(100));
        let err = match ServerSocket::bind(&root) {
            Ok(_) => panic!("long socket path accepted"),
            Err(err) => err,
        };
        assert_eq!(err.to_string(), "socket_path_too_long");
        assert_eq!(err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(), Some(36));
        let err = connect(&root).await.unwrap_err();
        assert_eq!(err.to_string(), "socket_path_too_long");
        assert_eq!(err.downcast_ref::<std::io::Error>().unwrap().raw_os_error(), Some(36));
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn duplicate_start_stale_socket_and_permissions() {
        // Scenarios: 重复启动, 残留 socket, 权限检查.
        let root = tempfile::Builder::new().prefix("rg").tempdir_in("/tmp").unwrap();
        let root = root.path();
        std::fs::create_dir_all(root.join("regia")).unwrap();
        let path = root.join("regia/regiad.sock");
        drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
        let first = ServerSocket::bind(root).unwrap();
        assert_eq!(
            std::fs::metadata(root.join("regia")).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(ServerSocket::bind(root).is_err());
        assert!(UnixStream::connect(&path).await.is_ok());
        drop(first);
        assert!(!path.exists());
    }
}

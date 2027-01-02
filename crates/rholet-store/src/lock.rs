use anyhow::{Context, Result};
use rustix::fs::{FlockOperation, flock};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::{Read, Seek, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process,
    thread::sleep,
    time::Duration,
};

pub struct SessionLock {
    file: File,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LiveSession {
    pub pid: u32,
    pub socket: PathBuf,
}

impl SessionLock {
    pub fn acquire(path: &Path) -> Result<Option<Self>> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        // A concurrent `probe` holds the shared lock for an instant.
        for _ in 0..20 {
            if flock(&file, FlockOperation::NonBlockingLockExclusive).is_ok() {
                file.set_len(0)?;
                return Ok(Some(Self { file }));
            }
            sleep(Duration::from_millis(10));
        }
        Ok(None)
    }

    pub fn publish(&mut self, socket: &Path) -> Result<()> {
        let live = LiveSession {
            pid: process::id(),
            socket: socket.to_owned(),
        };
        self.file.rewind()?;
        Ok(self.file.write_all(&serde_json::to_vec(&live)?)?)
    }
}

pub fn probe(path: &Path) -> Option<LiveSession> {
    let mut file = File::open(path).ok()?;
    if flock(&file, FlockOperation::NonBlockingLockShared).is_ok() {
        return None;
    }
    let mut text = String::new();
    file.read_to_string(&mut text).ok()?;
    serde_json::from_str(&text).ok()
}

/// Whether a session process holds the lock, even one that has not published its socket yet.
pub fn is_held(path: &Path) -> bool {
    File::open(path).is_ok_and(|file| flock(&file, FlockOperation::NonBlockingLockShared).is_err())
}

#[cfg(test)]
mod tests {
    use super::{SessionLock, is_held, probe};
    use std::path::Path;

    #[test]
    fn only_a_held_and_published_lock_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lock");
        assert!(probe(&path).is_none());
        assert!(!is_held(&path));
        let mut lock = SessionLock::acquire(&path).unwrap().unwrap();
        assert!(probe(&path).is_none());
        assert!(is_held(&path));
        lock.publish(Path::new("/x.sock")).unwrap();
        assert_eq!(probe(&path).unwrap().socket, Path::new("/x.sock"));
        assert!(SessionLock::acquire(&path).unwrap().is_none());
        drop(lock);
        assert!(probe(&path).is_none());
        assert!(!is_held(&path));
        assert!(SessionLock::acquire(&path).unwrap().is_some());
    }
}

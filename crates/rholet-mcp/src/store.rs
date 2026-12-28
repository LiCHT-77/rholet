use async_trait::async_trait;
use rholet_store::{Paths, paths::create_private_dir};
use rmcp::transport::auth::{AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials};
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};

/// The sign-in for one address, shared by all sessions of this user.
#[derive(Clone)]
pub struct CredentialFile(PathBuf);

fn failed(e: impl std::fmt::Display) -> AuthError {
    AuthError::InternalError(format!("cannot use the stored sign-in: {e}"))
}

impl CredentialFile {
    pub fn new(paths: &Paths, address: &str, client_id: Option<&str>) -> Self {
        let key = format!("{address}\n{}", client_id.unwrap_or_default());
        let digest = aws_lc_rs::digest::digest(&aws_lc_rs::digest::SHA256, key.as_bytes());
        let name: String = digest.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect();
        Self(paths.state_dir.join("mcp").join(format!("{name}.json")))
    }

    pub fn read(&self) -> Result<Option<StoredCredentials>, AuthError> {
        match fs::read(&self.0) {
            Ok(text) => serde_json::from_slice(&text).map_err(failed),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(e)),
        }
    }

    pub fn remove(&self) -> io::Result<bool> {
        match fs::remove_file(&self.0) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn write(&self, credentials: &StoredCredentials) -> anyhow::Result<()> {
        let dir = self.0.parent().expect("the file is inside the state directory");
        create_private_dir(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec_pretty(credentials)?)?;
        file.as_file().sync_all()?;
        file.persist(&self.0)?;
        Ok(())
    }
}

#[async_trait]
impl CredentialStore for CredentialFile {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        self.read()
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.write(&credentials).map_err(failed)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.remove().map(drop).map_err(failed)
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        create_private_dir(self.0.parent().expect("the file is inside the state directory"))
            .map_err(failed)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.0.with_extension("lock"))
            .map_err(failed)?;
        let lock = tokio::task::spawn_blocking(move || lock.lock().map(|()| lock))
            .await
            .map_err(failed)?
            .map_err(failed)?;
        Ok(Some(CredentialRefreshGuard::new(lock)))
    }
}

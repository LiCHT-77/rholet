use async_trait::async_trait;
use aws_lc_rs::digest::{self, SHA256};
use rholet_store::{Paths, paths::create_private_dir};
use rmcp::transport::auth::{AuthError, CredentialRefreshGuard, CredentialStore, StoredCredentials};
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};
use tokio::task;

#[derive(Serialize, Deserialize)]
pub struct SavedSignIn {
    #[serde(flatten)]
    pub credentials: StoredCredentials,
    /// The secret that the authorization server gave the client when it registered it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
}

/// The sign-in for one address, shared by all sessions of this user.
#[derive(Clone)]
pub struct CredentialFile {
    path: PathBuf,
    client_secret: Option<String>,
}

fn failed(e: impl fmt::Display) -> AuthError {
    AuthError::InternalError(format!("cannot use the stored sign-in: {e}"))
}

impl CredentialFile {
    pub fn new(paths: &Paths, address: &str, client_id: Option<&str>) -> Self {
        let key = format!("{address}\n{}", client_id.unwrap_or_default());
        let digest = digest::digest(&SHA256, key.as_bytes());
        let name: String = digest.as_ref()[..16].iter().map(|b| format!("{b:02x}")).collect();
        Self {
            path: paths.state_dir.join("mcp").join(format!("{name}.json")),
            client_secret: None,
        }
    }

    /// Saves this secret of a registered client with every sign-in.
    pub fn with_client_secret(self, client_secret: Option<String>) -> Self {
        Self {
            client_secret,
            ..self
        }
    }

    pub fn read(&self) -> Result<Option<SavedSignIn>, AuthError> {
        match fs::read(&self.path) {
            Ok(text) => serde_json::from_slice(&text).map_err(failed),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(failed(e)),
        }
    }

    pub fn remove(&self) -> io::Result<bool> {
        match fs::remove_file(&self.path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    fn write(&self, credentials: StoredCredentials) -> anyhow::Result<()> {
        let saved = SavedSignIn {
            credentials,
            client_secret: self.client_secret.clone(),
        };
        let dir = self
            .path
            .parent()
            .expect("the file is inside the state directory");
        create_private_dir(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(&serde_json::to_vec_pretty(&saved)?)?;
        file.as_file().sync_all()?;
        file.persist(&self.path)?;
        Ok(())
    }
}

#[async_trait]
impl CredentialStore for CredentialFile {
    async fn load(&self) -> Result<Option<StoredCredentials>, AuthError> {
        Ok(self.read()?.map(|saved| saved.credentials))
    }

    async fn save(&self, credentials: StoredCredentials) -> Result<(), AuthError> {
        self.write(credentials).map_err(failed)
    }

    async fn clear(&self) -> Result<(), AuthError> {
        self.remove().map(drop).map_err(failed)
    }

    async fn acquire_refresh_guard(&self) -> Result<Option<CredentialRefreshGuard>, AuthError> {
        create_private_dir(
            self.path
                .parent()
                .expect("the file is inside the state directory"),
        )
        .map_err(failed)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.path.with_extension("lock"))
            .map_err(failed)?;
        let lock = task::spawn_blocking(move || lock.lock().map(|()| lock))
            .await
            .map_err(failed)?
            .map_err(failed)?;
        Ok(Some(CredentialRefreshGuard::new(lock)))
    }
}

#[cfg(test)]
mod tests {
    use super::CredentialFile;
    use rholet_store::Paths;
    use rmcp::transport::auth::CredentialStore;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt, path::Path, time::Duration};
    use tokio::time::timeout;

    #[tokio::test]
    async fn a_sign_in_is_private_until_it_is_removed_and_renewed_by_one_session_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: dir.path().join("config"),
            data_dir: dir.path().join("data"),
            state_dir: dir.path().join("state"),
            runtime_dir: dir.path().join("run"),
        };
        let file = CredentialFile::new(&paths, "https://a.example/mcp", Some("rholet"));
        let other = CredentialFile::new(&paths, "https://a.example/mcp", Some("another"));
        assert!(!file.remove().unwrap());
        assert!(file.read().unwrap().is_none());

        let credentials = json!({"client_id": "rholet", "token_response": null});
        file.save(serde_json::from_value(credentials).unwrap())
            .await
            .unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&file.path), 0o600);
        assert_eq!(mode(file.path.parent().unwrap()), 0o700);
        assert_eq!(file.read().unwrap().unwrap().credentials.client_id, "rholet");
        assert!(other.read().unwrap().is_none());

        let guard = file.acquire_refresh_guard().await.unwrap();
        assert!(guard.is_some());
        let second = file.acquire_refresh_guard();
        tokio::pin!(second);
        assert!(timeout(Duration::from_millis(100), &mut second).await.is_err());
        drop(guard);
        assert!(second.await.unwrap().is_some());

        assert!(file.remove().unwrap());
        assert!(file.read().unwrap().is_none());
    }
}

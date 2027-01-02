use anyhow::{Context, Result};
use rholet_store::{Paths, paths::create_private_dir};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::PathBuf,
};
use tokio::task;

#[derive(Clone, Serialize, Deserialize)]
pub struct Host {
    pub id: String,
    pub account: Option<Account>,
    /// Issued by a sign-in that did not get as far as an account.
    pub pending: Option<Registration>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Registration {
    pub issuer: String,
    pub client_id: String,
}

/// A registration of Rholet with one provider account and workspace. It outlives its sign-ins.
#[derive(Clone, Serialize, Deserialize)]
pub struct Account {
    pub issuer: String,
    pub client_id: String,
    pub subject: String,
    pub email: Option<String>,
    pub session: Session,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Session {
    SignedIn(Tokens),
    SignedOut,
    #[serde(rename = "plan_declined", alias = "scope_declined")]
    ScopeDeclined,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Tokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_at: u64,
}

impl Tokens {
    pub fn expired_at(&self, time: u64) -> bool {
        self.expires_at <= time
    }
}

#[derive(Clone)]
pub struct Store {
    dir: PathBuf,
    file: PathBuf,
}

pub struct LockedStore {
    store: Store,
    _lock: File,
    pub host: Host,
}

impl Store {
    pub fn new(paths: &Paths, provider: &str) -> Self {
        Self {
            dir: paths.state_dir.clone(),
            file: paths.account_file(provider),
        }
    }

    pub fn read(&self) -> Result<Option<Host>> {
        let text = match fs::read(&self.file) {
            Ok(text) => text,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", self.file.display())),
        };
        let host = serde_json::from_slice(&text);
        host.with_context(|| format!("cannot parse {}", self.file.display()))
    }

    pub async fn lock(&self) -> Result<LockedStore> {
        create_private_dir(&self.dir)?;
        let path = self.file.with_extension("lock");
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)
            .with_context(|| format!("cannot open {}", path.display()))?;
        let lock = task::spawn_blocking(move || lock.lock().map(|()| lock)).await??;
        let host = self.read()?.unwrap_or_else(|| Host {
            id: uuid::Uuid::new_v4().urn().to_string(),
            account: None,
            pending: None,
        });
        Ok(LockedStore {
            store: self.clone(),
            _lock: lock,
            host,
        })
    }
}

impl LockedStore {
    pub fn save(&self) -> Result<()> {
        let mut file = tempfile::NamedTempFile::new_in(&self.store.dir)?;
        file.write_all(&serde_json::to_vec_pretty(&self.host)?)?;
        file.as_file().sync_all()?;
        file.persist(&self.store.file)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::Tokens;

    #[test]
    fn a_token_has_expired_from_the_moment_it_names() {
        let tokens = Tokens {
            access_token: "a".into(),
            refresh_token: "r".into(),
            expires_at: 1000,
        };
        assert!(!tokens.expired_at(999));
        assert!(tokens.expired_at(1000));
        assert!(tokens.expired_at(1001));
    }
}

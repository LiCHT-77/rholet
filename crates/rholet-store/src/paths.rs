use anyhow::{Context, Result, ensure};
use rholet_protocol::{ExecId, SessionId};
use rustix::process;
use std::{
    env, fs,
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

#[derive(Clone, Debug)]
pub struct Paths {
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub runtime_dir: PathBuf,
}

impl Paths {
    pub fn from_env() -> Result<Self> {
        Self::resolve(|key| env::var_os(key).map(PathBuf::from))
    }

    fn resolve(var: impl Fn(&str) -> Option<PathBuf>) -> Result<Self> {
        let absolute = |key: &str| var(key).filter(|p| p.is_absolute());
        let home = absolute("HOME");
        let base = |key: &str, default: &str| -> Result<PathBuf> {
            absolute(key)
                .or_else(|| Some(home.as_ref()?.join(default)))
                .map(|p| p.join("rholet"))
                .with_context(|| format!("neither {key} nor HOME is an absolute path"))
        };
        Ok(Self {
            config_dir: base("XDG_CONFIG_HOME", ".config")?,
            data_dir: base("XDG_DATA_HOME", ".local/share")?,
            state_dir: base("XDG_STATE_HOME", ".local/state")?,
            runtime_dir: absolute("XDG_RUNTIME_DIR").map_or_else(
                || {
                    absolute("TMPDIR")
                        .unwrap_or_else(|| "/tmp".into())
                        .join(format!("rholet-{}", process::getuid().as_raw()))
                },
                |p| p.join("rholet"),
            ),
        })
    }

    pub fn config_file(&self) -> PathBuf {
        self.config_dir.join("config.json")
    }
    pub(crate) fn legacy_config_file(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }
    pub fn plugins_dir(&self) -> PathBuf {
        self.data_dir.join("plugins")
    }
    pub fn index_file(&self) -> PathBuf {
        self.data_dir.join("index.db")
    }
    pub fn sessions_dir(&self) -> PathBuf {
        self.data_dir.join("sessions")
    }
    pub fn session_dir(&self, id: &SessionId) -> PathBuf {
        self.sessions_dir().join(id.as_str())
    }
    pub fn journal_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("journal.jsonl")
    }
    pub fn telemetry_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("telemetry.jsonl")
    }
    pub fn execs_dir(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("execs")
    }
    pub fn exec_log_file(&self, id: &SessionId, exec_id: &ExecId) -> PathBuf {
        self.execs_dir(id).join(format!("{}.log", exec_id.as_str()))
    }
    pub fn lock_file(&self, id: &SessionId) -> PathBuf {
        self.session_dir(id).join("lock")
    }
    pub fn log_file(&self, id: &SessionId) -> PathBuf {
        self.state_dir.join("logs").join(format!("{id}.log"))
    }
    pub fn token_file(&self) -> PathBuf {
        self.state_dir.join("serve-token")
    }
    pub fn account_file(&self, provider: &str) -> PathBuf {
        let mut encoded = String::new();
        for b in provider.bytes() {
            match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => encoded.push(b as char),
                _ => encoded.push_str(&format!("%{b:02x}")),
            }
        }
        self.state_dir.join(format!("{encoded}.json"))
    }
    pub fn socket_file(&self, id: &SessionId) -> PathBuf {
        self.runtime_dir.join(format!("{id}.sock"))
    }
}

pub fn create_private_dir(path: &Path) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("cannot create {}", path.display()))
}

/// Creates the socket directory and refuses one that another user could have planted in a
/// shared temporary directory.
pub fn create_runtime_dir(path: &Path) -> Result<()> {
    create_private_dir(path)?;
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir() && meta.uid() == process::getuid().as_raw() && meta.mode() & 0o077 == 0,
        "{} must be a directory owned by you with mode 0700",
        path.display()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Paths, create_runtime_dir};
    use std::{fs, os::unix::fs::PermissionsExt, path::Path};

    fn resolve(vars: &[(&str, &str)]) -> Paths {
        Paths::resolve(|key| vars.iter().find(|(k, _)| *k == key).map(|(_, v)| v.into())).unwrap()
    }

    #[test]
    fn xdg_variables_win_and_relative_ones_are_ignored() {
        let paths = resolve(&[
            ("HOME", "/h"),
            ("XDG_CONFIG_HOME", "/c"),
            ("XDG_DATA_HOME", "relative"),
            ("XDG_RUNTIME_DIR", "/run/user/1"),
        ]);
        assert_eq!(paths.config_file(), Path::new("/c/rholet/config.json"));
        assert_eq!(paths.index_file(), Path::new("/h/.local/share/rholet/index.db"));
        assert_eq!(
            paths.socket_file(&"x".into()),
            Path::new("/run/user/1/rholet/x.sock")
        );
    }

    #[test]
    fn a_world_accessible_runtime_dir_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(create_runtime_dir(dir.path()).is_err());
        assert!(create_runtime_dir(&dir.path().join("fresh")).is_ok());
    }

    #[test]
    fn an_account_file_is_named_after_the_provider_and_stays_in_its_directory() {
        let paths = resolve(&[("HOME", "/h"), ("XDG_STATE_HOME", "/s")]);
        let file = |provider| paths.account_file(provider);
        assert_eq!(file("Open-AI_2.x"), Path::new("/s/rholet/Open-AI_2.x.json"));
        assert_eq!(file("../a%é"), Path::new("/s/rholet/..%2fa%25%c3%a9.json"));
    }
}

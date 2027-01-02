use crate::journal;
use crate::paths;
use anyhow::{Result, bail};
use rholet_protocol::{SessionId, SessionMeta, SessionStatus, SessionSummary};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, config::DbConfig, params};
use std::{fs, path::Path, time::Duration};

const SCHEMA_VERSION: i64 = 2;
const COLUMNS: &str =
    "id, cwd, created_at, title, model, effort, parent, depth, updated_at, message_count, status";

pub struct Index {
    db: Connection,
}

impl Index {
    pub fn open(paths: &paths::Paths) -> Result<Self> {
        paths::create_private_dir(&paths.data_dir)?;
        let mut db = Connection::open(paths.index_file())?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db.pragma_update(None, "synchronous", "NORMAL")?;
        db.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
        let version = |db: &Connection| db.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0));
        if version(&db)? < SCHEMA_VERSION {
            let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let current = version(&tx)?;
            if current < SCHEMA_VERSION {
                if current < 1 {
                    tx.execute_batch(
                        "CREATE TABLE sessions (
                            id TEXT PRIMARY KEY, cwd TEXT NOT NULL, created_at INTEGER NOT NULL, title TEXT,
                            model TEXT, effort TEXT, parent TEXT, depth INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                            message_count INTEGER NOT NULL, status TEXT NOT NULL
                        ) STRICT;
                        CREATE INDEX sessions_updated ON sessions (updated_at DESC);
                        CREATE TABLE trusted_dirs (path TEXT PRIMARY KEY) STRICT;",
                    )?;
                    for entry in fs::read_dir(paths.sessions_dir()).into_iter().flatten().flatten() {
                        if let Ok(Some(summary)) = journal::summarize(&entry.path().join("journal.jsonl")) {
                            upsert(&tx, &summary)?;
                        }
                    }
                }
                if current == 1 {
                    tx.execute_batch("ALTER TABLE sessions ADD COLUMN effort TEXT")?;
                }
                tx.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            }
            tx.commit()?;
        }
        Ok(Self { db })
    }

    pub fn upsert(&self, summary: &SessionSummary) -> Result<()> {
        upsert(&self.db, summary)
    }

    pub fn list(&self) -> Result<Vec<SessionSummary>> {
        let mut query = self.db.prepare(&format!(
            "SELECT {COLUMNS} FROM sessions ORDER BY updated_at DESC, id DESC"
        ))?;
        Ok(query.query_map([], summary)?.collect::<Result<_, _>>()?)
    }

    pub fn get(&self, id: &SessionId) -> Result<Option<SessionSummary>> {
        let mut query = self
            .db
            .prepare(&format!("SELECT {COLUMNS} FROM sessions WHERE id = ?1"))?;
        Ok(query.query_row([id.as_str()], summary).optional()?)
    }

    pub fn delete(&self, id: &SessionId) -> Result<()> {
        self.db
            .execute("DELETE FROM sessions WHERE id = ?1", [id.as_str()])?;
        Ok(())
    }

    pub fn resolve(&self, prefix: &str) -> Result<SessionId> {
        let prefix = prefix.to_lowercase();
        let mut query = self
            .db
            .prepare("SELECT id FROM sessions WHERE substr(id, 1, length(?1)) = ?1 LIMIT 2")?;
        let mut ids = query
            .query_map([&prefix], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        match ids.len() {
            1 if !prefix.is_empty() => Ok(SessionId(ids.remove(0))),
            0 => bail!("no session matches \"{prefix}\""),
            _ => bail!("\"{prefix}\" matches more than one session"),
        }
    }

    pub fn trust(&self, dir: &Path) -> Result<()> {
        self.db.execute(
            "INSERT OR IGNORE INTO trusted_dirs VALUES (?1)",
            [dir.to_string_lossy()],
        )?;
        Ok(())
    }

    pub fn untrust(&self, dir: &Path) -> Result<()> {
        self.db.execute(
            "DELETE FROM trusted_dirs WHERE path = ?1",
            [dir.to_string_lossy()],
        )?;
        Ok(())
    }

    pub fn is_trusted(&self, dir: &Path) -> Result<bool> {
        let mut query = self.db.prepare("SELECT 1 FROM trusted_dirs WHERE path = ?1")?;
        Ok(query
            .query_row([dir.to_string_lossy()], |_| Ok(()))
            .optional()?
            .is_some())
    }
}

fn upsert(db: &Connection, s: &SessionSummary) -> Result<()> {
    db.execute(
        &format!(
            "INSERT OR REPLACE INTO sessions ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)"
        ),
        params![
            s.meta.id.as_str(),
            s.meta.cwd,
            s.meta.created_at as i64,
            s.meta.title,
            s.meta.model,
            s.meta.effort,
            s.meta.parent.as_ref().map(SessionId::as_str),
            s.meta.depth,
            s.updated_at as i64,
            s.message_count as i64,
            serde_json::to_string(&s.status)?,
        ],
    )?;
    Ok(())
}

fn summary(row: &Row) -> rusqlite::Result<SessionSummary> {
    Ok(SessionSummary {
        meta: SessionMeta {
            id: SessionId(row.get(0)?),
            cwd: row.get(1)?,
            created_at: row.get::<_, i64>(2)? as u64,
            title: row.get(3)?,
            model: row.get(4)?,
            effort: row.get(5)?,
            model_from_config: None,
            effort_from_config: None,
            parent: row.get::<_, Option<String>>(6)?.map(SessionId),
            depth: row.get(7)?,
        },
        status: serde_json::from_str(&row.get::<_, String>(10)?).unwrap_or(SessionStatus::Stopped),
        updated_at: row.get::<_, i64>(8)? as u64,
        message_count: row.get::<_, i64>(9)? as u64,
        persistence_error: None,
    })
}

#[cfg(test)]
mod tests {
    use super::Index;
    use crate::journal;
    use crate::paths;
    use rholet_protocol::{Event, EventEnvelope, SessionId, SessionMeta, SessionStatus, SessionSummary};
    use rusqlite::{Connection, TransactionBehavior};
    use std::{fs, path::Path};

    fn paths(root: &Path) -> paths::Paths {
        paths::Paths {
            config_dir: root.join("c"),
            data_dir: root.join("d"),
            state_dir: root.join("s"),
            runtime_dir: root.join("r"),
        }
    }

    fn meta(id: &str) -> SessionMeta {
        SessionMeta {
            id: id.into(),
            cwd: "/w".into(),
            created_at: 1,
            title: Some("t".into()),
            model: None,
            effort: None,
            model_from_config: None,
            effort_from_config: None,
            parent: None,
            depth: 0,
        }
    }

    fn row(id: &str, updated_at: u64) -> SessionSummary {
        SessionSummary {
            meta: meta(id),
            status: SessionStatus::Stopped,
            updated_at,
            message_count: 0,
            persistence_error: None,
        }
    }

    #[test]
    fn lists_by_recency_and_resolves_unambiguous_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let index = Index::open(&paths(dir.path())).unwrap();
        let error = |prefix: &str| index.resolve(prefix).unwrap_err().to_string();
        assert_eq!(error("abc"), "no session matches \"abc\"");
        index.upsert(&row("abc1", 1)).unwrap();
        assert!(index.resolve("").is_err());
        index.upsert(&row("abd2", 2)).unwrap();
        assert_eq!(index.list().unwrap(), [row("abd2", 2), row("abc1", 1)]);
        assert_eq!(index.resolve("ABC").unwrap().as_str(), "abc1");
        assert_eq!(error("ab"), "\"ab\" matches more than one session");
        assert!(index.resolve("").is_err());
        assert!(index.resolve("%").is_err());
    }

    #[test]
    fn effort_is_indexed_and_version_one_indexes_are_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        fs::create_dir_all(&paths.data_dir).unwrap();
        {
            let db = Connection::open(paths.index_file()).unwrap();
            db.execute_batch(
                "CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, cwd TEXT NOT NULL, created_at INTEGER NOT NULL, title TEXT,
                    model TEXT, parent TEXT, depth INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                    message_count INTEGER NOT NULL, status TEXT NOT NULL
                ) STRICT;
                CREATE INDEX sessions_updated ON sessions (updated_at DESC);
                CREATE TABLE trusted_dirs (path TEXT PRIMARY KEY) STRICT;
                INSERT INTO sessions VALUES ('abc1', '/w', 1, 't', NULL, NULL, 0, 1, 0, '\"stopped\"');
                PRAGMA user_version = 1;",
            )
            .unwrap();
        }

        let index = Index::open(&paths).unwrap();
        assert_eq!(index.list().unwrap(), [row("abc1", 1)]);
        let mut effort = row("abc1", 2);
        effort.meta.effort = Some("high".into());
        index.upsert(&effort).unwrap();
        assert_eq!(index.get(&SessionId::from("abc1")).unwrap(), Some(effort));
    }

    #[test]
    fn a_missing_index_is_rebuilt_from_the_journals() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        let id = SessionId::from("abc1");
        fs::create_dir_all(paths.session_dir(&id)).unwrap();
        let event = EventEnvelope {
            seq: 1,
            at: 7,
            event: Event::SessionCreated { meta: meta("abc1") },
        };
        journal::Journal::open(&paths.journal_file(&id))
            .unwrap()
            .0
            .append(&event)
            .unwrap();
        assert_eq!(Index::open(&paths).unwrap().list().unwrap(), [row("abc1", 7)]);
    }

    #[test]
    fn an_index_opens_while_another_process_writes_to_it() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        Index::open(&paths).unwrap().upsert(&row("abc1", 1)).unwrap();
        let mut writer = Connection::open(paths.index_file()).unwrap();
        let _writing = writer
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .unwrap();
        assert_eq!(Index::open(&paths).unwrap().list().unwrap(), [row("abc1", 1)]);
    }
}

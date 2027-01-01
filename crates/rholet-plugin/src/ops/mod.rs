mod fs;
mod http;
mod process;

use crate::host::{OpResult, PluginError};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};

enum Resource {
    Http(Rc<http::Body>),
    Process(Rc<process::Process>),
}

#[derive(Clone)]
pub struct Resources(Rc<Inner>);

struct Inner {
    cwd: PathBuf,
    next: Cell<u32>,
    open: RefCell<HashMap<u32, Resource>>,
}

#[derive(Deserialize)]
struct Rid {
    rid: u32,
}

pub fn parse<T: DeserializeOwned>(args: Value) -> OpResult<T> {
    Ok(serde_json::from_value(args)?)
}

impl Resources {
    pub fn new(cwd: PathBuf) -> Self {
        Self(Rc::new(Inner {
            cwd,
            next: Cell::new(1),
            open: Default::default(),
        }))
    }

    fn insert(&self, resource: Resource) -> u32 {
        let rid = self.0.next.replace(self.0.next.get() + 1);
        self.0.open.borrow_mut().insert(rid, resource);
        rid
    }

    fn http(&self, rid: u32) -> OpResult<Rc<http::Body>> {
        match self.0.open.borrow().get(&rid) {
            Some(Resource::Http(body)) => Ok(body.clone()),
            _ => Err(PluginError::new("the response body is closed")),
        }
    }

    fn process(&self, rid: u32) -> OpResult<Rc<process::Process>> {
        match self.0.open.borrow().get(&rid) {
            Some(Resource::Process(process)) => Ok(process.clone()),
            _ => Err(PluginError::new("the process handle is closed")),
        }
    }

    pub fn close(&self, args: Value) -> OpResult {
        self.0.open.borrow_mut().remove(&parse::<Rid>(args)?.rid);
        Ok(Value::Null)
    }

    pub async fn call(&self, op: &str, args: Value) -> Result<OpResult, Value> {
        Ok(match op {
            "timer.sleep" => sleep(args).await,
            "http.request" => self.http_request(args).await,
            "http.read" => self.http_read(args).await,
            "process.spawn" => self.process_spawn(args),
            "process.read" => self.process_read(args).await,
            "process.write" => self.process_write(args).await,
            "process.close_stdin" => self.process_close_stdin(args).await,
            "process.kill" => self.process_kill(args),
            _ if op.starts_with("fs.") => fs::call(&self.0.cwd, op, args).await,
            _ => return Err(args),
        })
    }
}

async fn sleep(args: Value) -> OpResult {
    #[derive(Deserialize)]
    struct Args {
        ms: f64,
    }
    let ms = parse::<Args>(args)?.ms.clamp(0.0, u32::MAX as f64);
    tokio::time::sleep(Duration::from_millis(ms as u64)).await;
    Ok(Value::Null)
}

fn resolve(cwd: &Path, path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), std::env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => cwd.join(path),
    }
}

#[derive(Default)]
struct Utf8Stream {
    carry: Vec<u8>,
}

impl Utf8Stream {
    fn push(&mut self, bytes: &[u8]) -> String {
        self.carry.extend_from_slice(bytes);
        let tail = (1..=self.carry.len().min(3))
            .find(|n| {
                let lead = self.carry[self.carry.len() - n];
                let len = match lead {
                    0xC0..=0xDF => 2,
                    0xE0..=0xEF => 3,
                    0xF0..=0xF7 => 4,
                    _ => 0,
                };
                len > *n
            })
            .unwrap_or(0);
        let rest = self.carry.split_off(self.carry.len() - tail);
        let text = String::from_utf8_lossy(&self.carry).into_owned();
        self.carry = rest;
        text
    }

    fn finish(&mut self) -> String {
        String::from_utf8_lossy(&std::mem::take(&mut self.carry)).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::Utf8Stream;

    #[test]
    fn a_character_split_across_chunks_survives() {
        let bytes = "aéあ😀b".as_bytes();
        let mut stream = Utf8Stream::default();
        let mut out: String = bytes.iter().map(|b| stream.push(&[*b])).collect();
        out.push_str(&stream.finish());
        assert_eq!(out, "aéあ😀b");
    }

    #[test]
    fn a_complete_character_at_the_end_of_a_chunk_is_not_held_back() {
        let mut stream = Utf8Stream::default();
        for text in ["é", "あ", "😀"] {
            assert_eq!(stream.push(text.as_bytes()), text);
        }
    }

    #[test]
    fn invalid_bytes_do_not_hold_back_later_text() {
        let mut stream = Utf8Stream::default();
        assert_eq!(stream.push(b"\xffok"), "\u{fffd}ok");
        assert_eq!(stream.push(b"\xe3"), "");
        assert_eq!(stream.finish(), "\u{fffd}");
    }
}

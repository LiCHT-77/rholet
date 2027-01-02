use crate::error;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use std::{
    any::Any,
    cell::{Cell, RefCell},
    collections::HashMap,
    env,
    path::{Path, PathBuf},
    rc::Rc,
};

#[derive(Clone)]
pub struct Resources(Rc<Inner>);

struct Inner {
    cwd: PathBuf,
    next: Cell<u32>,
    open: RefCell<HashMap<u32, Rc<dyn Any>>>,
}

#[derive(Deserialize)]
pub struct Rid {
    pub rid: u32,
}

pub fn parse<T: DeserializeOwned>(args: Value) -> error::OpResult<T> {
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

    pub fn cwd(&self) -> &Path {
        &self.0.cwd
    }

    pub fn insert(&self, resource: impl Any) -> u32 {
        let rid = self.0.next.replace(self.0.next.get() + 1);
        self.0.open.borrow_mut().insert(rid, Rc::new(resource));
        rid
    }

    pub fn get<T: Any>(&self, rid: u32, closed: &str) -> error::OpResult<Rc<T>> {
        let resource = self.0.open.borrow().get(&rid).cloned();
        resource
            .and_then(|resource| resource.downcast().ok())
            .ok_or_else(|| error::PluginError::new(closed))
    }

    pub fn close(&self, args: Value) -> error::OpResult {
        self.0.open.borrow_mut().remove(&parse::<Rid>(args)?.rid);
        Ok(Value::Null)
    }
}

pub fn resolve(cwd: &Path, path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), env::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => cwd.join(path),
    }
}

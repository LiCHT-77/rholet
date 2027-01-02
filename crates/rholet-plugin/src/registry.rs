use rholet_protocol::PluginSource;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, mem};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Tool,
    Provider,
    Loop,
    Context,
    Permissions,
    Command,
    Rpc,
    Hook,
    Event,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Offer {
    pub kind: Kind,
    pub name: String,
    #[serde(default)]
    pub spec: Value,
    pub handlers: BTreeMap<String, u32>,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub id: u32,
    pub plugin: String,
    pub source: PluginSource,
    pub offer: Offer,
}

#[derive(Default)]
pub struct Registry {
    next: u32,
    entries: Vec<Entry>,
}

fn rank(entry: &Entry) -> (u8, u32) {
    let source = match entry.source {
        PluginSource::Builtin => 0,
        PluginSource::Installed => 1,
        PluginSource::Path => 2,
    };
    (source, entry.id)
}

impl Registry {
    pub fn add(&mut self, plugin: &str, source: PluginSource, offer: Offer) -> u32 {
        self.next += 1;
        self.entries.push(Entry {
            id: self.next,
            plugin: plugin.into(),
            source,
            offer,
        });
        self.next
    }

    pub fn remove(&mut self, plugin: &str, id: u32) -> Option<Entry> {
        let position = self
            .entries
            .iter()
            .position(|e| e.id == id && e.plugin == plugin)?;
        Some(self.entries.remove(position))
    }

    pub fn remove_plugin(&mut self, plugin: &str) -> Vec<Entry> {
        let mut removed = Vec::new();
        let mut entries = mem::take(&mut self.entries);
        entries.retain(|e| {
            if e.plugin == plugin {
                removed.push(e.clone());
                false
            } else {
                true
            }
        });
        self.entries = entries;
        removed
    }

    pub fn find(&self, kind: Kind, name: &str) -> Option<Entry> {
        self.all(kind)
            .filter(|e| e.offer.name == name)
            .max_by_key(|e| rank(e))
            .cloned()
    }

    pub fn of_plugin(&self, kind: Kind, plugin: &str) -> Option<Entry> {
        self.all(kind).filter(|e| e.plugin == plugin).last().cloned()
    }

    pub fn rpc(&self, plugin: &str, method: &str) -> Option<Entry> {
        self.all(Kind::Rpc)
            .filter(|e| e.plugin == plugin && e.offer.name == method)
            .last()
            .cloned()
    }

    pub fn all(&self, kind: Kind) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(move |e| e.offer.kind == kind)
    }

    pub fn unique(&self, kind: Kind) -> Vec<Entry> {
        let mut best: BTreeMap<&str, &Entry> = BTreeMap::new();
        for entry in self.all(kind) {
            let slot = best.entry(&entry.offer.name).or_insert(entry);
            if rank(entry) > rank(slot) {
                *slot = entry;
            }
        }
        best.into_values().cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::{Kind, Offer, Registry};
    use rholet_protocol::PluginSource;
    use serde_json::Value;
    use std::collections::BTreeMap;

    #[test]
    fn external_plugins_override_built_in_ones_whatever_the_load_order() {
        let offer = || Offer {
            kind: Kind::Tool,
            name: "read".into(),
            spec: Value::Null,
            handlers: BTreeMap::new(),
        };
        let mut registry = Registry::default();
        let id = registry.add("mine", PluginSource::Path, offer());
        registry.add("tools", PluginSource::Builtin, offer());
        assert_eq!(registry.find(Kind::Tool, "read").unwrap().plugin, "mine");
        let unique = registry.unique(Kind::Tool);
        assert_eq!(unique.len(), 1);
        assert_eq!(unique[0].plugin, "mine");
        registry.remove("tools", id);
        assert_eq!(registry.find(Kind::Tool, "read").unwrap().plugin, "mine");
        registry.remove_plugin("mine");
        assert_eq!(registry.find(Kind::Tool, "read").unwrap().plugin, "tools");
        registry.add("mine", PluginSource::Path, offer());
        assert_eq!(registry.unique(Kind::Tool)[0].plugin, "mine");
    }

    #[test]
    fn a_method_is_found_only_under_the_plugin_that_exposes_it() {
        let mut registry = Registry::default();
        let mut expose = |plugin: &str, method: &str| {
            let offer = Offer {
                kind: Kind::Rpc,
                name: method.into(),
                spec: Value::Null,
                handlers: BTreeMap::new(),
            };
            registry.add(plugin, PluginSource::Installed, offer)
        };
        let wanted = expose("notes", "add");
        expose("notes", "list");
        expose("tasks", "add");
        assert_eq!(registry.rpc("notes", "add").unwrap().id, wanted);
        assert!(registry.rpc("tasks", "list").is_none());
    }
}

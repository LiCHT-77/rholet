use crate::{
    graph::Graph,
    rust::{Import, Reference, Source},
};
use anyhow::{Result, bail};
use std::collections::BTreeMap;

const MAX_REEXPORTS: usize = 8;

pub fn dependencies(sources: &BTreeMap<String, Source>) -> Result<Graph> {
    let mut modules = Modules(BTreeMap::new());
    for (file, source) in sources {
        if let Some((other, _)) = modules.0.insert(module_path(file), (file, source)) {
            bail!("{file} and {other} are the same module");
        }
    }
    let mut graph = Graph::default();
    for (module, (file, source)) in &modules.0 {
        graph.add_module(file);
        for to in modules.targets(module, source) {
            graph.add_dependency(file, to);
        }
    }
    Ok(graph)
}

fn module_path(file: &str) -> Vec<String> {
    let path = file
        .trim_start_matches("crates/")
        .trim_end_matches(".rs")
        .replace('-', "_");
    let mut path: Vec<_> = path.split('/').map(str::to_owned).collect();
    path.remove(1);
    if path
        .last()
        .is_some_and(|last| matches!(last.as_str(), "lib" | "main" | "mod"))
    {
        path.pop();
    }
    path
}

struct Modules<'a>(BTreeMap<Vec<String>, (&'a str, &'a Source)>);

impl<'a> Modules<'a> {
    fn targets(&self, module: &[String], source: &Source) -> Vec<&'a str> {
        let mut targets = Vec::new();
        for import in source.imports.iter().filter(|import| !import.is_glob()) {
            targets.extend(
                self.path_in_workspace(module, &import.from)
                    .and_then(|path| self.definition_or_module(&path)),
            );
        }
        for reference in &source.paths {
            let qualified = reference.path.len() > 1;
            let path = qualified
                .then(|| self.path_in_workspace(module, reference))
                .flatten();
            targets.extend(match path {
                Some(path) => self.definition_or_module(&path),
                None => self.imported_by_glob(module, source, &reference.path[0], 0),
            });
        }
        targets
    }

    fn path_in_workspace(&self, module: &[String], reference: &Reference) -> Option<Vec<String>> {
        let mut base = [module, &reference.inline_modules].concat();
        let mut path = reference.path.as_slice();
        match path.first()?.as_str() {
            "crate" => {
                base.truncate(1);
                path = &path[1..];
            }
            "self" => path = &path[1..],
            "super" => {
                while path.first().is_some_and(|first| first == "super") {
                    base.pop();
                    path = &path[1..];
                }
            }
            _ if path.len() > 1 && self.0.contains_key(&path[..1]) => base.clear(),
            first => {
                base.push(first.to_owned());
                if !self.0.contains_key(&base) {
                    return None;
                }
                path = &path[1..];
            }
        }
        base.extend_from_slice(path);
        Some(base)
    }

    fn definition_or_module(&self, path: &[String]) -> Option<&'a str> {
        let (module, _) = self.split(path)?;
        self.definition(path, 0).or(Some(self.0[module].0))
    }

    fn split<'p>(&self, path: &'p [String]) -> Option<(&'p [String], &'p [String])> {
        (1..=path.len())
            .rev()
            .map(|n| path.split_at(n))
            .find(|(module, _)| self.0.contains_key(*module))
    }

    fn definition(&self, path: &[String], reexports: usize) -> Option<&'a str> {
        let (module, rest) = self.split(path)?;
        let (file, source) = self.0[module];
        let Some((name, rest)) = rest.split_first() else {
            return Some(file);
        };
        if source.defined.contains(name) {
            return Some(file);
        }
        if reexports == MAX_REEXPORTS {
            return None;
        }
        let named = |import: &&Import| import.name.as_ref() == Some(name);
        if let Some(import) = source.imports.iter().find(named) {
            let mut target = self.path_in_workspace(module, &import.from)?;
            target.extend_from_slice(rest);
            return self.definition(&target, reexports + 1);
        }
        self.imported_by_glob(module, source, name, reexports)
    }

    fn imported_by_glob(
        &self,
        module: &[String],
        source: &Source,
        name: &str,
        reexports: usize,
    ) -> Option<&'a str> {
        let known = |import: &Import| import.name.as_deref() == Some(name);
        if source.defined.contains(name) || source.imports.iter().any(known) {
            return None;
        }
        let globs = source.imports.iter().filter(|import| import.is_glob());
        globs
            .filter_map(|glob| self.path_in_workspace(module, &glob.from))
            .find_map(|mut target| {
                target.push(name.to_owned());
                self.definition(&target, reexports + 1)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rust;

    fn targets(files: &[(&str, &str)], from: &str) -> Vec<String> {
        let sources = files.iter().map(|(file, source)| {
            let file = format!("crates/{file}");
            (file, rust::read(source).unwrap())
        });
        let graph = dependencies(&sources.collect()).unwrap();
        let from = format!("crates/{from}");
        let targets = graph.dependencies(&from);
        targets
            .map(|to| to.trim_start_matches("crates/").to_owned())
            .collect()
    }

    #[test]
    fn a_reexported_name_leads_to_its_definition() {
        let files = [
            (
                "a-b/src/lib.rs",
                "mod event; mod ids; pub use event::Event; pub use ids::*;",
            ),
            ("a-b/src/event.rs", "pub struct Event;"),
            ("a-b/src/ids.rs", "id!(SessionId);"),
            ("c/src/main.rs", "use a_b::{Event, SessionId};"),
        ];
        assert_eq!(
            targets(&files, "c/src/main.rs"),
            ["a-b/src/event.rs", "a-b/src/ids.rs"]
        );
    }

    #[test]
    fn paths_in_function_bodies_and_macros_count() {
        let files = [
            ("a/src/lib.rs", "mod x; mod y; mod z;"),
            (
                "a/src/x.rs",
                "fn f() { crate::y::g(); json!({\"k\": super::z::h()}); }",
            ),
            ("a/src/y.rs", "pub fn g() {}"),
            ("a/src/z.rs", "pub fn h() {}"),
        ];
        assert_eq!(targets(&files, "a/src/x.rs"), ["a/src/y.rs", "a/src/z.rs"]);
    }

    #[test]
    fn a_glob_depends_only_on_the_names_in_use() {
        let files = [
            (
                "a/src/lib.rs",
                "mod x; mod y; mod z; pub use y::Y; pub use z::Z; pub fn now() {}",
            ),
            ("a/src/x.rs", "use crate::*; fn f(y: Y) {}"),
            ("a/src/y.rs", "pub struct Y;"),
            ("a/src/z.rs", "pub struct Z;"),
        ];
        assert_eq!(targets(&files, "a/src/x.rs"), ["a/src/y.rs"]);
    }

    #[test]
    fn a_variable_is_not_the_module_of_the_same_name() {
        let files = [
            ("a/src/lib.rs", "mod x; fn f() { let x = 1; g(x); }"),
            ("a/src/x.rs", ""),
        ];
        assert_eq!(targets(&files, "a/src/lib.rs"), [""; 0]);
    }

    #[test]
    fn restricting_visibility_is_no_dependency() {
        let files = [
            ("a/src/lib.rs", "mod x;"),
            (
                "a/src/x.rs",
                "pub(crate) fn f() {} mod m { pub(super) fn g() { super::f() } }",
            ),
        ];
        assert_eq!(targets(&files, "a/src/x.rs"), [""; 0]);
    }
}

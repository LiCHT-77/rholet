use crate::graph;
use crate::sources;
use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::Path,
    process::Command,
};

const ROOT_ITEMS: [&str; 5] = ["mod ", "pub mod ", "pub use ", "use std::", "fn main()"];
const PATH_ROOTS: [&str; 3] = ["crate", "super", "self"];

#[derive(Deserialize)]
struct Metadata {
    packages: Vec<Package>,
}

#[derive(Deserialize)]
struct Package {
    name: String,
    publish: Option<Vec<String>>,
    dependencies: Vec<Dependency>,
}

#[derive(Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
}

pub struct Crate {
    pub name: String,
    pub shipped: bool,
    /// The crates of the workspace that this one builds on.
    pub dependencies: BTreeSet<String>,
    /// The modules and crates that each module imports. The crate root is not a module.
    pub imports: graph::Edges,
}

#[derive(Debug, PartialEq)]
enum Line {
    /// A module of the same crate, as a path below `src`.
    Module(String),
    /// A module below the current one.
    Child(String),
    Crate(String),
    Violation(&'static str),
    Other,
}

pub fn read(violations: &mut Vec<String>) -> Result<Vec<Crate>> {
    let packages = packages()?;
    let names: BTreeSet<_> = packages.iter().map(|package| package.name.clone()).collect();
    let mut crates = Vec::new();
    for package in packages {
        let normal = package.dependencies.into_iter().filter(|it| it.kind.is_none());
        let dependencies = normal
            .map(|it| it.name)
            .filter(|name| names.contains(name))
            .collect();
        let directory = format!("crates/{}", package.name);
        let sources = sources::read(&format!("{directory}/src"), ".rs")?;
        globs(&sources, violations);
        if Path::new(&format!("{directory}/tests")).is_dir() {
            globs(&sources::read(&format!("{directory}/tests"), ".rs")?, violations);
        }
        crates.push(Crate {
            shipped: package.publish.is_none_or(|registries| !registries.is_empty()),
            imports: imports(&directory, &sources, &dependencies, violations),
            dependencies,
            name: package.name,
        });
    }
    Ok(crates)
}

fn packages() -> Result<Vec<Package>> {
    let output = Command::new(env::var_os("CARGO").unwrap_or_else(|| "cargo".into()))
        .args(["metadata", "--format-version=1", "--no-deps", "--locked"])
        .output()
        .context("cannot run cargo metadata")?;
    let problem = String::from_utf8_lossy(&output.stderr);
    ensure!(output.status.success(), "cargo metadata failed: {problem}");
    Ok(serde_json::from_slice::<Metadata>(&output.stdout)?.packages)
}

/// Clippy does not look for these in tests and in `pub use`.
fn globs(sources: &BTreeMap<String, String>, violations: &mut Vec<String>) {
    for (file, source) in sources {
        let is_glob = |line: &&str| line.split("::").skip(1).any(|part| part.starts_with('*'));
        let globs = source.lines().filter(is_glob);
        violations.extend(globs.map(|line| format!("{file}: name what you import: {}", line.trim())));
    }
}

fn imports(
    directory: &str,
    sources: &BTreeMap<String, String>,
    dependencies: &BTreeSet<String>,
    violations: &mut Vec<String>,
) -> graph::Edges {
    let mut edges = graph::Edges::new();
    for (file, source) in sources {
        let is_root = ["lib", "main"]
            .iter()
            .any(|root| *file == format!("{directory}/src/{root}.rs"));
        let mut imported = BTreeSet::new();
        violations.extend(after_tests(source).map(|line| {
            format!(
                "{file}: nothing may follow the tests, which are not measured: {}",
                line.trim()
            )
        }));
        for line in source.lines().take_while(|line| !starts_tests(line)) {
            let violation = match read_line(line, dependencies) {
                _ if is_root => (sources.len() > 1 && is_code(line)).then_some("a crate root holds no code"),
                Line::Module(path) => import(format!("{directory}/src/{path}.rs"), sources, &mut imported),
                Line::Child(name) => {
                    let directory = file.trim_end_matches(".rs");
                    import(format!("{directory}/{name}.rs"), sources, &mut imported)
                }
                Line::Crate(name) => {
                    imported.insert(name);
                    None
                }
                Line::Violation(violation) => Some(violation),
                Line::Other => None,
            };
            violations.extend(violation.map(|violation| format!("{file}: {violation}: {}", line.trim())));
        }
        if !is_root {
            edges.insert(file.clone(), imported);
        }
    }
    edges
}

fn starts_tests(line: &str) -> bool {
    matches!(line, "mod tests {" | "pub(crate) mod tests {")
}

fn after_tests(source: &str) -> Option<&str> {
    let tests = source.lines().skip_while(|line| !starts_tests(line));
    let mut after = tests.skip_while(|line| *line != "}").skip(1);
    after.find(|line| !line.is_empty())
}

fn import(
    module: String,
    sources: &BTreeMap<String, String>,
    imported: &mut BTreeSet<String>,
) -> Option<&'static str> {
    if sources.contains_key(&module) {
        imported.insert(module);
        None
    } else {
        Some("import a module by the path of its file, not what is in it")
    }
}

fn is_code(line: &str) -> bool {
    line.starts_with(char::is_alphabetic) && !ROOT_ITEMS.iter().any(|item| line.starts_with(item))
}

fn read_line(line: &str, dependencies: &BTreeSet<String>) -> Line {
    let (visibility, item) = match line.split_once(' ') {
        Some((visibility, item)) if visibility.starts_with("pub") => (visibility, item),
        _ => ("", line),
    };
    if line.trim_start().starts_with("//") {
        Line::Other
    } else if let Some(name) = item.strip_prefix("mod ") {
        Line::Child(name.trim_end_matches(';').to_owned())
    } else if let Some(path) = item.strip_prefix("use ") {
        if visibility.is_empty() {
            read_import(path.trim_end_matches(';'), dependencies)
        } else {
            Line::Violation("only a crate root re-exports")
        }
    } else if item.starts_with("extern crate ") || names_workspace(line, dependencies) {
        Line::Violation("declare the dependency with a `use` at the top of the file")
    } else if line.starts_with("impl") && !line.contains(" for ") && line.contains("::") {
        Line::Violation("the methods of a type belong next to its definition")
    } else {
        Line::Other
    }
}

fn read_import(path: &str, dependencies: &BTreeSet<String>) -> Line {
    let path = path.split_once(" as ").map_or(path, |(path, _)| path);
    let (root, module) = path.split_once("::").unwrap_or((path, ""));
    if root == "crate" {
        Line::Module(module.replace("::", "/"))
    } else if let Some(name) = dependencies.iter().find(|name| name.replace('-', "_") == root) {
        Line::Crate(name.clone())
    } else if names_workspace(path, dependencies) {
        Line::Violation("import one module by its full path")
    } else {
        Line::Other
    }
}

fn names_workspace(text: &str, dependencies: &BTreeSet<String>) -> bool {
    let crates = dependencies.iter().map(|name| name.replace('-', "_"));
    let mut roots = PATH_ROOTS.into_iter().map(str::to_owned).chain(crates);
    roots.any(|root| text.contains(&format!("{root}::")))
}

#[cfg(test)]
mod tests {
    use super::{Line, imports, is_code, read_line};

    fn line(line: &str) -> Line {
        read_line(line, &["rholet-store".to_owned()].into())
    }

    #[test]
    fn a_module_is_imported_by_its_path() {
        assert_eq!(line("use crate::exec;"), Line::Module("exec".into()));
        assert_eq!(
            line("use crate::exec::process as p;"),
            Line::Module("exec/process".into())
        );
        assert_eq!(line("pub mod process;"), Line::Child("process".into()));
        assert_eq!(line("use rholet_store::{"), Line::Crate("rholet-store".into()));
        assert_eq!(line("use rholet_store as s;"), Line::Crate("rholet-store".into()));
        assert_eq!(line("use std::fs::{self, File};"), Line::Other);
        assert_eq!(line("pub(super) fn f() -> Self { Self::new() }"), Line::Other);
    }

    #[test]
    fn a_dependency_is_declared_nowhere_else() {
        let hidden = [
            "    crate::exec::run();",
            "    use crate::exec;",
            "    super::run();",
            "use super::exec;",
            "use {crate::exec, std::fs};",
            "fn f(paths: &rholet_store::Paths) {",
            "pub use crate::exec::run;",
            "pub(crate) use rholet_store::Paths;",
            "impl exec::Process {",
        ];
        for hidden in hidden {
            assert!(matches!(line(hidden), Line::Violation(_)), "{hidden}");
        }
    }

    #[test]
    fn imports_lead_to_files() {
        let files = [
            (
                "c/src/lib.rs",
                "mod a;\nmod b;\npub use a::run;\nfn helper() {}\n",
            ),
            (
                "c/src/a.rs",
                "mod inner;\nuse crate::b;\nuse crate::b::Item;\nuse rholet_store::Paths;\n\
                 #[cfg(test)]\nmod tests {\n    use crate::unseen;\n}\n",
            ),
            ("c/src/a/inner.rs", ""),
            ("c/src/b.rs", ""),
        ];
        let files = files
            .map(|(file, source)| (file.to_owned(), source.to_owned()))
            .into();
        let mut violations = Vec::new();
        let edges = imports("c", &files, &["rholet-store".to_owned()].into(), &mut violations);
        let expected = ["c/src/a/inner.rs", "c/src/b.rs", "rholet-store"].map(str::to_owned);
        assert_eq!(edges["c/src/a.rs"], expected.into());
        assert_eq!(edges.len(), 3);
        let expected = [
            "c/src/a.rs: import a module by the path of its file, not what is in it: use crate::b::Item;",
            "c/src/lib.rs: a crate root holds no code: fn helper() {}",
        ];
        assert_eq!(violations, expected);
    }

    #[test]
    fn nothing_hides_behind_the_tests() {
        let violations = |source: &str| {
            let files = [("c/src/a.rs", source), ("c/src/b.rs", "")];
            let files = files.map(|(file, source)| (file.to_owned(), source.to_owned()));
            let mut violations = Vec::new();
            imports("c", &files.into(), &[].into(), &mut violations);
            violations
        };
        let tests = "#[cfg(test)]\npub(crate) mod tests {\n    use crate::b::Item;\n}\n";
        assert_eq!(violations(tests), [""; 0]);
        assert_eq!(
            violations(&format!("{tests}\nuse crate::b;\n")),
            ["c/src/a.rs: nothing may follow the tests, which are not measured: use crate::b;"]
        );
        assert_eq!(violations("// mod tests {\nuse crate::b::Item;\n").len(), 1);
        assert_eq!(violations("mod b; // why\n").len(), 1);
        assert_eq!(violations("extern crate alloc as b;\n").len(), 1);
    }

    #[test]
    fn main_may_call_the_module_that_does_the_work() {
        assert!(!is_code("fn main() -> ExitCode {"));
        assert!(!is_code("    cli::main()"));
        assert!(is_code("pub async fn run() {"));
        assert!(is_code("pub const LIMIT: usize = 1;"));
    }
}

use crate::graph;
use crate::sources;
use anyhow::Result;
use std::collections::BTreeMap;

pub fn read(violations: &mut Vec<String>) -> Result<graph::Edges> {
    Ok(imports(&sources::read("plugins", ".ts")?, violations))
}

fn imports(sources: &BTreeMap<String, String>, violations: &mut Vec<String>) -> graph::Edges {
    let mut edges = graph::Edges::new();
    for (file, source) in sources {
        let directory = file.rsplit_once('/').map_or("", |(directory, _)| directory);
        let modules = edges.entry(file.clone()).or_default();
        for line in source.lines().filter(|line| names_module(line)) {
            let module = imported(line).map(|name| format!("{directory}/{name}.ts"));
            if let Some(module) = module.filter(|module| sources.contains_key(module)) {
                modules.insert(module);
            } else {
                let line = line.trim();
                violations.push(format!(
                    "{file}: import a module next to this one with `from \"./module\";`: {line}"
                ));
            }
        }
    }
    edges
}

/// Plugins can only load other files by a path that starts like this.
fn names_module(line: &str) -> bool {
    let mut texts = line.split(['"', '\'', '`']);
    texts.any(|text| text.starts_with("./") || text.starts_with("../"))
}

fn imported(line: &str) -> Option<&str> {
    line.split_once(" from \"./")?.1.strip_suffix("\";")
}

#[cfg(test)]
mod tests {
    use super::imports;

    #[test]
    fn relative_imports_are_dependencies() {
        let index = "import { definePlugin } from \"@rholet/sdk\";\nimport {\n  type B,\n} from \"./b\";\n";
        let sources = [("p/index.ts", index), ("p/b.ts", "export { c } from \"../c\";\n")];
        let sources = sources.map(|(file, source)| (file.to_owned(), source.to_owned()));
        let mut violations = Vec::new();
        let edges = imports(&sources.into(), &mut violations);
        assert_eq!(edges["p/index.ts"], ["p/b.ts".to_owned()].into());
        assert_eq!(
            violations,
            [
                "p/b.ts: import a module next to this one with `from \"./module\";`: export { c } from \"../c\";"
            ]
        );
    }
    #[test]
    fn a_module_named_in_another_way_is_reported() {
        let hidden = [
            "import { b } from './b';",
            "import { b } from \"./b\"",
            "import { b } from \"./b\"; // why",
            "import { b } from \"./b\"; import { b as c } from \"./b\";",
            "import \"./b\";",
            "  './b';",
            "const b = () => import(`./b`);",
            "type B = typeof import(\"../p/b\");",
        ];
        for line in hidden {
            let sources = [("p/index.ts", line), ("p/b.ts", "")];
            let sources = sources.map(|(file, source)| (file.to_owned(), source.to_owned()));
            let mut violations = Vec::new();
            imports(&sources.into(), &mut violations);
            assert_eq!(violations.len(), 1, "{line}");
        }
    }
}

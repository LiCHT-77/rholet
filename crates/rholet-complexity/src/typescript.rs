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
        for path in source
            .lines()
            .filter_map(imported)
            .filter(|path| path.starts_with('.'))
        {
            let module = format!("{directory}/{}.ts", path.trim_start_matches("./"));
            if sources.contains_key(&module) {
                modules.insert(module);
            } else {
                violations.push(format!("{file}: {path} is not a module next to this one"));
            }
        }
    }
    edges
}

fn imported(line: &str) -> Option<&str> {
    line.split_once(" from \"")?.1.strip_suffix("\";")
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
        assert_eq!(violations, ["p/b.ts: ../c is not a module next to this one"]);
    }
}

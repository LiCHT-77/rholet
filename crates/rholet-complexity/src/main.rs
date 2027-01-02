mod function;
mod graph;
mod limits;
mod resolve;
mod rust;
mod typescript;

use anyhow::{Context, Result, bail};
use function::Function;
use limits::Measured;
use std::{cmp::Reverse, collections::BTreeMap, fs, path::Path};

fn main() -> Result<()> {
    let measured = measure()?;
    let violations = measured.violations();
    if !violations.is_empty() {
        bail!("the code is too complex\n{}", violations.join("\n"));
    }
    println!(
        "{} functions, {} modules, propagation cost {:.4}",
        measured.complexity.len(),
        measured.fan_out.len(),
        measured.propagation_cost
    );
    Ok(())
}

fn measure() -> Result<Measured> {
    let mut shipped = BTreeMap::new();
    let mut tools = BTreeMap::new();
    for package in entries("crates")? {
        let sources = if is_shipped(&package)? {
            &mut shipped
        } else {
            &mut tools
        };
        sources.extend(read_all(&format!("{package}/src"), ".rs", rust::read)?);
    }
    let propagation_cost = resolve::dependencies(&shipped)?.propagation_cost();
    let mut rust = shipped;
    rust.extend(tools);
    let typescript = read_all("plugins", ".ts", typescript::read)?;
    let mut complexity = BTreeMap::new();
    rust.iter()
        .for_each(|(file, source)| record(&mut complexity, file, &source.functions));
    typescript
        .iter()
        .for_each(|(file, source)| record(&mut complexity, file, &source.functions));
    let mut graph = resolve::dependencies(&rust)?;
    graph.extend(typescript::dependencies(&typescript)?);
    Ok(Measured {
        complexity,
        fan_out: graph
            .fan_out()
            .map(|(module, n)| (module.to_owned(), n))
            .collect(),
        cycles: graph.cycles(),
        propagation_cost,
    })
}

fn is_shipped(package: &str) -> Result<bool> {
    let manifest: toml::Table = fs::read_to_string(format!("{package}/Cargo.toml"))?.parse()?;
    Ok(manifest["package"].get("publish") != Some(&toml::Value::Boolean(false)))
}

fn record(complexity: &mut BTreeMap<String, usize>, file: &str, functions: &[Function]) {
    let mut functions: Vec<_> = functions.iter().collect();
    functions.sort_by_key(|function| Reverse(function.complexity));
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for function in functions {
        let count = seen.entry(&function.name).or_default();
        *count += 1;
        let key = match count {
            1 => format!("{file} {}", function.name),
            n => format!("{file} {}#{n}", function.name),
        };
        complexity.insert(key, function.complexity);
    }
}

fn read_all<T>(
    directory: &str,
    extension: &str,
    read: impl Fn(&str) -> Result<T> + Copy,
) -> Result<BTreeMap<String, T>> {
    let mut sources = BTreeMap::new();
    for path in entries(directory)? {
        if Path::new(&path).is_dir() {
            sources.extend(read_all(&path, extension, read)?);
        } else if path.ends_with(extension) {
            let source = read(&fs::read_to_string(&path)?).with_context(|| path.clone())?;
            sources.insert(path, source);
        }
    }
    Ok(sources)
}

fn entries(directory: &str) -> Result<Vec<String>> {
    let entries = fs::read_dir(directory).with_context(|| format!("cannot read {directory}"))?;
    entries
        .map(|entry| Ok(format!("{directory}/{}", entry?.file_name().to_string_lossy())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_simple_closure_does_not_rename_a_complex_one() {
        let closure = |complexity| Function {
            name: "f::{closure}".to_owned(),
            complexity,
        };
        let mut recorded = BTreeMap::new();
        record(&mut recorded, "a.rs", &[closure(1), closure(20), closure(2)]);
        assert_eq!(recorded["a.rs f::{closure}"], 20);
        assert_eq!(recorded["a.rs f::{closure}#2"], 2);
    }
}

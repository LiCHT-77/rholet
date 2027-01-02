mod baseline;
mod function;
mod graph;
mod resolve;
mod rust;
mod typescript;

use anyhow::{Context, Result, bail};
use baseline::{Baseline, Measured};
use clap::Parser;
use function::Function;
use std::{cmp::Reverse, collections::BTreeMap, fs, path::Path};

const BASELINE: &str = "complexity.json";

/// Fails when code gets more complex than complexity.json allows. Run it in the root of the repository.
#[derive(Parser)]
struct Args {
    /// Record improvements in complexity.json
    #[arg(long)]
    update: bool,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let text = fs::read_to_string(BASELINE).with_context(|| format!("cannot read {BASELINE}"))?;
    let baseline: Baseline =
        serde_json::from_str(&text).with_context(|| format!("cannot parse {BASELINE}"))?;
    let measured = measure()?;
    let regressions = baseline.regressions(&measured);
    if !regressions.is_empty() {
        bail!("the code became more complex\n{}", regressions.join("\n"));
    }
    let tightened = serde_json::to_string_pretty(&baseline.tightened(&measured))? + "\n";
    if args.update {
        fs::write(BASELINE, tightened)?;
    } else if tightened != text {
        bail!("{BASELINE} is out of date, run `cargo run -p rholet-complexity -- --update`");
    }
    println!(
        "{} functions and {} modules over the limit, {} cycles, propagation cost {:.4}",
        baseline.complexity.len(),
        baseline.fan_out.len(),
        measured.cycles.len(),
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

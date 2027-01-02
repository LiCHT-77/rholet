use crate::limits;
use crate::rust;
use crate::typescript;
use anyhow::{Result, bail};

pub fn run() -> Result<()> {
    let mut violations = Vec::new();
    let crates = rust::read(&mut violations)?;
    let plugins = typescript::read(&mut violations)?;
    let measured = limits::Measured::new(&crates, &plugins);
    violations.extend(measured.violations());
    if !violations.is_empty() {
        bail!("see ARCHITECTURE.md\n{}", violations.join("\n"));
    }
    println!("{measured}");
    Ok(())
}

use anyhow::{Context, Result};
use std::{collections::BTreeMap, fs, path::Path};

pub fn read(directory: &str, extension: &str) -> Result<BTreeMap<String, String>> {
    let mut sources = BTreeMap::new();
    let entries = fs::read_dir(directory).with_context(|| format!("cannot read {directory}"))?;
    for entry in entries {
        let path = format!("{directory}/{}", entry?.file_name().to_string_lossy());
        if Path::new(&path).is_dir() {
            sources.extend(read(&path, extension)?);
        } else if path.ends_with(extension) {
            let text = fs::read_to_string(&path).with_context(|| format!("cannot read {path}"))?;
            sources.insert(path, text);
        }
    }
    Ok(sources)
}

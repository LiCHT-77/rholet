use crate::error;
use crate::ops::resources;
use base64::{Engine, prelude::BASE64_STANDARD};
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::UNIX_EPOCH,
};
use tokio::task;

const MAX_GREP_FILE: u64 = 10 * 1024 * 1024;
const MAX_GREP_LINE: usize = 400;

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub async fn call(cwd: &Path, op: &str, args: Value) -> error::OpResult {
    let (cwd, op) = (cwd.to_owned(), op.to_owned());
    let cancelled = Arc::new(AtomicBool::new(false));
    let _guard = CancelOnDrop(cancelled.clone());
    task::spawn_blocking(move || run(&cwd, &op, args, &cancelled))
        .await
        .map_err(error::PluginError::new)?
}

#[derive(Deserialize)]
struct Target {
    path: String,
    #[serde(default)]
    text: String,
}

fn run(cwd: &Path, op: &str, args: Value, cancelled: &AtomicBool) -> error::OpResult {
    match op {
        "fs.glob" => return glob(cwd, resources::parse(args)?, cancelled),
        "fs.grep" => return grep(cwd, resources::parse(args)?, cancelled),
        _ => {}
    }
    let args: Target = resources::parse(args)?;
    let path = resources::resolve(cwd, &args.path);
    let named = |e: io::Error| error::PluginError::new(format!("{}: {e}", path.display()));
    Ok(match op {
        "fs.read_text" => {
            let bytes = fs::read(&path).map_err(named)?;
            String::from_utf8(bytes)
                .map_err(|_| error::PluginError::new(format!("{}: not a UTF-8 text file", path.display())))?
                .into()
        }
        "fs.read_base64" => BASE64_STANDARD.encode(fs::read(&path).map_err(named)?).into(),
        "fs.write_text" => {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).map_err(named)?;
            }
            fs::write(&path, args.text).map_err(named)?;
            Value::Null
        }
        "fs.stat" => stat(&path).map_err(named)?,
        "fs.list" => {
            let mut entries = fs::read_dir(&path)
                .map_err(named)?
                .map(|entry| {
                    let entry = entry?;
                    let directory = fs::metadata(entry.path()).is_ok_and(|m| m.is_dir());
                    let kind = if directory { "directory" } else { "file" };
                    Ok((entry.file_name().to_string_lossy().into_owned(), kind))
                })
                .collect::<io::Result<Vec<_>>>()
                .map_err(named)?;
            entries.sort();
            entries
                .into_iter()
                .map(|(name, kind)| json!({"name": name, "type": kind}))
                .collect()
        }
        "fs.mkdir" => {
            fs::create_dir_all(&path).map_err(named)?;
            Value::Null
        }
        "fs.remove" => {
            remove(&path).map_err(named)?;
            Value::Null
        }
        "fs.resolve" => real_path(&path).to_string_lossy().into(),
        _ => return Err(error::PluginError::new(format!("unknown operation: {op}"))),
    })
}

fn stat(path: &Path) -> io::Result<Value> {
    match fs::metadata(path) {
        Ok(meta) => Ok(json!({
            "type": if meta.is_dir() { "directory" } else { "file" },
            "size": meta.len(),
            "modified_at": meta.modified().ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64),
        })),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Value::Null),
        Err(e) => Err(e),
    }
}

fn remove(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path)?.is_dir() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

/// Follows symlinks through the part of the path that exists, so that a file about to be
/// created resolves to where it will really be.
fn real_path(path: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut current = path;
    loop {
        if let Ok(real) = fs::canonicalize(current) {
            return rest.iter().rev().fold(real, |path, part| match part {
                Component::ParentDir => path.parent().map_or(path.clone(), Path::to_owned),
                Component::CurDir => path,
                part => path.join(part),
            });
        }
        let mut parts = current.components();
        let (Some(last), parent) = (parts.next_back(), parts.as_path()) else {
            return path.to_owned();
        };
        rest.push(last);
        current = parent;
    }
}

fn walk(root: &Path) -> ignore::Walk {
    WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(|e| e.file_name() != ".git")
        .sort_by_file_name(|a, b| a.cmp(b))
        .build()
}

fn matcher(pattern: &str) -> error::OpResult<GlobMatcher> {
    let pattern = if pattern.contains('/') {
        pattern.to_owned()
    } else {
        format!("**/{pattern}")
    };
    let glob = GlobBuilder::new(&pattern)
        .literal_separator(true)
        .build()
        .map_err(error::PluginError::new)?;
    Ok(glob.compile_matcher())
}

#[derive(Deserialize)]
struct Glob {
    pattern: String,
    path: String,
    limit: usize,
}

fn glob(cwd: &Path, args: Glob, cancelled: &AtomicBool) -> error::OpResult {
    let root = resources::resolve(cwd, &args.path);
    let matcher = matcher(&args.pattern)?;
    let mut paths = Vec::new();
    let mut truncated = false;
    for entry in walk(&root).flatten() {
        if cancelled.load(Ordering::Relaxed) {
            return Err(error::PluginError::aborted());
        }
        let relative = entry.path().strip_prefix(&root).unwrap_or(entry.path());
        if entry.file_type().is_some_and(|t| !t.is_dir()) && matcher.is_match(relative) {
            if paths.len() == args.limit {
                truncated = true;
                break;
            }
            paths.push(
                entry
                    .path()
                    .strip_prefix(cwd)
                    .unwrap_or(entry.path())
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    Ok(json!({"paths": paths, "truncated": truncated}))
}

#[derive(Deserialize)]
struct Grep {
    pattern: String,
    path: String,
    glob: Option<String>,
    ignore_case: bool,
    limit: usize,
}

fn grep(cwd: &Path, args: Grep, cancelled: &AtomicBool) -> error::OpResult {
    let root = resources::resolve(cwd, &args.path);
    if !root.exists() {
        return Err(error::PluginError::new(format!(
            "{} does not exist",
            root.display()
        )));
    }
    let regex = RegexBuilder::new(&args.pattern)
        .case_insensitive(args.ignore_case)
        .build()
        .map_err(error::PluginError::new)?;
    let filter = args.glob.as_deref().map(matcher).transpose()?;
    let absolute = args.glob.is_some_and(|glob| glob.starts_with('/'));
    let searched = match root.parent() {
        Some(parent) if root.is_file() => parent,
        _ => &root,
    };
    let selected = |path: &Path| {
        filter.as_ref().is_none_or(|filter| {
            let below = |base| path.strip_prefix(base).is_ok_and(|path| filter.is_match(path));
            if absolute {
                filter.is_match(path)
            } else {
                below(searched) || below(cwd)
            }
        })
    };
    let mut matches = Vec::new();
    for entry in walk(&root).flatten() {
        if cancelled.load(Ordering::Relaxed) {
            return Err(error::PluginError::aborted());
        }
        let path = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file())
            || !selected(path)
            || entry.metadata().is_ok_and(|m| m.len() > MAX_GREP_FILE)
        {
            continue;
        }
        let Ok(text) = fs::read(path).map(String::from_utf8) else {
            continue;
        };
        let Ok(text) = text else { continue };
        let shown = path.strip_prefix(cwd).unwrap_or(path).to_string_lossy();
        for (i, line) in text.lines().enumerate().filter(|(_, line)| regex.is_match(line)) {
            if matches.len() == args.limit {
                return Ok(json!({"matches": matches, "truncated": true}));
            }
            let line: String = line.chars().take(MAX_GREP_LINE).collect();
            matches.push(json!({"path": shown, "line": i + 1, "text": line}));
        }
    }
    Ok(json!({"matches": matches, "truncated": false}))
}

#[cfg(test)]
mod tests {
    use super::run;
    use crate::error;
    use serde_json::{Value, json};
    use std::{
        fs,
        os::unix,
        path::{Path, PathBuf},
        sync::atomic::AtomicBool,
        time::{Duration, Instant},
    };
    use tokio::{runtime::Builder, time};

    fn call(cwd: &Path, op: &str, args: Value) -> error::OpResult {
        run(cwd, op, args, &AtomicBool::new(false))
    }

    fn fixture() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/deep")).unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored.rs\n").unwrap();
        fs::write(dir.path().join("src/a.rs"), "fn one() {}\nfn Two() {}\n").unwrap();
        fs::write(dir.path().join("src/deep/b.rs"), "fn two() {}\n").unwrap();
        fs::write(dir.path().join("src/ignored.rs"), "fn two() {}\n").unwrap();
        fs::write(dir.path().join("src/bin"), b"\xff\xfe two").unwrap();
        dir
    }

    #[test]
    fn glob_honors_gitignore_and_directory_separators() {
        let dir = fixture();
        let paths = |pattern: &str| {
            call(
                dir.path(),
                "fs.glob",
                json!({"pattern": pattern, "path": ".", "limit": 10}),
            )
            .unwrap()["paths"]
                .take()
        };
        assert_eq!(paths("*.rs"), json!(["src/a.rs", "src/deep/b.rs"]));
        assert_eq!(paths("src/*.rs"), json!(["src/a.rs"]));
    }

    #[test]
    fn grep_reports_lines_and_stops_at_the_limit() {
        let dir = fixture();
        let args = json!({"pattern": "two", "path": "src", "ignore_case": true, "limit": 10});
        assert_eq!(
            call(dir.path(), "fs.grep", args).unwrap(),
            json!({"matches": [
                {"path": "src/a.rs", "line": 2, "text": "fn Two() {}"},
                {"path": "src/deep/b.rs", "line": 1, "text": "fn two() {}"},
            ], "truncated": false})
        );
        let args = json!({"pattern": "fn", "path": ".", "ignore_case": false, "limit": 1});
        assert_eq!(call(dir.path(), "fs.grep", args).unwrap()["truncated"], true);
    }

    #[test]
    fn grep_searches_only_the_files_its_glob_selects() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("tests/project");
        fs::create_dir_all(project.join("src/tests")).unwrap();
        for file in ["src/a.rs", "src/a.md", "src/tests/b.rs"] {
            fs::write(project.join(file), "needle\n").unwrap();
        }
        let found = |path: &str, glob: &str| {
            let args =
                json!({"pattern": "needle", "path": path, "glob": glob, "ignore_case": false, "limit": 10});
            let result = call(&project, "fs.grep", args).unwrap();
            let matches = result["matches"].as_array().unwrap().iter();
            matches
                .map(|m| m["path"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(found(".", "*.rs"), ["src/a.rs", "src/tests/b.rs"]);
        assert_eq!(found(".", "src/*.rs"), ["src/a.rs"]);
        assert_eq!(found("src/a.rs", "*.rs"), ["src/a.rs"]);
        assert!(found("src/a.md", "*.rs").is_empty());
        let absolute = format!("{}/src/*.rs", project.display());
        assert_eq!(found("src", &absolute), ["src/a.rs"]);
        assert_eq!(found(".", "**/tests/**"), ["src/tests/b.rs"]);
        assert_eq!(found("src", "**/src/*.rs"), ["src/a.rs"]);
        assert_eq!(found("src", "src/*.rs"), ["src/a.rs"]);
        assert_eq!(found("src", "tests/*.rs"), ["src/tests/b.rs"]);
        assert!(found("src/a.rs", "**/tests/**").is_empty());
    }

    #[test]
    fn grep_skips_files_over_ten_mebibytes() {
        let dir = tempfile::tempdir().unwrap();
        let limit = 10 * 1024 * 1024;
        for (name, size) in [("at.txt", limit), ("over.txt", limit + 1)] {
            let mut text = b"needle\n".to_vec();
            text.resize(size, b'x');
            fs::write(dir.path().join(name), text).unwrap();
        }
        let args = json!({"pattern": "needle", "path": ".", "ignore_case": false, "limit": 10});
        assert_eq!(
            call(dir.path(), "fs.grep", args).unwrap()["matches"],
            json!([{"path": "at.txt", "line": 1, "text": "needle"}])
        );
    }

    #[test]
    fn a_search_nobody_waits_for_stops() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("0");
        fs::write(&file, "x\n".repeat(5 * 1024 * 1024)).unwrap();
        for i in 1..2000 {
            fs::hard_link(&file, dir.path().join(i.to_string())).unwrap();
        }
        let runtime = Builder::new_current_thread().enable_time().build().unwrap();
        let args = json!({"pattern": "needle", "path": ".", "ignore_case": false, "limit": 1});
        let search = super::call(dir.path(), "fs.grep", args);
        let gave_up =
            runtime.block_on(async { time::timeout(Duration::from_millis(200), search).await.is_err() });
        assert!(gave_up);
        let stopping = Instant::now();
        drop(runtime);
        assert!(stopping.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn stat_tells_a_missing_file_from_one_it_cannot_look_at() {
        let dir = fixture();
        unix::fs::symlink("loop", dir.path().join("loop")).unwrap();
        let stat = |path: &str| call(dir.path(), "fs.stat", json!({"path": path}));
        assert_eq!(stat("missing").unwrap(), Value::Null);
        assert!(stat("loop").unwrap_err().message.contains("loop: "));
    }

    #[test]
    fn resolve_follows_symlinks_for_files_that_do_not_exist_yet() {
        let dir = fixture();
        let outside = tempfile::tempdir().unwrap();
        unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        let resolved = |path: &str| call(dir.path(), "fs.resolve", json!({"path": path})).unwrap();
        let real = |p: PathBuf| json!(p.to_string_lossy());
        let outside = fs::canonicalize(outside.path()).unwrap();
        assert_eq!(resolved("link/new/file"), real(outside.join("new/file")));
        assert_eq!(
            resolved("missing/../../x"),
            real(fs::canonicalize(dir.path()).unwrap().parent().unwrap().join("x"))
        );
    }
}

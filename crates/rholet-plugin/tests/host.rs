use futures_util::future::BoxFuture;
use rholet_plugin::{HostOps, Limits, PluginError, PluginHost, PluginSpec, host::OpResult};
use rholet_protocol::PluginSource;
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Recorder {
    handlers: Mutex<HashMap<String, u32>>,
    logs: Mutex<Vec<String>>,
}

impl HostOps for Recorder {
    fn call(self: Arc<Self>, _: String, op: String, args: Value) -> BoxFuture<'static, OpResult> {
        if op == "accounts.get" && args["name"] == "panic" {
            panic!("a host operation failed unexpectedly");
        }
        Box::pin(async move { Err(PluginError::new(format!("unknown operation: {op}"))) })
    }
    fn call_sync(&self, _: &str, op: &str, args: Value) -> OpResult {
        match op {
            "register" => {
                let id = args["handlers"]["run"].as_u64().unwrap() as u32;
                self.handlers
                    .lock()
                    .unwrap()
                    .insert(args["name"].as_str().unwrap().into(), id);
            }
            "log" => self
                .logs
                .lock()
                .unwrap()
                .push(args["text"].as_str().unwrap().into()),
            _ => return Err(PluginError::new(format!("unknown operation: {op}"))),
        }
        Ok(json!(1))
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    host: PluginHost,
    ops: Arc<Recorder>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ops = Arc::new(Recorder::default());
        let limits = Limits {
            memory: 64 << 20,
            busy: Duration::from_millis(300),
        };
        let host = PluginHost::spawn(dir.path().to_owned(), limits, ops.clone()).unwrap();
        Self { dir, host, ops }
    }

    fn write(&self, name: &str, code: &str) {
        fs::write(self.dir.path().join(name), code).unwrap();
    }

    async fn load(&self, file: &str) -> Result<(), PluginError> {
        let spec = PluginSpec::read(&self.dir.path().join(file), PluginSource::Path).unwrap();
        let info = json!({"plugin": {}, "session": {}, "config": {"greeting": "hi"}, "paths": {}});
        self.host.load(spec, info).await
    }

    async fn call_with(
        &self,
        plugin: &str,
        method: &str,
        args: Value,
        cancel: CancellationToken,
    ) -> OpResult {
        let handler = self.ops.handlers.lock().unwrap()[method];
        self.host.invoke(plugin, handler, args, cancel).await
    }

    async fn call(&self, plugin: &str, method: &str, args: Value) -> OpResult {
        self.call_with(plugin, method, args, CancellationToken::new())
            .await
    }
}

async fn until_gone(pid: &str) {
    for _ in 0..500 {
        let state = std::process::Command::new("ps")
            .args(["-o", "stat=", "-p", pid])
            .output()
            .unwrap()
            .stdout;
        if state.is_empty() || state.starts_with(b"Z") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("process {pid} still runs");
}

#[tokio::test]
async fn runs_typescript_across_modules_and_passes_config() {
    let f = Fixture::new();
    f.write("data.json", r#"{"mark": "!"}"#);
    f.write(
        "lib.ts",
        "export enum Mood { Good = 'good' }\nexport const twice = (n: number): number => n * 2;",
    );
    fs::create_dir(f.dir.path().join("plugin")).unwrap();
    f.write(
        "plugin/main.ts",
        r#"
        import { definePlugin, type Rholet } from "@rholet/sdk";
        import { Mood, twice } from "../lib.js";
        import data from "../data.json";
        export default definePlugin(async (rholet: Rholet) => {
          await rholet.sleep(1);
          rholet.rpc.expose("go", (n: number) => `${rholet.config.greeting} ${twice(n)} ${Mood.Good}${data.mark}`);
        });"#,
    );
    f.load("plugin/main.ts").await.unwrap();
    assert_eq!(
        f.call("main", "go", json!(21)).await.unwrap(),
        json!("hi 42 good!")
    );
}

#[tokio::test]
async fn load_failures_explain_themselves() {
    let f = Fixture::new();
    let message = async |name: &str, code: &str| {
        f.write(name, code);
        f.load(name).await.unwrap_err().message
    };
    assert!(message("a.ts", "export default (").await.contains("a.ts"));
    assert!(
        message("b.ts", "import x from 'left-pad'; export default () => x")
            .await
            .contains("bundle npm packages")
    );
    assert!(
        message("c.ts", "export const x = 1")
            .await
            .contains("default export")
    );
    assert_eq!(
        message("d.ts", "export default () => { throw new Error('boom') }").await,
        "boom"
    );
}

#[tokio::test]
async fn errors_reach_plugins_with_a_name_and_the_host_as_they_were_thrown() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        r#"export default (r) => {
          const caught = async (run) => {
            try { await run(); } catch (e) { return [e.name, e.retryable]; }
          };
          r.rpc.expose("host", () => caught(() => r.fs.readText("missing")));
          r.rpc.expose("address", () => caught(() => r.http.fetch("not an address")));
          r.rpc.expose("offline", (url) => caught(() => r.http.fetch(url)));
          r.rpc.expose("text", () => { throw "plain"; });
          r.rpc.expose("recurse", () => { const down = () => down() + 1; return down(); });
        }"#,
    );
    f.load("p.ts").await.unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let closed = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let caught = async |method: &str, args: Value| f.call("p", method, args).await.unwrap();
    assert_eq!(caught("host", Value::Null).await, json!(["Error", false]));
    assert_eq!(
        caught("address", Value::Null).await,
        json!(["NetworkError", false])
    );
    assert_eq!(
        caught("offline", json!(closed)).await,
        json!(["NetworkError", true])
    );

    let error = f.call("p", "text", Value::Null).await.unwrap_err();
    assert_eq!((&*error.name, &*error.message), ("Error", "plain"));
    assert!(!error.is_abort());
    let error = f.call("p", "recurse", Value::Null).await.unwrap_err();
    assert!(error.message.contains("stack"), "{error}");
}

#[tokio::test]
async fn plugins_create_read_and_remove_files() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        r#"export default (r) => r.rpc.expose("go", async () => {
          await r.fs.mkdir("a/b");
          await r.fs.writeText("a/b/c.txt", "hi");
          const encoded = await r.fs.readBase64("a/b/c.txt");
          await r.fs.remove("link");
          await r.fs.remove("old.txt");
          await r.fs.mkdir("a/empty");
          return [encoded, await r.fs.list("a")];
        })"#,
    );
    f.write("old.txt", "");
    let kept = tempfile::tempdir().unwrap();
    fs::write(kept.path().join("kept.txt"), "").unwrap();
    std::os::unix::fs::symlink(kept.path(), f.dir.path().join("link")).unwrap();
    f.load("p.ts").await.unwrap();
    assert_eq!(
        f.call("p", "go", Value::Null).await.unwrap(),
        json!(["aGk=", [{"name": "b", "type": "directory"}, {"name": "empty", "type": "directory"}]])
    );
    assert!(!f.dir.path().join("old.txt").exists());
    assert!(!f.dir.path().join("link").is_symlink());
    assert!(kept.path().join("kept.txt").exists());
}

#[tokio::test]
async fn a_plugin_that_fails_to_load_leaves_no_process_behind() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        r#"export default async (r) => {
          r.process.run({ shell: "echo $$ > pid; sleep 300" }).catch(() => {});
          while (!(await r.fs.stat("pid"))?.size) await r.sleep(5);
          throw new Error("boom");
        }"#,
    );
    assert_eq!(f.load("p.ts").await.unwrap_err().message, "boom");
    let pid = fs::read_to_string(f.dir.path().join("pid")).unwrap();
    until_gone(pid.trim()).await;
}

#[tokio::test]
async fn a_plugin_that_never_yields_is_interrupted_and_others_keep_working() {
    let f = Fixture::new();
    f.write(
        "bad.ts",
        "export default (r) => { r.rpc.expose('spin', async () => { await r.sleep(1); for (;;) {} }) }",
    );
    f.write("good.ts", "export default (r) => { r.rpc.expose('ok', () => 1) }");
    f.load("bad.ts").await.unwrap();
    f.load("good.ts").await.unwrap();
    let error = f.call("bad", "spin", Value::Null).await.unwrap_err();
    assert!(error.message.contains("interrupted"), "{error}");
    assert_eq!(f.call("good", "ok", Value::Null).await.unwrap(), json!(1));
}

#[tokio::test]
async fn an_error_that_nobody_awaits_does_not_end_other_calls() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        "export default (r) => r.rpc.expose('go', async () => {
           queueMicrotask(() => { throw new Error('lost'); });
           await r.sleep(1);
           return 1;
         })",
    );
    f.load("p.ts").await.unwrap();
    assert_eq!(f.call("p", "go", Value::Null).await.unwrap(), json!(1));
}

#[tokio::test]
async fn a_plugin_that_runs_out_of_memory_fails_the_call_instead_of_hanging() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        "export default (r) => {
           const fill = () => { const all = []; for (;;) all.push('x'.repeat(1024 * 1024)); };
           r.rpc.expose('at once', () => fill());
           r.rpc.expose('later', async () => { await r.sleep(1); fill(); });
           r.rpc.expose('ok', () => 1);
         }",
    );
    f.write(
        "load.ts",
        "export default () => { 'x'.repeat(100 * 1024 * 1024); }",
    );
    f.load("p.ts").await.unwrap();
    let in_time = async |call: BoxFuture<'_, OpResult>| {
        tokio::time::timeout(Duration::from_secs(20), call)
            .await
            .expect("the call answers instead of hanging")
    };
    for method in ["at once", "later"] {
        let call = f.call("p", method, Value::Null);
        let error = in_time(Box::pin(call)).await.unwrap_err();
        assert_eq!(error.message, "plugin p was stopped: out of memory");
        assert_eq!(f.call("p", "ok", Value::Null).await.unwrap(), json!(1));
    }
    let load = async { f.load("load.ts").await.map(|()| Value::Null) };
    let error = in_time(Box::pin(load)).await.unwrap_err();
    assert_eq!(error.message, "plugin load was stopped: out of memory");
}

#[tokio::test]
async fn a_panicking_host_operation_fails_the_call_instead_of_hanging() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        "export default (r) => {
           r.rpc.expose('panic', () => r.accounts.get('panic'));
           r.rpc.expose('ok', () => 1);
         }",
    );
    f.load("p.ts").await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), f.call("p", "panic", Value::Null))
        .await
        .expect("the call answers instead of hanging");
    let error = result.unwrap_err();
    assert_eq!(error.name, "PanicError");
    assert!(
        error.message.contains("a host operation failed unexpectedly"),
        "{error}"
    );
    assert_eq!(f.call("p", "ok", Value::Null).await.unwrap(), json!(1));
}

#[tokio::test]
async fn cancellation_reaches_the_signal_and_an_unresponsive_handler_is_abandoned() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        "export default (r) => {
           r.rpc.expose('polite', (_, { signal }) => r.sleep(60000, { signal }));
           r.rpc.expose('rude', () => r.sleep(60000));
         }",
    );
    f.load("p.ts").await.unwrap();
    for (method, at_most) in [
        ("polite", Duration::from_secs(1)),
        ("rude", Duration::from_secs(5)),
    ] {
        let cancel = CancellationToken::new();
        let started = Instant::now();
        let (result, ()) = tokio::join!(f.call_with("p", method, Value::Null, cancel.clone()), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            cancel.cancel();
        });
        assert!(result.unwrap_err().is_abort());
        assert!(started.elapsed() < at_most, "{method}");
    }
}

#[tokio::test]
async fn unloading_fails_calls_in_flight_and_a_reload_reads_the_file_again() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        "export default (r) => { r.rpc.expose('hang', () => r.sleep(60000)) }",
    );
    f.load("p.ts").await.unwrap();
    let (result, _) = tokio::join!(f.call("p", "hang", Value::Null), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        f.host.unload("p").await
    });
    assert!(result.unwrap_err().message.contains("unloaded"));
    f.write("p.ts", "export default (r) => { r.rpc.expose('v', () => 2) }");
    f.load("p.ts").await.unwrap();
    assert_eq!(f.call("p", "v", Value::Null).await.unwrap(), json!(2));
}

#[tokio::test]
async fn processes_report_output_exit_timeouts_and_leave_no_children() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        r#"export default (r) => {
          r.rpc.expose("run", (options) => r.process.run(options));
          r.rpc.expose("talk", async () => {
            const cat = await r.process.spawn({ command: "cat" });
            await cat.write("ping");
            const chunk = await cat.read();
            await cat.closeStdin();
            return [chunk.text, (await cat.read()).exit.code];
          });
        }"#,
    );
    f.load("p.ts").await.unwrap();
    let run = async |options: Value| f.call("p", "run", options).await.unwrap();

    let r = run(json!({"shell": "read x; echo out $x; echo err >&2; exit 3", "input": "in\n"})).await;
    assert_eq!(
        (&r["code"], &r["stdout"], &r["stderr"]),
        (&json!(3), &json!("out in\n"), &json!("err\n"))
    );

    let r = run(json!({"shell": "echo abcdef", "maxOutput": 4})).await;
    assert_eq!((&r["stdout"], &r["truncated"]), (&json!("def\n"), &json!(true)));

    let started = Instant::now();
    let r = run(json!({"shell": "sleep 60 & sleep 60", "timeoutMs": 100})).await;
    assert_eq!(r["timedOut"], json!(true));
    assert!(started.elapsed() < Duration::from_secs(2));

    let started = Instant::now();
    let pid = run(json!({"shell": "sleep 300 & echo $!"})).await["stdout"]
        .as_str()
        .unwrap()
        .trim()
        .to_owned();
    assert!(started.elapsed() < Duration::from_secs(20));
    until_gone(&pid).await;

    assert_eq!(
        f.call("p", "talk", Value::Null).await.unwrap(),
        json!(["ping", 0])
    );
}

#[tokio::test]
async fn a_process_that_ignores_the_request_to_stop_is_killed() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        "export default (r) => r.rpc.expose('run', (options) => r.process.run(options))",
    );
    f.load("p.ts").await.unwrap();
    let options = json!({"shell": "trap '' TERM; echo on; while :; do sleep 0.1; done", "timeoutMs": 500});
    let result = tokio::time::timeout(Duration::from_secs(20), f.call("p", "run", options))
        .await
        .expect("the process is killed")
        .unwrap();
    assert_eq!(
        (&result["signal"], &result["timedOut"]),
        (&json!(9), &json!(true))
    );
}

#[tokio::test]
async fn all_output_arrives_however_much_and_however_late_it_is_read() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        r#"export default (r) => {
          r.rpc.expose("run", (options) => r.process.run(options));
          r.rpc.expose("late", async () => {
            const child = await r.process.spawn({
              shell: "i=0; while [ $i -lt 200 ]; do echo $i; i=$((i+1)); sleep 0.005; done; touch done",
            });
            while (!(await r.fs.stat("done"))) await r.sleep(10);
            await r.sleep(700);
            let text = "";
            for (;;) {
              const chunk = await child.read();
              if (chunk.exit) return [text, chunk.exit.code];
              text += chunk.text;
            }
          });
        }"#,
    );
    f.load("p.ts").await.unwrap();
    let numbers = |count: usize| (0..count).map(|i| format!("{i}\n")).collect::<String>();
    let result = f.call("p", "run", json!({"shell": "seq 0 19999"})).await.unwrap();
    assert!(result["stdout"] == numbers(20000), "{}", result["stdout"]);
    assert_eq!(result["truncated"], json!(false));
    assert_eq!(
        f.call("p", "late", Value::Null).await.unwrap(),
        json!([numbers(200), 0])
    );
}

#[tokio::test]
async fn output_cut_inside_a_character_is_still_text() {
    let f = Fixture::new();
    f.write(
        "p.ts",
        "export default (r) => r.rpc.expose('run', (options) => r.process.run(options))",
    );
    f.load("p.ts").await.unwrap();
    let options = json!({"shell": "printf 'a😀bc'", "maxOutput": 3});
    let result = f.call("p", "run", options).await.unwrap();
    assert_eq!(
        (&result["stdout"], &result["truncated"]),
        (&json!("bc"), &json!(true))
    );
}

#[tokio::test]
async fn http_streams_server_sent_events() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let _ = socket.read(&mut [0; 4096]).await;
        let head = "HTTP/1.1 201 Created\r\nX-Kind: sse\r\nConnection: close\r\n\r\n";
        socket.write_all(head.as_bytes()).await.unwrap();
        for part in [": note\nevent: a\nda", "ta: 1\ndata: 2\r\n\r\n", "data: end"] {
            socket.write_all(part.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    });
    let f = Fixture::new();
    f.write(
        "p.ts",
        r#"export default (r) => r.rpc.expose("get", async (url) => {
          const response = await r.http.fetch(url);
          const events = [];
          for await (const event of response.events()) events.push(event);
          return { status: response.status, kind: response.headers["x-kind"], events };
        })"#,
    );
    f.load("p.ts").await.unwrap();
    assert_eq!(
        f.call("p", "get", json!(url)).await.unwrap(),
        json!({"status": 201, "kind": "sse", "events": [
            {"event": "a", "data": "1\n2"},
            {"event": "message", "data": "end"},
        ]})
    );
}

fn paths_in(dir: &Path) -> rholet_store::Paths {
    rholet_store::Paths {
        config_dir: dir.join("c"),
        data_dir: dir.join("d"),
        state_dir: dir.join("s"),
        runtime_dir: dir.join("r"),
    }
}

#[test]
fn a_plugin_cannot_take_the_place_of_another_or_leave_the_plugin_directory() {
    use rholet_plugin::install::{install, remove};
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let source = |file: &str| {
        let path = dir.path().join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "export default () => {}").unwrap();
        path.to_str().unwrap().to_owned()
    };
    let plugin = |dir_name: &str, name: &str| {
        source(&format!("{dir_name}/index.ts"));
        let root = dir.path().join(dir_name);
        fs::write(root.join("rholet.toml"), format!("name = \"{name}\"")).unwrap();
        root.to_str().unwrap().to_owned()
    };
    let installed = || {
        let entries = fs::read_dir(paths.plugins_dir()).unwrap();
        let mut names: Vec<_> = entries.map(|e| e.unwrap().file_name()).collect();
        names.sort();
        names
    };

    install(&paths, &plugin("first", "hello")).unwrap();
    let error = install(&paths, &source("hello.ts")).unwrap_err();
    assert_eq!(
        error.to_string(),
        "plugin hello is already installed; remove it first"
    );
    for name in ["../escaped", "", "Hello", "a b", "-a"] {
        let error = install(&paths, &plugin("second", name)).unwrap_err();
        assert!(error.to_string().contains("must consist of"), "{error}");
    }
    assert_eq!(installed(), ["hello"]);

    fs::write(paths.plugins_dir().join("copied.ts"), "export default () => {}").unwrap();
    remove(&paths, "copied").unwrap();
    assert_eq!(installed(), ["hello"]);
}

#[test]
fn installs_updates_and_removes_plugins_from_git_and_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let paths = paths_in(dir.path());
    let repo = dir.path().join("repo");
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-C"])
            .arg(&repo)
            .args(args)
            .status()
            .unwrap();
        assert!(status.success());
    };
    let commit = |version: &str| {
        fs::write(
            repo.join("rholet.toml"),
            format!("name = \"hello\"\nversion = \"{version}\"\n"),
        )
        .unwrap();
        fs::write(repo.join("index.ts"), "export default () => {}").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-qm", version]);
    };
    fs::create_dir(&repo).unwrap();
    git(&["init", "-q", "-b", "main"]);
    commit("1.0.0");
    git(&["tag", "v1"]);

    let url = format!("file://{}", repo.display());
    let version = || {
        let path = paths.plugins_dir().join("hello");
        PluginSpec::read(Path::new(&path), PluginSource::Installed)
            .unwrap()
            .manifest
            .version
    };
    use rholet_plugin::install::{install, remove, update};
    assert_eq!(install(&paths, &url).unwrap().manifest.name, "hello");
    assert!(install(&paths, &url).is_err());
    commit("2.0.0");
    assert_eq!(update(&paths, None).unwrap().len(), 1);
    assert_eq!(version(), "2.0.0");
    assert!(update(&paths, None).unwrap().is_empty());
    remove(&paths, "hello").unwrap();

    install(&paths, &format!("{url}#v1")).unwrap();
    assert!(update(&paths, Some("hello")).unwrap().is_empty());
    assert_eq!(version(), "1.0.0");
    let broken = paths.plugins_dir().join("broken");
    std::os::unix::fs::symlink(dir.path().join("gone"), &broken).unwrap();
    assert!(update(&paths, Some("hello")).unwrap().is_empty());
    let error = update(&paths, Some("broken")).unwrap_err();
    assert!(error.to_string().starts_with("cannot open plugin"), "{error}");
    remove(&paths, "broken").unwrap();
    remove(&paths, "hello").unwrap();

    install(&paths, repo.to_str().unwrap()).unwrap();
    fs::write(
        repo.join("rholet.toml"),
        "name = \"hello\"\nversion = \"3.0.0\"\n",
    )
    .unwrap();
    assert_eq!(version(), "3.0.0");
    assert!(update(&paths, None).unwrap().is_empty());
    remove(&paths, "hello").unwrap();
    assert!(repo.join("index.ts").is_file());
    assert!(remove(&paths, "hello").is_err());
}

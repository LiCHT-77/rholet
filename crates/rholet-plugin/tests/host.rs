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

#[tokio::test]
async fn runs_typescript_across_modules_and_passes_config() {
    let f = Fixture::new();
    f.write("data.json", r#"{"mark": "!"}"#);
    f.write(
        "lib.ts",
        "export enum Mood { Good = 'good' }\nexport const twice = (n: number): number => n * 2;",
    );
    f.write(
        "main.ts",
        r#"
        import { definePlugin, type Rholet } from "@rholet/sdk";
        import { Mood, twice } from "./lib.js";
        import data from "./data.json";
        export default definePlugin(async (rholet: Rholet) => {
          await rholet.sleep(1);
          rholet.rpc.expose("go", (n: number) => `${rholet.config.greeting} ${twice(n)} ${Mood.Good}${data.mark}`);
        });"#,
    );
    f.load("main.ts").await.unwrap();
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

    let pid = run(json!({"shell": "sleep 61 & echo $!"})).await["stdout"]
        .as_str()
        .unwrap()
        .trim()
        .to_owned();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let state = std::process::Command::new("ps")
        .args(["-o", "stat=", "-p", &pid])
        .output()
        .unwrap()
        .stdout;
    assert!(
        state.is_empty() || state.starts_with(b"Z"),
        "{}",
        String::from_utf8_lossy(&state)
    );

    assert_eq!(
        f.call("p", "talk", Value::Null).await.unwrap(),
        json!(["ping", 0])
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

#[test]
fn installs_updates_and_removes_plugins_from_git_and_from_disk() {
    let dir = tempfile::tempdir().unwrap();
    let paths = rholet_store::Paths {
        config_dir: dir.path().join("c"),
        data_dir: dir.path().join("d"),
        state_dir: dir.path().join("s"),
        runtime_dir: dir.path().join("r"),
    };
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
    remove(&paths, "hello").unwrap();

    install(&paths, repo.to_str().unwrap()).unwrap();
    fs::write(
        repo.join("rholet.toml"),
        "name = \"hello\"\nversion = \"3.0.0\"\n",
    )
    .unwrap();
    assert_eq!(version(), "3.0.0");
    remove(&paths, "hello").unwrap();
    assert!(repo.join("index.ts").is_file());
    assert!(remove(&paths, "hello").is_err());
}

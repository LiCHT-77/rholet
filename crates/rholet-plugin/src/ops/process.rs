use super::{
    resources::{Resources, Rid, parse, resolve},
    utf8::Utf8Stream,
};
use crate::error::{OpResult, PluginError};
use rustix::process::{Pid, Signal, kill_process_group};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::Cell, collections::BTreeMap, os::unix::process::ExitStatusExt, process::Stdio, rc::Rc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, mpsc},
    task::spawn_local,
    time::timeout,
};

const TERM_GRACE: Duration = Duration::from_secs(2);
/// How long to keep reading after the child exits, for a background grandchild that inherited
/// its pipes.
const PIPE_GRACE: Duration = Duration::from_millis(300);

pub struct Process {
    group: Pid,
    exited: Rc<Cell<bool>>,
    stdin: Mutex<Option<ChildStdin>>,
    output: Mutex<mpsc::Receiver<Value>>,
}

impl Drop for Process {
    fn drop(&mut self) {
        if !self.exited.get() {
            let _ = kill_process_group(self.group, Signal::KILL);
        }
    }
}

#[derive(Deserialize)]
struct Spawn {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    shell: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    stdin: bool,
}

async fn pump(stream: &'static str, mut pipe: impl AsyncRead + Unpin, output: mpsc::Sender<Value>) {
    let mut buffer = vec![0; 16 * 1024];
    let mut utf8 = Utf8Stream::default();
    loop {
        let read = pipe.read(&mut buffer).await.unwrap_or(0);
        let text = if read == 0 {
            utf8.finish()
        } else {
            utf8.push(&buffer[..read])
        };
        if !text.is_empty()
            && output
                .send(json!({"stream": stream, "text": text}))
                .await
                .is_err()
        {
            return;
        }
        if read == 0 {
            return;
        }
    }
}

async fn supervise(mut child: Child, group: Pid, exited: Rc<Cell<bool>>, output: mpsc::Sender<Value>) {
    let stdout = spawn_local(pump(
        "stdout",
        child.stdout.take().expect("piped"),
        output.clone(),
    ));
    let stderr = spawn_local(pump(
        "stderr",
        child.stderr.take().expect("piped"),
        output.clone(),
    ));
    let status = child.wait().await;
    exited.set(true);
    for mut reader in [stdout, stderr] {
        // A slow reader of `output` must not count against the grace period.
        while timeout(PIPE_GRACE, &mut reader).await.is_err() {
            if output.capacity() > 0 {
                reader.abort();
                break;
            }
        }
    }
    let _ = kill_process_group(group, Signal::KILL);
    let exit = match status {
        Ok(status) => json!({"code": status.code(), "signal": status.signal()}),
        Err(_) => json!({"code": null, "signal": null}),
    };
    let _ = output.send(json!({"exit": exit})).await;
}

impl Resources {
    pub(super) fn process_spawn(&self, args: Value) -> OpResult {
        let args: Spawn = parse(args)?;
        let mut command = match (&args.command, &args.shell) {
            (Some(program), None) => {
                let mut command = Command::new(program);
                command.args(&args.args);
                command
            }
            (None, Some(script)) => {
                let mut command = Command::new("/bin/sh");
                command.arg("-c").arg(script);
                command
            }
            _ => return Err(PluginError::new("pass either `command` or `shell`")),
        };
        let mut child = command
            .current_dir(
                args.cwd
                    .as_deref()
                    .map_or_else(|| self.cwd().to_owned(), |dir| resolve(self.cwd(), dir)),
            )
            .envs(&args.env)
            .stdin(if args.stdin { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| {
                PluginError::new(format!(
                    "cannot start {}: {e}",
                    args.command.as_deref().unwrap_or("/bin/sh")
                ))
            })?;
        let pid = child
            .id()
            .and_then(|id| Pid::from_raw(id as i32))
            .expect("a child that was not waited for");
        let (sender, output) = mpsc::channel(64);
        let exited = Rc::new(Cell::new(false));
        let process = Process {
            group: pid,
            exited: exited.clone(),
            stdin: Mutex::new(child.stdin.take()),
            output: Mutex::new(output),
        };
        spawn_local(supervise(child, pid, exited, sender));
        let rid = self.insert(process);
        Ok(json!({"rid": rid, "pid": pid.as_raw_nonzero()}))
    }

    fn process(&self, rid: u32) -> OpResult<Rc<Process>> {
        self.get(rid, "the process handle is closed")
    }

    pub(super) async fn process_read(&self, args: Value) -> OpResult {
        let process = self.process(parse::<Rid>(args)?.rid)?;
        let chunk = process.output.lock().await.recv().await;
        Ok(chunk.unwrap_or_else(|| json!({"exit": {"code": null, "signal": null}})))
    }

    pub(super) async fn process_write(&self, args: Value) -> OpResult {
        #[derive(Deserialize)]
        struct Args {
            rid: u32,
            text: String,
        }
        let args: Args = parse(args)?;
        let process = self.process(args.rid)?;
        let mut stdin = process.stdin.lock().await;
        let stdin = stdin
            .as_mut()
            .ok_or_else(|| PluginError::new("stdin is closed"))?;
        stdin.write_all(args.text.as_bytes()).await?;
        stdin.flush().await?;
        Ok(Value::Null)
    }

    pub(super) async fn process_close_stdin(&self, args: Value) -> OpResult {
        self.process(parse::<Rid>(args)?.rid)?.stdin.lock().await.take();
        Ok(Value::Null)
    }

    pub(super) fn process_kill(&self, args: Value) -> OpResult {
        let process = self.process(parse::<Rid>(args)?.rid)?;
        if process.exited.get() {
            return Ok(Value::Null);
        }
        let _ = kill_process_group(process.group, Signal::TERM);
        let (exited, group) = (process.exited.clone(), process.group);
        spawn_local(async move {
            tokio::time::sleep(TERM_GRACE).await;
            if !exited.get() {
                let _ = kill_process_group(group, Signal::KILL);
            }
        });
        Ok(Value::Null)
    }
}

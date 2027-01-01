use crate::session::Session;
use rholet_plugin::{PluginError, host::OpResult};
use rholet_protocol::{
    Event, Exec, ExecId, ExecStatus,
    method::{ExecOutput, ExecReadParams, ExecWaitParams, ExecWaitReason, ExecWaitResult},
    now_ms,
};
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    fs::{File, OpenOptions},
    io::{Read, Seek, SeekFrom, Write},
    os::unix::fs::OpenOptionsExt,
    os::unix::process::{CommandExt, ExitStatusExt},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::sync::watch;

const TERM_GRACE: Duration = Duration::from_secs(2);
const PIPE_GRACE: Duration = Duration::from_millis(300);
const DEFAULT_WAIT_MS: u64 = 30_000;
const DEFAULT_READ_BYTES: usize = 64 * 1024;
const MAX_READ_BYTES: usize = 1024 * 1024;

pub struct ExecProcess {
    info: Mutex<Exec>,
    log: Mutex<Option<File>>,
    output_bytes: AtomicU64,
    version: watch::Sender<u64>,
    stop_requested: AtomicBool,
    active_pumps: AtomicUsize,
    group: i32,
}

impl ExecProcess {
    fn new(info: Exec, log: File) -> Self {
        Self {
            info: Mutex::new(info),
            log: Mutex::new(Some(log)),
            output_bytes: AtomicU64::new(0),
            version: watch::channel(0).0,
            stop_requested: AtomicBool::new(false),
            active_pumps: AtomicUsize::new(2),
            group: 0,
        }
    }

    fn recovered(info: Exec) -> Self {
        let output_bytes = std::fs::metadata(&info.log_path).map_or(0, |meta| meta.len());
        let group = info.pid as i32;
        Self {
            info: Mutex::new(info),
            log: Mutex::new(None),
            output_bytes: AtomicU64::new(output_bytes),
            version: watch::channel(0).0,
            stop_requested: AtomicBool::new(false),
            active_pumps: AtomicUsize::new(0),
            group,
        }
    }

    fn info(&self) -> Exec {
        self.info.lock().unwrap().clone()
    }

    fn running(&self) -> bool {
        self.info.lock().unwrap().status == ExecStatus::Running
    }

    fn output_len(&self) -> u64 {
        self.output_bytes.load(Ordering::Relaxed)
    }

    fn bump(&self) {
        self.version.send_modify(|version| *version += 1);
    }

    fn note_log_error(&self, error: std::io::Error) {
        let mut info = self.info.lock().unwrap();
        if info.log_error.is_none() {
            info.log_error = Some(format!("the output log could not be written: {error}"));
        }
    }
}

#[derive(Deserialize)]
pub struct ExecStart {
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    shell: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

fn display_command(start: &ExecStart) -> String {
    match (&start.command, &start.shell) {
        (Some(command), None) => std::iter::once(command.clone())
            .chain(start.args.iter().cloned())
            .collect::<Vec<_>>()
            .join(" "),
        (None, Some(shell)) => shell.clone(),
        _ => String::new(),
    }
}

fn resolve_cwd(base: &Path, cwd: Option<&str>) -> PathBuf {
    match cwd {
        Some(cwd) => {
            let path = PathBuf::from(cwd);
            if path.is_absolute() { path } else { base.join(path) }
        }
        None => base.to_owned(),
    }
}

/// Length of a UTF-8 character at the end of `bytes` whose remaining bytes are missing.
fn unfinished_character(bytes: &[u8]) -> usize {
    for length in 1..=bytes.len().min(3) {
        let width = match bytes[bytes.len() - length] {
            0x80..=0xbf => continue,
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => 1,
        };
        return if width > length { length } else { 0 };
    }
    0
}

fn pump(mut pipe: impl Read + Send + 'static, process: Arc<ExecProcess>, done: std::sync::mpsc::Sender<()>) {
    let mut buffer = [0; 16 * 1024];
    let mut held = 0;
    loop {
        let read = pipe.read(&mut buffer[held..]).unwrap_or(0);
        let filled = held + read;
        // The log is read while it grows, so a character split between two reads waits for its rest.
        held = if read == 0 {
            0
        } else {
            unfinished_character(&buffer[..filled])
        };
        let ready = filled - held;
        let written = {
            let mut guard = process.log.lock().unwrap();
            match guard.as_mut().map(|log| log.write_all(&buffer[..ready])) {
                Some(Ok(())) => true,
                Some(Err(error)) => {
                    process.note_log_error(error);
                    guard.take();
                    false
                }
                None => false,
            }
        };
        if written {
            process.output_bytes.fetch_add(ready as u64, Ordering::Relaxed);
            process.bump();
        }
        if read == 0 {
            break;
        }
        buffer.copy_within(ready..filled, 0);
    }
    if process.active_pumps.fetch_sub(1, Ordering::AcqRel) == 1 {
        process.log.lock().unwrap().take();
    }
    let _ = done.send(());
    process.bump();
}

#[cfg(target_os = "linux")]
fn parse_stat(stat: &str) -> Option<(char, i32)> {
    let (_, fields) = stat.rsplit_once(')')?;
    let mut fields = fields.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let pgrp = fields.nth(1)?.parse().ok()?;
    Some((state, pgrp))
}

// /proc/<pid>/stat describes only the main thread. A thread-group leader can be a zombie while
// worker threads keep the process alive, so a zombie leader needs one level of task inspection.
#[cfg(target_os = "linux")]
fn inspect_process(path: &Path, group: i32) -> (bool, bool) {
    let Ok(stat) = std::fs::read_to_string(path.join("stat")) else {
        return (false, false);
    };
    let Some((state, pgrp)) = parse_stat(&stat) else {
        return (false, false);
    };
    if pgrp != group {
        return (false, false);
    }
    if state != 'Z' {
        return (true, true);
    }
    let Ok(tasks) = std::fs::read_dir(path.join("task")) else {
        return (true, true);
    };
    let mut saw_thread = false;
    for task in tasks.flatten() {
        if !task
            .file_name()
            .to_string_lossy()
            .chars()
            .all(|c| c.is_ascii_digit())
        {
            continue;
        }
        if let Ok(stat) = std::fs::read_to_string(task.path().join("stat"))
            && let Some((state, _)) = parse_stat(&stat)
        {
            saw_thread = true;
            if state != 'Z' {
                return (true, true);
            }
        }
    }
    // A race that hides every thread is unknown; keep the execution alive rather than losing it.
    (true, !saw_thread)
}

#[cfg(target_os = "linux")]
fn group_alive(group: i32) -> bool {
    let mut saw_member = false;
    if let Ok(entries) = std::fs::read_dir("/proc") {
        for entry in entries.flatten() {
            let numeric = entry
                .file_name()
                .to_string_lossy()
                .chars()
                .all(|c| c.is_ascii_digit());
            if !numeric {
                continue;
            }
            let (member, live) = inspect_process(&entry.path(), group);
            if member {
                saw_member = true;
                if live {
                    return true;
                }
            }
        }
    }
    // If hidepid or a race kept us from inspecting members, fall back to the group probe.
    !saw_member && Pid::from_raw(group).is_some_and(|pid| test_kill_process_group(pid).is_ok())
}

#[cfg(not(target_os = "linux"))]
fn group_alive(group: i32) -> bool {
    Pid::from_raw(group).is_some_and(|pid| test_kill_process_group(pid).is_ok())
}

fn monitor(
    mut child: Child,
    process: Arc<ExecProcess>,
    session: Weak<Session>,
    exec_id: ExecId,
    done: std::sync::mpsc::Receiver<()>,
) {
    let status = child.wait();
    // The execution owns the whole process group, not just the shell or command that started it.
    // A command can therefore put work in the background without losing logging or cleanup.
    // Pipe EOF usually proves liveness without scanning /proc; the slow timeout only detects a
    // descendant that escaped its group while keeping a pipe open.
    let mut pumps_done = 0;
    while group_alive(process.group) {
        if pumps_done == 2 {
            thread::sleep(Duration::from_millis(100));
            continue;
        }
        match done.recv_timeout(Duration::from_secs(2)) {
            Ok(()) => pumps_done += 1,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => pumps_done = 2,
        }
    }
    // Once the group is empty its pipes are closed too. Give the pump threads a brief chance to
    // flush what they already read.
    while pumps_done < 2 {
        match done.recv_timeout(PIPE_GRACE) {
            Ok(()) => pumps_done += 1,
            Err(_) => break,
        }
    }
    let stop = process.stop_requested.load(Ordering::Relaxed);
    let (code, signal) = match status {
        Ok(status) => (status.code(), status.signal()),
        Err(_) => (None, None),
    };
    if let Some(session) = session.upgrade() {
        session.finish_exec(
            &exec_id,
            if stop {
                ExecStatus::Stopped
            } else {
                ExecStatus::Exited
            },
            code,
            signal,
        );
    }
}

fn kill_group(group: i32, signal: Signal) {
    if let Some(pid) = Pid::from_raw(group) {
        let _ = kill_process_group(pid, signal);
    }
}

fn finish_reason(exec: &Exec) -> Option<ExecWaitReason> {
    match exec.status {
        ExecStatus::Running => None,
        ExecStatus::Exited => Some(ExecWaitReason::Exited),
        ExecStatus::Stopped => Some(ExecWaitReason::Stopped),
        ExecStatus::Interrupted => Some(ExecWaitReason::Interrupted),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::parse_stat;

    #[test]
    fn linux_stat_parsing_handles_spaces_in_command_names() {
        assert_eq!(parse_stat("123 (worker) Z 1 456 7"), Some(('Z', 456)));
        assert_eq!(parse_stat("123 (odd name) S 1 456 7"), Some(('S', 456)));
    }
}

fn read_exact_at(file: &mut File, offset: u64, len: usize) -> std::io::Result<Vec<u8>> {
    let mut bytes = vec![0; len];
    file.seek(SeekFrom::Start(offset))?;
    let mut read = 0;
    while read < len {
        let n = file.read(&mut bytes[read..])?;
        if n == 0 {
            break;
        }
        read += n;
    }
    bytes.truncate(read);
    Ok(bytes)
}

impl Session {
    pub fn recover_execs(self: &Arc<Self>) {
        let execs = self.hub.read(|state| state.execs.clone());
        for exec in execs {
            let running = exec.status == ExecStatus::Running;
            let id = exec.id.clone();
            self.execs
                .lock()
                .unwrap()
                .insert(id.clone(), Arc::new(ExecProcess::recovered(exec)));
            if running {
                // The output pump stopped with the previous session process. Whether the command
                // itself still runs is unknown, so the durable record ends here instead of pretending
                // that later output is being captured.
                self.finish_exec(&id, ExecStatus::Interrupted, None, None);
            }
        }
    }

    pub fn exec_process(&self, id: &ExecId) -> OpResult<Arc<ExecProcess>> {
        self.execs
            .lock()
            .unwrap()
            .get(id)
            .cloned()
            .ok_or_else(|| PluginError::new(format!("there is no exec {id}")))
    }

    pub fn start_exec(self: &Arc<Self>, start: ExecStart) -> OpResult<Exec> {
        if start.command.is_some() == start.shell.is_some() {
            return Err(PluginError::new("pass either `command` or `shell`"));
        }
        let session_id = self.hub.read(|s| s.meta.id.clone());
        let exec_id = ExecId::generate();
        let dir = self.paths.execs_dir(&session_id);
        std::fs::create_dir_all(&dir).map_err(PluginError::from)?;
        let log_path = self.paths.exec_log_file(&session_id, &exec_id);
        let log = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&log_path)
            .map_err(PluginError::from)?;
        let base = PathBuf::from(self.hub.read(|s| s.meta.cwd.clone()));
        let cwd = resolve_cwd(&base, start.cwd.as_deref());
        let display = display_command(&start);
        // Keep the real command behind a one-byte stdin gate. The session can then commit
        // ExecStarted before any user code runs, rather than spawning a crash window first.
        let mut command = match (&start.command, &start.shell) {
            (Some(program), None) => {
                let mut command = Command::new("/bin/sh");
                command
                    .arg("-c")
                    .arg("IFS= read -r _; exec \"$@\"")
                    .arg("rholet-exec")
                    .arg(program)
                    .args(&start.args);
                command
            }
            (None, Some(script)) => {
                let mut command = Command::new("/bin/sh");
                command
                    .arg("-c")
                    .arg("IFS= read -r _; exec /bin/sh -c \"$1\"")
                    .arg("rholet-exec")
                    .arg(script);
                command
            }
            _ => unreachable!(),
        };
        let mut child = command
            .current_dir(&cwd)
            .envs(&start.env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn()
            .map_err(|e| PluginError::new(format!("cannot start {display}: {e}")))?;
        let pid = child.id();
        let info = Exec {
            id: exec_id.clone(),
            pid,
            command: display,
            cwd: cwd.to_string_lossy().into_owned(),
            log_path: log_path.to_string_lossy().into_owned(),
            status: ExecStatus::Running,
            log_error: None,
            exit_code: None,
            exit_signal: None,
            started_at: now_ms(),
            finished_at: None,
        };
        let mut process = ExecProcess::new(info.clone(), log);
        process.group = pid as i32;
        let process = Arc::new(process);
        self.execs
            .lock()
            .unwrap()
            .insert(exec_id.clone(), process.clone());
        if let Err(error) = self.hub.commit(Event::ExecStarted { exec: info.clone() }) {
            self.execs.lock().unwrap().remove(&exec_id);
            if let Some(pid) = Pid::from_raw(pid as i32) {
                let _ = kill_process_group(pid, Signal::KILL);
            }
            let _ = child.kill();
            let _ = child.wait();
            return Err(PluginError::new(error));
        }
        if let Some(mut gate) = child.stdin.take() {
            // A write error means the wrapper died before it could start the command; the monitor
            // records that exit normally. Dropping the gate closes the pipe either way.
            let _ = gate.write_all(b"\n");
        }

        let (done, finished) = std::sync::mpsc::channel();
        for pipe in [
            child
                .stdout
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
            child
                .stderr
                .take()
                .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
        ]
        .into_iter()
        .flatten()
        {
            thread::spawn({
                let (process, done) = (process.clone(), done.clone());
                move || pump(pipe, process, done)
            });
        }
        drop(done);
        thread::spawn({
            let (process, session, exec_id) = (process.clone(), Arc::downgrade(self), exec_id.clone());
            move || monitor(child, process, session, exec_id, finished)
        });
        Ok(info)
    }

    pub fn finish_exec(
        &self,
        id: &ExecId,
        status: ExecStatus,
        exit_code: Option<i32>,
        exit_signal: Option<i32>,
    ) {
        let Some(process) = self.execs.lock().unwrap().get(id).cloned() else {
            return;
        };
        let finished_at = now_ms();
        if process.info.lock().unwrap().status.is_finished() {
            return;
        }
        // The process is gone even when the journal cannot say so. Waiters have to learn that, and
        // its process group must not be signalled again.
        if let Err(error) = self.hub.commit(Event::ExecFinished {
            exec_id: id.clone(),
            status,
            exit_code,
            exit_signal,
            finished_at,
        }) {
            tracing::error!("cannot record the end of exec {id}: {error}");
        }
        {
            let mut info = process.info.lock().unwrap();
            if info.status.is_finished() {
                return;
            }
            info.status = status;
            info.exit_code = exit_code;
            info.exit_signal = exit_signal;
            info.finished_at = Some(finished_at);
        }
        process.bump();
    }

    pub async fn wait_exec(self: &Arc<Self>, params: ExecWaitParams) -> OpResult<ExecWaitResult> {
        let process = self.exec_process(&params.exec_id)?;
        let mut version = process.version.subscribe();
        let prompt = self.hub.wait_for(|state| (!state.queue.is_empty()).then_some(()));
        tokio::pin!(prompt);
        let timeout = tokio::time::sleep(Duration::from_millis(
            params.timeout_ms.unwrap_or(DEFAULT_WAIT_MS),
        ));
        tokio::pin!(timeout);
        let result = loop {
            let info = process.info();
            if let Some(reason) = finish_reason(&info) {
                break (info, reason);
            }
            if params.offset.is_some_and(|offset| process.output_len() > offset) {
                break (info, ExecWaitReason::Output);
            }
            tokio::select! {
                _ = version.changed() => continue,
                _ = &mut prompt => break (process.info(), ExecWaitReason::Prompt),
                _ = &mut timeout => break (process.info(), ExecWaitReason::Timeout),
            }
        };
        let (info, reason) = result;
        let (info, reason) = if matches!(reason, ExecWaitReason::Prompt | ExecWaitReason::Timeout) {
            let current = process.info();
            finish_reason(&current).map_or((info, reason), |finished| (current, finished))
        } else {
            (info, reason)
        };
        Ok(ExecWaitResult { exec: info, reason })
    }

    pub fn read_exec(&self, params: ExecReadParams) -> OpResult<ExecOutput> {
        let process = self.exec_process(&params.exec_id)?;
        let info = process.info();
        let path = PathBuf::from(&info.log_path);
        let total = std::fs::metadata(&path).map_or_else(
            |_| process.output_len(),
            |meta| meta.len().max(process.output_len()),
        );
        let start = params.offset.unwrap_or(0).min(total);
        let end = total;
        let max = params
            .max_output
            .unwrap_or(DEFAULT_READ_BYTES)
            .clamp(1, MAX_READ_BYTES);
        let pending = end - start;
        let mut file = File::open(&path).map_err(PluginError::from)?;
        let (text, truncated) = if pending <= max as u64 {
            let bytes = read_exact_at(&mut file, start, pending as usize).map_err(PluginError::from)?;
            (String::from_utf8_lossy(&bytes).into_owned(), false)
        } else {
            let head_len = max / 2;
            let tail_len = max - head_len;
            let mut head = read_exact_at(&mut file, start, head_len).map_err(PluginError::from)?;
            head.truncate(head.len() - unfinished_character(&head));
            let tail_start = end.saturating_sub(tail_len as u64);
            let mut tail = read_exact_at(&mut file, tail_start, tail_len).map_err(PluginError::from)?;
            let cut = tail
                .iter()
                .take(3)
                .take_while(|byte| *byte & 0xc0 == 0x80)
                .count();
            tail.drain(..cut);
            let omitted = pending - head.len() as u64 - tail.len() as u64;
            let marker = format!(
                "\n(... {omitted} bytes omitted; the full output is in {} ...)\n",
                info.log_path
            );
            (
                format!(
                    "{}{}{}",
                    String::from_utf8_lossy(&head),
                    marker,
                    String::from_utf8_lossy(&tail)
                ),
                true,
            )
        };
        Ok(ExecOutput {
            text,
            offset: start,
            next_offset: end,
            total_bytes: total,
            truncated,
        })
    }

    pub fn stop_exec(&self, id: &ExecId) -> OpResult<Exec> {
        let process = self.exec_process(id)?;
        if !process.running() {
            return Ok(process.info());
        }
        process.stop_requested.store(true, Ordering::Relaxed);
        kill_group(process.group, Signal::TERM);
        let delayed = process.clone();
        thread::spawn(move || {
            thread::sleep(TERM_GRACE);
            if delayed.running() {
                kill_group(delayed.group, Signal::KILL);
            }
        });
        Ok(process.info())
    }

    pub async fn stop_execs(&self) {
        let ids: Vec<_> = self
            .execs
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, process)| process.running())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let _ = self.stop_exec(&id);
        }
        for _ in 0..30 {
            if !self
                .execs
                .lock()
                .unwrap()
                .values()
                .any(|process| process.running())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        tracing::warn!("some execs did not stop before the session ended");
    }

    pub fn list_execs(&self) -> serde_json::Value {
        let mut execs: Vec<_> = self
            .execs
            .lock()
            .unwrap()
            .values()
            .map(|process| process.info())
            .collect();
        execs.sort_by_key(|exec| exec.started_at);
        json!(execs)
    }
}

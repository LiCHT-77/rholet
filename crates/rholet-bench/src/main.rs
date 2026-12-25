use anyhow::{Context, Result, ensure};
use clap::Parser;
use rholet_client::{Endpoint, Live, LocalBroker, SessionConnection, Update};
use rholet_protocol::{
    Event, SessionId,
    method::{CreateParams, session as session_methods},
};
use rholet_store::{Paths, lock};
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};
use tokio::{io::AsyncWriteExt, net::UnixStream, time::sleep};

const PLUGIN: &str = r#"
export default (rholet) => {
  rholet.providers.register({
    id: "bench",
    async *stream() { yield { type: "text", text: "ok" }; },
  });
  rholet.rpc.expose("emit", (sent) => rholet.events.emit("tick", sent));
};
"#;

#[derive(Parser)]
struct Args {
    /// The rh binary to measure
    #[arg(long)]
    rh: Option<PathBuf>,
    /// Sessions to start
    #[arg(long, default_value_t = 30)]
    starts: usize,
    /// Clients that read events
    #[arg(long, default_value_t = 8)]
    clients: usize,
    /// Events to send
    #[arg(long, default_value_t = 1000)]
    events: usize,
    /// Seconds to watch an idle session
    #[arg(long, default_value_t = 10)]
    idle: u64,
    /// Extra turns to run in one session
    #[arg(long, default_value_t = 0)]
    turns: usize,
    /// Megabytes of superseded journal updates to write
    #[arg(long, default_value_t = 0)]
    journal_mb: u64,
    /// Compact the context at this many estimated tokens
    #[arg(long)]
    context_tokens: Option<u64>,
}

/// Linux reports CPU time to user space in this unit on every architecture.
const CLOCK_TICKS: u64 = 100;

struct Usage {
    memory_kib: u64,
    cpu: Duration,
    fds: usize,
}

fn usage(pid: u32) -> Result<Usage> {
    if let Ok(rollup) = fs::read_to_string(format!("/proc/{pid}/smaps_rollup")) {
        let pss = rollup
            .lines()
            .find_map(|l| l.strip_prefix("Pss:"))
            .context("no Pss")?;
        let memory_kib = pss.trim().trim_end_matches(" kB").parse()?;
        let stat = fs::read_to_string(format!("/proc/{pid}/stat"))?;
        let fields = stat
            .rsplit_once(')')
            .context("unexpected /proc/pid/stat")?
            .1
            .split_whitespace();
        let ticks: u64 = fields
            .skip(11)
            .take(2)
            .map(|n| n.parse::<u64>())
            .sum::<Result<_, _>>()?;
        let fds = fs::read_dir(format!("/proc/{pid}/fd")).map_or(0, |entries| entries.count());
        return Ok(Usage {
            memory_kib,
            cpu: Duration::from_millis(ticks * 1000 / CLOCK_TICKS),
            fds,
        });
    }
    let output = Command::new("ps")
        .args(["-o", "rss=,time=", "-p", &pid.to_string()])
        .output()?;
    let output = String::from_utf8(output.stdout)?;
    let mut fields = output.split_whitespace();
    let memory_kib = fields.next().context("the process is gone")?.parse()?;
    let time = fields.next().context("ps printed no time")?;
    let seconds = time
        .split([':', '-'])
        .try_fold(0.0, |sum, part| part.parse::<f64>().map(|n| sum * 60.0 + n))?;
    Ok(Usage {
        memory_kib,
        cpu: Duration::from_secs_f64(seconds),
        fds: 0,
    })
}

fn report(name: &str, mut samples: Vec<Duration>) {
    samples.sort();
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q).round() as usize].as_secs_f64() * 1000.0;
    println!(
        "{name:<44} p50 {:>8.3} ms   p99 {:>8.3} ms   n={}",
        at(0.5),
        at(0.99),
        samples.len()
    );
}

struct Bench {
    endpoint: Endpoint,
    paths: Paths,
    cwd: String,
}

impl Bench {
    async fn create(&self) -> Result<SessionId> {
        let params = CreateParams {
            cwd: Some(self.cwd.clone()),
            ..Default::default()
        };
        Ok(self.endpoint.connect().await?.create(params).await?)
    }

    async fn attach(&self, id: &SessionId) -> Result<SessionConnection> {
        Ok(self.endpoint.connect().await?.attach(id.as_str()).await?)
    }

    fn usage(&self, id: &SessionId) -> Result<Usage> {
        usage(
            lock::probe(&self.paths.lock_file(id))
                .context("the session is not running")?
                .pid,
        )
    }

    async fn run(&self, args: &Args) -> Result<()> {
        let mut starts = Vec::new();
        let mut sessions = Vec::new();
        for _ in 0..args.starts {
            let started = Instant::now();
            let id = self.create().await?;
            Live::subscribe(&self.attach(&id).await?.rpc).await?;
            starts.push(started.elapsed());
            sessions.push(id);
        }
        report("new session, until a client has its state", starts);
        sleep(Duration::from_secs(1)).await;
        let total: u64 = sessions
            .iter()
            .map(|id| Ok(self.usage(id)?.memory_kib))
            .sum::<Result<u64>>()?;
        let each = total as f64 / sessions.len() as f64 / 1024.0;
        println!(
            "{:<44} {each:>12.1} MiB  over {} sessions",
            "memory of a fresh session (PSS)",
            sessions.len()
        );

        let id = &sessions[0];
        let mut session = self.attach(id).await?;
        Live::subscribe(&session.rpc).await?;
        session
            .rpc
            .call::<Value>("session.prompt", json!({"text": "hi"}))
            .await?;
        session.rpc.call::<Value>("session.wait", json!({})).await?;
        let after = self.usage(id)?.memory_kib as f64 / 1024.0;
        println!(
            "{:<44} {after:>12.1} MiB",
            "memory after a turn, plugins loaded (PSS)"
        );

        sleep(Duration::from_secs(1)).await;
        let before = self.usage(id)?.cpu;
        sleep(Duration::from_secs(args.idle)).await;
        let busy = (self.usage(id)?.cpu - before).as_secs_f64();
        let share = 100.0 * busy / args.idle as f64;
        println!(
            "{:<44} {share:>12.3} %    over {} s, one client",
            "CPU while idle", args.idle
        );

        while session.notifications.try_recv().is_ok() {}
        self.fan_out(id, &session, args).await?;

        if args.turns > 0 {
            self.turns(id, &session, args.turns).await?;
        }
        if args.journal_mb > 0 {
            self.journal(id, &session, args.journal_mb).await?;
        }
        Ok(())
    }

    async fn turns(&self, id: &SessionId, session: &SessionConnection, turns: usize) -> Result<()> {
        let before = self.usage(id)?;
        let journal_before = fs::metadata(self.paths.journal_file(id))?.len();
        let started = Instant::now();
        let mut latencies = Vec::with_capacity(turns);
        for i in 0..turns {
            let sent = Instant::now();
            session
                .rpc
                .call::<Value>(session_methods::PROMPT, json!({"text": format!("turn {i}")}))
                .await?;
            session
                .rpc
                .call::<Value>(session_methods::WAIT, json!({}))
                .await?;
            latencies.push(sent.elapsed());
        }
        let elapsed = started.elapsed();
        report("time for one turn as the session grows", latencies.clone());
        if turns >= 4 {
            let half = turns / 2;
            report("first half of the turns", latencies[..half].to_vec());
            report("second half of the turns", latencies[half..].to_vec());
        }
        let after = self.usage(id)?;
        let journal_after = fs::metadata(self.paths.journal_file(id))?.len();
        println!(
            "{:<44} {:>12.1} MiB  +{} KiB journal, {} fds, {} turns in {:.3}s",
            "memory after a long session (PSS)",
            after.memory_kib as f64 / 1024.0,
            journal_after.saturating_sub(journal_before) / 1024,
            after.fds,
            turns,
            elapsed.as_secs_f64()
        );
        println!(
            "{:<44} {:>12.1} KiB  over {} turns",
            "memory growth per turn",
            (after.memory_kib as f64 - before.memory_kib as f64) / turns as f64,
            turns
        );
        Ok(())
    }

    async fn journal(&self, id: &SessionId, session: &SessionConnection, mb: u64) -> Result<()> {
        let filler = "x".repeat(16 * 1024);
        let target = mb * 1024 * 1024;
        let path = self.paths.journal_file(id);
        let updates = target.div_ceil(filler.len() as u64);
        for update in 0..updates {
            session
                .rpc
                .call::<Value>(
                    session_methods::UPDATE,
                    json!({"title": format!("{update}:{}", filler)}),
                )
                .await?;
        }
        let compacted = fs::metadata(&path)?.len();
        println!(
            "{:<44} {:>12.1} MiB  after {} MiB of superseded updates",
            "journal after compaction",
            compacted as f64 / 1024.0 / 1024.0,
            mb
        );

        let broker = self.endpoint.connect().await?;
        broker.stop(id.as_str()).await?;
        let started = Instant::now();
        let restarted = self.attach(id).await?;
        Live::subscribe(&restarted.rpc).await?;
        println!(
            "{:<44} {:>12.3} ms",
            "restart with a compacted journal",
            started.elapsed().as_secs_f64() * 1000.0
        );
        Ok(())
    }

    async fn fan_out(&self, id: &SessionId, sender: &SessionConnection, args: &Args) -> Result<()> {
        let mut stuck = UnixStream::connect(self.paths.socket_file(id)).await?;
        stuck
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"session.subscribe\"}\n")
            .await?;
        let origin = Instant::now();
        let mut readers = Vec::new();
        for _ in 0..args.clients {
            let mut client = self.attach(id).await?;
            Live::subscribe(&client.rpc).await?;
            let wanted = args.events;
            readers.push(tokio::spawn(async move {
                let mut delays = Vec::with_capacity(wanted);
                while delays.len() < wanted {
                    let notification = client.notifications.recv().await.context("disconnected")?;
                    if let Some(Update::Event(event)) = Update::read(notification)?
                        && let Event::Custom { payload, .. } = event.event
                    {
                        let sent = Duration::from_micros(payload.as_u64().context("no time")?);
                        delays.push(origin.elapsed().saturating_sub(sent));
                    }
                }
                anyhow::Ok(delays)
            }));
        }
        let mut calls = Vec::new();
        for _ in 0..args.events {
            let sent = origin.elapsed();
            let params = json!({"plugin": "bench", "method": "emit", "params": sent.as_micros() as u64});
            sender.rpc.call::<Value>("plugin.call", params).await?;
            calls.push(origin.elapsed() - sent);
        }
        let mut delays = Vec::new();
        for reader in readers {
            delays.extend(reader.await??);
        }
        let name = format!("event through a plugin to {} clients, 1 stuck", args.clients);
        report(&name, delays);
        report("call answered by a plugin meanwhile", calls);
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args = Args::parse();
    let rh = match &args.rh {
        Some(path) => fs::canonicalize(path)?,
        None => std::env::current_exe()?.with_file_name("rh"),
    };
    ensure!(rh.is_file(), "{} does not exist; pass --rh", rh.display());
    let home = tempfile::Builder::new().prefix("rhb").tempdir()?;
    let dir = |name: &str| -> Result<PathBuf> {
        let path = home.path().join(name);
        fs::create_dir_all(&path)?;
        Ok(path)
    };
    let paths = Paths {
        config_dir: dir("config/rholet")?,
        data_dir: home.path().join("data/rholet"),
        state_dir: home.path().join("state/rholet"),
        runtime_dir: home.path().join("run/rholet"),
    };
    fs::write(home.path().join("bench.ts"), PLUGIN)?;
    let mut config = serde_json::json!({
        "model": "bench/x",
        "plugins": {
            "bench": {"path": "../../bench.ts", "config": {}},
            "permissions": {"config": {"mode": "auto"}},
        }
    });
    if let Some(max_tokens) = args.context_tokens {
        config["plugins"]["context"] = serde_json::json!({
            "config": {"max_tokens": max_tokens, "keep_tokens": (max_tokens / 4).max(1)}
        });
    }
    fs::write(paths.config_file(), serde_json::to_string_pretty(&config)?)?;
    let wrapper = write_wrapper(home.path(), &rh)?;
    let bench = Bench {
        endpoint: Endpoint::Local(LocalBroker::new(paths.clone(), wrapper)),
        paths,
        cwd: dir("work")?.to_string_lossy().into_owned(),
    };
    let result = bench.run(&args).await;
    let broker = bench.endpoint.connect().await?;
    for session in broker.list().await? {
        broker.stop(session.meta.id.as_str()).await?;
    }
    result
}

fn write_wrapper(home: &Path, rh: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let path = home.join("rh");
    let vars = [
        ("CONFIG_HOME", "config"),
        ("DATA_HOME", "data"),
        ("STATE_HOME", "state"),
        ("RUNTIME_DIR", "run"),
    ];
    let vars: Vec<_> = vars
        .iter()
        .map(|(k, dir)| format!("XDG_{k}='{}'", home.join(dir).display()))
        .collect();
    fs::write(
        &path,
        format!("#!/bin/sh\n{} exec '{}' \"$@\"\n", vars.join(" "), rh.display()),
    )?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
    Ok(path)
}

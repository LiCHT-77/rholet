use crate::broker;
use crate::rpc;
use crate::wire;
use anyhow::{Context, Result, bail, ensure};
use rholet_protocol::{
    ErrorObject, PROTOCOL_VERSION, RpcResult, SessionId, SessionSummary, keep_tail,
    method::{CreateParams, DiscoverResult, Empty, SessionParams, SessionRef, broker as methods, session},
};
use std::{
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, BufReader},
    process::Command,
    sync::mpsc,
    time,
};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

const MAX_COMPLAINTS: usize = 4096;

#[derive(Clone)]
pub enum Endpoint {
    Local(broker::LocalBroker),
    Ssh {
        destination: String,
        port: Option<u16>,
        rh: String,
    },
    WebSocket {
        url: String,
        token: String,
    },
}

impl Endpoint {
    pub fn remote(url: &str, token: Option<String>, rh: String) -> Result<Self> {
        if let Some(rest) = url.strip_prefix("ssh://") {
            let rest = rest.trim_end_matches('/');
            let (destination, port) = match rest.rsplit_once(':') {
                Some((host, port)) if !port.contains(']') => {
                    (host, Some(port.parse().context("invalid SSH port")?))
                }
                _ => (rest, None),
            };
            let (user, host) = destination.split_at(destination.rfind('@').map_or(0, |at| at + 1));
            // ssh looks up a host in brackets by name instead of reading it as an address.
            let address = host.strip_prefix('[').and_then(|host| host.strip_suffix(']'));
            let host = address.unwrap_or(host);
            ensure!(!host.is_empty(), "{url} names no host");
            return Ok(Self::Ssh {
                destination: format!("{user}{host}"),
                port,
                rh,
            });
        }
        if url.starts_with("ws://") || url.starts_with("wss://") {
            let token = token
                .context("a WebSocket remote needs a token; run `rh serve --print-token` on its host")?;
            return Ok(Self::WebSocket {
                url: url.into(),
                token,
            });
        }
        bail!("{url} must start with ssh://, ws:// or wss://")
    }

    pub async fn open(&self) -> Result<(wire::Wire, Arc<Mutex<String>>)> {
        let complaints = Arc::new(Mutex::new(String::new()));
        let wire = match self {
            Self::Local(broker) => {
                let (near, far) = wire::Wire::pair();
                let broker = broker.clone();
                tokio::spawn(async move { broker.serve(far).await });
                near
            }
            Self::Ssh {
                destination,
                port,
                rh,
            } => ssh(destination, *port, rh, complaints.clone())?,
            Self::WebSocket { url, token } => {
                let mut request = url.into_client_request()?;
                request
                    .headers_mut()
                    .insert("authorization", format!("Bearer {token}").parse()?);
                let connecting = tokio_tungstenite::connect_async(request);
                let (socket, _) = time::timeout(Duration::from_secs(30), connecting)
                    .await
                    .context("timed out")?
                    .with_context(|| format!("cannot connect to {url}"))?;
                wire::Wire::from_websocket(socket)
            }
        };
        Ok((wire, complaints))
    }

    pub async fn connect(&self) -> Result<Broker> {
        let (wire, complaints) = self.open().await?;
        let (rpc, notifications) = rpc::RpcClient::new(wire);
        let peer: DiscoverResult = match rpc.call(methods::DISCOVER, Empty {}).await {
            Ok(peer) => peer,
            Err(e) => {
                // ssh explains itself on stderr just before or after it closes the pipe.
                time::sleep(Duration::from_millis(50)).await;
                bail!("{e}\n{}", complaints.lock().unwrap().trim_end())
            }
        };
        ensure!(
            peer.protocol == PROTOCOL_VERSION,
            "rh {} speaks protocol {}, this one speaks {PROTOCOL_VERSION}",
            peer.version,
            peer.protocol
        );
        Ok(Broker { rpc, notifications })
    }
}

fn ssh(destination: &str, port: Option<u16>, rh: &str, complaints: Arc<Mutex<String>>) -> Result<wire::Wire> {
    let mut command = Command::new("ssh");
    command.arg("-T").args(["-o", "ServerAliveInterval=15"]);
    if let Some(port) = port {
        command.args(["-p", &port.to_string()]);
    }
    let mut child = command
        .args(["--", destination, rh, "connect"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("cannot run ssh")?;
    let stdin = child.stdin.take().expect("piped");
    let stdout = child.stdout.take().expect("piped");
    let stderr = child.stderr.take().expect("piped");
    tokio::spawn(async move {
        collect_complaints(stderr, &complaints).await;
        let _ = child.wait().await;
    });
    Ok(wire::Wire::from_io(stdout, stdin))
}

async fn collect_complaints(stderr: impl AsyncRead + Unpin, complaints: &Mutex<String>) {
    let mut lines = BufReader::new(stderr).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        tracing::info!("ssh: {line}");
        let mut complaints = complaints.lock().unwrap();
        complaints.push_str(&line);
        complaints.push('\n');
        keep_tail(&mut complaints, MAX_COMPLAINTS);
    }
}

pub struct Broker {
    rpc: rpc::RpcClient,
    notifications: mpsc::Receiver<rpc::Notification>,
}

pub struct SessionConnection {
    pub id: SessionId,
    pub rpc: rpc::RpcClient,
    pub notifications: mpsc::Receiver<rpc::Notification>,
}

impl Broker {
    pub async fn list(&self) -> RpcResult<Vec<SessionSummary>> {
        self.rpc.call(methods::LIST, Empty {}).await
    }

    pub async fn create(&self, params: CreateParams) -> RpcResult<SessionId> {
        Ok(self
            .rpc
            .call::<SessionRef>(methods::CREATE, params)
            .await?
            .session_id)
    }

    pub async fn stop(&self, session_id: &str) -> RpcResult<()> {
        self.rpc
            .call(
                methods::STOP,
                SessionParams {
                    session_id: session_id.into(),
                },
            )
            .await
    }

    pub async fn delete(&self, session_id: &str) -> RpcResult<()> {
        self.rpc
            .call(
                methods::DELETE,
                SessionParams {
                    session_id: session_id.into(),
                },
            )
            .await
    }

    pub async fn attach(self, session_id: &str) -> RpcResult<SessionConnection> {
        let params = SessionParams {
            session_id: session_id.into(),
        };
        let SessionRef { session_id } = self.rpc.call(methods::ATTACH, params).await?;
        check_compatible_session(&self.rpc, &session_id).await?;
        Ok(SessionConnection {
            id: session_id,
            rpc: self.rpc,
            notifications: self.notifications,
        })
    }
}

/// Checks the protocol of an already-open session connection before any operation is sent to it.
pub async fn check_compatible_session(rpc: &rpc::RpcClient, session_id: &SessionId) -> RpcResult<()> {
    let peer: DiscoverResult = rpc.call(session::DISCOVER, Empty {}).await?;
    ensure_compatible(session_id, &peer)
}

fn ensure_compatible(session_id: &SessionId, peer: &DiscoverResult) -> RpcResult<()> {
    if peer.protocol == PROTOCOL_VERSION {
        return Ok(());
    }
    Err(ErrorObject::new(
        ErrorObject::CONFLICT,
        format!(
            "session {session_id} runs rh {} with protocol {}, but this client speaks protocol {PROTOCOL_VERSION}; run `rh stop {session_id}` and retry so it starts with the new version, or use the matching rh",
            peer.version, peer.protocol
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::{Endpoint, collect_complaints, ensure_compatible};
    use rholet_protocol::{ErrorObject, PROTOCOL_VERSION, SessionId, method::DiscoverResult};
    use std::sync::Mutex;

    #[test]
    fn remote_urls_are_parsed_and_checked() {
        let ssh = |url: &str| match Endpoint::remote(url, None, "rh".into()).unwrap() {
            Endpoint::Ssh {
                destination, port, ..
            } => (destination, port),
            _ => panic!("not ssh"),
        };
        assert_eq!(ssh("ssh://me@host"), ("me@host".into(), None));
        assert_eq!(ssh("ssh://me@host:2222/"), ("me@host".into(), Some(2222)));
        assert!(Endpoint::remote("ssh://", None, "rh".into()).is_err());
        assert!(Endpoint::remote("ws://host", None, "rh".into()).is_err());
        assert!(Endpoint::remote("http://host", Some("t".into()), "rh".into()).is_err());
    }

    #[test]
    fn a_protocol_mismatch_explains_the_cause_and_recovery() {
        let peer = DiscoverResult {
            version: "0.1.0".into(),
            protocol: PROTOCOL_VERSION - 1,
            methods: Vec::new(),
        };
        let error = ensure_compatible(&SessionId("s".into()), &peer).unwrap_err();
        assert_eq!(error.code, ErrorObject::CONFLICT);
        assert!(
            error
                .message
                .contains(&format!("protocol {}", PROTOCOL_VERSION - 1))
        );
        assert!(error.message.contains("rh stop s"));
    }

    #[test]
    fn an_ipv6_address_is_given_to_ssh_without_the_brackets_of_the_url() {
        let ssh = |url: &str| match Endpoint::remote(url, None, "rh".into()).unwrap() {
            Endpoint::Ssh {
                destination, port, ..
            } => (destination, port),
            _ => panic!("not ssh"),
        };
        assert_eq!(ssh("ssh://[::1]"), ("::1".into(), None));
        assert_eq!(ssh("ssh://me@[fe80::1]:2222/"), ("me@fe80::1".into(), Some(2222)));
        assert_eq!(ssh("ssh://a[b]@host"), ("a[b]@host".into(), None));
        assert_eq!(ssh("ssh://a[b]@[::1]:22"), ("a[b]@::1".into(), Some(22)));
        assert!(Endpoint::remote("ssh://me@[]", None, "rh".into()).is_err());
    }

    #[tokio::test]
    async fn the_reason_ssh_gives_survives_a_long_banner() {
        let stderr = format!("{}Permission denied (publickey).\n", "welcome\n".repeat(1000));
        let complaints = Mutex::new(String::new());
        collect_complaints(stderr.as_bytes(), &complaints).await;
        let complaints = complaints.into_inner().unwrap();
        assert!(
            complaints.ends_with("welcome\nPermission denied (publickey).\n"),
            "{complaints}"
        );
        assert!(complaints.len() <= 4096);
    }
}

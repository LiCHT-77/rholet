use crate::broker;
use crate::wire;
use anyhow::{Context, Result};
use rholet_store::{Paths, paths};
use std::{fs, io::Write, os::unix::fs::OpenOptionsExt, time::Duration};
use tokio::{net::TcpListener, time::timeout};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        handshake::server::{Callback, ErrorResponse, Request, Response},
        http::StatusCode,
    },
};

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

pub fn token(paths: &Paths) -> Result<String> {
    let file = paths.token_file();
    if let Ok(token) = fs::read_to_string(&file) {
        return Ok(token.trim().to_owned());
    }
    paths::create_private_dir(&paths.state_dir)?;
    let token = format!("{}{}", ulid::Ulid::generate(), ulid::Ulid::generate()).to_lowercase();
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&file)
        .with_context(|| format!("cannot create {}", file.display()))?;
    out.write_all(token.as_bytes())?;
    Ok(token)
}

struct Authorize {
    expected: String,
}

impl Callback for Authorize {
    fn on_request(self, request: &Request, response: Response) -> Result<Response, ErrorResponse> {
        let given = request
            .headers()
            .get("authorization")
            .map_or(&[][..], |v| v.as_bytes());
        let expected = self.expected.as_bytes();
        let same =
            given.len() == expected.len() && given.iter().zip(expected).fold(0, |d, (a, b)| d | (a ^ b)) == 0;
        if same {
            return Ok(response);
        }
        let mut refusal = ErrorResponse::new(Some("a valid bearer token is required".into()));
        *refusal.status_mut() = StatusCode::UNAUTHORIZED;
        Err(refusal)
    }
}

pub async fn serve(listener: TcpListener, token: String, broker: broker::LocalBroker) -> Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let authorize = Authorize {
            expected: format!("Bearer {token}"),
        };
        let broker = broker.clone();
        tokio::spawn(async move {
            match timeout(HANDSHAKE_TIMEOUT, accept_hdr_async(stream, authorize)).await {
                Ok(Ok(socket)) => broker.serve(wire::Wire::from_websocket(socket)).await,
                Ok(Err(e)) => tracing::warn!("{peer}: {e}"),
                Err(_) => tracing::warn!("{peer}: the handshake timed out"),
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::serve;
    use crate::broker;
    use crate::endpoint;
    use rholet_store::Paths;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn only_the_whole_token_opens_the_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths {
            config_dir: dir.path().join("c"),
            data_dir: dir.path().join("d"),
            state_dir: dir.path().join("s"),
            runtime_dir: dir.path().join("r"),
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}", listener.local_addr().unwrap());
        tokio::spawn(serve(
            listener,
            "aabb".into(),
            broker::LocalBroker::new(paths, "rh".into()),
        ));
        let connect = async |token: &str| {
            let endpoint = endpoint::Endpoint::remote(&url, Some(token.into()), "rh".into()).unwrap();
            endpoint.connect().await.map(|_| ()).map_err(|e| format!("{e:#}"))
        };
        assert_eq!(connect("aabb").await, Ok(()));
        for wrong in ["", "aab", "aabbb", "bbbb", "aabc"] {
            let refused = connect(wrong).await.unwrap_err();
            assert!(refused.contains("401"), "{wrong:?}: {refused}");
        }
    }
}

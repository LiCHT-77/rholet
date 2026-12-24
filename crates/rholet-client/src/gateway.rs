use crate::{LocalBroker, Wire};
use anyhow::{Context, Result};
use rholet_store::Paths;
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
    rholet_store::paths::create_private_dir(&paths.state_dir)?;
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

pub async fn serve(listener: TcpListener, token: String, broker: LocalBroker) -> Result<()> {
    loop {
        let (stream, peer) = listener.accept().await?;
        let _ = stream.set_nodelay(true);
        let authorize = Authorize {
            expected: format!("Bearer {token}"),
        };
        let broker = broker.clone();
        tokio::spawn(async move {
            match timeout(HANDSHAKE_TIMEOUT, accept_hdr_async(stream, authorize)).await {
                Ok(Ok(socket)) => broker.serve(Wire::from_websocket(socket)).await,
                Ok(Err(e)) => tracing::warn!("{peer}: {e}"),
                Err(_) => tracing::warn!("{peer}: the handshake timed out"),
            }
        });
    }
}

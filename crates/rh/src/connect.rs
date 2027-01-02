use crate::stdio;
use anyhow::{Context, Result};
use rholet_client::{Endpoint, Wire};
use rholet_protocol::{
    Message, RpcId,
    method::{SessionParams, broker},
};
use serde_json::json;
use tokio::io;

pub async fn connect(endpoint: &Endpoint, session: Option<String>) -> Result<()> {
    let (mut wire, complaints) = endpoint.open().await?;
    if let Some(session_id) = session {
        let params = json!(SessionParams { session_id });
        let attach = Message::Request {
            id: RpcId::Null,
            method: broker::ATTACH.into(),
            params,
        };
        wire.tx.send(attach.to_line()).await?;
        let reply = wire.rx.recv().await;
        let reply = reply.with_context(|| complaints.lock().unwrap().trim_end().to_owned())?;
        if let Message::Response { result, .. } = Message::parse(&reply)? {
            result?;
        }
    }
    let (near, mut far) = Wire::pair();
    let stdio = tokio::spawn(async move {
        // The last answers have to be out before the process ends.
        while let Some(line) = far.rx.recv().await {
            stdio::print(line)?;
        }
        Ok::<_, anyhow::Error>(())
    });
    let input = Wire::from_io(io::stdin(), io::sink());
    let client = Wire {
        tx: near.tx,
        rx: input.rx,
    };
    client.bridge(wire).await;
    stdio.await?
}

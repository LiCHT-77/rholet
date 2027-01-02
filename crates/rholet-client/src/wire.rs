use futures_util::{SinkExt, StreamExt};
use tokio::{
    io::{AsyncRead, AsyncWrite, AsyncWriteExt},
    net::UnixStream,
    sync::mpsc,
    task::JoinHandle,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};
use tokio_util::codec::{FramedRead, LinesCodec};

const MAX_MESSAGE: usize = 64 * 1024 * 1024;
const BUFFER: usize = 64;

pub struct Wire {
    pub tx: mpsc::Sender<String>,
    pub rx: mpsc::Receiver<String>,
}

impl Wire {
    pub fn pair() -> (Self, Self) {
        let (a_tx, b_rx) = mpsc::channel(BUFFER);
        let (b_tx, a_rx) = mpsc::channel(BUFFER);
        (Self { tx: a_tx, rx: a_rx }, Self { tx: b_tx, rx: b_rx })
    }

    pub fn from_io(
        read: impl AsyncRead + Unpin + Send + 'static,
        write: impl AsyncWrite + Unpin + Send + 'static,
    ) -> Self {
        Self::with_writer(read, write).0
    }

    /// The task ends once everything sent before `tx` was dropped is written.
    pub fn with_writer(
        read: impl AsyncRead + Unpin + Send + 'static,
        mut write: impl AsyncWrite + Unpin + Send + 'static,
    ) -> (Self, JoinHandle<()>) {
        let (near, mut far) = Self::pair();
        tokio::spawn(async move {
            let mut lines = FramedRead::new(read, LinesCodec::new_with_max_length(MAX_MESSAGE));
            loop {
                tokio::select! {
                    line = lines.next() => match line {
                        Some(Ok(line)) if line.is_empty() => {}
                        Some(Ok(line)) => {
                            if far.tx.send(line).await.is_err() {
                                return;
                            }
                        }
                        _ => return,
                    },
                    () = far.tx.closed() => return,
                }
            }
        });
        let writer = tokio::spawn(async move {
            while let Some(mut line) = far.rx.recv().await {
                line.push('\n');
                while let Ok(next) = far.rx.try_recv() {
                    line.push_str(&next);
                    line.push('\n');
                }
                if write.write_all(line.as_bytes()).await.is_err() || write.flush().await.is_err() {
                    return;
                }
            }
            let _ = write.shutdown().await;
        });
        (near, writer)
    }

    pub fn from_unix(stream: UnixStream) -> Self {
        let (read, write) = stream.into_split();
        Self::from_io(read, write)
    }

    pub fn from_websocket<S>(socket: WebSocketStream<S>) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (near, mut far) = Self::pair();
        let (mut sink, mut stream) = socket.split();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    frame = stream.next() => match frame {
                        Some(Ok(Message::Text(text))) => {
                            if far.tx.send(text.to_string()).await.is_err() {
                                return;
                            }
                        }
                        Some(Ok(Message::Close(_)) | Err(_)) | None => return,
                        Some(Ok(_)) => {}
                    },
                    () = far.tx.closed() => return,
                }
            }
        });
        tokio::spawn(async move {
            while let Some(line) = far.rx.recv().await {
                if sink.send(Message::text(line)).await.is_err() {
                    return;
                }
            }
            let _ = sink.close().await;
        });
        near
    }

    pub async fn bridge(self, peer: Self) {
        async fn forward(mut from: mpsc::Receiver<String>, to: mpsc::Sender<String>) {
            while let Some(line) = from.recv().await {
                if to.send(line).await.is_err() {
                    return;
                }
            }
        }
        let requests = tokio::spawn(forward(self.rx, peer.tx));
        forward(peer.rx, self.tx).await;
        requests.abort();
    }
}

#[cfg(test)]
mod tests {
    use super::Wire;
    use std::time::Duration;
    use tokio::{
        io::{AsyncBufReadExt, BufReader, BufWriter, duplex, empty},
        time,
    };

    #[tokio::test(start_paused = true)]
    async fn a_message_is_not_left_in_the_buffer_of_the_writer() {
        let (near, far) = duplex(1024);
        let wire = Wire::from_io(empty(), BufWriter::new(near));
        wire.tx.send("hello".into()).await.unwrap();
        let mut line = String::new();
        time::timeout(Duration::from_secs(60), BufReader::new(far).read_line(&mut line))
            .await
            .expect("the message was sent")
            .unwrap();
        assert_eq!(line, "hello\n");
    }
}

use bytes::Bytes;
use std::{
    cell::Cell,
    io,
    pin::Pin,
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::TcpStream,
    time::{Sleep, sleep},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message,
        protocol::{Role, WebSocketConfig},
    },
};

const MAX_MESSAGE: usize = 256 * 1024;
const MAX_INCOMING: usize = 16 << 20;
const ASSEMBLY_TIMEOUT: Duration = Duration::from_secs(10);

// Tungstenite assembles fragmented messages internally. Meter bytes before
// they enter the codec, including any data pipelined with the HTTP upgrade.
// Reserve a small allowance per socket so a full pool still admits controls.
pub(crate) struct Input<'a> {
    pub stream: TcpStream,
    prefix: Bytes,
    pending: usize,
    total: &'a Cell<usize>,
    expiry: Option<Pin<Box<Sleep>>>,
}

impl Input<'_> {
    fn account(&mut self, pending: usize) -> io::Result<()> {
        const ALLOWANCE: usize = 4096;
        if pending <= ALLOWANCE && self.pending <= ALLOWANCE {
            self.pending = pending;
            return Ok(());
        }
        let total = self.total.get() - self.pending.saturating_sub(ALLOWANCE)
            + pending.saturating_sub(ALLOWANCE);
        if total > MAX_INCOMING {
            return Err(io::ErrorKind::OutOfMemory.into());
        }
        // A ping or pong proves the peer is alive, but cannot extend the
        // time it holds a share of the pool for an unfinished message.
        if pending <= ALLOWANCE {
            self.expiry = None;
        } else if self.expiry.is_none() {
            self.expiry = Some(Box::pin(sleep(ASSEMBLY_TIMEOUT)));
        }
        self.total.set(total);
        self.pending = pending;
        Ok(())
    }

    pub fn expired(&mut self, cx: &mut Context<'_>) -> bool {
        self.expiry
            .as_mut()
            .is_some_and(|timer| timer.as_mut().poll(cx).is_ready())
    }

    pub fn received(&mut self, msg: &Message) {
        // Ping/pong can interrupt a fragmented message. Release just that
        // control frame (2 header + 4 mask bytes). A data message completes
        // reassembly. Read-ahead is bounded by the 512-byte codec read size.
        let remaining = match msg {
            Message::Ping(b) | Message::Pong(b) => self.pending.saturating_sub(6 + b.len()),
            _ => 0,
        };
        self.account(remaining).unwrap();
    }
}

impl Drop for Input<'_> {
    fn drop(&mut self) {
        self.account(0).unwrap();
    }
}

impl AsyncRead for Input<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.expired(cx) {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        let before = buf.filled().len();
        if self.prefix.is_empty() {
            ready!(Pin::new(&mut self.stream).poll_read(cx, buf))?;
        } else {
            let n = self.prefix.len().min(buf.remaining());
            buf.put_slice(&self.prefix.split_to(n));
            if self.prefix.is_empty() {
                self.prefix = Bytes::new();
            }
        }
        let pending = self.pending + (buf.filled().len() - before);
        if let Err(err) = self.account(pending) {
            buf.set_filled(before);
            return Poll::Ready(Err(err));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Input<'_> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

pub type Socket<'a> = WebSocketStream<Input<'a>>;

pub async fn open(stream: TcpStream, prefix: Bytes, total: &Cell<usize>) -> Socket<'_> {
    let config = WebSocketConfig::default()
        .read_buffer_size(512)
        .write_buffer_size(8192)
        .max_message_size(Some(MAX_MESSAGE))
        .max_frame_size(Some(MAX_MESSAGE));
    let io = Input {
        stream,
        prefix: if prefix.is_empty() {
            Bytes::new()
        } else {
            prefix
        },
        total,
        pending: 0,
        expiry: None,
    };
    Socket::from_raw_socket(io, Role::Server, Some(config)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::{
        Error,
        protocol::frame::{
            Frame,
            coding::{Data, OpCode},
        },
    };

    async fn pair(total: &Cell<usize>) -> (Socket<'_>, WebSocketStream<TcpStream>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        (
            open(server, Bytes::new(), total).await,
            WebSocketStream::from_raw_socket(client, Role::Client, None).await,
        )
    }

    fn fragment(size: usize, first: bool) -> Message {
        let kind = if first { Data::Binary } else { Data::Continue };
        Message::Frame(Frame::message(vec![1; size], OpCode::Data(kind), !first))
    }

    #[tokio::test]
    async fn fragmented_input_stays_charged_across_control_frames() {
        let total = Cell::new(0);
        let (mut ws, mut client) = pair(&total).await;
        client.send(fragment(8192, true)).await.unwrap();
        client.send(Message::Ping(Bytes::new())).await.unwrap();
        let ping = ws.next().await.unwrap().unwrap();
        assert!(ping.is_ping());
        ws.get_mut().received(&ping);
        assert!(total.get() >= 4096);

        client.send(fragment(16, false)).await.unwrap();
        let message = ws.next().await.unwrap().unwrap();
        assert_eq!(message.len(), 8208);
        ws.get_mut().received(&message);
        assert_eq!(total.get(), 0);
    }

    #[tokio::test]
    async fn pongs_do_not_extend_the_message_deadline() {
        let total = Cell::new(0);
        let (mut ws, mut client) = pair(&total).await;
        client.send(fragment(8192, true)).await.unwrap();
        client.send(Message::Pong(Bytes::new())).await.unwrap();
        let pong = ws.next().await.unwrap().unwrap();
        assert!(pong.is_pong());
        ws.get_mut().received(&pong);
        assert!(total.get() > 0);

        tokio::time::pause();
        tokio::time::advance(Duration::from_secs(6)).await;
        tokio::time::resume();
        client.send(Message::Pong(Bytes::new())).await.unwrap();
        let pong = ws.next().await.unwrap().unwrap();
        ws.get_mut().received(&pong);
        tokio::time::pause();
        let start = tokio::time::Instant::now();
        assert!(
            matches!(ws.next().await, Some(Err(Error::Io(e))) if e.kind() == io::ErrorKind::TimedOut)
        );
        assert!(start.elapsed() <= Duration::from_secs(5));
        drop(ws);
        assert_eq!(total.get(), 0);
    }

    #[tokio::test]
    async fn budget_rejects_excess_and_releases_on_drop() {
        let base = MAX_INCOMING - 8192;
        let total = Cell::new(base);
        let (mut ws, mut client) = pair(&total).await;
        client.send(fragment(16384, true)).await.unwrap();
        assert!(
            matches!(ws.next().await, Some(Err(Error::Io(e))) if e.kind() == io::ErrorKind::OutOfMemory)
        );
        assert!(total.get() <= MAX_INCOMING && total.get() > base);
        drop(ws);
        assert_eq!(total.get(), base);
    }

    #[tokio::test]
    async fn limit_applies_to_the_reassembled_message() {
        let total = Cell::new(0);
        let (mut ws, mut client) = pair(&total).await;
        let send = async {
            client.send(fragment(MAX_MESSAGE / 2, true)).await.unwrap();
            client
                .send(fragment(MAX_MESSAGE / 2 + 1, false))
                .await
                .unwrap();
        };
        let (_, result) = tokio::join!(send, ws.next());
        assert!(matches!(result, Some(Err(Error::Capacity(_)))));
        drop(ws);
        assert_eq!(total.get(), 0);
    }
}

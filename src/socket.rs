use crate::App;
use futures_util::{SinkExt, StreamExt};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use std::io::{self, IoSlice};
use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::Rc,
    time::Duration,
};
use tokio::{
    net::TcpStream,
    sync::Notify,
    time::{Instant, sleep_until, timeout},
};
use tokio_tungstenite::tungstenite::protocol::frame::{
    FrameHeader,
    coding::{Data, OpCode},
};
use tokio_tungstenite::{
    WebSocketStream,
    tungstenite::{
        Message, Utf8Bytes,
        protocol::{CloseFrame, Role, WebSocketConfig},
    },
};

const MAX_BACKLOG: usize = 256 * 1024;
const MAX_TOTAL: usize = 32 * 1024 * 1024;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

// Server frames are unmasked and identical for all recipients. Encode
// once, then use scatter/gather writes without a per-client payload copy.
#[derive(Clone)]
pub struct Text(Rc<FrameData>);

struct FrameData {
    bytes: Vec<u8>,
    queued: Cell<usize>,
}

impl From<String> for Text {
    fn from(text: String) -> Self {
        Self::frame(&[&text])
    }
}
impl Text {
    // All parts are valid UTF-8. Size the final server frame once and
    // append borrowed JSON directly, including payloads over 64 KiB.
    pub fn frame(parts: &[&str]) -> Self {
        let header = FrameHeader {
            opcode: OpCode::Data(Data::Text),
            ..Default::default()
        };
        let len = parts.iter().map(|s| s.len()).sum::<usize>();
        let mut bytes = Vec::with_capacity(header.len(len as u64) + len);
        header.format(len as u64, &mut bytes).unwrap();
        for part in parts {
            bytes.extend_from_slice(part.as_bytes());
        }
        Self(Rc::new(FrameData {
            bytes,
            queued: Cell::new(0),
        }))
    }

    fn cost(&self) -> usize {
        self.0.bytes.len() + 64
    }
}

#[derive(Default)]
pub struct Backlog {
    bytes: Cell<usize>,
    closing: Cell<usize>,
}

// Include spare VecDeque capacity in the per-recipient estimate. The
// encoded payload is shared and charged only while at least one peer queues it.
const ENTRY: usize = 2 * std::mem::size_of::<Text>();

impl Backlog {
    pub fn can_send(&self, frame: &Text, recipients: usize) -> bool {
        // Reserve headroom for control frames and errors. Reject an overloaded
        // send before delivering it to a subset of the room.
        self.bytes.get() + frame.cost() + recipients * ENTRY <= MAX_TOTAL - (1 << 20)
    }

    fn reserve(&self, frame: &Text) -> bool {
        let count = frame.0.queued.get();
        let cost = ENTRY + if count == 0 { frame.cost() } else { 0 };
        if self.bytes.get() + cost > MAX_TOTAL {
            return false;
        }
        frame.0.queued.set(count + 1);
        self.bytes.set(self.bytes.get() + cost);
        true
    }

    fn release(&self, frame: &Text) {
        let remaining = frame.0.queued.get() - 1;
        frame.0.queued.set(remaining);
        let cost = ENTRY + if remaining == 0 { frame.cost() } else { 0 };
        self.bytes.set(self.bytes.get() - cost);
    }

    pub fn drained(&self) -> bool {
        self.closing.get() == 0
    }
}

pub struct Peer {
    pub origin: String,
    queue: RefCell<VecDeque<Text>>,
    ready: Notify,
    closing: Cell<Option<(u16, &'static str)>>,
    bytes: Cell<usize>,
    blocked: Cell<bool>,
    total: Rc<Backlog>,
}

impl Peer {
    pub fn is_closing(&self) -> bool {
        self.closing.get().is_some()
    }

    pub fn new(origin: String, total: Rc<Backlog>) -> Self {
        Self {
            origin,
            blocked: Cell::new(false),
            total,
            queue: RefCell::default(),
            ready: Notify::new(),
            closing: Cell::new(None),
            bytes: Cell::new(0),
        }
    }

    pub fn error(&self, message: &str) {
        self.text(
            serde_json::json!({"type":"error","message":message})
                .to_string()
                .into(),
        );
    }

    pub fn text(&self, text: Text) {
        if self.is_closing() {
            return;
        }
        let size = text.cost();
        let mut queue = self.queue.borrow_mut();
        // A burst can arrive before the first write. Only declare a slow
        // consumer after its socket has actually applied backpressure.
        if self.blocked.get() && (self.bytes.get() + size > MAX_BACKLOG || queue.len() >= 256) {
            return self.close(1013, "slow consumer");
        }
        if !self.total.reserve(&text) {
            return self.close(1013, "server busy");
        }
        self.bytes.set(self.bytes.get() + size);
        queue.push_back(text);
        if queue.len() == 1 {
            self.ready.notify_one();
        }
    }

    pub fn close(&self, code: u16, reason: &'static str) {
        if self.closing.get().is_none() {
            self.closing.set(Some((code, reason)));
            self.total.closing.set(self.total.closing.get() + 1);
            self.ready.notify_one();
        }
    }

    fn write_some(&self, stream: &TcpStream, offset: &mut usize) -> io::Result<()> {
        let mut queue = self.queue.borrow_mut();
        let n = if queue.len() == 1 {
            stream.try_write(&queue[0].0.bytes[*offset..])?
        } else {
            let mut batch = [IoSlice::new(&[]); 16];
            let count = queue.len().min(batch.len());
            for (buf, frame) in batch.iter_mut().zip(queue.iter()) {
                *buf = IoSlice::new(&frame.0.bytes);
            }
            batch[0].advance(*offset);
            stream.try_write_vectored(&batch[..count])?
        };
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        *offset += n;
        while let Some(text) = queue.front() {
            if *offset < text.0.bytes.len() {
                break;
            }
            *offset -= text.0.bytes.len();
            self.bytes.set(self.bytes.get() - text.cost());
            self.total.release(text);
            queue.pop_front();
        }
        Ok(())
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        if self.closing.get().is_some() {
            self.total.closing.set(self.total.closing.get() - 1);
        }
        for text in self.queue.get_mut().iter() {
            self.total.release(text);
        }
    }
}

type Socket = WebSocketStream<TcpStream>;

enum Event {
    Read(Message),
    Write,
    End,
}

async fn next_event(ws: &mut Socket, peer: &Peer) -> Event {
    tokio::select! {
        biased;
        _ = peer.ready.notified() => Event::Write,
        message = ws.next(), if !peer.is_closing() => match message {
            Some(Ok(message)) => Event::Read(message),
            _ => Event::End,
        },
    }
}

// Read controller inputs while waiting for the socket to become writable.
// Tungstenite may send a pong while reading, so only read at a frame boundary.
async fn resume(ws: &mut Socket, peer: &Peer, offset: usize) -> Event {
    use std::{future::poll_fn, task::Poll};
    poll_fn(|cx| match ws.get_ref().poll_write_ready(cx) {
        Poll::Ready(Ok(())) => Poll::Ready(Event::Write),
        Poll::Ready(Err(_)) => Poll::Ready(Event::End),
        Poll::Pending if offset != 0 || peer.is_closing() => Poll::Pending,
        Poll::Pending => ws.poll_next_unpin(cx).map(|result| match result {
            Some(Ok(message)) => Event::Read(message),
            _ => Event::End,
        }),
    })
    .await
}

pub async fn serve(app: Rc<App>, socket: Upgraded, origin: String) {
    // Release HTTP buffers at upgrade, preserving any pipelined frame.
    let Ok(parts) = socket.downcast::<TokioIo<TcpStream>>() else {
        return;
    };
    let config = WebSocketConfig::default()
        .read_buffer_size(512)
        .write_buffer_size(8192)
        .max_message_size(Some(16 << 20))
        .max_frame_size(Some(16 << 20));
    let mut ws = Socket::from_partially_read(
        parts.io.into_inner(),
        parts.read_buf.to_vec(),
        Role::Server,
        Some(config),
    )
    .await;
    drop(parts.read_buf);
    let peer = {
        let mut relay = app.relay.borrow_mut();
        relay.counters.origin(&origin).connections += 1;
        Rc::new(Peer::new(origin, relay.queued.clone()))
    };
    let mut slot = None;
    let mut last_seen = Instant::now();
    const PING: Duration = Duration::from_secs(5);
    const IDLE: Duration = Duration::from_secs(10);
    let timer = sleep_until(last_seen + PING);
    tokio::pin!(timer);
    let mut offset = 0;
    let mut write_deadline = None;
    'session: loop {
        let event = if let Some(deadline) = write_deadline {
            // Only a successful write resets the stall timer.
            if Instant::now() >= deadline {
                break;
            }
            tokio::time::timeout_at(deadline, resume(&mut ws, &peer, offset))
                .await
                .unwrap_or(Event::End)
        } else {
            tokio::select! {
                biased;
                _ = &mut timer => {
                    let idle = last_seen.elapsed();
                    if idle >= IDLE { break; }
                    if idle >= PING {
                        let ping = ws.send(Message::Ping(Default::default()));
                        if !matches!(timeout(WRITE_TIMEOUT, ping).await, Ok(Ok(()))) { break; }
                        timer.as_mut().reset(last_seen + IDLE);
                    } else {
                        timer.as_mut().reset(last_seen + PING);
                    }
                    continue;
                }
                event = next_event(&mut ws,&peer) => event,
            }
        };
        match event {
            Event::End => break,
            Event::Write => {
                while !peer.queue.borrow().is_empty() {
                    match peer.write_some(ws.get_ref(), &mut offset) {
                        Ok(()) => write_deadline = None,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            peer.blocked.set(true);
                            write_deadline.get_or_insert_with(|| Instant::now() + WRITE_TIMEOUT);
                            continue 'session;
                        }
                        Err(_) => break 'session,
                    }
                }
                peer.blocked.set(false);
                write_deadline = None;
                if let Some((code, reason)) = peer.closing.get() {
                    let frame = CloseFrame {
                        code: code.into(),
                        reason: Utf8Bytes::from_static(reason),
                    };
                    let _ = timeout(WRITE_TIMEOUT, ws.close(Some(frame))).await;
                    break;
                }
            }
            Event::Read(message) => {
                last_seen = Instant::now();
                match message {
                    Message::Text(text) => app
                        .relay
                        .borrow_mut()
                        .message(&app.cfg, &peer, &mut slot, &text),
                    Message::Binary(data) => match std::str::from_utf8(&data) {
                        Ok(text) => app
                            .relay
                            .borrow_mut()
                            .message(&app.cfg, &peer, &mut slot, text),
                        Err(_) => peer.error("Invalid JSON"),
                    },
                    Message::Ping(_) => {
                        if !matches!(timeout(WRITE_TIMEOUT, ws.flush()).await, Ok(Ok(()))) {
                            break;
                        }
                    }
                    Message::Close(_) => {
                        let _ = timeout(WRITE_TIMEOUT, ws.flush()).await;
                        break;
                    }
                    _ => (),
                }
            }
        }
    }
    if let Some(slot) = slot {
        app.relay.borrow_mut().leave(&peer, slot);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn first_frame_wakes_writer_without_waiting_for_a_timer() {
        let peer = Peer::new("x".into(), Rc::default());
        let start = Instant::now();
        peer.text("one".to_owned().into());
        timeout(Duration::from_secs(1), peer.ready.notified())
            .await
            .unwrap();
        assert_eq!(start.elapsed(), Duration::ZERO);
    }

    #[tokio::test]
    async fn blocked_output_still_accepts_inputs_at_frame_boundaries() {
        use futures_util::FutureExt;
        use tokio::net::TcpSocket;

        let listener = TcpSocket::new_v4().unwrap();
        listener.set_send_buffer_size(4096).unwrap();
        listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = listener.listen(1).unwrap();
        let client = TcpSocket::new_v4().unwrap();
        client.set_recv_buffer_size(4096).unwrap();
        let conn = client
            .connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let mut ws = Socket::from_raw_socket(server, Role::Server, None).await;
        let mut client = Socket::from_raw_socket(conn, Role::Client, None).await;
        let peer = Peer::new("x".into(), Rc::default());
        client.send(Message::text("input")).await.unwrap();
        ws.get_ref().readable().await.unwrap();

        // Fill only the download direction. The client never drains it.
        timeout(Duration::from_secs(2), async {
            loop {
                match ws.get_ref().try_write(&[0; 8192]) {
                    Ok(_) => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                    Err(e) => panic!("{e}"),
                }
                assert!(!matches!(
                    resume(&mut ws, &peer, 1).now_or_never(),
                    Some(Event::Read(_))
                ));
                match resume(&mut ws, &peer, 0).await {
                    Event::Write => continue,
                    Event::Read(Message::Text(msg)) if msg == "input" => break,
                    _ => panic!("missing controller input"),
                }
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn a_large_broadcast_shares_its_payload_and_a_writable_burst_is_allowed() {
        let total = Rc::new(Backlog::default());
        let text: Text = "a".repeat(1024 * 1024).into();
        let mut peers = Vec::new();
        for _ in 0..40 {
            let peer = Peer::new("x".into(), total.clone());
            peer.text(text.clone());
            assert!(!peer.is_closing());
            peers.push(peer);
        }
        assert_eq!(total.bytes.get(), text.cost() + 40 * ENTRY);
        let survivor = peers.pop().unwrap();
        drop(peers);
        assert_eq!(total.bytes.get(), text.cost() + ENTRY);
        survivor.text("b".repeat(130 * 1024).into());
        assert!(!survivor.is_closing());
        drop(survivor);
        assert_eq!(total.bytes.get(), 0);
    }

    #[test]
    fn slow_consumer_does_not_take_another_peers_budget() {
        let total = Rc::new(Backlog::default());
        let slow = Peer::new("x".into(), total.clone());
        let fast = Peer::new("y".into(), total.clone());
        let text: Text = "a".repeat(16384).into();
        slow.blocked.set(true);
        for _ in 0..32 {
            slow.text(text.clone());
        }
        fast.text(text.clone());
        assert_eq!(slow.closing.get(), Some((1013, "slow consumer")));
        assert!(slow.bytes.get() <= MAX_BACKLOG);
        assert!(fast.closing.get().is_none());
        assert!(!total.drained());
        drop(slow);
        assert_eq!(total.bytes.get(), text.cost() + ENTRY);
        assert!(total.drained());
        drop(fast);
        assert_eq!(total.bytes.get(), 0);
    }

    #[test]
    fn global_queue_limit_and_terminal_close_are_stable() {
        let total = Rc::new(Backlog::default());
        total.bytes.set(MAX_TOTAL);
        let peer = Peer::new(String::new(), total.clone());
        peer.text("hello".to_string().into());
        peer.close(4001, "room closed");
        assert!(peer.queue.borrow().is_empty());
        assert_eq!(peer.closing.get(), Some((1013, "server busy")));
        assert_eq!(total.bytes.get(), MAX_TOTAL);
    }
}

use crate::{App, Response, reply};
use bytes::Bytes;
use futures_util::{StreamExt, future::join_all, stream::FuturesUnordered};
use hickory_resolver::{
    ResolverBuilder, TokioResolver,
    net::{NetError, runtime::TokioRuntimeProvider},
    proto::rr::RData,
};
use http_body_util::Empty;
use hyper::{Request, StatusCode, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::{net::Ipv6Addr, time::Duration};
use tokio::{
    net::TcpStream,
    time::{sleep, timeout},
};

pub fn resolver(
    mut builder: ResolverBuilder<TokioRuntimeProvider>,
) -> Result<TokioResolver, NetError> {
    // A peer can wake between lookups. Refresh the roster and negative
    // address answers on every attempt, even before their TTL expires.
    builder.options_mut().cache_size = 0;
    builder.build()
}

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

pub fn replay(kind: &str, destination: &str) -> Response {
    if !valid_id(destination) {
        return reply(400, "Invalid routing hint");
    }
    let value = format!("{kind}={destination};timeout=5s;fallback=force_self");
    let Ok(header) = value.parse() else {
        return reply(400, "Invalid routing hint");
    };
    let mut res = reply(409, "");
    res.headers_mut().insert("fly-replay", header);
    res
}

/// Started machines as (id, region).
fn machines(txt: &str) -> Result<Vec<(&str, &str)>, ()> {
    txt.split(',')
        .map(|row| {
            let mut fields = row.split_whitespace();
            let id = fields.next().filter(|s| valid_id(s)).ok_or(())?;
            Ok((id, fields.next().ok_or(())?))
        })
        .collect()
}

fn siblings<'a>(txt: &'a str, region: &str, instance: &str) -> Result<Vec<&'a str>, ()> {
    let mut local = machines(txt)?;
    local.retain(|&(_, r)| r == region);
    // A region missing entirely from DNS cannot confirm a miss. A roster
    // listing only us is normal when the other machine is suspended.
    if local.is_empty() {
        return Err(());
    }
    Ok(local
        .into_iter()
        .map(|(id, _)| id)
        .filter(|&id| id != instance)
        .collect())
}

fn unlisted(txt: &str, region: &str, instance: &str) -> Result<bool, ()> {
    let machines = machines(txt)?;
    // A roster without us is not complete enough to rule a region out.
    if !machines.iter().any(|&(id, _)| id == instance) {
        return Err(());
    }
    Ok(machines.iter().all(|&(_, r)| r != region))
}

type Lookup = Result<Option<String>, ()>;
/// Started machines in this region as (id, private address). An address that
/// did not resolve must not keep the search from asking the others.
pub type Siblings = Vec<(String, Option<Ipv6Addr>)>;

async fn probe(stream: TcpStream, host: &str, code: &str, id: &str) -> Lookup {
    let (mut client, conn) = http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|_| ())?;
    // The pinned path avoids recursive sibling probes on a miss.
    let req = Request::get(format!("/room/{code}?instance={id}"))
        .header("host", host)
        .body(Empty::<Bytes>::new())
        .map_err(|_| ())?;
    let response = client.send_request(req);
    tokio::pin!(response);
    // A Connection: close response can finish both futures in the same poll.
    let result = tokio::select! {
        result = &mut response => result,
        _ = conn => response.await,
    };
    match result.map_err(|_| ())?.status() {
        StatusCode::OK => Ok(Some(id.to_owned())),
        StatusCode::NOT_FOUND => Ok(None),
        _ => Err(()),
    }
}

pub async fn find(app: &App, code: &str) -> Lookup {
    // Never queue requests. Both attempts and the delay share one slot and deadline.
    let _slot = app.searches.try_acquire().map_err(|_| ())?;
    timeout(Duration::from_secs(3), async {
        if let Ok(found) = discover(app, code, true).await {
            return Ok(found);
        }
        sleep(Duration::from_millis(rand::random_range(100..=200))).await;
        discover(app, code, false).await
    })
    .await
    .map_err(|_| ())?
}

/// Whether no machine is started in `region`, so no room can be open there.
pub async fn region_empty(app: &App, region: &str) -> Result<bool, ()> {
    let _slot = app.searches.try_acquire().map_err(|_| ())?;
    let txt = timeout(Duration::from_secs(3), roster(app))
        .await
        .map_err(|_| ())??;
    unlisted(&txt, region, &app.cfg.instance)
}

async fn roster(app: &App) -> Result<String, ()> {
    let dns = app.dns.as_ref().ok_or(())?;
    let records = dns
        .txt_lookup(format!("vms.{}.internal.", app.cfg.fly))
        .await
        .map_err(|_| ())?;
    let mut txt = String::new();
    for answer in records.answers() {
        let RData::TXT(record) = &answer.data else {
            continue;
        };
        if !txt.is_empty() {
            txt.push(',');
        }
        for bytes in &record.txt_data {
            txt.push_str(std::str::from_utf8(bytes).map_err(|_| ())?);
        }
    }
    Ok(txt)
}

pub async fn load_siblings(app: &App) -> Result<Siblings, ()> {
    let dns = app.dns.as_ref().ok_or(())?;
    let txt = roster(app).await?;
    let ids = siblings(&txt, &app.cfg.region, &app.cfg.instance)?;
    let found: Siblings = join_all(ids.into_iter().map(|id| async move {
        let name = format!("{id}.vm.{}.internal.", app.cfg.fly);
        let ips = dns.ipv6_lookup(name).await.ok();
        let ip = ips.and_then(|ips| {
            ips.answers().iter().find_map(|answer| match &answer.data {
                RData::AAAA(ip) => Some(ip.0),
                _ => None,
            })
        });
        (id.to_owned(), ip)
    }))
    .await;
    if found.iter().all(|(_, ip)| ip.is_some()) {
        *app.siblings.borrow_mut() = Some(found.clone());
    }
    Ok(found)
}

async fn ask(app: &App, code: &str, id: &str, ip: Option<Ipv6Addr>) -> Lookup {
    let ip = ip.ok_or(())?;
    let port = app.cfg.port;
    // TCP resends a lost SYN only after a second, so try a new connection first.
    let connect = || timeout(Duration::from_millis(250), TcpStream::connect((ip, port)));
    let mut stream = connect().await;
    if stream.is_err() {
        stream = connect().await;
    }
    // A timeout cannot rule out a live room. Retry with a fresh machine list.
    let Ok(Ok(stream)) = stream else {
        return Err(());
    };
    let host = format!("{id}.vm.{}.internal:{port}", app.cfg.fly);
    probe(stream, &host, code, id).await
}

async fn discover(app: &App, code: &str, retry_empty: bool) -> Lookup {
    // Fly DNS can stall on one host while the private network still works.
    // Two queries at the 1 s each seen in production must fit, or the saved
    // list would never update there.
    let mut outcome = Ok(None);
    let siblings = match timeout(Duration::from_millis(2250), load_siblings(app)).await {
        Ok(result) => result?,
        Err(_) => {
            // The saved list may omit a sibling that just started.
            outcome = Err(());
            app.siblings.borrow().clone().ok_or(())?
        }
    };
    // A newly started owner may be missing from the first DNS answer.
    if retry_empty && siblings.is_empty() {
        return Err(());
    }
    let mut probes = siblings
        .iter()
        .map(|(id, ip)| ask(app, code, id, *ip))
        .collect::<FuturesUnordered<_>>();
    // Dropping the remaining futures cancels their pending TCP connections.
    while let Some(result) = probes.next().await {
        match result {
            Ok(Some(_)) => return result,
            Ok(None) => (),
            Err(()) => outcome = Err(()),
        }
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::SinkExt;
    use hickory_resolver::{
        config::{NameServerConfig, ResolverConfig},
        proto::{
            op::Message,
            rr::{
                Record, RecordType,
                rdata::{AAAA, TXT},
            },
        },
    };
    use http_body_util::BodyExt;
    use std::{cell::Cell, rc::Rc};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpListener, UdpSocket},
        task::LocalSet,
    };
    use tokio_tungstenite::{client_async, tungstenite::client::IntoClientRequest};

    #[test]
    fn replay_only_accepts_a_single_destination() {
        for id in ["", "one;two", "two=3", "one two"] {
            let response = replay("instance", id);
            assert_eq!(response.status(), 400);
            assert!(!response.headers().contains_key("fly-replay"));
        }
        assert_eq!(replay("instance", "vm-123").status(), 409);
    }
    #[test]
    fn only_local_siblings() {
        assert_eq!(
            siblings("one fra, two iad,three fra, four fra", "fra", "one").unwrap(),
            ["three", "four"]
        );
        assert_eq!(siblings("one fra,two iad", "fra", "one"), Ok(vec![]));
        for txt in ["", "two iad", "one fra,invalid"] {
            assert_eq!(siblings(txt, "fra", "one"), Err(()));
        }
    }

    #[test]
    fn only_a_complete_roster_rules_a_region_out() {
        assert_eq!(unlisted("one fra,two iad", "ams", "one"), Ok(true));
        assert_eq!(unlisted("one fra,two iad", "iad", "one"), Ok(false));
        for txt in ["", "two iad", "one fra,invalid"] {
            assert_eq!(unlisted(txt, "ams", "one"), Err(()));
        }
    }

    enum Peer {
        Http(&'static [u16]),
        Waking,
        Alone,
        DnsError,
        Refused,
        Slow,
        Busy,
    }

    #[tokio::test]
    async fn only_explicit_misses_are_negative() {
        assert_eq!(lookup(Peer::Http(&[200])).await, Ok(Some("two".into())));
        assert_eq!(lookup(Peer::Http(&[404])).await, Ok(None));
        assert_eq!(lookup(Peer::Http(&[409, 503])).await, Err(()));
    }

    #[tokio::test]
    async fn lookup_refreshes_a_list_that_only_contains_us() {
        assert_eq!(lookup(Peer::Waking).await, Ok(Some("two".into())));
        assert_eq!(lookup(Peer::Alone).await, Ok(None));
    }

    #[tokio::test]
    async fn transient_failure_recovers_on_second_probe() {
        assert_eq!(
            lookup(Peer::Http(&[503, 200])).await,
            Ok(Some("two".into()))
        );
    }

    #[tokio::test]
    async fn dns_and_connection_errors_are_inconclusive() {
        assert_eq!(lookup(Peer::DnsError).await, Err(()));
        assert_eq!(lookup(Peer::Refused).await, Err(()));
    }

    #[tokio::test]
    async fn discovery_deadline_includes_dns_time() {
        assert_eq!(lookup(Peer::Slow).await, Err(()));
    }

    #[tokio::test]
    async fn busy_relay_does_not_queue_another_lookup() {
        assert_eq!(
            timeout(Duration::from_secs(1), lookup(Peer::Busy))
                .await
                .unwrap(),
            Err(())
        );
    }

    #[tokio::test]
    async fn saved_siblings_can_find_rooms_but_cannot_confirm_misses() {
        let tcp = TcpListener::bind("[::1]:0").await.unwrap();
        let (_udp, app) = fixture(tcp.local_addr().unwrap().port()).await;
        assert_eq!(find(&app, "ABCDEF").await, Err(()));
        *app.siblings.borrow_mut() = Some(vec![]);
        assert_eq!(find(&app, "ABCDEF").await, Err(()));

        *app.siblings.borrow_mut() = Some(vec![
            ("two".into(), Some(Ipv6Addr::LOCALHOST)),
            ("unresolved".into(), None),
        ]);
        let sibling = async {
            let (mut stream, _) = tcp.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
            stream.write_all(reply).await.unwrap();
        };
        let (found, _) = tokio::join!(find(&app, "ABCDEF"), sibling);
        assert_eq!(found, Ok(Some("two".into())));
    }

    #[tokio::test]
    async fn unresolved_sibling_neither_hides_the_others_nor_is_saved() {
        let (udp, app) = fixture(0).await;
        let nameserver = async {
            let mut buf = [0; 1024];
            loop {
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                let mut reply = Message::from_vec(&buf[..n]).unwrap().into_response();
                let name = reply.queries[0].name.clone();
                let data = match name.to_string().to_lowercase().as_str() {
                    "vms.test.internal." => {
                        let roster = b"one fra,two fra,three fra".as_slice();
                        Some(RData::TXT(TXT::try_new([roster].into_iter()).unwrap()))
                    }
                    "two.vm.test.internal." => Some(RData::AAAA(AAAA(Ipv6Addr::LOCALHOST))),
                    _ => None,
                };
                if let Some(data) = data {
                    reply.add_answer(Record::from_rdata(name, 30, data));
                }
                udp.send_to(&reply.to_vec().unwrap(), from).await.unwrap();
            }
        };
        let found = tokio::select! {
            _ = nameserver => unreachable!(),
            found = load_siblings(&app) => found,
        };
        let two = ("two".into(), Some(Ipv6Addr::LOCALHOST));
        assert_eq!(found, Ok(vec![two, ("three".into(), None)]));
        assert_eq!(*app.siblings.borrow(), None);
    }

    #[tokio::test]
    async fn sibling_that_never_accepts_is_inconclusive() {
        // A full backlog drops new connections, like a stopped machine.
        let socket = tokio::net::TcpSocket::new_v6().unwrap();
        socket.bind("[::1]:0".parse().unwrap()).unwrap();
        let tcp = socket.listen(1).unwrap();
        let addr = tcp.local_addr().unwrap();
        let mut queued = Vec::new();
        while let Ok(stream) = timeout(Duration::from_millis(100), TcpStream::connect(addr)).await {
            queued.push(stream.unwrap());
        }
        let (_udp, app) = fixture(addr.port()).await;
        let search = ask(&app, "ABCDEF", "two", Some(Ipv6Addr::LOCALHOST));
        let found = timeout(Duration::from_secs(2), search).await;
        assert_eq!(found, Ok(Err(())));

        // Dropping only the first attempt must not hide the room.
        let search = ask(&app, "ABCDEF", "two", Some(Ipv6Addr::LOCALHOST));
        let sibling = async {
            sleep(Duration::from_millis(100)).await;
            loop {
                let (mut stream, _) = tcp.accept().await.unwrap();
                let mut head = [0; 1024];
                if matches!(
                    timeout(Duration::from_millis(20), stream.read(&mut head)).await,
                    Ok(Ok(1..))
                ) {
                    let reply = b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n";
                    stream.write_all(reply).await.unwrap();
                    return stream;
                }
            }
        };
        let both = async { tokio::join!(search, sibling).0 };
        let found = timeout(Duration::from_secs(2), both).await;
        assert_eq!(found, Ok(Ok(Some("two".into()))));
    }

    // Drive the real route. The roster has a machine in iad and none in ams.
    #[tokio::test]
    async fn bounced_replay_misses_only_if_the_home_region_is_empty() {
        const AMS: &str = "111111";
        const IAD: &str = "E64fHZ";
        const SOURCE: &str = "instance=two;region=iad";

        async fn connect(app: &Rc<App>) -> TcpStream {
            let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client = TcpStream::connect(tcp.local_addr().unwrap());
            let (client, server) = tokio::join!(client, tcp.accept());
            crate::serve_http(app.clone(), server.unwrap().0);
            client.unwrap()
        }

        let (udp, app) = fixture(0).await;
        let app = Rc::new(app);
        let queries = Cell::new(0);
        let nameserver = async {
            let mut buf = [0; 1024];
            loop {
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                queries.set(queries.get() + 1);
                let mut reply = Message::from_vec(&buf[..n]).unwrap().into_response();
                let name = reply.queries[0].name.clone();
                let roster = TXT::try_new([b"one fra,two iad".as_slice()].into_iter()).unwrap();
                reply.add_answer(Record::from_rdata(name, 30, RData::TXT(roster)));
                udp.send_to(&reply.to_vec().unwrap(), from).await.unwrap();
            }
        };
        let traffic = async {
            for (code, bounced, status, replay, lookups) in [
                (AMS, false, 409, Some("region=ams"), 0),
                (IAD, true, 409, Some("region=iad"), 1),
                (AMS, true, 404, None, 1),
            ] {
                queries.set(0);
                let (mut client, conn) = http1::handshake(TokioIo::new(connect(&app).await))
                    .await
                    .unwrap();
                tokio::task::spawn_local(conn);
                let mut req = Request::get(format!("/room/{code}")).header("host", "relay");
                if bounced {
                    req = req.header("fly-replay-src", SOURCE);
                }
                let req = req.body(Empty::<Bytes>::new()).unwrap();
                let res = client.send_request(req).await.unwrap();
                assert_eq!(res.status(), status, "{code} {bounced}");
                let header = res.headers().get("fly-replay").map(|h| h.to_str().unwrap());
                assert_eq!(header.and_then(|h| h.split(';').next()), replay);
                assert_eq!(queries.get(), lookups, "{code} {bounced}");
                if status == 404 {
                    let body = res.into_body().collect().await.unwrap().to_bytes();
                    assert_eq!(body, r#"{"error":"Room not found"}"#);
                }
            }

            let mut req = format!("ws://relay/{AMS}").into_client_request().unwrap();
            req.headers_mut()
                .insert("fly-replay-src", SOURCE.parse().unwrap());
            let (mut ws, _) = client_async(req, connect(&app).await).await.unwrap();
            let join = format!(r#"{{"type":"join","clientId":"guest","room":"{AMS}"}}"#);
            ws.send(join.into()).await.unwrap();
            let reply = ws.next().await.unwrap().unwrap();
            assert_eq!(
                serde_json::from_str::<serde_json::Value>(reply.to_text().unwrap()).unwrap(),
                serde_json::json!({"type": "error", "message": "Room not found"})
            );
        };
        LocalSet::new()
            .run_until(async {
                tokio::select! {
                    _ = nameserver => unreachable!(),
                    _ = traffic => (),
                    _ = sleep(Duration::from_secs(5)) => panic!("bounced replay timed out"),
                }
            })
            .await;
    }

    // Machine "one" in fra, resolving names through the returned socket.
    async fn fixture(port: u16) -> (UdpSocket, App) {
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        let mut ns = NameServerConfig::udp(addr.ip());
        ns.connections[0].port = addr.port();
        let dns = resolver(TokioResolver::builder_with_config(
            ResolverConfig::from_name_servers(vec![ns]),
            TokioRuntimeProvider::default(),
        ))
        .unwrap();
        let app = App {
            cfg: crate::Config {
                port,
                region: "fra".into(),
                instance: "one".into(),
                region_idx: Some(6),
                fly: "test".into(),
                dashboard: String::new(),
                idle_exit: None,
            },
            relay: Default::default(),
            dns: Some(dns),
            siblings: Default::default(),
            searches: tokio::sync::Semaphore::new(1),
        };
        (udp, app)
    }

    // Exercise real DNS packets, split TXT records and IPv6 HTTP on loopback.
    async fn lookup(peer: Peer) -> Lookup {
        let delay = if matches!(peer, Peer::Slow) {
            Duration::from_millis(1800)
        } else {
            Duration::ZERO
        };
        let tcp = TcpListener::bind("[::1]:0").await.unwrap();
        let (udp, app) = fixture(tcp.local_addr().unwrap().port()).await;
        if matches!(peer, Peer::Busy) {
            let _slot = app.searches.try_acquire().unwrap();
            return find(&app, "ABCDEF").await;
        }
        let nameserver = async {
            let mut buf = [0; 1024];
            let mut waking = matches!(peer, Peer::Waking);
            let ready = tokio::time::Instant::now() + delay;
            loop {
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                let mut reply = Message::from_vec(&buf[..n]).unwrap().into_response();
                if matches!(peer, Peer::DnsError) {
                    reply.metadata.response_code =
                        hickory_resolver::proto::op::ResponseCode::NXDomain;
                    udp.send_to(&reply.to_vec().unwrap(), from).await.unwrap();
                    continue;
                }
                let query = &reply.queries[0];
                let data = match (
                    query.name.to_string().to_lowercase().as_str(),
                    query.query_type,
                ) {
                    ("vms.test.internal.", RecordType::TXT)
                        if waking || matches!(peer, Peer::Alone) =>
                    {
                        waking = false;
                        RData::TXT(TXT::try_new([b"one fra".as_slice()].into_iter()).unwrap())
                    }
                    ("vms.test.internal.", RecordType::TXT) => {
                        // Retries share the same simulated outage.
                        tokio::time::sleep_until(ready).await;
                        RData::TXT(
                            TXT::try_new(
                                ["one fra,t".as_bytes(), "wo fra,three iad".as_bytes()].into_iter(),
                            )
                            .unwrap(),
                        )
                    }
                    ("two.vm.test.internal.", RecordType::AAAA) => {
                        RData::AAAA(AAAA(std::net::Ipv6Addr::LOCALHOST))
                    }
                    _ => panic!("unexpected lookup {query:?}"),
                };
                reply.add_answer(Record::from_rdata(query.name.clone(), 30, data));
                udp.send_to(&reply.to_vec().unwrap(), from).await.unwrap();
            }
        };
        let sibling = async {
            let statuses = match peer {
                Peer::Http(statuses) => statuses,
                Peer::Slow | Peer::Waking => &[200][..],
                _ => {
                    drop(tcp);
                    return;
                }
            };
            for status in statuses {
                let (mut stream, _) = tcp.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.unwrap());
                }
                assert!(head.starts_with(b"GET /room/ABCDEF?instance=two HTTP/1.1\r\n"));
                if !delay.is_zero() {
                    // Both phases would fit in separate three-second timeouts.
                    assert_eq!(
                        timeout(delay, stream.read(&mut [0]))
                            .await
                            .unwrap()
                            .unwrap(),
                        0
                    );
                    return;
                }
                stream.write_all(format!("HTTP/1.1 {status} test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            }
        };
        let traffic = async {
            let (found, _) = tokio::join!(find(&app, "ABCDEF"), sibling);
            found
        };
        tokio::select! {
            _ = nameserver => unreachable!(),
            found = traffic => found,
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("sibling lookup timed out"),
        }
    }
}

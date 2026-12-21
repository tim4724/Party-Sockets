use crate::{App, Response, reply};
use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesUnordered};
use hickory_resolver::{
    ResolverBuilder, TokioResolver,
    net::{NetError, runtime::TokioRuntimeProvider},
    proto::rr::RData,
};
use http_body_util::Empty;
use hyper::{Request, StatusCode, client::conn::http1};
use hyper_util::rt::TokioIo;
use std::time::Duration;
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
        if let Ok(found) = discover(app, code).await {
            return Ok(found);
        }
        sleep(Duration::from_millis(rand::random_range(100..=200))).await;
        discover(app, code).await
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

async fn discover(app: &App, code: &str) -> Lookup {
    let cfg = &app.cfg;
    let dns = app.dns.as_ref().ok_or(())?;
    let txt = roster(app).await?;
    let mut probes = FuturesUnordered::new();
    for id in siblings(&txt, &cfg.region, &cfg.instance)? {
        probes.push(async move {
            let name = format!("{id}.vm.{}.internal", cfg.fly);
            let ips = dns.ipv6_lookup(format!("{name}.")).await.map_err(|_| ())?;
            for answer in ips.answers() {
                let RData::AAAA(ip) = &answer.data else {
                    continue;
                };
                if let Ok(stream) = TcpStream::connect((ip.0, cfg.port)).await {
                    return probe(stream, &format!("{name}:{}", cfg.port), code, id).await;
                }
            }
            Err(())
        });
    }
    // Dropping the remaining futures cancels their pending TCP connections.
    let mut outcome = Ok(None);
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
    async fn lookup_sees_peer_that_woke_before_dns_ttl_expired() {
        assert_eq!(lookup(Peer::Waking).await, Ok(Some("two".into())));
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

    // Exercise real DNS packets, split TXT records and IPv6 HTTP on loopback.
    async fn lookup(peer: Peer) -> Lookup {
        let delay = if matches!(peer, Peer::Slow) {
            Duration::from_millis(1800)
        } else {
            Duration::ZERO
        };
        use hickory_resolver::{
            config::{NameServerConfig, ResolverConfig},
            proto::{
                op::Message,
                rr::{
                    RData, Record, RecordType,
                    rdata::{AAAA, TXT},
                },
            },
        };
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::{TcpListener, UdpSocket},
        };
        let udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = udp.local_addr().unwrap();
        let mut ns = NameServerConfig::udp(addr.ip());
        ns.connections[0].port = addr.port();
        let dns = resolver(TokioResolver::builder_with_config(
            ResolverConfig::from_name_servers(vec![ns]),
            TokioRuntimeProvider::default(),
        ))
        .unwrap();
        let tcp = TcpListener::bind("[::1]:0").await.unwrap();
        let app = App {
            cfg: crate::Config {
                port: tcp.local_addr().unwrap().port(),
                region: "fra".into(),
                instance: "one".into(),
                region_idx: Some(6),
                fly: "test".into(),
                dashboard: String::new(),
                idle_exit: None,
            },
            relay: Default::default(),
            dns: Some(dns),
            searches: tokio::sync::Semaphore::new(1),
        };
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
                    ("vms.test.internal.", RecordType::TXT) if waking => {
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
            if matches!(peer, Peer::Waking) {
                assert_eq!(find(&app, "ABCDEF").await, Ok(None));
            }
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

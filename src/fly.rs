use crate::{App, Response, reply};
use bytes::Bytes;
use futures_util::{StreamExt, stream::FuturesUnordered};
use http_body_util::Empty;
use hyper::{Request, client::conn::http1};
use hyper_util::rt::TokioIo;
use once_cell as _;
use std::time::Duration;
use tokio::{net::TcpStream, time::timeout};

pub fn replay(kind: &str, destination: &str) -> Response {
    let value = format!("{kind}={destination};timeout=5s;fallback=force_self");
    let Ok(header) = value.parse() else {
        return reply(400, "Invalid routing hint");
    };
    let mut res = reply(409, "");
    res.headers_mut().insert("fly-replay", header);
    res
}

fn siblings<'a>(txt: &'a str, region: &str, instance: &str) -> Vec<&'a str> {
    txt.split(',')
        .filter_map(|row| {
            let mut fields = row.split_whitespace();
            let id = fields.next()?;
            (fields.next()? == region
                && id != instance
                && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            .then_some(id)
        })
        .collect()
}

async fn probe(stream: TcpStream, host: &str, code: &str, id: &str) -> Option<()> {
    let (mut client, conn) = http1::handshake(TokioIo::new(stream)).await.ok()?;
    // The pinned path avoids recursive sibling probes on a miss.
    let req = Request::get(format!("/room/{code}?instance={id}"))
        .header("host", host)
        .body(Empty::<Bytes>::new())
        .ok()?;
    let response = client.send_request(req);
    tokio::pin!(response);
    // A Connection: close response can finish both futures in the same poll.
    let result = tokio::select! {
        result = &mut response => result,
        _ = conn => response.await,
    };
    result.ok()?.status().is_success().then_some(())
}

pub async fn find(app: &App, code: &str) -> Option<String> {
    let cfg = &app.cfg;
    let dns = app.dns.as_ref()?;
    let records = timeout(
        Duration::from_secs(3),
        dns.txt_lookup(format!("vms.{}.internal.", cfg.fly)),
    )
    .await
    .ok()?
    .ok()?;
    let mut txt = String::new();
    for answer in records.answers() {
        let hickory_resolver::proto::rr::RData::TXT(record) = &answer.data else {
            continue;
        };
        for bytes in &record.txt_data {
            txt.push_str(std::str::from_utf8(bytes).ok()?);
        }
    }
    let mut probes = FuturesUnordered::new();
    for id in siblings(&txt, &cfg.region, &cfg.instance) {
        probes.push(async move {
            let name = format!("{id}.vm.{}.internal", cfg.fly);
            let ips = dns.lookup_ip(format!("{name}.")).await.ok()?;
            for ip in ips.iter() {
                if let Ok(stream) = TcpStream::connect((ip, cfg.port)).await {
                    probe(stream, &format!("{name}:{}", cfg.port), code, id).await?;
                    return Some(id.to_owned());
                }
            }
            None
        });
    }
    // Dropping the remaining futures cancels their pending TCP connections.
    timeout(Duration::from_secs(3), async {
        while let Some(found) = probes.next().await {
            if found.is_some() {
                return found;
            }
        }
        None
    })
    .await
    .ok()
    .flatten()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_local_siblings() {
        assert_eq!(
            siblings("one fra, two iad,three fra,invalid, four fra", "fra", "one"),
            ["three", "four"]
        );
    }

    #[tokio::test]
    async fn pinned_probe_handles_connection_close_and_misses() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for status in [200, 404, 409] {
            let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            let server = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.unwrap());
                }
                assert!(head.starts_with(b"GET /room/ABCDEF?instance=peer HTTP/1.1\r\n"));
                stream.write_all(format!("HTTP/1.1 {status} test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
            };
            let (result, _) = tokio::join!(
                probe(client, "peer.vm.test.internal", "ABCDEF", "peer"),
                server
            );
            assert_eq!(result.is_some(), status == 200);
        }
    }

    // Exercise real DNS packets and the IPv6 HTTP probe on loopback. The
    // sibling address has only an AAAA record, like a Fly 6PN address.
    #[tokio::test]
    async fn discovers_ipv6_peer_from_split_txt_record() {
        use hickory_resolver::{
            TokioResolver,
            config::{NameServerConfig, ResolverConfig},
            net::runtime::TokioRuntimeProvider,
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
        let dns = TokioResolver::builder_with_config(
            ResolverConfig::from_name_servers(vec![ns]),
            TokioRuntimeProvider::default(),
        )
        .build()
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
            },
            relay: Default::default(),
            dns: Some(dns),
        };
        let nameserver = async {
            let mut buf = [0; 1024];
            loop {
                let (n, from) = udp.recv_from(&mut buf).await.unwrap();
                let mut reply = Message::from_vec(&buf[..n]).unwrap().into_response();
                let query = &reply.queries[0];
                let data = match (
                    query.name.to_string().to_lowercase().as_str(),
                    query.query_type,
                ) {
                    ("vms.test.internal.", RecordType::TXT) => Some(RData::TXT(
                        TXT::try_new(
                            ["one fra,t".as_bytes(), "wo fra,three iad".as_bytes()].into_iter(),
                        )
                        .unwrap(),
                    )),
                    ("two.vm.test.internal.", RecordType::AAAA) => {
                        Some(RData::AAAA(AAAA(std::net::Ipv6Addr::LOCALHOST)))
                    }
                    ("two.vm.test.internal.", RecordType::A) => None,
                    _ => panic!("unexpected lookup {query:?}"),
                };
                if let Some(data) = data {
                    reply.add_answer(Record::from_rdata(query.name.clone(), 1, data));
                }
                udp.send_to(&reply.to_vec().unwrap(), from).await.unwrap();
            }
        };
        let sibling = async {
            let (mut stream, _) = tcp.accept().await.unwrap();
            let mut head = Vec::new();
            while !head.ends_with(b"\r\n\r\n") {
                head.push(stream.read_u8().await.unwrap());
            }
            assert!(head.starts_with(b"GET /room/ABCDEF?instance=two HTTP/1.1\r\n"));
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}")
                .await
                .unwrap();
        };
        let traffic = async {
            let (found, _) = tokio::join!(find(&app, "ABCDEF"), sibling);
            assert_eq!(found.as_deref(), Some("two"));
        };
        tokio::select! {
            _ = nameserver => unreachable!(),
            _ = traffic => (),
            _ = tokio::time::sleep(Duration::from_secs(5)) => panic!("sibling lookup timed out"),
        }
    }
}

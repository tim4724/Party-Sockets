mod fly;
mod inbound;
mod metrics;
mod protocol;
mod relay;
mod socket;

use bytes::Bytes;
use hickory_resolver::TokioResolver;
use http_body_util::Full;
use hyper::{Request, body::Incoming, header, server::conn::http1, service::service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use percent_encoding::percent_decode_str;
use relay::Relay;
use std::{cell::RefCell, convert::Infallible, env, rc::Rc, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    signal::unix::{SignalKind, signal},
    sync::Semaphore,
    task::{LocalSet, spawn_local},
    time::{Instant, interval},
};
use tokio_tungstenite::tungstenite::handshake::server::create_response_with_body;
use url::form_urlencoded;

struct Config {
    port: u16,
    instance: String,
    region: String,
    fly: String,
    region_idx: Option<u64>,
    dashboard: String,
    idle_exit: Option<Duration>,
}

impl Config {
    fn load() -> Self {
        let fly = env::var("FLY_APP_NAME").unwrap_or_default();
        let region = env::var("REGION")
            .or_else(|_| env::var("FLY_REGION"))
            .unwrap_or_default();
        let instance = env::var("INSTANCE_ID")
            .or_else(|_| env::var("FLY_MACHINE_ID"))
            .unwrap_or_default();
        let region_idx = if fly.is_empty() {
            None
        } else {
            protocol::region_index(&region)
        };
        let dashboard = env::var("DASHBOARD_URL").unwrap_or_else(|_| {
            if fly.is_empty() {
                String::new()
            } else {
                format!(
                    "https://fly-metrics.net/d/fly-app/fly-app?var-app={}",
                    protocol::encode(&fly)
                )
            }
        });
        Self {
            port: env::var("PORT")
                .unwrap_or_else(|_| "3000".into())
                .parse()
                .expect("Invalid PORT"),
            instance,
            region,
            fly,
            region_idx,
            dashboard,
            idle_exit: env::var("IDLE_EXIT_SECONDS")
                .ok()
                .map(|s| Duration::from_secs(s.parse().expect("Invalid IDLE_EXIT_SECONDS"))),
        }
    }
}

struct App {
    cfg: Config,
    relay: RefCell<Relay>,
    dns: Option<TokioResolver>,
    siblings: RefCell<Option<fly::Siblings>>,
    searches: Semaphore,
}

type Response = hyper::Response<Full<Bytes>>;

fn reply(status: u16, body: impl Into<Bytes>) -> Response {
    hyper::Response::builder()
        .status(status)
        .body(Full::new(body.into()))
        .unwrap()
}

fn json(status: u16, body: impl Into<Bytes>) -> Response {
    let mut res = reply(status, body);
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    api_headers(res)
}

fn api_headers(mut res: Response) -> Response {
    res.headers_mut().insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        header::HeaderValue::from_static("*"),
    );
    // A cached miss or stale pin can cut off a reconnect to a live game.
    res.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    res
}

fn redirect(location: &str) -> Response {
    let Ok(value) = location.parse() else {
        return reply(400, "Invalid redirect");
    };
    let mut res = reply(302, "");
    res.headers_mut().insert(header::LOCATION, value);
    res
}

fn unavailable() -> Response {
    json(503, r#"{"error":"Routing temporarily unavailable"}"#)
}

fn unpin(path: &str, query: &[u8]) -> Response {
    // A retry must stay on this relay, even for an unusual request path.
    if !path.starts_with('/') || path.starts_with("//") || path.contains('\\') {
        return json(400, r#"{"error":"Invalid redirect path"}"#);
    }
    let mut clean = form_urlencoded::Serializer::new(String::new());
    clean.extend_pairs(form_urlencoded::parse(query).filter(|(k, _)| k != "instance"));
    let query = clean.finish();
    let location = if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    };
    api_headers(redirect(&location))
}

async fn route(app: Rc<App>, mut req: Request<Incoming>) -> Response {
    let cfg = &app.cfg;
    let path = req.uri().path();
    let upgrade = req
        .headers()
        .get(header::UPGRADE)
        .is_some_and(|h| h.as_bytes().eq_ignore_ascii_case(b"websocket"));
    let query = req.uri().query().unwrap_or("").as_bytes();
    let pin = if cfg.fly.is_empty() {
        None
    } else {
        form_urlencoded::parse(query)
            .find(|(k, _)| k == "instance")
            .map(|(_, v)| v)
            .filter(|s| !s.is_empty())
    };
    // fly-replay-src also accompanies successful hops. Only a failed replay
    // forbids another hop, including a sibling replay in the home region.
    if !cfg.fly.is_empty() && req.headers().contains_key("fly-replay-failed") {
        app.relay.borrow_mut().counters.replay_failures += 1;
        if !upgrade && pin.as_deref().is_some_and(|id| id != cfg.instance) {
            return unpin(path, query);
        }
        return unavailable();
    }
    if let Some(id) = &pin
        && id != &cfg.instance
    {
        return fly::replay("instance", id);
    }

    match path {
        "/health" => return json(200, r#"{"status":"ok"}"#),
        "/metrics" => {
            let mut res = reply(200, metrics::render(cfg, &app.relay.borrow()));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("text/plain; version=0.0.4"),
            );
            return res;
        }
        _ => (),
    }
    let api = path
        .strip_prefix("/room/")
        .filter(|s| !s.is_empty() && !s.contains('/'));
    let code = api
        .or_else(|| path.strip_prefix('/'))
        .map(|s| percent_decode_str(s).decode_utf8_lossy())
        .filter(|s| api.is_some() || s.len() == 6);
    if let Some(code) = code.as_deref() {
        if pin.is_none()
            && cfg.region_idx.is_some()
            && let Some(region) = protocol::region_of(code)
        {
            let remote = region != cfg.region;
            if remote {
                // Fly hands a replay to another region when the wanted one has no
                // machine. Replaying again would loop until its proxy gives up.
                let bounced = req.headers().contains_key("fly-replay-src");
                if !bounced || fly::region_empty(&app, region).await != Ok(true) {
                    return fly::replay("region", region);
                }
            }
            let local = app.relay.borrow().rooms.contains_key(code);
            if !remote && !local {
                match fly::find(&app, code).await {
                    Ok(Some(id)) => return fly::replay("instance", &id),
                    Ok(None) => (),
                    Err(()) => {
                        app.relay.borrow_mut().counters.discovery_failures += 1;
                        return unavailable();
                    }
                }
            }
        }
        if api.is_some() {
            let mut res = match app.relay.borrow().rooms.get(code) {
                Some(room) => json(200, room.info().to_string()),
                None => json(404, r#"{"error":"Room not found"}"#),
            };
            if let Ok(id) = cfg.instance.parse() {
                res.headers_mut().insert("x-instance-id", id);
                res.headers_mut().insert(
                    header::ACCESS_CONTROL_EXPOSE_HEADERS,
                    header::HeaderValue::from_static("X-Instance-Id"),
                );
            }
            return res;
        }
    }
    if upgrade {
        // Joins carry a room code or a pin, so treat any other socket as a new
        // host. This machine no longer accepts new rooms.
        if code.is_none() && pin.is_none() && !cfg.fly.is_empty() && app.relay.borrow().draining {
            return fly::replay("elsewhere", "true");
        }
        let Ok(res) = create_response_with_body(&req, Full::default) else {
            return reply(400, "Invalid upgrade");
        };
        let origin = req
            .headers()
            .get(header::ORIGIN)
            .and_then(|h| h.to_str().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or("unknown")
            .to_string();
        let on_upgrade = hyper::upgrade::on(&mut req);
        spawn_local(async move {
            if let Ok(socket) = on_upgrade.await {
                socket::serve(app, socket, origin).await;
            }
        });
        return res;
    }
    if !cfg.dashboard.is_empty() {
        return redirect(&cfg.dashboard);
    }
    let relay = app.relay.borrow();
    let clients: usize = relay.rooms.values().map(|r| r.active.len()).sum();
    let mut res = reply(
        200,
        format!("rooms: {}\nclients: {clients}\n", relay.rooms.len()),
    );
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    res
}

fn serve_http(app: Rc<App>, stream: TcpStream) {
    let _ = stream.set_nodelay(true);
    spawn_local(async move {
        let service = service_fn(move |req| {
            let app = app.clone();
            async move { Ok::<_, Infallible>(route(app, req).await) }
        });
        let _ = http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(Duration::from_secs(10))
            .max_buf_size(32768)
            .serve_connection(TokioIo::new(stream), service)
            .with_upgrades()
            .await;
    });
}

async fn run() -> std::io::Result<()> {
    let mut cfg = Config::load();
    // A Kubernetes pod can run with IPv6 disabled. Prefer dual-stack
    // (Fly uses private IPv6) and let the OS try IPv4 if unavailable.
    let listener = TcpListener::bind(
        &[
            std::net::SocketAddr::from(([0u16; 8], cfg.port)),
            std::net::SocketAddr::from(([0u8; 4], cfg.port)),
        ][..],
    )
    .await?;
    cfg.port = listener.local_addr()?.port();
    let dns = if cfg.region_idx.is_some() {
        TokioResolver::builder_tokio()
            .and_then(fly::resolver)
            .inspect_err(|err| eprintln!("Fly peer discovery unavailable: {err}"))
            .ok()
    } else {
        None
    };
    println!("Party-Sockets running on port {}", cfg.port);
    let app = Rc::new(App {
        cfg,
        relay: RefCell::default(),
        dns,
        siblings: RefCell::default(),
        searches: Semaphore::new(32),
    });
    // Save the siblings now, in case DNS stalls before the first search.
    let startup = app.clone();
    spawn_local(async move { fly::load_siblings(&startup).await });
    let mut term = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut last_room = Instant::now();
    let mut tick = interval(Duration::from_millis(500));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = term.recv() => app.relay.borrow_mut().draining = true,
            _ = interrupt.recv() => app.relay.borrow_mut().draining = true,
            _ = tick.tick() => {
                let mut relay = app.relay.borrow_mut();
                if !relay.rooms.is_empty() {
                    last_room = Instant::now();
                }
                let idle = app.cfg.idle_exit.is_some_and(|t| last_room.elapsed() >= t);
                // Let pending terminal WebSocket frames reach their sockets.
                if (relay.draining || idle) && relay.rooms.is_empty() && relay.queued.drained() {
                    return Ok(());
                }
                relay.expire(Instant::now());
            }
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => serve_http(app.clone(), stream),
                Err(e) => {
                    eprintln!("accept failed: {e}");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            },
        }
    }
}

// One shared Fly CPU. Room transitions run synchronously on the same thread
// as I/O, so a reconnect cannot race a capacity check or a state replay.
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    LocalSet::new().run_until(run()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpin_only_redirects_to_local_paths() {
        for path in ["//other.example/", r"/\other.example/", "*"] {
            let response = unpin(path, b"instance=old");
            assert_eq!(response.status(), 400);
            assert!(!response.headers().contains_key(header::LOCATION));
        }
    }
}

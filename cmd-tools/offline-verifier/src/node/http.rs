use super::{
    api::{self, PeerStatus},
    store::{Candidate, Store},
    NodeResult,
};
use crate::MAX_INPUT;
use serde_json::{json, Value};
use std::{
    io::Read,
    net::SocketAddr,
    path::Path,
    sync::{mpsc, Arc, Mutex},
    thread,
    time::Duration,
};
use tiny_http::{Header, Method, Response, Server};

pub fn agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .try_proxy_from_env(false)
        .redirects(0)
        .timeout(Duration::from_secs(10))
        .build()
}

fn fetch(agent: &ureq::Agent, peer: SocketAddr, path: &str, limit: usize) -> NodeResult<Value> {
    let response = agent.get(&format!("http://{peer}/api/v1/{path}")).call()?;
    let mut buf = Vec::new();
    response
        .into_reader()
        .take(limit as u64 + 1)
        .read_to_end(&mut buf)?;
    if buf.len() > limit {
        return Err("peer response exceeds size limit".into());
    }
    let mut value: Value = serde_json::from_slice(&buf)?;
    if value["Error"].as_i64() != Some(0) {
        return Err(format!("peer error on {path}: {}", value["Error"]).into());
    }
    Ok(value["Result"].take())
}

fn verifier_pool() -> NodeResult<rayon::ThreadPool> {
    let threads = thread::available_parallelism()
        .map_or(1, usize::from)
        .min(4);
    let crypto = rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(|n| format!("block-verify-{n}"))
        .build()?;
    Ok(crypto)
}

pub fn sync(store: &mut Store, agent: &ureq::Agent, peer: SocketAddr) -> NodeResult<()> {
    sync_blocks(store, agent, peer, u32::MAX, &verifier_pool()?)?;
    Ok(())
}

fn sync_blocks(
    store: &mut Store,
    agent: &ureq::Agent,
    peer: SocketAddr,
    batch: u32,
    crypto: &rayon::ThreadPool,
) -> NodeResult<(bool, u32)> {
    let (height, hash) = store.tip()?;
    let remote = fetch(agent, peer, "block/height", 4096)?
        .as_u64()
        .ok_or("invalid peer height")?;
    let target = u32::try_from(remote)?;
    if target < height {
        return Err(format!("peer is behind ({target} < {height})").into());
    }
    let common = fetch(agent, peer, &format!("block/hash/{height}"), 4096)?;
    if common.as_str() != Some(&hash) {
        return Err(format!("peer disagrees at height {height}").into());
    }
    let stop = target.min(height.saturating_add(batch));
    if stop > height {
        download_range(store, agent, peer, height + 1, stop, crypto)?;
    }
    Ok((stop == target, target))
}

// Each lane owns at most one outstanding block. A rendezvous with the single
// writer supplies backpressure even if the lowest height is slow to arrive.
// No DB connection or transaction is shared with the download/crypto workers.
fn download_range(
    store: &mut Store,
    agent: &ureq::Agent,
    peer: SocketAddr,
    first: u32,
    last: u32,
    crypto: &rayon::ThreadPool,
) -> NodeResult<()> {
    let lanes = (last - first + 1).min(4) as usize;
    thread::scope(|scope| {
        let mut receivers = Vec::with_capacity(lanes);
        for lane in 0..lanes {
            let (send, recv) = mpsc::sync_channel(0);
            receivers.push(recv);
            thread::Builder::new()
                .name(format!("block-fetch-{lane}"))
                .spawn_scoped(scope, move || {
                    for height in (first + lane as u32..=last).step_by(lanes) {
                        let result = fetch_candidate(agent, peer, height, crypto);
                        let failed = result.is_err();
                        if send.send(result).is_err() || failed {
                            break;
                        }
                    }
                })?;
        }
        for (index, height) in (first..=last).enumerate() {
            let result = receivers[index % lanes].recv()?;
            let candidate = result.map_err(|e| format!("height {height}: {e}"))?;
            store
                .commit(candidate)
                .map_err(|e| format!("height {height}: {e}"))?;
        }
        Ok(())
    })
}
fn fetch_candidate(
    agent: &ureq::Agent,
    peer: SocketAddr,
    height: u32,
    crypto: &rayon::ThreadPool,
) -> NodeResult<Candidate> {
    let value = fetch(
        agent,
        peer,
        &format!("block/details/height/{height}?raw=1"),
        2 * MAX_INPUT + 4096,
    )?;
    let raw = hex::decode(value.as_str().ok_or("invalid raw block response")?)?;
    drop(value);
    crypto.install(move || Candidate::from_peer(raw, height))
}

fn sync_pool(store: &mut Store, agent: &ureq::Agent, peer: SocketAddr) -> NodeResult<()> {
    let value = fetch(agent, peer, "mempool", 300 << 10)?;
    let ids = value.as_array().ok_or("invalid mempool response")?;
    if ids.len() > 4096 {
        return Err("oversize pool inventory".into());
    }
    let mut requests = 0;
    for id in ids
        .iter()
        .filter_map(Value::as_str)
        .filter(|id| api::valid_id(id))
    {
        if store.known_tx(id)? {
            continue;
        }
        requests += 1;
        // A peer can confirm or evict an entry between inventory and lookup.
        if let Ok(value) = fetch(agent, peer, &format!("mempool/{id}"), (2 << 20) + 1024) {
            if let Some(raw) = value.as_str().and_then(|s| hex::decode(s).ok()) {
                let _ = store.submit(&raw, Some(id));
            }
        }
        if requests == 16 {
            break;
        }
    }
    Ok(())
}
fn lookup(store: &Store, url: &str) -> NodeResult<Option<(&'static str, Value)>> {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    if let Some(id) = path
        .strip_prefix("/api/v1/mempool/")
        .filter(|id| api::valid_id(id) && query.is_empty())
    {
        return Ok(store
            .pending(id)?
            .map(|raw| ("getpendingtransaction", json!(hex::encode(raw)))));
    }
    if path == "/api/v1/mempool" && query.is_empty() {
        return Ok(Some(("getmempool", json!(store.pool()?))));
    }
    Ok(None)
}

// Only explicitly supplied seeds can extend an uncertified chain. Once VBFT
// is enabled, addresses learned from peers may also supply certified blocks.
const MAX_PEERS: usize = 16;

fn learn(
    agent: &ureq::Agent,
    peer: SocketAddr,
    anchor: &str,
    own: SocketAddr,
    peers: &mut Vec<SocketAddr>,
) -> NodeResult<()> {
    let value = fetch(agent, peer, "node/peers", 4096)?;
    if value["anchor"].as_str() != Some(anchor) {
        return Err("different discovery anchor".into());
    }
    for addr in value["peers"]
        .as_array()
        .ok_or("invalid peer list")?
        .iter()
        .filter_map(Value::as_str)
    {
        if let Ok(addr) = super::local(addr) {
            if addr.port() != 0 && addr != own && peers.len() < MAX_PEERS && !peers.contains(&addr)
            {
                peers.push(addr);
            }
        }
    }
    Ok(())
}
fn read_body(req: &mut tiny_http::Request) -> NodeResult<Vec<u8>> {
    const LIMIT: u64 = 1 << 20;
    let mut body = Vec::new();
    req.as_reader().take(LIMIT + 1).read_to_end(&mut body)?;
    if body.len() as u64 > LIMIT {
        return Err("oversize API request".into());
    }
    Ok(body)
}
pub fn serve(
    db: &Path,
    bind: SocketAddr,
    mut seeds: Vec<SocketAddr>,
    ws: Option<SocketAddr>,
    eth: Option<SocketAddr>,
    transport: Option<super::p2p::Config>,
) -> NodeResult<()> {
    let reader = Store::for_sync(db)?;
    let anchor = reader.anchor()?;
    let server = Server::http(bind)?;
    let own = server
        .server_addr()
        .to_ip()
        .ok_or("expected TCP listener")?;
    seeds.sort_unstable();
    seeds.dedup();
    if seeds.len() > MAX_PEERS || seeds.iter().any(|s| s.port() == 0 || *s == own) {
        return Err("invalid seed list".into());
    }
    let peers = Arc::new(Mutex::new(seeds.clone()));
    let status = Arc::new(Mutex::new(super::p2p::Directory::default()));
    let wire_addr = transport
        .map(|cfg| super::p2p::start(reader.clone(), cfg.bind, cfg.seeds, cfg.key, status.clone()))
        .transpose()?;
    let ws_addr = ws
        .map(|a| super::websocket::listen(reader.clone(), a, status.clone()))
        .transpose()?;
    let eth_addr = if let Some(addr) = eth {
        let listener = Server::http(addr)?;
        let address = listener.server_addr();
        let eth_store = reader.clone();
        let status = status.clone();
        thread::Builder::new()
            .name("ethereum-rpc".into())
            .spawn(move || {
                for mut req in listener.incoming_requests() {
                    if reject_browser(&req) {
                        let _ = req.respond(Response::empty(403));
                        continue;
                    }
                    let online = status.lock().unwrap().status();
                    let result = if req.method() == &Method::Post {
                        read_body(&mut req)
                            .and_then(|b| super::eth_api::dispatch(&eth_store, &b, online))
                            .map(|v| (200, v))
                    } else if req.method() == &Method::Options {
                        Ok((200, Value::Null))
                    } else {
                        Ok((405, Value::Null))
                    };
                    respond(req, result);
                }
            })?;
        Some(address)
    } else {
        None
    };
    if !seeds.is_empty() {
        let status = status.clone();
        let shared = peers.clone();
        let anchor = anchor.clone();
        let mut writer = reader.clone();
        let crypto = verifier_pool()?;
        thread::Builder::new()
            .name("peer-sync".into())
            .spawn(move || {
                let agent = agent();
                let mut known = seeds.clone();
                let mut last_error = None;
                loop {
                    let mut online = PeerStatus::default();
                    let mut error = None;
                    let mut reached = false;
                    let mut catching_up = false;
                    for peer in known.clone() {
                        // Older REST-only seeds can still provide blocks.
                        let discovery = learn(&agent, peer, &anchor, own, &mut known);
                        if !seeds.contains(&peer)
                            && (discovery.is_err()
                                || !matches!(writer.committee_height(), Ok(Some(_))))
                        {
                            continue;
                        }
                        match sync_blocks(&mut writer, &agent, peer, 64, &crypto) {
                            Ok((at_tip, height)) => {
                                online.count += 1;
                                online.highest = online.highest.max(height);
                                reached = true;
                                catching_up |= !at_tip;
                                if at_tip && discovery.is_ok() {
                                    let _ = sync_pool(&mut writer, &agent, peer);
                                }
                            }
                            Err(e) => error = Some(e.to_string()),
                        }
                    }
                    if reached {
                        error = None;
                    }
                    if error != last_error {
                        if let Some(e) = &error {
                            eprintln!("sync: {e}");
                        }
                        last_error = error;
                    }
                    status.lock().unwrap().http = online;
                    *shared.lock().unwrap() = known.clone();
                    if !catching_up {
                        thread::sleep(Duration::from_secs(1));
                    }
                }
            })?;
    }
    let graphql = super::graphql::Api::new(reader.clone())?;
    println!("listening http://{}", server.server_addr());
    if let Some(a) = wire_addr {
        println!("p2p tcp://{a}")
    }
    if let Some(a) = ws_addr {
        println!("websocket ws://{a}")
    }
    if let Some(a) = eth_addr {
        println!("ethereum http://{a}")
    }
    let service = Service {
        store: reader,
        peers,
        status,
        own,
        anchor,
        graphql,
    };
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                for request in server.incoming_requests() {
                    service.handle(request)
                }
            });
        }
    });
    Ok(())
}
struct Service {
    store: Store,
    peers: Arc<Mutex<Vec<SocketAddr>>>,
    status: Arc<Mutex<super::p2p::Directory>>,
    own: SocketAddr,
    anchor: String,
    graphql: super::graphql::Api,
}

pub(super) fn local_origin(origin: &str) -> bool {
    url::Url::parse(origin).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && match url.host() {
                Some(url::Host::Domain("localhost")) => true,
                Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
                Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
                _ => false,
            }
    })
}
pub(super) fn local_host(host: &str) -> bool {
    host.parse::<SocketAddr>()
        .is_ok_and(|a| a.ip().is_loopback())
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
        || host == "localhost"
        || host == "[::1]"
        || host
            .strip_prefix("localhost:")
            .is_some_and(|p| p.parse::<u16>().is_ok())
}
fn reject_browser(req: &tiny_http::Request) -> bool {
    req.headers().iter().any(|h| {
        (h.field.equiv("Origin") && !local_origin(h.value.as_str()))
            || (h.field.equiv("Host") && !local_host(h.value.as_str()))
    })
}
fn respond(req: tiny_http::Request, result: NodeResult<(u16, Value)>) {
    let (status, body) = result.unwrap_or_else(|e| {
        eprintln!("API: {e}");
        (400, json!({"error":"invalid request"}))
    });
    let bytes = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(&body).expect("JSON value")
    };
    let mut resp = Response::from_data(bytes)
        .with_status_code(status)
        .with_header(Header::from_bytes("Content-Type", "application/json;charset=utf-8").unwrap());
    if let Some(origin) = req.headers().iter().find(|h| h.field.equiv("Origin")) {
        if let Ok(h) = Header::from_bytes("Access-Control-Allow-Origin", origin.value.as_bytes()) {
            resp.add_header(h)
        }
        resp.add_header(Header::from_bytes("Vary", "Origin").unwrap());
        resp.add_header(
            Header::from_bytes("Access-Control-Allow-Headers", "Content-Type").unwrap(),
        );
    }
    if let Err(e) = req.respond(resp) {
        eprintln!("response: {e}")
    }
}
impl Service {
    fn handle(&self, mut request: tiny_http::Request) {
        if reject_browser(&request) {
            let _ = request.respond(Response::empty(403));
            return;
        }
        let mut reader = self.store.clone();
        let online = self.status.lock().unwrap().status();
        let path = request.url().split('?').next().unwrap_or("").to_owned();
        let (status, body) = if request.method() == &Method::Post
            && matches!(
                path.as_str(),
                "/" | "/api/v1/transaction" | "/query" | "/eth"
            ) {
            let url = request.url().to_owned();
            let result = read_body(&mut request).and_then(|body| {
                if path == "/" {
                    api::rpc(&mut reader, online, &body)
                } else if path == "/query" {
                    Ok((200, self.graphql.execute(&body)?))
                } else if path == "/eth" {
                    Ok((200, super::eth_api::dispatch(&reader, &body, online)?))
                } else {
                    let reply = match serde_json::from_slice::<Value>(&body) {
                        Ok(req) => {
                            let preexec =
                                url.split_once('?').is_some_and(|(_, q)| {
                                    url::form_urlencoded::parse(q.as_bytes())
                                        .any(|(k, v)| k == "preExec" && v != "0")
                                }) || req.get("PreExec").is_some_and(|v| v != "0" && v != 0);
                            api::submit(&mut reader, &req["Data"], preexec)
                        }
                        Err(_) => api::Reply(41003, json!("")),
                    };
                    Ok((200, reply.rest("sendrawtransaction")))
                }
            });
            result.unwrap_or_else(|e| {
                eprintln!("API request: {e}");
                (400, json!({"error":"invalid API request"}))
            })
        } else if request.method() == &Method::Options {
            (200, Value::Null)
        } else if request.method() != &Method::Get {
            (405, json!({"Error":405,"Desc":"GET required"}))
        } else if let Some(body) = api::rest(&reader, online, request.url()).unwrap_or_else(|e| {
            eprintln!("query: {e}");
            Some(api::Reply(45001, json!("")).rest(""))
        }) {
            (200, body)
        } else {
            let response = if request.url() == "/api/v1/node/peers" {
                let mut addresses = vec![self.own];
                addresses.extend(self.peers.lock().unwrap().iter().copied());
                Ok(Some((
                    "getpeers",
                    json!({"anchor":self.anchor,"peers":addresses}),
                )))
            } else {
                lookup(&reader, request.url())
            };
            match response {
                Ok(Some((action, result))) => (
                    200,
                    json!({"Action":action,"Error":0,"Desc":"SUCCESS","Result":result}),
                ),
                Ok(None) => (404, json!({"Error":404,"Desc":"not found"})),
                Err(e) => {
                    eprintln!("query: {e}");
                    (500, json!({"Error":500,"Desc":"database error"}))
                }
            }
        };
        respond(request, Ok((status, body)));
    }
}

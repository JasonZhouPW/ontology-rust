// Ontology TCP transport. All downloaded blocks pass the normal VBFT commit path.
pub(super) mod dht;
pub(super) mod wire;
use super::{store::Store, NodeResult};
use crate::{display, Hash, Reader};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    hash::{BuildHasher, RandomState},
    io::ErrorKind,
    net::{IpAddr, Ipv6Addr, SocketAddr, TcpListener, TcpStream},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use wire::{recv, send};

const CONNECTIONS: usize = 16;
#[derive(Default)]
pub(super) struct Directory {
    pub http: super::api::PeerStatus,
    peers: BTreeMap<u64, (SocketAddr, u32, dht::Id)>,
    candidates: VecDeque<SocketAddr>,
    slots: usize,
    validator: Option<super::vbft::live::Handle>,
}
impl Directory {
    fn learn(&mut self, remote: IpAddr, own: SocketAddr, advertised: SocketAddr, a: SocketAddr) {
        if discoverable(remote, a)
            && a != own
            && a != advertised
            && self.candidates.len() < 64
            && !self.candidates.contains(&a)
        {
            self.candidates.push_back(a);
        }
    }
    pub fn status(&self) -> super::api::PeerStatus {
        super::api::PeerStatus {
            count: self.http.count + self.peers.len(),
            highest: self
                .peers
                .values()
                .map(|p| p.1)
                .max()
                .unwrap_or(0)
                .max(self.http.highest),
        }
    }
}
type Shared = Arc<Mutex<Directory>>;
struct Slot(Shared, Option<u64>);
impl Drop for Slot {
    fn drop(&mut self) {
        let mut d = self.0.lock().unwrap();
        d.slots -= 1;
        if let Some(id) = self.1 {
            d.peers.remove(&id);
        }
    }
}
fn slot(d: &Shared, outbound: bool) -> Option<Slot> {
    let mut guard = d.lock().unwrap();
    // Reserve four outbound slots so inbound handshakes cannot displace every seed.
    let limit = if outbound {
        CONNECTIONS
    } else {
        CONNECTIONS - 4
    };
    if guard.slots >= limit {
        return None;
    }
    guard.slots += 1;
    Some(Slot(d.clone(), None))
}
pub(super) struct Config {
    pub bind: SocketAddr,
    pub seeds: Vec<SocketAddr>,
    pub key: Option<Vec<u8>>,
    pub journal: Option<std::path::PathBuf>,
}
pub(super) fn start(store: Store, cfg: Config, dir: Shared) -> NodeResult<SocketAddr> {
    let Config {
        bind,
        seeds,
        key,
        journal,
    } = cfg;
    if crate::network().name == "local"
        && (!bind.ip().is_loopback() || seeds.iter().any(|s| !s.ip().is_loopback()))
    {
        return Err("local network requires loopback P2P".into());
    }
    if journal.is_some() && crate::network().name != "local" {
        return Err("active validation requires an explicit local committee genesis".into());
    }
    if store.committee_height()?.is_none() {
        return Err("P2P requires an authenticated VBFT anchor".into());
    }
    if seeds.len() > 16
        || seeds
            .iter()
            .any(|p| p.port() == 0 || p.ip().is_unspecified() || p.ip().is_multicast())
    {
        return Err("invalid P2P seeds".into());
    }
    let listener = TcpListener::bind(bind)?;
    let own = listener.local_addr()?;
    let id = match key {
        Some(k) => dht::Identity::from_key(&k)?,
        None => dht::Identity::legacy(RandomState::new().hash_one(own)),
    };
    if let Some(path) = journal {
        let key = super::vbft::signer::read_key(std::io::stdin().lock())?;
        dir.lock().unwrap().validator = Some(super::vbft::live::start(store.clone(), path, key)?);
    }
    let serve = store.clone();
    let incoming = dir.clone();
    thread::Builder::new()
        .name("ontology-p2p-listen".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                if let Some(permit) = slot(&incoming, false) {
                    let serve = serve.clone();
                    let _ = thread::Builder::new()
                        .name("ontology-peer".into())
                        .spawn(move || session(serve, stream, false, own, id, permit));
                }
            }
        })?;
    thread::Builder::new()
        .name("ontology-p2p-dial".into())
        .spawn(move || {
            let mut seeds: VecDeque<_> = seeds.into();
            let mut turn = false;
            loop {
                let next = {
                    let mut peers = dir.lock().unwrap();
                    turn = !turn;
                    let candidate = if turn || seeds.is_empty() {
                        peers.candidates.pop_front()
                    } else {
                        None
                    };
                    let next = candidate.or_else(|| {
                        let s = seeds.pop_front()?;
                        seeds.push_back(s);
                        Some(s)
                    });
                    next.filter(|a| *a != own && !peers.peers.values().any(|(p, _, _)| p == a))
                };
                if let Some(addr) = next {
                    if let Some(permit) = slot(&dir, true) {
                        if let Ok(stream) =
                            TcpStream::connect_timeout(&addr, Duration::from_secs(3))
                        {
                            let reader = store.clone();
                            let _ = thread::Builder::new()
                                .name("ontology-peer".into())
                                .spawn(move || session(reader, stream, true, own, id, permit));
                        }
                    }
                }
                thread::sleep(Duration::from_secs(2))
            }
        })?;
    Ok(own)
}
fn hash_id(id: &str) -> NodeResult<Hash> {
    let mut h: Hash = hex::decode(id)?
        .try_into()
        .map_err(|_| "invalid ledger hash")?;
    h.reverse();
    Ok(h)
}
fn getdata(s: &mut TcpStream, kind: u8, id: Hash) -> NodeResult<()> {
    let mut body = vec![kind];
    body.extend(id);
    send(s, "getdata", &body)
}
fn discoverable(source: IpAddr, addr: SocketAddr) -> bool {
    if addr.port() == 0 || addr.ip().is_unspecified() || addr.ip().is_multicast() {
        return false;
    }
    if addr.ip().is_loopback() || source.is_loopback() {
        return addr.ip().is_loopback() && source.is_loopback();
    }
    match addr.ip() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            let reserved = ip.is_private()
                || ip.is_link_local()
                || ip.is_documentation()
                || a == 0
                || a >= 224
                || (a == 100 && (64..128).contains(&b))
                || (a == 192 && ((b == 0 && c == 0) || (b == 88 && c == 99)))
                || (a == 198 && matches!(b, 18 | 19));
            !reserved
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            (a & 0xe000) == 0x2000 && a != 0x2002 && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
        }
    }
}
fn addresses(s: &mut TcpStream, d: &Shared) -> NodeResult<()> {
    let peers = d.lock().unwrap().peers.clone();
    let remote = s.peer_addr()?.ip();
    let mut out = vec![0; 8];
    let mut n = 0u64;
    for (id, (a, _, _)) in peers {
        if !discoverable(remote, a) {
            continue;
        }
        out.extend([0; 8]);
        out.extend(1u64.to_le_bytes());
        let ip = match a.ip() {
            IpAddr::V4(v) => v.to_ipv6_mapped(),
            IpAddr::V6(v) => v,
        };
        out.extend(ip.octets());
        out.extend(a.port().to_le_bytes());
        out.extend([0; 2]);
        out.extend(id.to_le_bytes());
        n += 1;
    }
    out[..8].copy_from_slice(&n.to_le_bytes());
    send(s, "addr", &out)
}
fn send_headers(s: &mut TcpStream, store: &Store, r: &mut Reader) -> NodeResult<()> {
    if r.byte()? != 1 {
        return Err("invalid header locator".into());
    }
    let start: Hash = r.take(32)?.try_into()?;
    let stop: Hash = r.take(32)?.try_into()?;
    let lookup = |h: Hash| store.block_height(&display(h));
    let tip = store.tip()?.0;
    let end = if start == [0; 32] {
        tip
    } else {
        lookup(start)?.ok_or("unknown header")?
    };
    let after = if stop == [0; 32] {
        0
    } else {
        lookup(stop)?.ok_or("unknown header locator")?
    };
    let after = if start != [0; 32] && stop != [0; 32] {
        after.max(end.saturating_sub(500))
    } else {
        after
    };
    let mut bytes = vec![0; 4];
    let mut count = 0u32;
    for offset in 1..=end
        .checked_sub(after)
        .ok_or("invalid header range")?
        .min(500)
    {
        let raw = store
            .wire_header(after + offset)?
            .ok_or("missing local header")?;
        if bytes.len() + raw.len() > wire::MAX {
            break;
        }
        bytes.extend(raw);
        count += 1;
    }
    bytes[..4].copy_from_slice(&count.to_le_bytes());
    send(s, "headers", &bytes)
}
fn serve_data(s: &mut TcpStream, store: &Store, r: &mut Reader) -> NodeResult<()> {
    let kind = r.byte()?;
    let h: Hash = r.take(32)?.try_into()?;
    let id = display(h);
    if kind == 1 {
        let raw = match store.pending(&id)? {
            Some(raw) => Some(raw),
            None => store.transaction(&id)?,
        };
        if let Some(raw) = raw {
            return send(s, "tx", &raw);
        }
    } else if kind == 2 {
        if let Some(height) = store.block_height(&id)? {
            // A header-following node can serve the legacy format before state roots become mandatory.
            if height < crate::network().state_tree {
                if let Some(raw) = store.block(height)? {
                    return send(s, "block", &raw);
                }
            }
        }
    }
    send(s, "notfound", &h)
}
fn session(
    mut store: Store,
    mut s: TcpStream,
    outbound: bool,
    own: SocketAddr,
    self_id: dht::Identity,
    mut slot: Slot,
) -> NodeResult<()> {
    let (identity, mut remote_height, port) =
        wire::handshake(&mut s, outbound, own.port(), self_id, store.tip()?.0)?;
    let nonce = identity.nonce;
    let remote = s.peer_addr()?.ip();
    let advertised = SocketAddr::new(remote, port);
    {
        let mut dir = slot.0.lock().unwrap();
        if dir.peers.contains_key(&nonce) {
            return Err("duplicate peer".into());
        }
        dir.peers
            .insert(nonce, (advertised, remote_height, identity.id));
        slot.1 = Some(nonce);
    }
    let mut last_discovery = None;
    let mut target = None;
    if identity.key.is_none() {
        send(&mut s, "getaddr", &[])?;
    }
    let mut locator = None;
    let mut wanted: VecDeque<(u32, Hash)> = VecDeque::new();
    let mut deadline = None;
    let mut last_rx = Instant::now();
    let mut last_tick = None;
    let mut announced = BTreeSet::new();
    let mut window = Instant::now();
    let mut messages = 0usize;
    let mut received_bytes = 0usize;
    let validator = slot.0.lock().unwrap().validator.clone();
    let mut last_consensus = None;
    let mut initial = true;
    loop {
        if deadline.is_some_and(|d| Instant::now() > d)
            || last_rx.elapsed() > Duration::from_secs(90)
        {
            return Err("peer timed out".into());
        }
        if initial || last_tick.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(3)) {
            initial = false;
            last_tick = Some(Instant::now());
            if identity.key.is_some()
                && last_discovery.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(60))
            {
                send(&mut s, "findnode", &self_id.id)?;
                target = Some(self_id.id);
                last_discovery = Some(Instant::now());
            }
            let (height, tip) = store.tip()?;
            send(&mut s, "ping", &u64::from(height).to_le_bytes())?;
            if height < remote_height && locator.is_none() && wanted.is_empty() {
                let mut req = vec![1];
                req.extend([0; 32]);
                let tip = hash_id(&tip)?;
                req.extend(tip);
                send(&mut s, "getheaders", &req)?;
                locator = Some((height, tip));
                deadline = Some(Instant::now() + Duration::from_secs(30));
            }
            let pool: BTreeSet<_> = store.pool()?.into_iter().collect();
            announced.retain(|id| pool.contains(id));
            let new: Vec<_> = pool.difference(&announced).take(64).cloned().collect();
            // Go's InvHandle requests only the first hash of a transaction inventory.
            for id in new {
                let mut body = vec![1];
                body.extend(1u32.to_le_bytes());
                body.extend(hash_id(&id)?);
                send(&mut s, "inv", &body)?;
                announced.insert(id);
            }
        }
        if let Some(v) = &validator {
            if last_consensus.is_none_or(|t: Instant| t.elapsed() >= Duration::from_secs(1)) {
                for msg in v.outgoing().iter() {
                    send(&mut s, "consensus", msg)?;
                }
                last_consensus = Some(Instant::now());
            }
        }
        s.set_read_timeout(Some(Duration::from_secs(1)))?;
        match s.peek(&mut [0]) {
            Ok(0) => return Ok(()),
            Ok(_) => {}
            Err(e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => continue,
            Err(e) => return Err(e.into()),
        }
        let (cmd, data) = recv(&mut s, Instant::now() + Duration::from_secs(15))?;
        last_rx = Instant::now();
        if window.elapsed() >= Duration::from_secs(1) {
            window = last_rx;
            messages = 0;
            received_bytes = 0;
        }
        messages += 1;
        received_bytes += data.len();
        if messages > 1024 || received_bytes > 32 << 20 {
            return Err("peer rate limit exceeded".into());
        }
        let mut r = Reader { rest: &data };
        match cmd.as_str() {
            "ping" | "pong" => {
                remote_height = r.u64()?.try_into()?;
                if let Some(p) = slot.0.lock().unwrap().peers.get_mut(&nonce) {
                    p.1 = remote_height
                }
                if cmd == "ping" {
                    send(&mut s, "pong", &u64::from(store.tip()?.0).to_le_bytes())?
                }
            }
            "getaddr" => addresses(&mut s, &slot.0)?,
            "findnode" => dht::answer(
                &mut s,
                &slot.0,
                self_id.id,
                identity.id,
                r.take(20)?.try_into()?,
            )?,
            "findnodeack" => {
                let expected = target.take().ok_or("unsolicited DHT response")?;
                for a in dht::candidates(&mut r, expected)? {
                    slot.0.lock().unwrap().learn(remote, own, advertised, a);
                }
            }
            "addr" => {
                let n = r.u64()?;
                if n > 64 {
                    return Err("too many peer addresses".into());
                }
                for _ in 0..n {
                    r.take(16)?;
                    let ip = Ipv6Addr::from(<[u8; 16]>::try_from(r.take(16)?)?);
                    let port = u16::from_le_bytes(r.take(2)?.try_into()?);
                    r.take(10)?;
                    let a = SocketAddr::new(
                        ip.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(ip.into()),
                        port,
                    );
                    slot.0.lock().unwrap().learn(remote, own, advertised, a);
                }
            }
            "consensus" => {
                if let Some(v) = &validator {
                    v.push(data);
                    continue;
                }
                if wanted.is_empty() && locator.is_none() {
                    if let Some((height, id)) = store.peer_commit_hint(&data)? {
                        getdata(&mut s, 2, id)?;
                        wanted.push_back((height, id));
                        deadline = Some(Instant::now() + Duration::from_secs(30));
                    }
                }
                continue;
            }
            "getheaders" => send_headers(&mut s, &store, &mut r)?,
            "headers" => {
                let (mut height, mut parent) = locator.take().ok_or("unsolicited headers")?;
                let n = r.u32()?;
                if n == 0 || n > 500 {
                    return Err("invalid header count".into());
                }
                for _ in 0..n {
                    let h = wire::header(&mut r)?;
                    height = height.checked_add(1).ok_or("height overflow")?;
                    if h.height != height || h.parent != parent {
                        return Err("header chain mismatch".into());
                    }
                    parent = h.hash;
                    wanted.push_back((height, h.hash))
                }
                getdata(&mut s, 2, wanted[0].1)?;
                deadline = Some(Instant::now() + Duration::from_secs(30));
            }
            "getdata" => serve_data(&mut s, &store, &mut r)?,
            "block" => {
                let Some((height, id)) = wanted.front().copied() else {
                    continue;
                };
                if crate::read_header(&mut r)?.hash != id {
                    continue;
                }
                store.check_peer_header(height, &data)?;
                store.commit(wire::block_payload(data, height, id)?)?;
                wanted.pop_front();
                if let Some((_, id)) = wanted.front() {
                    getdata(&mut s, 2, *id)?;
                    deadline = Some(Instant::now() + Duration::from_secs(30))
                } else {
                    deadline = None;
                    initial = true
                }
                continue;
            }
            "inv" => {
                let kind = r.byte()?;
                let n = r.u32()?;
                if n > 64 {
                    return Err("excess inventory".into());
                }
                for _ in 0..n {
                    let h: Hash = r.take(32)?.try_into()?;
                    if kind == 1 && !store.known_tx(&display(h))? {
                        getdata(&mut s, 1, h)?;
                    }
                }
            }
            "tx" => {
                if let Ok(id) = store.submit(&data, None) {
                    if announced.len() < 4096 {
                        announced.insert(id);
                    }
                }
                continue;
            }
            "notfound" => {
                let id = r.take(32)?;
                if wanted.front().is_some_and(|(_, h)| h == id) {
                    return Err("requested block unavailable".into());
                }
            }
            _ => continue,
        }
        if !r.rest.is_empty() {
            return Err("trailing P2P message bytes".into());
        }
    }
}

use super::*;
use p256::elliptic_curve::sec1::ToEncodedPoint;
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};

pub(super) type Id = [u8; 20];
#[derive(Clone, Copy)]
pub(super) struct Identity {
    pub key: Option<[u8; 33]>,
    pub id: Id,
    pub nonce: u64,
}
impl Identity {
    pub fn legacy(nonce: u64) -> Self {
        let mut id = [0; 20];
        id[..8].copy_from_slice(&nonce.to_le_bytes());
        Self {
            key: None,
            id,
            nonce,
        }
    }
    pub fn from_key(bytes: &[u8]) -> NodeResult<Self> {
        let key: [u8; 33] = bytes.try_into()?;
        if !sufficient_work(&key) {
            return Err("P2P key requires 18 proof-of-work bits".into());
        }
        crate::public_key(&key)?;
        let mut script = vec![33];
        script.extend(key);
        script.push(0xac);
        let id: Id = Ripemd160::digest(Sha256::digest(script)).into();
        let nonce = id.iter().fold(0u128, |n, b| {
            (n * 256 + u128::from(*b)) % u128::from(u64::MAX)
        }) as u64;
        Ok(Self {
            key: Some(key),
            id,
            nonce,
        })
    }
}
fn sufficient_work(key: &[u8]) -> bool {
    let h = crate::hash(key);
    h[0] == 0 && h[1] == 0 && h[2] < 64
}
pub(in crate::node) fn generate_key() -> NodeResult<String> {
    let mut seed = [0; 32];
    let secret = loop {
        getrandom::fill(&mut seed).map_err(|_| "OS entropy unavailable")?;
        if let Ok(s) = p256::SecretKey::from_slice(&seed) {
            break s;
        }
    };
    let mut point = p256::ProjectivePoint::from(*secret.public_key().as_affine());
    loop {
        let key = point.to_affine().to_encoded_point(true);
        if sufficient_work(key.as_bytes()) {
            return Ok(hex::encode(key.as_bytes()));
        }
        point += p256::ProjectivePoint::GENERATOR;
    }
}

pub(super) fn supported(bytes: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return false;
    };
    let s = s.trim();
    let s = s.strip_prefix('v').unwrap_or(s);
    let dots = s.bytes().filter(|b| *b == b'.').count();
    let version = if dots < 2 && !s.contains(['+', '-']) {
        format!("{}{}", s, ".0".repeat(2 - dots))
    } else {
        s.to_owned()
    };
    semver::Version::parse(&version)
        .is_ok_and(|v| v >= semver::Version::parse("1.9.1-beta").unwrap())
}
pub(super) fn exchange(
    s: &mut TcpStream,
    outbound: bool,
    key: &[u8; 33],
    deadline: Instant,
) -> NodeResult<Identity> {
    let mut data = vec![33];
    data.extend(key);
    if outbound {
        send(s, "updatekadid", &data)?;
    }
    let (cmd, b) = recv(s, deadline)?;
    if cmd != "updatekadid" {
        return Err("expected peer identity".into());
    }
    let mut r = Reader { rest: &b };
    let id = Identity::from_key(r.blob()?)?;
    if !r.rest.is_empty() {
        return Err("trailing identity bytes".into());
    }
    if !outbound {
        send(s, "updatekadid", &data)?;
    }
    Ok(id)
}

pub(super) fn answer(
    s: &mut TcpStream,
    d: &Shared,
    own: Id,
    remote: Id,
    target: Id,
) -> NodeResult<()> {
    let mut body = target.to_vec();
    body.push(u8::from(target == own));
    body.push(0);
    let mut neighbors = Vec::new();
    let remote_ip = s.peer_addr()?.ip();
    if target != own {
        for (addr, _, id) in d.lock().unwrap().peers.values() {
            if *id != remote && addr.port() != 0 && discoverable(remote_ip, *addr) {
                let distance: Id = std::array::from_fn(|i| target[i] ^ id[i]);
                neighbors.push((distance, *id, *addr));
            }
        }
        neighbors.sort_unstable();
        neighbors.truncate(3);
    }
    body.extend((neighbors.len() as u32).to_le_bytes());
    for (_, id, addr) in neighbors {
        body.extend(id);
        let a = addr.to_string();
        body.push(a.len() as u8);
        body.extend(a.as_bytes());
    }
    send(s, "findnodeack", &body)
}

pub(super) fn candidates(r: &mut Reader, expected: Id) -> NodeResult<Vec<SocketAddr>> {
    if r.take(20)? != expected || r.byte()? > 1 {
        return Err("unexpected DHT response".into());
    }
    r.blob()?;
    let n = r.u32()?;
    if n > 64 {
        return Err("excess DHT peers".into());
    }
    let mut peers = Vec::new();
    for _ in 0..n {
        r.take(20)?;
        if let Ok(addr) = std::str::from_utf8(r.blob()?)?.parse() {
            peers.push(addr);
        }
    }
    Ok(peers)
}

use super::*;
use std::io::{Read, Write};
pub(super) const MAX: usize = 5 * 1024 * 1024 - 24;
fn magic() -> u32 {
    match crate::network().id {
        1 => 0x8c77ab60,
        2 => 0xdf29882d,
        id => 0x7000_0000 | ((id as u32) & 0x0fff_ffff),
    }
}
fn read_until(s: &mut TcpStream, mut b: &mut [u8], deadline: Instant) -> NodeResult<()> {
    while !b.is_empty() {
        let timeout = deadline
            .checked_duration_since(Instant::now())
            .filter(|t| !t.is_zero())
            .ok_or("P2P read deadline")?;
        s.set_read_timeout(Some(timeout))?;
        let n = s.read(b)?;
        if n == 0 {
            return Err("peer disconnected".into());
        }
        b = &mut b[n..];
    }
    Ok(())
}
pub(super) fn recv(s: &mut TcpStream, deadline: Instant) -> NodeResult<(String, Vec<u8>)> {
    let mut hdr = [0; 24];
    read_until(s, &mut hdr, deadline)?;
    if hdr[..4] != magic().to_le_bytes() {
        return Err("wrong network magic".into());
    }
    let cmd = &hdr[4..16];
    let n = cmd.iter().position(|b| *b == 0).unwrap_or(cmd.len());
    if n == 0 || cmd[n..].iter().any(|b| *b != 0) || !cmd[..n].iter().all(u8::is_ascii_alphanumeric)
    {
        return Err("invalid command".into());
    }
    let name = std::str::from_utf8(&cmd[..n])?.to_owned();
    let limit = match name.as_str() {
        "version" => 512,
        "updatekadid" => 34,
        "findnode" => 20,
        "findnodeack" => 8192,
        "verack" => 1,
        "getaddr" => 0,
        "addr" => 8 + 64 * 44,
        "ping" | "pong" => 8,
        "getheaders" => 65,
        "getdata" => 33,
        "inv" => 5 + 64 * 32,
        "tx" => 1 << 20,
        "notfound" => 32,
        _ => MAX,
    };
    let len = u32::from_le_bytes(hdr[16..20].try_into()?) as usize;
    if len > limit {
        return Err("P2P payload exceeds limit".into());
    }
    let mut data = vec![0; len];
    read_until(s, &mut data, deadline)?;
    if crate::hash(&data)[..4] != hdr[20..] {
        return Err("bad message checksum".into());
    }
    Ok((name, data))
}
pub(super) fn send(s: &mut TcpStream, cmd: &str, data: &[u8]) -> NodeResult<()> {
    if data.len() > MAX {
        return Err("P2P payload exceeds limit".into());
    }
    let mut hdr = [0; 24];
    hdr[..4].copy_from_slice(&magic().to_le_bytes());
    hdr[4..4 + cmd.len()].copy_from_slice(cmd.as_bytes());
    hdr[16..20].copy_from_slice(&(data.len() as u32).to_le_bytes());
    hdr[20..].copy_from_slice(&crate::hash(data)[..4]);
    s.write_all(&hdr)?;
    s.write_all(data)?;
    Ok(())
}
pub(super) fn handshake(
    s: &mut TcpStream,
    outbound: bool,
    port: u16,
    node: dht::Identity,
    height: u32,
) -> NodeResult<(dht::Identity, u32, u16)> {
    let mut v = vec![0; 76];
    v[4..12].copy_from_slice(&1u64.to_le_bytes());
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_nanos() as u64;
    v[12..20].copy_from_slice(&now.to_le_bytes());
    v[20..22].copy_from_slice(&port.to_le_bytes());
    v[58..66].copy_from_slice(&node.nonce.to_le_bytes());
    v[66..74].copy_from_slice(&u64::from(height).to_le_bytes());
    v[74] = 1;
    let name: &[u8] = if node.key.is_some() {
        b"1.9.1+ontology-rust"
    } else {
        env!("CARGO_PKG_VERSION").as_bytes()
    };
    v.push(name.len() as u8);
    v.extend(name);
    let deadline = Instant::now() + Duration::from_secs(10);
    s.set_nodelay(true)?;
    s.set_write_timeout(Some(Duration::from_secs(10)))?;
    if outbound {
        send(s, "version", &v)?
    }
    let (cmd, remote) = recv(s, deadline)?;
    if cmd != "version" {
        return Err("expected peer version".into());
    }
    let mut r = Reader { rest: &remote };
    r.take(20)?;
    let port = u16::from_le_bytes(r.take(2)?.try_into()?);
    r.take(36)?;
    let nonce = r.u64()?;
    let height = r.u64()?.try_into()?;
    r.byte()?;
    if r.byte()? > 1 {
        return Err("invalid consensus flag".into());
    }
    let version = if r.rest.is_empty() {
        &[][..]
    } else {
        r.blob()?
    };
    if !r.rest.is_empty() || nonce == node.nonce {
        return Err("invalid peer version or self connection".into());
    }
    if !outbound {
        send(s, "version", &v)?;
    }
    let identity = match node.key {
        Some(key) if dht::supported(version) => {
            let remote = dht::exchange(s, outbound, &key, deadline)?;
            if remote.nonce != nonce {
                return Err("peer nonce differs from routing identity".into());
            }
            remote
        }
        _ => dht::Identity::legacy(nonce),
    };
    if outbound {
        send(s, "verack", &[0])?;
    }
    let (cmd, ack) = recv(s, deadline)?;
    if cmd != "verack" || !matches!(&ack[..], [0] | [1]) {
        return Err("expected verack".into());
    }
    if !outbound {
        send(s, "verack", &[0])?
    }
    Ok((identity, height, port))
}
pub(in crate::node) fn header<'a>(r: &mut Reader<'a>) -> NodeResult<crate::Header<'a>> {
    let h = crate::read_header(r)?;
    for _ in 0..2 {
        let count = r.length()?;
        if count > 128 {
            return Err("peer header exceeds signer limit".into());
        }
        for _ in 0..count {
            r.blob()?;
        }
    }
    Ok(h)
}
pub(super) fn block_payload(
    mut data: Vec<u8>,
    expected: u32,
    digest: crate::Hash,
) -> NodeResult<super::super::store::Candidate> {
    let mut r = Reader { rest: &data };
    let h = header(&mut r)?;
    if h.height != expected || h.hash != digest {
        return Err("block does not match requested header".into());
    }
    for _ in 0..r.u32()? {
        crate::parse_transaction(&mut r, expected)?;
    }
    let n = data.len() - r.rest.len();
    let required = expected >= crate::network().state_tree;
    if !r.rest.is_empty() || required {
        let root: crate::Hash = r.take(32)?.try_into()?;
        if required && root == [0; 32] {
            return Err("missing state commitment".into());
        }
        if crate::network()
            .checkpoints
            .iter()
            .any(|c| c.height == expected && crate::display(root) != c.state_root)
        {
            return Err("peer state commitment differs from checkpoint".into());
        }
        if !r.rest.is_empty() {
            match r.byte()? {
                0 => {}
                1 => {
                    verify_cross_chain(&mut r, expected, &data[..n])?;
                }
                _ => return Err("invalid cross-chain flag".into()),
            }
        }
    }
    if !r.rest.is_empty() {
        return Err("trailing block message".into());
    }
    data.truncate(n);
    super::super::store::Candidate::from_peer(data, expected)
}

// The parent cross-state root still needs an executed ledger for an independent comparison.
fn verify_cross_chain(r: &mut Reader, height: u32, block: &[u8]) -> NodeResult<()> {
    let unsigned = r.take(37)?;
    if unsigned[0] != 0
        || u32::from_le_bytes(unsigned[1..5].try_into()?).checked_add(1) != Some(height)
    {
        return Err("cross-chain version or parent mismatch".into());
    }
    let digest = crate::hash(unsigned);
    let mut h = Reader { rest: block };
    crate::read_header(&mut h)?;
    let n = h.length()?;
    if n == 0 || n > 128 {
        return Err("unsupported cross-chain signer count".into());
    }
    let mut keys = Vec::with_capacity(n);
    for _ in 0..n {
        keys.push(crate::public_key(h.blob()?)?);
    }
    let count = r.length()?;
    if count < n {
        return Err("incomplete cross-chain signature set".into());
    }
    for i in 0..count {
        let sig = r.blob()?;
        if i < n {
            let j = keys
                .iter()
                .position(|k| crate::signature(k, &digest, sig).is_ok())
                .ok_or("invalid cross-chain signature")?;
            keys.swap_remove(j);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn block_frame_checks_state_commitment_and_cross_chain_parent() {
        let raw = include_bytes!("../../../testdata/21097339.bin");
        let h = crate::read_header(&mut Reader { rest: raw }).unwrap();
        let check = |trailer: &[u8]| {
            let mut data = raw.to_vec();
            data.extend(trailer);
            block_payload(data, h.height, h.hash).is_ok()
        };
        assert!(!check(&[]));
        assert!(!check(&[0; 32]));
        let mut trailer = vec![55; 32];
        trailer.push(0);
        assert!(check(&trailer));
        trailer[32] = 1;
        trailer.extend([0; 37]);
        trailer.push(0);
        assert!(!check(&trailer));
    }
}

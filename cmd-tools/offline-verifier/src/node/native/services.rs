use super::*;

pub(super) fn invoke(
    s: &mut Storage,
    c: &mut Context,
    id: u8,
    method: &str,
    r: &mut Reader,
) -> NodeResult<Vec<u8>> {
    match (id, method) {
        (9, "createCrossChainTx") => create_cross_chain_tx(s, c, r),
        (255, "evmInvoke") => precompile(s, c, r),
        (4, _) => params(s, c, method, r),
        (6, "initContractAdmin") => {
            let did = r.blob()?;
            let caller = c.caller.ok_or("Auth requires calling contract")?;
            if !valid_did(did) {
                return Err("invalid OntID".into());
            }
            let k = key(id, &[&caller, &[1]]);
            if s.contains_key(&k) {
                return Ok(vec![0]);
            }
            s.insert(k, item(0, did));
            let mut display = caller;
            display.reverse();
            c.notify(
                id,
                json!([method, hex::encode(display), std::str::from_utf8(did)?]),
            );
            Ok(vec![1])
        }
        (7, "getAuthorizeInfo") => {
            let addr = read_addr(r)?;
            let pubkey = r.blob()?;
            let k = key(7, &[b"voteInfoPool", &hex::decode(pubkey)?, &addr]);
            let mut result = Vec::new();
            if let Some(raw) = stored(s, &k)? {
                let mut entry = Reader { rest: raw };
                varbytes(&mut result, entry.blob()?);
                result.extend(entry.take(20 + 6 * 8)?);
            } else {
                varbytes(&mut result, pubkey);
                result.extend(addr);
                result.extend([0; 6 * 8]);
            }
            Ok(result)
        }
        (10, "bindProxy") => {
            let chain = number(r)?;
            let hash = r.blob()?;
            require_operator(s, c)?;
            let mut val = Vec::new();
            varbytes(&mut val, hash);
            s.insert(
                key(10, &[b"bindProxy", &chain.to_le_bytes()]),
                item(0, &val),
            );
            c.notify(10, json!([method, chain, hex::encode(hash)]));
            Ok(vec![1])
        }
        (7, "getView") => {
            let v = stored(s, &key(id, &[b"governanceView"]))?.ok_or("missing governance view")?;
            let mut src = Reader { rest: v };
            let view = src.u32()?;
            src.take(36)?;
            Ok(view.to_le_bytes().to_vec())
        }
        (7, "getAddressFee") => {
            let a = read_addr(r)?;
            let n = match stored(s, &key(id, &[b"splitFeeAddress", &a]))? {
                None => 0,
                Some(v) => {
                    let mut src = Reader { rest: v };
                    src.take(20)?;
                    src.u64()?
                }
            };
            Ok(n.to_le_bytes().to_vec())
        }
        (10, "getProxyHash" | "getAssetHash" | "getCrossedAmount" | "getCrossedLimit") => {
            let k = if method == "getProxyHash" {
                key(id, &[b"bindProxy", &number(r)?.to_le_bytes()])
            } else {
                let a = read_addr(r)?;
                let chain = number(r)?.to_le_bytes();
                match method {
                    "getAssetHash" => key(id, &[b"bindAssetTargetAssetHash", &a, &chain]),
                    "getCrossedLimit" => key(id, &[b"bindAssetAssetCrossLimit", &a, &chain]),
                    _ => key(id, &[b"AssetCrossedAmount", &a, &chain]),
                }
            };
            let bs = stored(s, &k)?
                .map(|v| Reader { rest: v }.blob())
                .transpose()?
                .unwrap_or_default();
            if method.starts_with("getCrossed") {
                let mut le = bs
                    .iter()
                    .skip_while(|&&x| x == 0)
                    .copied()
                    .collect::<Vec<_>>();
                le.reverse();
                if le.last().is_some_and(|x| x & 128 != 0) {
                    le.push(0)
                }
                Ok(le)
            } else {
                Ok(bs.to_vec())
            }
        }
        (11, "FsGetGlobalParam") => {
            if c.height < c.network.ontfs {
                return Err("OntFS is not active".into());
            }
            let mut values = [
                86400, 10000000, 100000000, 2, 9, 3600, 1048576, 102400, 256, 60, 60,
            ];
            if let Some(v) = stored(s, &key(id, &[b"ontFsGlobalParam"]))? {
                let mut src = Reader { rest: v }; // The Go storage reader skips ChallengeInterval even though its writer includes it.
                values[5] = 0;
                for (i, x) in values.iter_mut().enumerate() {
                    if i != 5 {
                        *x = number(&mut src)?
                    }
                }
            }
            let mut out = Vec::new();
            for x in values {
                varbytes(&mut out, &neo(x.into()))
            }
            let mut result = vec![1];
            varbytes(&mut result, &out);
            Ok(result)
        }
        _ => Err(format!("native handler pending: {id:02x}/{method}").into()),
    }
}

pub(super) fn valid_did(did: &[u8]) -> bool {
    did.strip_prefix(b"did:ont:")
        .and_then(super::super::projection::decode_checked)
        .is_some()
}

type Params = Vec<(Vec<u8>, Vec<u8>)>;
fn decode_params(r: &mut Reader) -> NodeResult<Params> {
    let mut p = Vec::new();
    for _ in 0..number(r)? {
        p.push((r.blob()?.to_vec(), r.blob()?.to_vec()));
    }
    Ok(p)
}
fn encode_params(p: &Params) -> Vec<u8> {
    let mut v = Vec::new();
    varbytes(&mut v, &neo(p.len() as u128));
    for (k, b) in p {
        varbytes(&mut v, k);
        varbytes(&mut v, b);
    }
    v
}
fn params(s: &mut Storage, c: &mut Context, method: &str, r: &mut Reader) -> NodeResult<Vec<u8>> {
    let role = |name: &[u8]| -> NodeResult<Address> {
        stored(s, &key(4, &[name]))?
            .map(|v| read_addr(&mut Reader { rest: v }))
            .transpose()
            .map(|a| a.unwrap_or_default())
    };
    let get = |kind: u8| -> NodeResult<Params> {
        stored(s, &key(4, &[b"param", &[kind]]))?
            .map(|v| decode_params(&mut Reader { rest: v }))
            .transpose()
            .map(|p| p.unwrap_or_default())
    };
    let set_role = |s: &mut Storage, name: &[u8], addr: Address| {
        let mut data = Vec::new();
        varbytes(&mut data, &addr);
        s.insert(key(4, &[name]), item(0, &data));
    };
    let write = |s: &mut Storage, which: u8, p: &Params| {
        s.insert(key(4, &[b"param", &[which]]), item(0, &encode_params(p)));
    };
    let authorize = |c: &Context, a: &Address| -> NodeResult<()> {
        if a == &[0; 20] {
            return Err("missing assigned role".into());
        }
        c.require(a)
    };
    let display = super::super::projection::address;
    match method {
        "init" => {
            if role(b"admin").unwrap_or_default() != [0; 20]
                || role(b"operator").unwrap_or_default() != [0; 20]
            {
                return Err("global parameters already initialized".into());
            }
            let mut inner = Reader { rest: r.blob()? };
            let p = decode_params(&mut inner)?;
            let admin = read_addr(&mut inner)?;
            write(s, 0, &p);
            write(s, 1, &p);
            set_role(s, b"admin", admin);
            set_role(s, b"operator", admin);
        }
        "addDestroyedContract" | "removeDestroyedContract" => {
            authorize(c, &role(b"operator")?)?;
            for _ in 0..number(r)? {
                let addr = read_addr(r)?;
                let k = hex::encode(addr);
                if method == "addDestroyedContract" {
                    if id(addr).is_ok() {
                        return Err("native contract cannot be destroyed".into());
                    }
                    c.destroyed.insert(k, c.height);
                } else {
                    c.destroyed.remove(&k);
                }
            }
        }
        "getGlobalParam" => {
            let count = number(r)?;
            let p = get(0)?;
            if count == 0 || p.is_empty() {
                return Err("no parameters".into());
            }
            let mut seen = BTreeSet::new();
            let mut result = Vec::new();
            for _ in 0..count {
                let name = r.blob()?;
                if seen.insert(name) {
                    let val = p
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                        .unwrap_or_default();
                    result.push((name.to_vec(), val));
                }
            }
            return Ok(encode_params(&result));
        }
        "transferAdmin" | "setOperator" => {
            let admin = role(b"admin")?;
            authorize(c, &admin)?;
            let dest = read_addr(r)?;
            if method == "transferAdmin" {
                set_role(s, b"transfer", dest);
                c.notify(4, json!([method, display(&admin), display(&dest)]));
            } else {
                set_role(s, b"operator", dest);
                c.notify(4, json!([method, display(&dest)]));
            }
        }
        "acceptAdmin" => {
            let dest = read_addr(r)?;
            authorize(c, &dest)?;
            if role(b"transfer")? != dest {
                return Err("admin transfer not approved".into());
            }
            s.remove(&key(4, &[b"transfer"]));
            set_role(s, b"admin", dest);
            c.notify(4, json!([method, display(&dest)]));
        }
        "setGlobalParam" | "createSnapshot" => {
            authorize(c, &role(b"operator")?)?;
            let mut pending = get(1)?;
            let updates = if method == "createSnapshot" {
                write(s, 0, &pending);
                pending
            } else {
                let updates = decode_params(r)?;
                for (k, v) in &updates {
                    if let Some(old) = pending.iter_mut().find(|(name, _)| name == k) {
                        old.1.clone_from(v)
                    } else {
                        pending.push((k.clone(), v.clone()))
                    }
                }
                write(s, 1, &pending);
                updates
            };
            if updates.is_empty() {
                return Err("empty global parameters".into());
            }
            let text = updates
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{},{}",
                        String::from_utf8_lossy(k),
                        String::from_utf8_lossy(v)
                    )
                })
                .collect::<Vec<_>>()
                .join(";");
            c.notify(4, json!([method, text]));
        }
        _ => return Err(format!("native handler pending: GlobalParams/{method}").into()),
    }
    Ok(vec![1])
}

fn create_cross_chain_tx(s: &mut Storage, c: &mut Context, r: &mut Reader) -> NodeResult<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let chain = number(r)?;
    let target = r.blob()?;
    let method = r.blob()?;
    let args = r.blob()?;
    let caller = c
        .caller
        .ok_or("cross-chain request needs calling contract")?;
    let hash = c
        .tx_hash
        .ok_or("cross-chain request needs transaction hash")?;
    let counter = key(9, &[b"crossChainID"]);
    let seq = stored(s, &counter)?
        .map(|v| Reader { rest: v }.u64())
        .transpose()?
        .unwrap_or(0);
    let mut request = Vec::new();
    varbytes(&mut request, &hash);
    varbytes(&mut request, &seq.to_le_bytes());
    varbytes(&mut request, &caller);
    request.extend(chain.to_le_bytes());
    varbytes(&mut request, target);
    varbytes(&mut request, method);
    varbytes(&mut request, args);
    let k = key(9, &[b"request", &chain.to_le_bytes(), &seq.to_le_bytes()]);
    c.notify(
        9,
        json!([
            "makeFromOntProof",
            hex::encode(hash),
            chain,
            c.height,
            hex::encode(&k[20..]),
            hex::encode(caller),
            hex::encode(args)
        ]),
    );
    let leaf = Sha256::new()
        .chain_update([0])
        .chain_update(&request)
        .finalize();
    c.cross_hashes.push(hex::encode(leaf));
    s.insert(k, item(0, &request));
    s.insert(counter, item(0, &seq.wrapping_add(1).to_le_bytes()));
    Ok(vec![1])
}

fn ecrecover(input: &[u8]) -> Option<[u8; 32]> {
    use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
    use sha3::{Digest, Keccak256};
    let mut padded = [0u8; 128];
    let n = input.len().min(padded.len());
    padded[..n].copy_from_slice(&input[..n]);
    if padded[32..63] != [0; 31] || !matches!(padded[63], 27 | 28) {
        return None;
    }
    let mut parity = padded[63] == 28;
    let mut sig = Signature::from_slice(&padded[64..]).ok()?;
    if let Some(low) = sig.normalize_s() {
        sig = low;
        parity = !parity;
    }
    let key =
        VerifyingKey::recover_from_prehash(&padded[..32], &sig, RecoveryId::new(parity, false))
            .ok()?;
    let mut address: [u8; 32] =
        Keccak256::digest(&key.to_encoded_point(false).as_bytes()[1..]).into();
    address[..12].fill(0);
    Some(address)
}

// These EVM precompiles have identical addresses and gas schedules in both network profiles.
fn precompile(s: &mut Storage, c: &mut Context, r: &mut Reader) -> NodeResult<Vec<u8>> {
    use sha2::{Digest, Sha256};
    let caller = read_addr(r)?;
    let target = read_addr(r)?;
    let input = r.blob()?;
    c.require(&caller)?;
    c.caller.ok_or("evmInvoke requires a calling contract")?;
    let words = (input.len() as u64).div_ceil(32);
    let (base, per_word) = match target {
        a if a == address(1) => (3000, 0),
        a if a == address(2) => (60, 12),
        a if a == address(3) => (600, 120),
        a if a == address(4) => (15, 3),
        _ => return Err("EVM bytecode or unsupported precompile".into()),
    };
    let gas = c.gas.as_mut().ok_or("expected explicit EVM gas budget")?;
    *gas = gas
        .checked_sub(base + per_word * words)
        .ok_or("EVM out of gas")?;
    // Go's zero-value transfer rewrites the sender and target ONG balances in their canonical encoding.
    for addr in [caller, target] {
        token::normalize_ong(s, &addr)?
    }
    Ok(match target[19] {
        1 => ecrecover(input).map(Vec::from).unwrap_or_default(),
        2 => Sha256::digest(input).to_vec(),
        3 => {
            let mut out = vec![0; 12];
            out.extend(ripemd::Ripemd160::digest(input));
            out
        }
        _ => input.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_info_looks_up_the_complete_storage_key() {
        let owner = [0x45; 20];
        let mut storage = Storage::new();
        let mut ctx = query_context(0, 0);
        // Raw historical storage is keyed by peer bytes followed by the fixed-width address.
        for (peer, balance) in [("ab", 1u64), ("ab00", 2u64)] {
            let mut record = Vec::new();
            varbytes(&mut record, peer.as_bytes());
            record.extend(owner);
            record.extend(balance.to_le_bytes());
            record.extend([0; 40]);
            storage.insert(
                key(7, &[b"voteInfoPool", &hex::decode(peer).unwrap(), &owner]),
                item(0, &record),
            );
        }
        for (peer, expected) in [("ab", 1u64), ("ab00", 2u64), ("ab0000", 0u64)] {
            let mut args = Vec::new();
            varbytes(&mut args, &owner);
            varbytes(&mut args, peer.as_bytes());
            let out = invoke(
                &mut storage,
                &mut ctx,
                7,
                "getAuthorizeInfo",
                &mut Reader { rest: &args },
            )
            .unwrap();
            let mut record = Reader { rest: &out };
            assert_eq!(record.blob().unwrap(), peer.as_bytes());
            assert_eq!(record.take(20).unwrap(), owner);
            assert_eq!(record.u64().unwrap(), expected);
        }
    }
}

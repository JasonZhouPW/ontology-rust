pub(crate) mod governance;
pub(super) mod live;
pub(super) mod round;
pub(super) mod signer;
// Mainnet header certificate policy, selected by the height being verified.
use super::NodeResult;
use crate::{display, public_key, read_header, Header, Reader};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[cfg(test)]
const QUORUM_ACTIVATION: u32 = crate::network::MAINNET.quorum;

struct Committee {
    keys: HashSet<Vec<u8>>,
    by_index: HashMap<u32, Vec<u8>>,
    interval: u32,
    legacy_quorum: usize,
}

impl Committee {
    fn parse(config: &Value) -> NodeResult<Self> {
        let peers = config["peers"].as_array().ok_or("missing committee")?;
        if peers.is_empty() || config["n"].as_u64() != Some(peers.len() as u64) {
            return Err("invalid committee size".into());
        }
        let mut keys = HashSet::new();
        let mut by_index = HashMap::new();
        for peer in peers {
            let key = hex::decode(peer["id"].as_str().ok_or("missing committee public key")?)?;
            public_key(&key)?;
            let index = u32::try_from(peer["index"].as_u64().ok_or("missing VBFT index")?)?;
            if by_index.insert(index, key.clone()).is_some() {
                return Err("duplicate VBFT peer index".into());
            }
            if !keys.insert(key) {
                return Err("duplicate committee public key".into());
            }
        }
        let interval = u32::try_from(
            config["MaxBlockChangeView"]
                .as_u64()
                .ok_or("missing config interval")?,
        )?;
        if interval == 0 {
            return Err("zero config interval".into());
        }
        let c = usize::try_from(
            config["c"]
                .as_u64()
                .ok_or("missing committee fault bound")?,
        )?;
        if c >= keys.len() {
            return Err("invalid committee fault bound".into());
        }
        Ok(Self {
            legacy_quorum: c + 1,
            keys,
            by_index,
            interval,
        })
    }
    // Caller verifies every signature over this header via verify_block.
    fn certificate(&self, reader: &mut Reader, height: u32) -> NodeResult<()> {
        let n = self.keys.len();
        let count = reader.length()?;
        let legacy = height < crate::network().quorum;
        let quorum = if legacy {
            self.legacy_quorum
        } else {
            n - (n - 1) / 3
        };
        if count < quorum || (!legacy && count > n) {
            return Err("VBFT certificate outside quorum bounds".into());
        }
        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        for _ in 0..count {
            let key = reader.blob()?;
            if !self.keys.contains(key) || (!legacy && !seen.insert(key)) {
                return Err("VBFT signer unknown or repeated".into());
            }
            if legacy {
                keys.push(key);
            }
        }
        if legacy {
            if reader.length()? != count {
                return Err("header signature count mismatch".into());
            }
            // Go's historical rule tracks the serialized signature for each key.
            let mut votes = HashSet::new();
            for key in keys {
                if !votes.insert((key, reader.blob()?)) {
                    return Err("repeated VBFT vote".into());
                }
            }
        }
        Ok(())
    }
}
pub(super) fn check_certificate(config: &Value, raw: &[u8]) -> NodeResult<()> {
    let mut r = Reader { rest: raw };
    let h = read_header(&mut r)?;
    Committee::parse(config)?.certificate(&mut r, h.height)
}
pub(super) fn check_peer_certificate(config: &str, raw: &[u8]) -> NodeResult<()> {
    let mut r = Reader { rest: raw };
    let h = read_header(&mut r)?;
    if (Reader { rest: r.rest }).length()? > 128 {
        return Err("peer header exceeds signer limit".into());
    }
    Committee::parse(&serde_json::from_str(config)?)?.certificate(&mut r, h.height)
}

// A signed commit is a download hint. Only validate_next can certify the fetched block.
pub(super) fn commit_hint(
    payload: &[u8],
    next: u32,
    config: &str,
) -> NodeResult<Option<crate::Hash>> {
    let mut outer = Reader { rest: payload };
    outer.take(40)?;
    let sender = u32::from(u16::from_le_bytes(outer.take(2)?.try_into()?));
    outer.take(4)?;
    let mut msg = Reader {
        rest: outer.blob()?,
    };
    if msg.byte()? != 2 {
        return Ok(None);
    }
    let committer = msg.u32()?;
    let proposer = msg.u32()?;
    if msg.u32()? != next {
        return Ok(None);
    }
    let digest: crate::Hash = msg.take(32)?.try_into()?;
    if msg.byte()? > 1 || sender != committer {
        return Err("invalid VBFT commit identity".into());
    }
    let unsigned = &payload[..payload.len() - outer.rest.len()];
    let owner = outer.blob()?;
    let envelope_sig = outer.blob()?;
    if !outer.rest.is_empty() {
        return Err("trailing consensus envelope".into());
    }
    let committee = Committee::parse(&serde_json::from_str(config)?)?;
    if committee
        .by_index
        .get(&sender)
        .is_none_or(|key| key != owner)
        || !committee.by_index.contains_key(&proposer)
    {
        return Err("commit outside active committee".into());
    }
    let signer = public_key(owner)?;
    crate::signature(&signer, unsigned, envelope_sig)?;
    let count = msg.length()?;
    if count > committee.keys.len() {
        return Err("too many endorsements".into());
    }
    let mut seen = HashSet::new();
    for _ in 0..count {
        let index = msg.u32()?;
        if !seen.insert(index) {
            return Err("duplicate endorsement".into());
        }
        let key = committee.by_index.get(&index).ok_or("unknown endorser")?;
        crate::signature(&public_key(key)?, &digest, msg.blob()?)?;
    }
    crate::signature(&signer, &digest, msg.blob()?)?;
    if !msg.rest.is_empty() {
        return Err("trailing commit data".into());
    }
    Ok(Some(digest))
}
fn info(h: &Header) -> NodeResult<Value> {
    Ok(serde_json::from_slice(h.payload)?)
}
pub(super) fn config_height(info: &Value) -> NodeResult<u32> {
    Ok(info["last_config_block_num"]
        .as_u64()
        .ok_or("missing last config height")?
        .try_into()?)
}
// Bind the caller's trusted configuration to the single anchor before publication.
pub(super) fn anchor_config(bytes: &[u8], raw: &[u8], expected: &str) -> NodeResult<(u32, String)> {
    let cfg = read_header(&mut Reader { rest: raw })?;
    if display(cfg.hash) != expected {
        return Err("trusted config hash mismatch".into());
    }
    let anchor = read_header(&mut Reader { rest: bytes })?;
    let tip = anchor.height;
    let anchor_info = info(&anchor)?;
    let matches = if anchor_info["new_chain_config"].is_null() {
        cfg.height < tip && config_height(&anchor_info)? == cfg.height
    } else {
        anchor.hash == cfg.hash
    };
    if !matches {
        return Err("configuration does not match trusted anchor".into());
    }
    let config = &info(&cfg)?["new_chain_config"];
    Committee::parse(config)?;
    Ok((cfg.height, config.to_string()))
}

// The Go proposal builder inserts precisely CreateGovernaceTransaction(height)
// at MaxBlockChangeView in both full and empty proposals.
fn system_transaction(height: u32) -> Vec<u8> {
    let mut raw = vec![0, 0xd1];
    raw.extend(height.to_le_bytes());
    raw.extend(0u64.to_le_bytes());
    raw.extend(u64::MAX.to_le_bytes());
    raw.extend([0; 20]);
    let prefix = b"\x00\x0acommitDpos\x14";
    let suffix = b"\x07\x00\x68\x16Ontology.Native.Invoke";
    raw.push((prefix.len() + 19 + suffix.len()) as u8);
    raw.extend(prefix);
    raw.extend([0; 19]);
    raw.extend(suffix);
    raw.extend([0; 2]); // empty attributes, empty witnesses
    raw
}
fn system_hash(raw: &[u8]) -> crate::Hash {
    crate::hash(&raw[..raw.len() - 1])
}
pub(crate) fn governance_transaction(
    r: &mut Reader,
    height: u32,
) -> crate::Result<crate::Transaction> {
    if !r.rest.starts_with(&[0, 0xd1]) || r.rest.get(2..6) != Some(&height.to_le_bytes()) {
        return Err("wrong scheduled governance transaction");
    }
    let expected = system_transaction(height);
    if r.take(expected.len())? != expected {
        return Err("wrong scheduled governance transaction");
    }
    let hash = system_hash(&expected);
    Ok(crate::Transaction {
        category: "governance",
        thresholds: Vec::new(),
        hash,
        witnesses: 0,
        kind: 0xd1,
        nonce: height,
        gas_price: 0,
        gas_limit: u64::MAX,
        payer: [0; 20],
    })
}

// Validate the certificate against an immutable parent snapshot. The caller
// rechecks that snapshot before publishing a rotation with the block.
pub(super) fn validate_next(
    raw: &[u8],
    previous: &[u8],
    active_height: u32,
    config: &str,
    block: &crate::VerifiedBlock,
    stake: Option<&super::native::staking::State>,
) -> NodeResult<Option<String>> {
    let mut r = Reader { rest: raw };
    let h = read_header(&mut r)?;
    let previous = read_header(&mut Reader { rest: previous })?;
    if h.timestamp <= previous.timestamp {
        return Err("nonincreasing VBFT timestamp".into());
    }
    let cfg = serde_json::from_str(config)?;
    let committee = Committee::parse(&cfg)?;
    let scheduled = h
        .height
        .checked_sub(active_height)
        .ok_or("invalid config height")?
        >= committee.interval;
    if scheduled != block.governance {
        return Err("unexpected or missing scheduled governance transaction".into());
    }
    committee.certificate(&mut r, h.height)?;
    let payload = info(&h)?;
    let leader = u32::try_from(payload["leader"].as_u64().ok_or("missing VBFT leader")?)?;
    super::vrf::verify(
        committee.by_index.get(&leader).ok_or("unknown proposer")?,
        h.height,
        &info(&previous)?,
        &payload,
    )?;
    // Early mainnet rotations (including 183) point at themselves. Go's
    // LoadCfgFromBlock selects the inline configuration on such headers.
    let last_config = config_height(&payload)?;
    if let Some(pool) = &crate::network().governance {
        let expected = if scheduled {
            serde_json::to_value(pool.next(&cfg, active_height, h.height, stake)?)?
        } else {
            Value::Null
        };
        if last_config != active_height
            || payload["new_chain_config"] != expected
            || block.transactions.len() > usize::from(scheduled || stake.is_some())
        {
            return Err("block differs from local governance transition".into());
        }
    }
    let self_reference = !payload["new_chain_config"].is_null() && last_config == h.height;
    if last_config != active_height && !self_reference {
        return Err("VBFT config history mismatch".into());
    }
    if scheduled && payload["new_chain_config"].is_null() {
        return Err("missing scheduled committee change".into());
    }
    if !payload["new_chain_config"].is_null() {
        Committee::parse(&payload["new_chain_config"])?;
        return Ok(Some(payload["new_chain_config"].to_string()));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;
    const CONFIG: &[u8] = include_bytes!("../../node-testdata/21045689.bin");
    const PREV: &[u8] = include_bytes!("../../testdata/21097338.bin");
    const NEXT: &[u8] = include_bytes!("../../testdata/21097339.bin");

    #[test]
    fn signed_commit_hint_binds_committee_sender_height_and_endorsements() {
        use p256::ecdsa::{signature::Signer, Signature, SigningKey};
        let signer = SigningKey::from_bytes(&[3; 32].into()).unwrap();
        let key = signer.verifying_key().to_encoded_point(true);
        let cfg=serde_json::json!({"n":1,"c":0,"MaxBlockChangeView":60,"peers":[{"id":hex::encode(key.as_bytes()),"index":0}]}).to_string();
        let sign = |b: &[u8]| -> [u8; 64] {
            let sig: Signature = signer.sign(b);
            sig.to_bytes().into()
        };
        let hash = [4; 32];
        let mut msg = vec![2];
        msg.extend([0; 8]);
        msg.extend(11u32.to_le_bytes());
        msg.extend(hash);
        msg.extend([0, 1, 0, 0, 0, 0, 64]);
        msg.extend(sign(&hash));
        msg.push(64);
        msg.extend(sign(&hash));
        let envelope = |m: &[u8]| {
            let mut raw = vec![0; 46];
            raw.push(m.len() as u8);
            raw.extend(m);
            let proof = sign(&raw);
            raw.push(33);
            raw.extend(key.as_bytes());
            raw.push(64);
            raw.extend(proof);
            raw
        };
        let mut raw = envelope(&msg);
        assert_eq!(commit_hint(&raw, 11, &cfg).unwrap(), Some(hash));
        assert_eq!(commit_hint(&raw, 12, &cfg).unwrap(), None);
        raw[42] ^= 1;
        assert!(commit_hint(&raw, 11, &cfg).is_err());
        let last = msg.len() - 1;
        msg[last] ^= 1;
        assert!(commit_hint(&envelope(&msg), 11, &cfg).is_err());
    }

    #[test]
    fn historical_rosters_exclude_candidates_292_and_504() {
        for raw in [
            include_bytes!("../../node-testdata/20985689.bin").as_slice(),
            CONFIG,
        ] {
            let header = read_header(&mut Reader { rest: raw }).unwrap();
            let committee = Committee::parse(&info(&header).unwrap()["new_chain_config"]).unwrap();
            assert_eq!(committee.by_index.len(), 15);
            for index in [292, 504] {
                assert!(!committee.by_index.contains_key(&index));
            }
        }
    }

    #[test]
    fn real_committee_enforces_quorum_membership_and_distinct_signers() {
        let cfg = read_header(&mut Reader { rest: CONFIG }).unwrap();
        let c = Committee::parse(&info(&cfg).unwrap()["new_chain_config"]).unwrap();
        assert_eq!(c.keys.len(), 15);
        let mut r = Reader { rest: NEXT };
        read_header(&mut r).unwrap();
        c.certificate(&mut Reader { rest: r.rest }, QUORUM_ACTIVATION)
            .unwrap();
        let n = r.length().unwrap();
        let keys: Vec<_> = (0..n).map(|_| r.blob().unwrap().to_vec()).collect();
        let accepts = |keys: &[Vec<u8>]| {
            let mut bytes = vec![keys.len() as u8];
            for key in keys {
                bytes.push(key.len() as u8);
                bytes.extend_from_slice(key);
            }
            c.certificate(&mut Reader { rest: &bytes }, QUORUM_ACTIVATION)
                .is_ok()
        };
        assert!(accepts(&keys[..11]));
        assert!(!accepts(&keys[..10]));
        let mut duplicate = keys.clone();
        duplicate[1] = duplicate[0].clone();
        assert!(!accepts(&duplicate));
        let mut other = keys;
        other[0] = vec![0; 33];
        assert!(!accepts(&other));
    }

    #[test]
    fn historical_certificate_switches_at_activation() {
        let genesis = read_header(&mut Reader {
            rest: crate::MAINNET_GENESIS,
        })
        .unwrap();
        let committee = Committee::parse(&info(&genesis).unwrap()["new_chain_config"]).unwrap();
        assert_eq!(committee.legacy_quorum, 3);
        // Membership-only fixture. verify_block_body separately authenticates signatures.
        let keys: Vec<_> = committee.keys.iter().collect();
        let accepts = |height, voters: &[(usize, u8)]| {
            let mut bytes = vec![voters.len() as u8];
            for (index, _) in voters {
                bytes.push(33);
                bytes.extend_from_slice(keys[*index]);
            }
            bytes.push(voters.len() as u8);
            for (_, vote) in voters {
                bytes.extend_from_slice(&[1, *vote]);
            }
            committee
                .certificate(&mut Reader { rest: &bytes }, height)
                .is_ok()
        };
        let before = QUORUM_ACTIVATION - 1;
        assert!(accepts(before, &[(0, 1), (1, 1), (2, 1)]));
        assert!(!accepts(before, &[(0, 1), (1, 1)]));
        assert!(accepts(before, &[(0, 1), (0, 2), (1, 1)]));
        assert!(!accepts(before, &[(0, 1), (0, 1), (1, 1)]));
        assert!(!accepts(QUORUM_ACTIVATION, &[(0, 1), (1, 1), (2, 1)]));
        assert!(!accepts(
            QUORUM_ACTIVATION,
            &[(0, 1), (0, 2), (1, 1), (2, 1), (3, 1)]
        ));
        assert!(accepts(
            QUORUM_ACTIVATION,
            &[(0, 1), (1, 1), (2, 1), (3, 1), (4, 1)]
        ));
    }

    #[test]
    fn vrf_binds_proposer_height_and_previous_value() {
        let cfg = read_header(&mut Reader { rest: CONFIG }).unwrap();
        let c = Committee::parse(&info(&cfg).unwrap()["new_chain_config"]).unwrap();
        let current = read_header(&mut Reader { rest: NEXT }).unwrap();
        let payload = info(&current).unwrap();
        let previous = info(&read_header(&mut Reader { rest: PREV }).unwrap()).unwrap();
        let leader = payload["leader"].as_u64().unwrap() as u32;
        let key = &c.by_index[&leader];
        super::super::vrf::verify(key, current.height, &previous, &payload).unwrap();
        assert!(super::super::vrf::verify(key, current.height + 1, &previous, &payload).is_err());
        assert!(super::super::vrf::verify(key, current.height, &payload, &payload).is_err());
        let (_, other) = c.by_index.iter().find(|(i, _)| **i != leader).unwrap();
        assert!(super::super::vrf::verify(other, current.height, &previous, &payload).is_err());
    }
}

//! Fixed candidate stakes for an explicitly configured private genesis.
use super::{Committee, NodeResult};
use crate::Hash;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Candidate {
    index: u16,
    id: String,
    stake: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Pool {
    l: u32,
    candidates: Vec<Candidate>,
}

#[derive(Serialize)]
struct Peer<'a> {
    index: u16,
    id: &'a str,
}

// Field order participates in the block hash via Go's encoding/json.
#[derive(Serialize)]
pub(super) struct Config<'a> {
    version: u32,
    view: u32,
    n: u32,
    c: u32,
    block_msg_delay: u64,
    hash_msg_delay: u64,
    peer_handshake_timeout: u64,
    peers: Vec<Peer<'a>>,
    pos_table: Vec<u16>,
    #[serde(rename = "MaxBlockChangeView")]
    interval: u32,
}

impl Pool {
    pub(crate) fn from_genesis(info: &Value) -> NodeResult<Option<Self>> {
        let Some(raw) = info.get("local_governance") else {
            return Ok(None);
        };
        let mut pool: Self = serde_json::from_value(raw.clone())?;
        let cfg = &info["new_chain_config"];
        let committee = Committee::parse(cfg)?;
        let n = committee.keys.len();
        if !(4..=128).contains(&n)
            || committee.legacy_quorum - 1 != (n - 1) / 3
            || cfg["view"] != 1
            || cfg["version"] != 1
            || [
                "block_msg_delay",
                "hash_msg_delay",
                "peer_handshake_timeout",
            ]
            .iter()
            .any(|k| cfg.get(k).is_some_and(|v| v.as_u64() != Some(0)))
            || !(n..=256).contains(&pool.candidates.len())
            || !(2 * n as u32..=4096).contains(&pool.l)
            || !pool.l.is_multiple_of(n as u32)
        {
            return Err("invalid local governance pool, quorum, view or position count".into());
        }
        let mut keys = HashSet::new();
        let mut indices = HashMap::new();
        for candidate in &pool.candidates {
            let bytes = hex::decode(&candidate.id)?;
            crate::public_key(&bytes)?;
            if hex::encode(&bytes) != candidate.id
                || !keys.insert(bytes.clone())
                || indices.insert(u32::from(candidate.index), bytes).is_some()
            {
                return Err("noncanonical or duplicate governance candidate".into());
            }
        }
        if committee
            .by_index
            .iter()
            .any(|(i, key)| indices.get(i) != Some(key))
        {
            return Err("initial committee missing from governance pool".into());
        }
        pool.candidates
            .sort_unstable_by(|a, b| b.stake.cmp(&a.stake).then_with(|| b.id.cmp(&a.id)));
        pool.candidates[..n]
            .iter()
            .try_fold(0u64, |sum, p| sum.checked_add(p.stake))
            .ok_or("top committee stake sum overflow")?;
        Ok(Some(pool))
    }

    pub(super) fn index(&self, key: &[u8]) -> Option<u32> {
        let id = hex::encode(key);
        self.candidates
            .iter()
            .find(|p| p.id == id)
            .map(|p| u32::from(p.index))
    }

    pub(super) fn next(&self, active: &Value, last: u32, height: u32) -> NodeResult<Config<'_>> {
        let field = |k: &str| -> NodeResult<u32> {
            Ok(u32::try_from(
                active[k].as_u64().ok_or("invalid active config")?,
            )?)
        };
        let n = field("n")?;
        let peers = self
            .candidates
            .get(..n as usize)
            .ok_or("committee exceeds candidate count")?;
        let sum = peers
            .iter()
            .try_fold(0u64, |s, p| s.checked_add(p.stake))
            .ok_or("committee stake overflow")?;
        let scale = self.l / n - 1;
        let mut table = Vec::with_capacity(self.l as usize);
        for (i, p) in peers.iter().enumerate() {
            let rank = if p.stake == 0 {
                1
            } else {
                (p.stake as f64 * f64::from(scale) * f64::from(n) / sum as f64).ceil() as usize
            };
            table.extend(std::iter::repeat_n(i, rank));
        }
        let seed = if last == 0 {
            [0; 32]
        } else {
            super::system_hash(&super::system_transaction(last))
        };
        #[derive(Serialize)]
        struct Shuffle<'a> {
            txid: Hash,
            height: u32,
            node_id: &'a str,
            index: usize,
        }
        let mut encoded = Vec::with_capacity(280);
        for i in (1..table.len()).rev() {
            encoded.clear();
            serde_json::to_writer(
                &mut encoded,
                &Shuffle {
                    txid: seed,
                    height,
                    node_id: &peers[table[i]].id,
                    index: i,
                },
            )?;
            let hash = encoded.iter().fold(0xcbf29ce484222325u64, |h, b| {
                (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
            });
            table.swap(i, (hash % i as u64) as usize);
        }
        Ok(Config {
            version: 1,
            view: field("view")?
                .checked_add(1)
                .ok_or("governance view overflow")?,
            n,
            c: field("c")?,
            block_msg_delay: 0,
            hash_msg_delay: 0,
            peer_handshake_timeout: 0,
            peers: peers
                .iter()
                .map(|p| Peer {
                    index: p.index,
                    id: &p.id,
                })
                .collect(),
            pos_table: table.into_iter().map(|i| peers[i].index).collect(),
            interval: field("MaxBlockChangeView")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey;
    use serde_json::json;

    #[test]
    fn private_genesis_binds_indices_stakes_and_position_budget() {
        let mut peers = Vec::new();
        let mut candidates = Vec::new();
        for i in 0..4 {
            let key = SigningKey::from_slice(&[i + 1; 32]).unwrap();
            let id = hex::encode(key.verifying_key().to_encoded_point(true).as_bytes());
            peers.push(json!({"index":i, "id":id}));
            candidates.push(json!({"index":i, "id":id, "stake":0}));
        }
        let cfg = json!({"version":1,"view":1,"c":1,"n":4,"peers":peers,"MaxBlockChangeView":3});
        let mut info =
            json!({"local_governance":{"l":8,"candidates":candidates},"new_chain_config":cfg});
        let pool = Pool::from_genesis(&info).unwrap().unwrap();
        let mut seats = pool.next(&cfg, 0, 3).unwrap().pos_table;
        seats.sort_unstable();
        assert_eq!(seats, [0, 1, 2, 3]); // One position per selected zero-stake peer.
        for (path, value) in [
            ("/local_governance/l", json!(9)),
            ("/local_governance/l", json!(8192)),
            ("/local_governance/candidates/0/index", json!(1)),
            ("/local_governance/candidates/0/index", json!(4)),
            ("/local_governance/candidates/0/id", peers[1]["id"].clone()),
            ("/local_governance/candidates/0/id", json!("00")),
        ] {
            let mut bad = info.clone();
            *bad.pointer_mut(path).unwrap() = value;
            assert!(Pool::from_genesis(&bad).is_err(), "{path}");
        }
        info["local_governance"]["candidates"][0]["stake"] = json!(u64::MAX);
        assert!(Pool::from_genesis(&info).is_ok());
        info["local_governance"]["candidates"][1]["stake"] = json!(1);
        assert!(Pool::from_genesis(&info).is_err());
    }
}

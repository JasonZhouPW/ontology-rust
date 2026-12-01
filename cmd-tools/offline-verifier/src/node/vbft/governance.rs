//! Fixed candidate stakes for an explicitly configured private genesis.
use super::{Committee, NodeResult};
use crate::{
    node::native::staking::{Peer as StakePeer, State},
    Hash,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    balances: Option<BTreeMap<String, u64>>,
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
        if let Some(state) = pool.genesis_state(cfg)? {
            state.validate_genesis()?;
        }
        Ok(Some(pool))
    }

    pub(super) fn index(&self, key: &[u8]) -> Option<u32> {
        let id = hex::encode(key);
        self.candidates
            .iter()
            .find(|p| p.id == id)
            .map(|p| u32::from(p.index))
    }

    pub(in crate::node) fn dynamic(&self) -> bool {
        self.balances.is_some()
    }
    pub(in crate::node) fn genesis_state(&self, cfg: &Value) -> NodeResult<Option<State>> {
        let Some(balances) = &self.balances else {
            return Ok(None);
        };
        let active = Committee::parse(cfg)?;
        let mut peers = BTreeMap::new();
        let mut escrow = 0u64;
        for p in &self.candidates {
            let pk = hex::decode(&p.id)?;
            let mut script = vec![33];
            script.extend(&pk);
            script.push(0xac);
            let owner = hex::encode(ripemd::Ripemd160::digest(Sha256::digest(script)));
            escrow = escrow
                .checked_add(p.stake)
                .ok_or("initial escrow overflow")?;
            peers.insert(
                p.id.clone(),
                StakePeer {
                    init_pos: p.stake,
                    total_pos: 0,
                    owner,
                    consensus: active.keys.contains(&pk),
                    positions: BTreeMap::new(),
                },
            );
        }
        Ok(Some(State {
            view: 1,
            height: 0,
            seed: [0; 32],
            balances: balances.clone(),
            escrow,
            peers,
        }))
    }
    pub(super) fn next<'a>(
        &'a self,
        active: &Value,
        last: u32,
        height: u32,
        state: Option<&State>,
    ) -> NodeResult<Config<'a>> {
        let field = |k: &str| -> NodeResult<u32> {
            Ok(u32::try_from(
                active[k].as_u64().ok_or("invalid active config")?,
            )?)
        };
        let n = field("n")?;
        if self.dynamic() != state.is_some()
            || state.is_some_and(|s| {
                s.height != last || active["view"].as_u64() != Some(u64::from(s.view))
            })
        {
            return Err("governance state differs from parent view".into());
        }
        let mut peers = Vec::with_capacity(self.candidates.len());
        for p in &self.candidates {
            let stake = if let Some(s) = state {
                let peer = s.peers.get(&p.id).ok_or("missing governance peer")?;
                peer.init_pos
                    .checked_add(peer.total_pos)
                    .ok_or("peer weight overflow")?
            } else {
                p.stake
            };
            peers.push((p, stake));
        }
        peers.sort_unstable_by(|(a, x), (b, y)| y.cmp(x).then_with(|| b.id.cmp(&a.id)));
        peers.truncate(n as usize);
        let sum = peers
            .iter()
            .try_fold(0u64, |s, (_, w)| s.checked_add(*w))
            .ok_or("committee stake overflow")?;
        let scale = self.l / n - 1;
        let mut table = Vec::with_capacity(self.l as usize);
        for (i, (_, weight)) in peers.iter().enumerate() {
            let rank = if *weight == 0 {
                1
            } else {
                (*weight as f64 * f64::from(scale) * f64::from(n) / sum as f64).ceil() as usize
            };
            table.extend(std::iter::repeat_n(i, rank));
        }
        let seed = if let Some(s) = state {
            s.seed
        } else if last == 0 {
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
                    node_id: &peers[table[i]].0.id,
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
                .map(|(p, _)| Peer {
                    index: p.index,
                    id: &p.id,
                })
                .collect(),
            pos_table: table.into_iter().map(|i| peers[i].0.index).collect(),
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
        let mut seats = pool.next(&cfg, 0, 3, None).unwrap().pos_table;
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
        // Include a fifth candidate so rejection cannot be caused by removing a genesis voter.
        let mut alias_pool = info.clone();
        let alias = format!("{}00", peers[0]["id"].as_str().unwrap());
        alias_pool["local_governance"]["candidates"]
            .as_array_mut()
            .unwrap()
            .push(json!({"index":4, "id":alias, "stake":0}));
        assert!(Pool::from_genesis(&alias_pool).is_err());
        let mut alias_committee = cfg.clone();
        alias_committee["peers"][1]["id"] = json!(alias);
        assert!(Committee::parse(&alias_committee).is_err());
        info["local_governance"]["candidates"][0]["stake"] = json!(u64::MAX);
        assert!(Pool::from_genesis(&info).is_ok());
        info["local_governance"]["candidates"][1]["stake"] = json!(1);
        assert!(Pool::from_genesis(&info).is_err());
    }
}

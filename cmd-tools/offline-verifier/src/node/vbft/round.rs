use super::{Committee, NodeResult};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use sha2::{Digest, Sha512};
use std::collections::HashSet;

pub(in crate::node) struct Round {
    pub(super) height: u32,
    pub(super) committee: Committee,
    pub(super) proposers: Vec<u32>,
    pub(super) endorsers: Vec<u32>,
    pub(super) committers: Vec<u32>,
}

impl Round {
    pub(in crate::node) fn from_parent(
        height: u32,
        previous: &Value,
        cfg: &Value,
    ) -> NodeResult<Self> {
        let committee = Committee::parse(cfg)?;
        let c = committee.legacy_quorum - 1;
        let n = committee.keys.len();
        let proposer = u32::try_from(
            previous["leader"]
                .as_u64()
                .ok_or("missing parent proposer")?,
        )?;
        let vrf = previous["vrf_value"].as_str().ok_or("missing parent VRF")?;
        if vrf.len() != 88 || STANDARD.decode(vrf)?.len() != 65 {
            return Err("invalid parent VRF".into());
        }
        // Go hashes the JSON field order of seedData, followed by another SHA-512.
        let data = serde_json::to_vec(
            &json!({"block_num":height,"prev_block_proposer":proposer,"vrf_value":vrf}),
        )?;
        let seed = Sha512::digest(Sha512::digest(data));
        let positions = cfg["pos_table"]
            .as_array()
            .ok_or("missing VBFT position table")?;
        let mut table = Vec::with_capacity(positions.len());
        for pos in positions {
            let id = u32::try_from(pos.as_u64().ok_or("invalid position index")?)?;
            if !committee.by_index.contains_key(&id) {
                return Err("position outside committee".into());
            }
            table.push(id);
        }
        let mut peers = Vec::new();
        let mut seen = HashSet::new();
        for k in 0..table.len().min(512) {
            let byte = k / 8;
            // calcParticipant shifts a two-byte little-endian window and wraps its final byte.
            let window = u16::from_le_bytes([seed[byte], seed[(byte + 1) % 64]]);
            let index = table[usize::from(window >> (k % 8)) % table.len()];
            if seen.insert(index) {
                peers.push(index);
            }
            if peers.len() == n || peers.len() > 5 * c + 3 {
                break;
            }
        }
        if peers.len() <= 3 * c {
            for p in cfg["peers"].as_array().ok_or("missing committee")? {
                let id = u32::try_from(p["index"].as_u64().ok_or("invalid committee index")?)?;
                if seen.insert(id) {
                    peers.push(id);
                }
                if peers.len() > 3 * c {
                    break;
                }
            }
        }
        // Some historical committees have fewer than 3C + 1 members. Go uses every
        // available peer in that case. Committee::parse already enforces N > C.
        let (proposers, others) = peers.split_at(c + 1);
        let (first_endorsers, first_committers) = others.split_at(others.len() / 2);
        let target = 2 * c + 1;
        let mut endorsers = first_endorsers.to_vec();
        if endorsers.len() < target {
            let extra = std::iter::once(&proposers[c])
                .chain(first_committers.iter().rev())
                .chain(proposers[..c].iter().skip(1).rev());
            endorsers.extend(extra.take(target - endorsers.len()).copied());
        }
        let mut committers = first_committers.to_vec();
        if committers.len() < target {
            committers.extend(
                proposers
                    .iter()
                    .skip(1)
                    .chain(first_endorsers.iter().rev())
                    .take(target - committers.len())
                    .copied(),
            );
        }
        Ok(Self {
            height,
            committee,
            proposers: proposers.to_vec(),
            endorsers,
            committers,
        })
    }
    pub(in crate::node) fn report(&self) -> Value {
        json!({"height":self.height,"proposers":self.proposers,"endorsers":self.endorsers,"committers":self.committers})
    }
    pub(in crate::node) fn commit_decision(
        &self,
        raw: &[u8],
        owner: &[u8],
    ) -> NodeResult<super::signer::Commit> {
        let h = crate::read_header(&mut crate::Reader { rest: raw })?;
        let proposer = u32::try_from(
            super::info(&h)?["leader"]
                .as_u64()
                .ok_or("missing proposer")?,
        )?;
        if h.height != self.height || !self.proposers.contains(&proposer) {
            return Err("block outside selected proposer set".into());
        }
        let index = self
            .committers
            .iter()
            .find(|i| {
                self.committee
                    .by_index
                    .get(i)
                    .is_some_and(|key| key == owner)
            })
            .ok_or("signer is not a committer for this round")?;
        Ok(super::signer::Commit {
            height: h.height,
            hash: h.hash,
            proposer,
            committer: u16::try_from(*index)?,
        })
    }
}

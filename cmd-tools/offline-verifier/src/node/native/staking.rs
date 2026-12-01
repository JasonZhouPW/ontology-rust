//! Consensus-relevant projection of the private network governance contract.
use super::{parse_address, Address, NodeResult};
use crate::{Hash, Reader};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub(crate) struct Position {
    consensus: u64,
    candidate: u64,
    new: u64,
    withdraw_consensus: u64,
    withdraw_candidate: u64,
    unfrozen: u64,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Peer {
    pub init_pos: u64,
    pub total_pos: u64,
    pub owner: String,
    pub consensus: bool,
    pub positions: BTreeMap<String, Position>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct State {
    pub view: u32,
    pub height: u32,
    pub seed: Hash,
    pub balances: BTreeMap<String, u64>,
    pub escrow: u64,
    pub peers: BTreeMap<String, Peer>,
}

pub(crate) struct Call {
    owner: Address,
    peer: String,
    amount: u32,
    deposit: bool,
}

fn expect(r: &mut Reader, bytes: &[u8]) -> NodeResult<()> {
    if r.take(bytes.len())? != bytes {
        return Err("unsupported governance invoke script".into());
    }
    Ok(())
}

impl Call {
    // Match the Go SDK's literal struct with two one-element PACK arrays.
    // Every instruction and the end of the script must match before dispatch.
    pub fn decode(raw: &[u8], h: u32) -> NodeResult<Self> {
        let mut input = Reader { rest: raw };
        let crate::ParsedTx::Native { tx, payload, .. } = crate::parse_transaction(&mut input, h)?
        else {
            return Err("expected native stake transaction".into());
        };
        if !input.rest.is_empty()
            || tx.kind != 0xd1
            || tx.witnesses != 1
            || tx.gas_price != 0
            || tx.gas_limit < 20_000
            || raw.len() > 4096
        {
            return Err("unsupported private stake transaction".into());
        }
        let mut r = Reader {
            rest: Reader { rest: payload }.blob()?,
        };
        let append = [0x6a, 0x7c, 0xc8];
        expect(&mut r, &[0, 0xc6, 0x6b])?;
        let owner: Address = crate::witness::push(&mut r)?.try_into()?;
        if owner != tx.payer {
            return Err("stake owner differs from verified payer".into());
        }
        expect(&mut r, &append)?;
        let peer = std::str::from_utf8(crate::witness::push(&mut r)?)?.to_owned();
        expect(&mut r, &[0x51, 0xc1])?;
        expect(&mut r, &append)?;
        let amount = match r.rest.first() {
            Some(0x51..=0x60) => u32::from(r.byte()? - 0x50),
            _ => u32::try_from(super::unsigned(crate::witness::push(&mut r)?)?)?,
        };
        expect(&mut r, &[0x51, 0xc1])?;
        expect(&mut r, &append)?;
        expect(&mut r, &[0x6c])?;
        let deposit = match crate::witness::push(&mut r)? {
            b"authorizeForPeer" => true,
            b"unAuthorizeForPeer" => false,
            _ => return Err("unsupported governance method".into()),
        };
        if crate::witness::push(&mut r)? != super::address(7)
            || r.rest != b"\x00\x68\x16Ontology.Native.Invoke"
            || amount == 0
        {
            return Err("invalid governance call".into());
        }
        Ok(Self {
            owner,
            peer,
            amount,
            deposit,
        })
    }
}

impl State {
    pub(in crate::node) fn read_abi(&self, method: &str, args: &[u8]) -> NodeResult<Vec<u8>> {
        if method == "getView" {
            return Ok(self.view.to_le_bytes().to_vec());
        }
        let mut r = Reader { rest: args };
        let owner = super::read_addr(&mut r)?;
        let peer = r.blob()?;
        let pubkey = hex::decode(peer)?;
        let mut out = Vec::new();
        let empty = Position::default();
        let position = self
            .peers
            .get(&hex::encode(pubkey))
            .and_then(|p| p.positions.get(&hex::encode(owner)));
        // Go returns the stored public key for an existing authorization.
        if position.is_some() {
            super::varbytes(&mut out, &peer.to_ascii_lowercase());
        } else {
            super::varbytes(&mut out, peer);
        }
        out.extend(owner);
        let p = position.unwrap_or(&empty);
        for n in [
            p.consensus,
            p.candidate,
            p.new,
            p.withdraw_consensus,
            p.withdraw_candidate,
            p.unfrozen,
        ] {
            out.extend(n.to_le_bytes());
        }
        Ok(out)
    }
    pub fn validate_genesis(&self) -> NodeResult<()> {
        if self.balances.len() > 256 {
            return Err("too many private stake accounts".into());
        }
        let mut total = self.escrow;
        for (id, amount) in &self.balances {
            let a = parse_address(id)?;
            if hex::encode(a) != *id || a[..19] == [0; 19] {
                return Err("invalid funded account".into());
            }
            total = total.checked_add(*amount).ok_or("genesis ONT overflow")?;
        }
        if total > 1_000_000_000 {
            return Err("private allocations exceed ONT supply".into());
        }
        Ok(())
    }
    // Mutates an unpublished image. All fallible checks precede publication.
    pub fn invoke(&mut self, call: Call) -> NodeResult<()> {
        let who = hex::encode(call.owner);
        let balance = self
            .balances
            .get_mut(&who)
            .ok_or("unknown private stake account")?;
        let peer = self
            .peers
            .get_mut(&call.peer)
            .ok_or("unknown governance peer")?;
        let mut p = peer.positions.get(&who).cloned().unwrap_or_default();
        let mut n = u64::from(call.amount);
        if call.deposit {
            if who == peer.owner || !n.is_multiple_of(500) {
                return Err("invalid delegation owner or amount".into());
            }
            let total = peer.total_pos.checked_add(n).ok_or("peer stake overflow")?;
            // Private genesis sets PosLimit=20 and MaxAuthorize=20*InitPos.
            if total
                > peer
                    .init_pos
                    .checked_mul(20)
                    .ok_or("peer stake limit overflow")?
            {
                return Err("peer stake limit exceeded".into());
            }
            let remaining = balance.checked_sub(n).ok_or("insufficient ONT")?;
            let escrow = self.escrow.checked_add(n).ok_or("escrow overflow")?;
            p.new = p.new.checked_add(n).ok_or("delegation overflow")?;
            peer.total_pos = total;
            *balance = remaining;
            self.escrow = escrow;
        } else {
            let active = if peer.consensus {
                &mut p.consensus
            } else {
                &mut p.candidate
            };
            let available = active.checked_add(p.new).ok_or("active stake overflow")?;
            if available < 500 {
                n = available;
            } else if !n.is_multiple_of(500) {
                return Err("invalid withdrawal multiple".into());
            }
            let recent = n.min(p.new);
            let frozen = n - recent;
            *active = active
                .checked_sub(frozen)
                .ok_or("insufficient delegated stake")?;
            p.new -= recent;
            p.unfrozen = p
                .unfrozen
                .checked_add(recent)
                .ok_or("withdrawal overflow")?;
            let bucket = if peer.consensus {
                &mut p.withdraw_consensus
            } else {
                &mut p.withdraw_candidate
            };
            *bucket = bucket.checked_add(frozen).ok_or("withdrawal overflow")?;
            peer.total_pos = peer
                .total_pos
                .checked_sub(n)
                .ok_or("peer stake underflow")?;
        }
        peer.positions.insert(who, p);
        Ok(())
    }
    pub fn commit_dpos(
        &mut self,
        selected: &serde_json::Value,
        height: u32,
        seed: Hash,
    ) -> NodeResult<()> {
        let roster: BTreeSet<_> = selected["peers"]
            .as_array()
            .ok_or("missing elected roster")?
            .iter()
            .map(|p| p["id"].as_str().ok_or("invalid elected peer"))
            .collect::<Result<_, _>>()?;
        for (id, peer) in &mut self.peers {
            peer.consensus = roster.contains(id.as_str());
            for p in peer.positions.values_mut() {
                let total = p
                    .consensus
                    .checked_add(p.candidate)
                    .and_then(|a| a.checked_add(p.new))
                    .ok_or("stake overflow")?;
                (p.consensus, p.candidate) = if peer.consensus {
                    (total, 0)
                } else {
                    (0, total)
                };
                p.new = 0;
                p.unfrozen = p
                    .unfrozen
                    .checked_add(p.withdraw_candidate)
                    .ok_or("withdrawal overflow")?;
                p.withdraw_candidate = std::mem::take(&mut p.withdraw_consensus);
            }
        }
        self.view = self.view.checked_add(1).ok_or("governance view overflow")?;
        self.height = height;
        self.seed = seed;
        Ok(())
    }
}

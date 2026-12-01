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

const MAX_ENTRIES: usize = 1024;
// Covers the Go builder's maximum array of compressed key strings and u32 amounts.
pub(in crate::node) const MAX_STAKE_TX: usize = 80 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Method {
    Authorize,
    Revoke,
    Withdraw,
}

pub(crate) struct Call {
    owner: Address,
    entries: Vec<(String, u32)>,
    method: Method,
}

enum Literal<'a> {
    Small(u8),
    Bytes(&'a [u8]),
}

impl Literal<'_> {
    fn integer(&self) -> NodeResult<u32> {
        match self {
            Self::Small(n) => Ok(u32::from(*n)),
            Self::Bytes(bytes) => Ok(u32::try_from(super::unsigned(bytes)?)?),
        }
    }
}

// The builder pushes elements in reverse order, then the count and PACK.
fn packed<T>(r: &mut Reader, decode: impl Fn(Literal<'_>) -> NodeResult<T>) -> NodeResult<Vec<T>> {
    let mut elements = Vec::new();
    loop {
        let literal = match r.rest.first() {
            Some(0) => {
                r.byte()?;
                Literal::Small(0)
            }
            Some(0x51..=0x60) => Literal::Small(r.byte()? - 0x50),
            _ => Literal::Bytes(crate::witness::push(r)?),
        };
        if r.rest.first() == Some(&0xc1) {
            r.byte()?;
            if usize::try_from(literal.integer()?)? != elements.len() {
                return Err("governance PACK count mismatch".into());
            }
            elements.reverse();
            return Ok(elements);
        }
        if elements.len() == MAX_ENTRIES {
            return Err("too many governance entries".into());
        }
        elements.push(decode(literal)?);
    }
}

fn expect(r: &mut Reader, bytes: &[u8]) -> NodeResult<()> {
    if r.take(bytes.len())? != bytes {
        return Err("unsupported governance invoke script".into());
    }
    Ok(())
}

impl Call {
    // Match the Go SDK's literal struct containing two PACK arrays.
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
            || raw.len() > MAX_STAKE_TX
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
        let peers = packed(&mut r, |v| match v {
            Literal::Bytes(bytes) => Ok(std::str::from_utf8(bytes)?.to_owned()),
            _ => Err("expected governance public key string".into()),
        })?;
        expect(&mut r, &append)?;
        let amounts = packed(&mut r, |v| v.integer())?;
        if peers.len() != amounts.len() {
            return Err("governance array length mismatch".into());
        }
        expect(&mut r, &append)?;
        expect(&mut r, &[0x6c])?;
        let method = match crate::witness::push(&mut r)? {
            b"authorizeForPeer" => Method::Authorize,
            b"unAuthorizeForPeer" => Method::Revoke,
            b"withdraw" => Method::Withdraw,
            _ => return Err("unsupported governance method".into()),
        };
        if crate::witness::push(&mut r)? != super::address(7)
            || r.rest != b"\x00\x68\x16Ontology.Native.Invoke"
            || (method != Method::Withdraw || h > crate::network::NEW_WITHDRAW_BLOCK)
                && amounts.contains(&0)
        {
            return Err("invalid governance call".into());
        }
        Ok(Self {
            owner,
            entries: peers.into_iter().zip(amounts).collect(),
            method,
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
    // Stage only the affected (peer, delegator) rows. An invalid late entry must
    // also leave an image reusable when the proposer tries the next pending call.
    pub fn invoke(&mut self, call: Call) -> NodeResult<()> {
        let who = hex::encode(call.owner);
        let mut balance = *self
            .balances
            .get(&who)
            .ok_or("unknown private stake account")?;
        let mut escrow = self.escrow;
        let mut changes = BTreeMap::new();
        for (mut id, amount) in call.entries {
            let n = u64::from(amount);
            if call.method == Method::Withdraw {
                // Go keys authorization storage by decoded bytes, including their full length.
                hex::decode(&id)?;
                id.make_ascii_lowercase();
                if n == 0 && !self.peers.contains_key(&id) {
                    continue;
                }
            }
            let peer = self.peers.get(&id).ok_or("unknown governance peer")?;
            let (weight, p) = changes.entry(id).or_insert_with(|| {
                (
                    peer.total_pos,
                    peer.positions.get(&who).cloned().unwrap_or_default(),
                )
            });
            match call.method {
                Method::Authorize => {
                    if who == peer.owner || !n.is_multiple_of(500) {
                        return Err("invalid delegation owner or amount".into());
                    }
                    *weight = weight.checked_add(n).ok_or("peer stake overflow")?;
                    if *weight
                        > peer
                            .init_pos
                            .checked_mul(20)
                            .ok_or("peer stake limit overflow")?
                    {
                        return Err("peer stake limit exceeded".into());
                    }
                    balance = balance.checked_sub(n).ok_or("insufficient ONT")?;
                    escrow = escrow.checked_add(n).ok_or("escrow overflow")?;
                    p.new = p.new.checked_add(n).ok_or("delegation overflow")?;
                }
                Method::Revoke => {
                    let removed = p.revoke(peer.consensus, n)?;
                    *weight = weight.checked_sub(removed).ok_or("peer stake underflow")?;
                }
                Method::Withdraw => {
                    p.unfrozen = p
                        .unfrozen
                        .checked_sub(n)
                        .ok_or("insufficient unfrozen ONT")?;
                    escrow = escrow
                        .checked_sub(n)
                        .ok_or("insufficient governance escrow")?;
                    balance = balance.checked_add(n).ok_or("account balance overflow")?;
                }
            }
        }
        for (id, (weight, p)) in changes {
            let peer = self.peers.get_mut(&id).expect("staged an existing peer");
            peer.total_pos = weight;
            if call.method == Method::Withdraw && p == Position::default() {
                peer.positions.remove(&who);
            } else {
                peer.positions.insert(who.clone(), p);
            }
        }
        self.balances.insert(who, balance);
        self.escrow = escrow;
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

impl Position {
    fn revoke(&mut self, consensus: bool, requested: u64) -> NodeResult<u64> {
        let (active, frozen) = if consensus {
            (&mut self.consensus, &mut self.withdraw_consensus)
        } else {
            (&mut self.candidate, &mut self.withdraw_candidate)
        };
        let available = active
            .checked_add(self.new)
            .ok_or("active stake overflow")?;
        let n = if available < 500 {
            available
        } else {
            if !requested.is_multiple_of(500) {
                return Err("invalid withdrawal multiple".into());
            }
            requested
        };
        let recent = n.min(self.new);
        let vested = n - recent;
        *active = active
            .checked_sub(vested)
            .ok_or("insufficient delegated stake")?;
        self.new -= recent;
        self.unfrozen = self
            .unfrozen
            .checked_add(recent)
            .ok_or("withdrawal overflow")?;
        *frozen = frozen.checked_add(vested).ok_or("withdrawal overflow")?;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_late_withdrawal_preserves_the_proposers_working_state() {
        let owner = [1; 20];
        let who = hex::encode(owner);
        let mut state = State {
            view: 1,
            height: 0,
            seed: [0; 32],
            balances: BTreeMap::from([(who.clone(), 5)]),
            escrow: 25,
            peers: BTreeMap::from([(
                "aa".into(),
                Peer {
                    init_pos: 5,
                    total_pos: 0,
                    owner: String::new(),
                    consensus: false,
                    positions: BTreeMap::from([(
                        who.clone(),
                        Position {
                            unfrozen: 20,
                            ..Position::default()
                        },
                    )]),
                },
            )]),
        };
        let claim = |amount| Call {
            owner,
            method: Method::Withdraw,
            entries: vec![("AA".into(), 10), ("aa".into(), amount)],
        };
        let before = serde_json::to_vec(&state).unwrap();
        assert!(state.invoke(claim(11)).is_err());
        assert_eq!(before, serde_json::to_vec(&state).unwrap());
        state.invoke(claim(10)).unwrap();
        assert_eq!((state.balances[&who], state.escrow), (25, 5));
        assert!(!state.peers["aa"].positions.contains_key(&who));
    }
}

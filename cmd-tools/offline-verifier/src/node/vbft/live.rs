//! Local consensus for empty blocks and scheduled governance transactions. All outbound votes reserve the same per-height
//! block decision across roles before signing. Sealing uses the ordinary ledger path.
use super::{
    round::Round,
    signer::{self, Commit},
};
use crate::{
    node::{store::Store, vrf, NodeResult},
    Hash, Reader,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use p256::ecdsa::{signature::Signer, Signature, SigningKey};
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{mpsc, Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const MAX_MESSAGE: usize = 16 * 1024;
const RANK_DELAY: Duration = Duration::from_secs(5);

pub(in crate::node) struct Context {
    pub(in crate::node) stake_store: Option<Store>,
    round: Round,
    parent: Hash,
    time: u32,
    previous: serde_json::Value,
    cfg_height: u32,
    root: Hash,
    paused: bool,
    transition: Option<super::governance::Config<'static>>,
    transaction: Vec<u8>,
    tx_root: Hash,
}
impl Context {
    pub(in crate::node) fn new(
        height: u32,
        parent: &crate::Header,
        cfg_height: u32,
        cfg: &str,
        stake: impl FnOnce() -> NodeResult<Option<crate::node::native::staking::State>>,
        candidate_root: impl FnOnce(Hash) -> NodeResult<Hash>,
    ) -> NodeResult<Self> {
        let previous = serde_json::from_slice(parent.payload)?;
        let config = serde_json::from_str(cfg)?;
        let round = Round::from_parent(height, &previous, &config)?;
        let n = round.committee.keys.len();
        if !(4..=128).contains(&n)
            || n < 3 * (round.committee.legacy_quorum - 1) + 1
            || round
                .committee
                .by_index
                .keys()
                .any(|i| *i > u16::MAX.into())
        {
            return Err("unsupported local validator committee".into());
        }
        let scheduled = height
            .checked_sub(cfg_height)
            .ok_or("invalid config height")?
            >= round.committee.interval;
        let transition = crate::network()
            .governance
            .as_ref()
            .filter(|_| scheduled)
            .map(|pool| pool.next(&config, cfg_height, height, stake()?.as_ref()))
            .transpose()?;
        let paused = scheduled && transition.is_none();
        let (transaction, tx_root) = if transition.is_some() {
            let tx = super::system_transaction(height);
            let hash = super::system_hash(&tx);
            (tx, hash)
        } else {
            (Vec::new(), [0; 32])
        };
        Ok(Self {
            stake_store: None,
            round,
            parent: parent.hash,
            time: parent.timestamp,
            previous,
            cfg_height,
            root: candidate_root(tx_root)?,
            paused,
            transition,
            transaction,
            tx_root,
        })
    }
    fn valid_time(&self, time: u32) -> NodeResult<bool> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
        Ok(time > self.time && u64::from(time) <= now.saturating_add(600))
    }
    fn header(
        &self,
        leader: u32,
        value: &[u8],
        proof: &[u8],
        time: u32,
        roots: (Hash, Hash),
    ) -> NodeResult<Vec<u8>> {
        #[derive(serde::Serialize)]
        struct Info<'a> {
            leader: u32,
            vrf_value: String,
            vrf_proof: String,
            last_config_block_num: u32,
            new_chain_config: Option<&'a super::governance::Config<'a>>,
        }
        let info = Info {
            leader,
            vrf_value: STANDARD.encode(value),
            vrf_proof: STANDARD.encode(proof),
            last_config_block_num: self.cfg_height,
            new_chain_config: self.transition.as_ref(),
        };
        let mut raw = vec![0; 4];
        raw.extend(self.parent);
        raw.extend(roots.0);
        raw.extend(roots.1);
        raw.extend(time.to_le_bytes());
        raw.extend(self.round.height.to_le_bytes());
        raw.extend(u64::from(self.round.height).to_le_bytes());
        blob(&mut raw, &serde_json::to_vec(&info)?);
        raw.extend([0; 20]);
        Ok(raw)
    }
}

pub(in crate::node) fn genesis(
    timestamp: u32,
    interval: u32,
    keys: &[&str],
    governance: Option<super::governance::Pool>,
) -> NodeResult<Vec<u8>> {
    use serde_json::json;
    if !(4..=128).contains(&keys.len()) || interval == 0 {
        return Err("expected 4 to 128 public keys and positive rotation interval".into());
    }
    let mut peers = Vec::with_capacity(keys.len());
    for (index, key) in keys.iter().enumerate() {
        let bytes = hex::decode(key)?;
        crate::public_key(&bytes)?;
        peers.push(json!({"index":index,"id":hex::encode(bytes)}));
    }
    let n = keys.len();
    let config = json!({"version":1,"view":1,"n":n,"c":(n-1)/3,"peers":peers,"pos_table":(0..n).collect::<Vec<_>>(),"MaxBlockChangeView":interval});
    super::Committee::parse(&config)?;
    let mut info = json!({"leader":0,"vrf_value":STANDARD.encode([0;65]),"vrf_proof":STANDARD.encode([0;64]),"last_config_block_num":0,"new_chain_config":config});
    if let Some(pool) = governance {
        info["local_governance"] = serde_json::to_value(pool)?;
        super::governance::Pool::from_genesis(&info)?;
    }
    let mut raw = vec![0; 100];
    raw.extend(timestamp.to_le_bytes());
    raw.extend([0; 12]);
    blob(&mut raw, &serde_json::to_vec(&info)?);
    raw.extend([0; 26]); // next bookkeeper, empty certificate and zero transactions
    Ok(raw)
}

fn blob(out: &mut Vec<u8>, data: &[u8]) {
    // Local messages and bounded private-genesis payloads fit in a u16.
    if data.len() < 253 {
        out.push(data.len() as u8)
    } else {
        out.push(253);
        out.extend(
            u16::try_from(data.len())
                .expect("bounded consensus field")
                .to_le_bytes(),
        )
    }
    out.extend(data);
}
fn sign(key: &SigningKey, data: &[u8]) -> Vec<u8> {
    let sig: Signature = key.sign(data);
    sig.to_bytes().to_vec()
}
fn envelope(sender: u32, key: &SigningKey, msg: &[u8]) -> Vec<u8> {
    let mut out = vec![0; 40];
    out.extend((sender as u16).to_le_bytes());
    out.extend([0; 4]);
    blob(&mut out, msg);
    let sig = sign(key, &out);
    blob(
        &mut out,
        key.verifying_key().to_encoded_point(true).as_bytes(),
    );
    blob(&mut out, &sig);
    out
}
struct Proposal {
    transaction: Vec<u8>,
    header: Vec<u8>,
    hash: Hash,
    sig: Vec<u8>,
}
struct Votes {
    proposal: Proposal,
    endorsements: BTreeMap<u32, Vec<u8>>,
    commits: BTreeMap<u32, Vec<u8>>,
}
struct State {
    ctx: Context,
    since: Instant,
    own: u32,
    locked: Option<Hash>,
    watermark: (u32, Hash),
    skip_own_proposal: bool,
    candidates: BTreeMap<u32, Votes>,
    messages: BTreeMap<(u8, u32), Arc<[u8]>>,
}
impl State {
    fn new(ctx: Context, key: &SigningKey, journal: &std::path::Path) -> NodeResult<Self> {
        let pk = key.verifying_key().to_encoded_point(true);
        let own = ctx
            .round
            .committee
            .by_index
            .iter()
            .find(|(_, v)| v.as_slice() == pk.as_bytes())
            .map(|(index, _)| *index)
            .or_else(|| crate::network().governance.as_ref()?.index(pk.as_bytes()))
            .ok_or("validator key outside local committee and candidate pool")?;
        if ctx.paused {
            eprintln!(
                "VBFT signing paused at height {}: governance transaction required",
                ctx.round.height
            );
        }
        Ok(Self {
            ctx,
            since: Instant::now(),
            own,
            locked: None,
            watermark: signer::watermark(journal, key)?,
            skip_own_proposal: false,
            candidates: BTreeMap::new(),
            messages: BTreeMap::new(),
        })
    }
    fn receive(&mut self, raw: Arc<[u8]>) -> NodeResult<()> {
        if self.ctx.paused || raw.len() > MAX_MESSAGE {
            return Ok(());
        }
        let mut r = Reader { rest: &raw };
        r.take(40)?;
        let sender = u32::from(u16::from_le_bytes(r.take(2)?.try_into()?));
        r.take(4)?;
        let mut msg = Reader { rest: r.blob()? };
        let unsigned = &raw[..raw.len() - r.rest.len()];
        let owner = r.blob()?;
        let sig = r.blob()?;
        let kind = msg.byte()?;
        if kind > 2 || self.messages.contains_key(&(kind, sender)) {
            return Ok(());
        }
        let round = &self.ctx.round;
        if !r.rest.is_empty()
            || round
                .committee
                .by_index
                .get(&sender)
                .is_none_or(|k| k != owner)
            || msg.u32()? != sender
        {
            return Err("invalid consensus sender".into());
        }
        let key = crate::public_key(owner)?;
        crate::signature(&key, unsigned, sig)?;
        let accepted = if kind == 0 {
            self.proposal(sender, owner, &key, msg)?
        } else {
            self.vote(kind, sender, &key, msg)?
        };
        if accepted {
            self.messages.insert((kind, sender), raw);
        }
        Ok(())
    }
    fn proposal(
        &mut self,
        sender: u32,
        owner: &[u8],
        key: &p256::ecdsa::VerifyingKey,
        mut msg: Reader,
    ) -> NodeResult<bool> {
        let round = &self.ctx.round;
        if !round.proposers.contains(&sender) {
            return Err("sender is not a proposer".into());
        }
        let value = msg.blob()?;
        let proof = msg.blob()?;
        if value.len() != 65 || proof.len() != 64 || msg.u32()? != round.height {
            return Ok(false);
        }
        let time = msg.u32()?;
        if !self.ctx.valid_time(time)? {
            return Ok(false);
        }
        let count = msg.length()?;
        let mut roots = (self.ctx.tx_root, self.ctx.root);
        let raw = if self.ctx.transition.is_some() {
            if count != 1 || msg.take(self.ctx.transaction.len())? != self.ctx.transaction {
                return Err("invalid system transaction".into());
            }
            self.ctx.transaction.as_slice()
        } else if count == 0 {
            &[]
        } else {
            let store = self
                .ctx
                .stake_store
                .as_ref()
                .filter(|_| count == 1)
                .ok_or("unsupported proposal transactions")?;
            let start = msg.rest;
            crate::parse_transaction(&mut msg, round.height)?;
            let raw = &start[..start.len() - msg.rest.len()];
            roots = store.stake_roots(raw, round.height, self.ctx.parent)?;
            raw
        };
        let header = self.ctx.header(sender, value, proof, time, roots)?;
        let hash = crate::hash(&header);
        let empty_hash = if roots.0 == self.ctx.tx_root {
            hash
        } else {
            crate::hash(&self.ctx.header(
                sender,
                value,
                proof,
                time,
                (self.ctx.tx_root, self.ctx.root),
            )?)
        };
        if msg.take(32)? != hash || msg.take(32)? != empty_hash {
            return Err("proposal header mismatch".into());
        }
        let sig = msg.blob()?;
        crate::signature(key, &hash, sig)?;
        crate::signature(key, &empty_hash, msg.blob()?)?;
        if !msg.rest.is_empty() {
            return Err("trailing proposal".into());
        }
        vrf::verify(
            owner,
            round.height,
            &self.ctx.previous,
            &serde_json::json!({"vrf_value":STANDARD.encode(value),"vrf_proof":STANDARD.encode(proof)}),
        )?;
        self.candidates.insert(
            sender,
            Votes {
                proposal: Proposal {
                    transaction: raw.to_vec(),
                    header,
                    hash,
                    sig: sig.to_vec(),
                },
                endorsements: BTreeMap::from([(sender, sig.to_vec())]),
                commits: BTreeMap::new(),
            },
        );
        Ok(true)
    }
    fn vote(
        &mut self,
        kind: u8,
        sender: u32,
        key: &p256::ecdsa::VerifyingKey,
        mut msg: Reader,
    ) -> NodeResult<bool> {
        let round = &self.ctx.round;
        let leader = msg.u32()?;
        if msg.u32()? != round.height {
            return Ok(false);
        }
        let Some(votes) = self.candidates.get_mut(&leader) else {
            return Ok(false);
        };
        let hash = votes.proposal.hash;
        if msg.take(32)? != hash || msg.byte()? != 0 {
            return Err("vote outside proposed block".into());
        }
        let mut bundled = BTreeMap::new();
        if kind == 2 {
            if !round.committers.contains(&sender) {
                return Err("sender is not a committer".into());
            }
            let count = msg.length()?;
            if count > round.committee.keys.len() {
                return Err("excess endorsements".into());
            }
            for _ in 0..count {
                let i = msg.u32()?;
                if (i != leader && !round.endorsers.contains(&i)) || bundled.contains_key(&i) {
                    return Err("invalid bundled endorser".into());
                }
                let sig = msg.blob()?;
                crate::signature(
                    &crate::public_key(&round.committee.by_index[&i])?,
                    &hash,
                    sig,
                )?;
                bundled.insert(i, sig.to_vec());
            }
        } else if !round.endorsers.contains(&sender) {
            return Err("sender is not an endorser".into());
        }
        let sig = msg.blob()?;
        crate::signature(key, &hash, sig)?;
        if !msg.rest.is_empty() {
            return Err("trailing vote".into());
        }
        if kind == 1 {
            votes.endorsements.insert(sender, sig.to_vec());
        } else {
            votes.endorsements.extend(bundled);
            votes.commits.insert(sender, sig.to_vec());
        }
        Ok(true)
    }
    fn lock(
        &mut self,
        key: &SigningKey,
        journal: &std::path::Path,
        leader: u32,
        hash: Hash,
    ) -> NodeResult<()> {
        let decision = self.decision(leader, hash);
        signer::reserve(
            journal,
            key.verifying_key()
                .to_encoded_point(true)
                .as_bytes()
                .try_into()?,
            decision.height,
            &crate::hash(&decision.prefix()),
        )?;
        self.locked = Some(hash);
        Ok(())
    }
    fn decision(&self, leader: u32, hash: Hash) -> Commit {
        Commit {
            committer: self.own as u16,
            proposer: leader,
            height: self.ctx.round.height,
            hash,
        }
    }
    fn may_sign(&self, leader: u32, hash: Hash) -> bool {
        let h = self.ctx.round.height;
        self.locked.is_none_or(|locked| locked == hash)
            && (self.watermark.0 < h
                || (self.watermark.0 == h
                    && self.watermark.1 == crate::hash(&self.decision(leader, hash).prefix())))
    }
    fn eligible(&self, rank: usize) -> bool {
        self.since.elapsed() >= Duration::from_secs(1) + RANK_DELAY * (rank as u32)
    }
    fn progress(
        &mut self,
        key: &SigningKey,
        journal: &std::path::Path,
        store: &mut Store,
    ) -> NodeResult<()> {
        if self.ctx.paused
            || !self
                .ctx
                .valid_time(self.ctx.time.checked_add(1).ok_or("timestamp overflow")?)?
        {
            return Ok(());
        }
        let height = self.ctx.round.height;
        let leader = self
            .ctx
            .round
            .proposers
            .iter()
            .enumerate()
            .find(|(rank, i)| {
                self.eligible(*rank)
                    && (self
                        .candidates
                        .get(i)
                        .is_some_and(|v| self.may_sign(**i, v.proposal.hash))
                        || (**i == self.own
                            && !self.skip_own_proposal
                            && !self.candidates.contains_key(i)))
            })
            .map(|(_, i)| *i);
        if let Some(leader) = leader {
            if leader == self.own && !self.candidates.contains_key(&leader) && self.locked.is_none()
            {
                let (value, proof) = vrf::prove(
                    key,
                    height,
                    self.ctx.previous["vrf_value"]
                        .as_str()
                        .ok_or("missing VRF")?,
                )?;
                let time = self.ctx.time.checked_add(1).ok_or("timestamp overflow")?;
                let empty_roots = (self.ctx.tx_root, self.ctx.root);
                let empty_hash =
                    crate::hash(&self.ctx.header(leader, &value, &proof, time, empty_roots)?);
                let mut raw = self.ctx.transaction.clone();
                let mut hash = empty_hash;
                if let Some(stake) = self
                    .ctx
                    .stake_store
                    .as_ref()
                    .filter(|_| self.ctx.transition.is_none())
                {
                    if let Some(user) = stake.propose_stake(height, self.ctx.parent)? {
                        let roots = stake.stake_roots(&user, height, self.ctx.parent)?;
                        hash = crate::hash(&self.ctx.header(leader, &value, &proof, time, roots)?);
                        raw = user;
                    }
                }
                if self.may_sign(leader, hash) {
                    self.lock(key, journal, leader, hash)?;
                    let sig = sign(key, &hash);
                    let mut msg = vec![0];
                    msg.extend(leader.to_le_bytes());
                    blob(&mut msg, &value);
                    blob(&mut msg, &proof);
                    msg.extend(height.to_le_bytes());
                    msg.extend(time.to_le_bytes());
                    msg.push(u8::from(!raw.is_empty()));
                    msg.extend(&raw);
                    msg.extend(hash);
                    msg.extend(empty_hash);
                    blob(&mut msg, &sig);
                    blob(&mut msg, &sign(key, &empty_hash));
                    self.receive(envelope(leader, key, &msg).into())?;
                } else {
                    // On restart the journal may already name a fallback. Keep listening
                    // for it even when our own rank becomes eligible first.
                    self.skip_own_proposal = true;
                }
            }
        }
        // A late primary cannot displace an already reserved fallback proposal.
        let choice = self
            .locked
            .and_then(|hash| {
                self.candidates
                    .iter()
                    .find(|(_, v)| v.proposal.hash == hash)
                    .map(|(i, _)| *i)
            })
            .or(leader);
        if let Some(leader) = choice {
            if let Some(v) = self.candidates.get(&leader) {
                let hash = v.proposal.hash;
                let kind = if self.own != leader
                    && self.ctx.round.endorsers.contains(&self.own)
                    && !self.messages.contains_key(&(1, self.own))
                {
                    Some(1)
                } else if self.ctx.round.committers.contains(&self.own)
                    && v.endorsements.len() >= self.ctx.round.committee.legacy_quorum
                    && !self.messages.contains_key(&(2, self.own))
                {
                    Some(2)
                } else {
                    None
                };
                if let Some(kind) = kind {
                    let mut msg = vec![kind];
                    msg.extend(self.own.to_le_bytes());
                    msg.extend(leader.to_le_bytes());
                    msg.extend(height.to_le_bytes());
                    msg.extend(hash);
                    msg.push(0);
                    if kind == 2 {
                        msg.push(v.endorsements.len() as u8);
                        for (i, s) in &v.endorsements {
                            msg.extend(i.to_le_bytes());
                            blob(&mut msg, s);
                        }
                    }
                    self.lock(key, journal, leader, hash)?;
                    blob(&mut msg, &sign(key, &hash));
                    self.receive(envelope(self.own, key, &msg).into())?;
                }
            }
        }
        self.seal(store)
    }
    fn seal(&self, store: &mut Store) -> NodeResult<()> {
        let n = self.ctx.round.committee.keys.len();
        for (leader, v) in &self.candidates {
            if v.commits.is_empty() {
                continue;
            }
            let mut cert = v.endorsements.clone();
            cert.extend(v.commits.clone());
            if cert.len() < n - (n - 1) / 3 {
                continue;
            }
            cert.remove(leader);
            let entries = std::iter::once((leader, &v.proposal.sig)).chain(cert.iter());
            let mut block = v.proposal.header.clone();
            block.push((cert.len() + 1) as u8);
            for (i, _) in entries.clone() {
                blob(&mut block, &self.ctx.round.committee.by_index[i]);
            }
            block.push((cert.len() + 1) as u8);
            for (_, s) in entries {
                blob(&mut block, s);
            }
            block.extend(u32::from(!v.proposal.transaction.is_empty()).to_le_bytes());
            block.extend(&v.proposal.transaction);
            store.append(block)?;
            break;
        }
        Ok(())
    }
}

type Frames = Arc<[Arc<[u8]>]>;

#[derive(Clone)]
pub(in crate::node) struct Handle {
    tx: mpsc::SyncSender<Arc<[u8]>>,
    outgoing: Arc<Mutex<Frames>>,
}
impl Handle {
    pub(in crate::node) fn push(&self, data: Vec<u8>) {
        if data.len() <= MAX_MESSAGE {
            let _ = self.tx.try_send(data.into());
        }
    }
    pub(in crate::node) fn outgoing(&self) -> Frames {
        self.outgoing.lock().unwrap().clone()
    }
}
pub(in crate::node) fn start(
    mut store: Store,
    journal: PathBuf,
    key: SigningKey,
) -> NodeResult<Handle> {
    let mut state = State::new(store.live_context()?, &key, &journal)?;
    let (tx, rx) = mpsc::sync_channel(128);
    let outgoing = Arc::new(Mutex::new(Frames::default()));
    let published = outgoing.clone();
    std::thread::Builder::new()
        .name("vbft-validator".into())
        .spawn(move || {
            let mut run = || -> NodeResult<()> {
                let mut previous = Vec::new();
                let mut snapshot = None;
                loop {
                    if store.tip()?.0 != state.ctx.round.height - 1 {
                        previous = state.messages.values().cloned().collect();
                        state = State::new(store.live_context()?, &key, &journal)?;
                    }
                    if let Ok(msg) = rx.recv_timeout(Duration::from_millis(150)) {
                        let _ = state.receive(msg);
                    }
                    for msg in rx.try_iter().take(31) {
                        let _ = state.receive(msg);
                    }
                    if let Err(e) = state.progress(&key, &journal, &mut store) {
                        // A follower may commit the parent successor while the proposer is reading its stake snapshot.
                        if store.tip()?.0 != state.ctx.round.height - 1 {
                            continue;
                        }
                        return Err(e);
                    }
                    if state.since.elapsed() > Duration::from_secs(10) {
                        previous.clear();
                    }
                    let version = (state.ctx.round.height, previous.len(), state.messages.len());
                    if snapshot != Some(version) {
                        *published.lock().unwrap() = previous
                            .iter()
                            .chain(state.messages.values())
                            .cloned()
                            .collect();
                        snapshot = Some(version);
                    }
                }
            };

            if let Err(e) = run() {
                *published.lock().unwrap() = Frames::default();
                eprintln!("VBFT validator stopped: {e}");
            }
        })?;
    Ok(Handle { tx, outgoing })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vote_validation_is_atomic_and_binds_proposal_role_and_height() {
        let keys: Vec<_> = (1..=4)
            .map(|i| SigningKey::from_slice(&[i; 32]).unwrap())
            .collect();
        let pubs: Vec<_> = keys
            .iter()
            .map(|k| hex::encode(k.verifying_key().to_encoded_point(true).as_bytes()))
            .collect();
        let raw = genesis(
            10,
            100,
            &pubs.iter().map(String::as_str).collect::<Vec<_>>(),
            None,
        )
        .unwrap();
        let h = crate::read_header(&mut Reader { rest: &raw }).unwrap();
        let info: serde_json::Value = serde_json::from_slice(h.payload).unwrap();
        let ctx = Context::new(
            1,
            &h,
            0,
            &info["new_chain_config"].to_string(),
            || Ok(None),
            |_| Ok([7; 32]),
        )
        .unwrap();
        let leader = ctx.round.proposers[0];
        let committer = ctx.round.committers[0];
        let mut state = State {
            ctx,
            since: Instant::now(),
            own: leader,
            locked: None,
            watermark: (0, [0; 32]),
            skip_own_proposal: false,
            candidates: BTreeMap::new(),
            messages: BTreeMap::new(),
        };
        let digest = [8; 32];
        // Start with a known candidate. Proposal decoding is exercised by the Go wire test.
        state.candidates.insert(
            leader,
            Votes {
                proposal: Proposal {
                    transaction: vec![],
                    header: vec![],
                    hash: digest,
                    sig: vec![],
                },
                endorsements: BTreeMap::new(),
                commits: BTreeMap::new(),
            },
        );
        let message = |sender: u32, height: u32, hash: Hash, trailing: bool| {
            let mut msg = vec![2];
            msg.extend(sender.to_le_bytes());
            msg.extend(leader.to_le_bytes());
            msg.extend(height.to_le_bytes());
            msg.extend(hash);
            msg.extend([0, 1]);
            msg.extend(leader.to_le_bytes());
            blob(&mut msg, &sign(&keys[leader as usize], &hash));
            blob(&mut msg, &sign(&keys[sender as usize], &hash));
            if trailing {
                msg.push(0);
            }
            envelope(sender, &keys[sender as usize], &msg).into()
        };
        assert!(state.receive(message(leader, 1, digest, false)).is_err());
        assert!(state
            .receive(message(committer, 1, [9; 32], false))
            .is_err());
        state.receive(message(committer, 2, digest, false)).unwrap();
        assert!(state.receive(message(committer, 1, digest, true)).is_err());
        assert!(state.messages.is_empty());
        assert!(state.candidates[&leader].endorsements.is_empty());
        let good: Arc<[u8]> = message(committer, 1, digest, false);
        state.receive(good.clone()).unwrap();
        state.receive(good).unwrap();
        assert_eq!(state.candidates[&leader].endorsements.len(), 1);
        assert_eq!(state.candidates[&leader].commits.len(), 1);
        assert_eq!(state.messages.len(), 1);
        state.watermark = (1, crate::hash(&state.decision(leader, digest).prefix()));
        assert!(state.may_sign(leader, digest));
        assert!(!state.may_sign(leader, [9; 32]));
        state.watermark.0 = 2;
        assert!(!state.may_sign(leader, digest));
    }
}

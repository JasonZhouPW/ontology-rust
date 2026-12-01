mod execution;
mod proofs;
mod stakes;
use super::{vbft, NodeResult};
use crate::{display, verify_block, Hash, VerifiedBlock};
use redb::{
    ConcurrencyMode, Database, Durability, ReadTransaction, ReadableDatabase, ReadableTable,
    ReadableTableMetadata, TableDefinition, WriteTransaction,
};
use std::{io::Write, path::Path, sync::Arc};

const META: TableDefinition<&str, u64> = TableDefinition::new("ontology.meta");
const BLOCKS: TableDefinition<u32, &[u8]> = TableDefinition::new("blocks");
const HASHES: TableDefinition<u32, &[u8; 32]> = TableDefinition::new("block_hashes");
const HEIGHTS: TableDefinition<&[u8; 32], u32> = TableDefinition::new("block_heights");
const INDEX: TableDefinition<&[u8; 32], (u32, u32, u32)> = TableDefinition::new("transactions");
// The sequence preserves admission order across restarts. It also detects submissions
// racing the one height at which the pending set must be revalidated.
const POOL: TableDefinition<&[u8; 32], (u64, &[u8])> = TableDefinition::new("pending");
type SenderNonce = (&'static [u8; 20], u32);
const NONCES: TableDefinition<SenderNonce, (&[u8; 32], u64)> =
    TableDefinition::new("pending_eip_nonces");
const CONFIG: TableDefinition<&str, (u32, &str)> = TableDefinition::new("vbft");

#[derive(Clone)]
pub struct Store(Arc<Database>);

pub(super) struct Candidate {
    raw: Vec<u8>,
    block: VerifiedBlock,
}
impl Candidate {
    pub(super) fn from_peer(raw: Vec<u8>, height: u32) -> NodeResult<Self> {
        let block = crate::verify_block_body(&raw, crate::BlockUse::Sync(height))?;
        Ok(Self { raw, block })
    }
}

// Pool admission policy is independent of historical block decoding.
fn pending_transaction(raw: &[u8], height: u32) -> NodeResult<crate::Transaction> {
    let mut r = crate::Reader { rest: raw };
    let tx = crate::transaction(&mut r, height)?;
    if !r.rest.is_empty() {
        return Err("trailing transaction bytes".into());
    }
    check_gas_budget(tx.gas_limit, tx.gas_price)?;
    Ok(tx)
}

// The Go pool uses the committed tip for admission gates and separate rules
// for verifying signatures at the next height. Already admitted entries can
// remain in the pool during the short multi-signer admission window.
fn check_pool_fork(tip: u32, kind: u8, witness_groups: usize) -> NodeResult<()> {
    if kind == 0xd3 && tip < crate::network().decimals {
        return Err("EIP155 pool admission is not active".into());
    }
    if (crate::network().extra_signers - 9..crate::network().extra_signers).contains(&tip)
        && witness_groups > 1
    {
        return Err("multi-signer pool admission is suspended at this height".into());
    }
    Ok(())
}

fn check_gas_budget(limit: u64, price: u64) -> NodeResult<()> {
    limit
        .checked_mul(price)
        .ok_or("transaction gas budget overflow")?;
    Ok(())
}

fn replaces(old: u64, new: u64) -> bool {
    u128::from(new) > u128::from(old) * 101 / 100
}

fn check_pool_gas(kind: u8, limit: u64, price: u64, min_price: u64) -> NodeResult<()> {
    let minimum = if kind == 0xd0 { 20_000_000 } else { 20_000 };
    if limit < minimum || price < min_price || (kind == 0xd3 && limit > 15_000_000) {
        return Err("transaction outside pool gas limits".into());
    }
    Ok(())
}

fn key(id: &str) -> NodeResult<Hash> {
    let mut hash: Hash = hex::decode(id)?
        .try_into()
        .map_err(|_| "expected 32-byte hash")?;
    hash.reverse();
    Ok(hash)
}
fn meta(table: &impl ReadableTable<&'static str, u64>, name: &str) -> NodeResult<u64> {
    Ok(table
        .get(name)?
        .ok_or("incomplete ledger metadata")?
        .value())
}
fn active(read: &ReadTransaction, name: &str) -> NodeResult<Option<(u32, String)>> {
    Ok(read.open_table(CONFIG)?.get(name)?.map(|v| {
        let (h, s) = v.value();
        (h, s.to_owned())
    }))
}
fn head(read: &ReadTransaction) -> NodeResult<(u32, Hash)> {
    let hashes = read.open_table(HASHES)?;
    let (h, hash) = hashes.last()?.ok_or("empty ledger")?;
    Ok((h.value(), *hash.value()))
}
impl Store {
    pub fn open(path: &Path, create: bool) -> NodeResult<Self> {
        Self::open_file(path, create, false)
    }
    pub fn check(path: &Path) -> NodeResult<serde_json::Value> {
        Self::open_file(path, false, true)?.inspect(None)
    }
    fn open_file(path: &Path, create: bool, verify_pages: bool) -> NodeResult<Self> {
        let mut builder = Database::builder();
        builder.set_check_integrity_on_open(verify_pages);
        builder.set_concurrency_mode(ConcurrencyMode::MultiWriter);
        let db = if create {
            builder.create(path)?
        } else {
            builder.open(path)?
        };
        #[cfg(unix)]
        if create {
            // Persist the directory entry before acknowledging the first ledger commit.
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."));
            std::fs::File::open(parent)?.sync_all()?;
        }
        let store = Self(Arc::new(db));
        let r = store.0.begin_read()?;
        if !(create
            && r.list_tables()?.next().is_none()
            && r.list_multimap_tables()?.next().is_none())
        {
            let schema = meta(&r.open_table(META)?, "schema")?;
            if !(1..=6).contains(&schema) {
                return Err("unsupported Ontology ledger schema".into());
            }
            let network_id = if schema < 4 {
                1
            } else {
                meta(&r.open_table(META)?, "network")?
            };
            if network_id != crate::network().id {
                return Err("ledger belongs to a different network".into());
            }
            let (h, _) = head(&r)?;
            if r.open_table(BLOCKS)?.get(h)?.is_none() {
                return Err("missing tip block".into());
            }
            r.open_table(INDEX)?;
            r.open_table(POOL)?;
            r.open_table(CONFIG)?;
            if schema < 6 {
                drop(r);
                let w = store.write()?;
                let mut m = w.open_table(META)?;
                let previous = meta(&m, "schema")?;
                if previous == 1 {
                    let hashes = w.open_table(HASHES)?;
                    let mut heights = w.open_table(HEIGHTS)?;
                    for row in hashes.iter()? {
                        let (h, hash) = row?;
                        if heights.insert(hash.value(), h.value())?.is_some() {
                            return Err("duplicate block hash in ledger".into());
                        }
                    }
                }
                if previous < 3 {
                    for row in w.open_table(BLOCKS)?.iter()? {
                        let (h, raw) = row?;
                        let header = crate::read_header(&mut crate::Reader { rest: raw.value() })?;
                        proofs::append(&w, h.value(), header.root)?;
                    }
                }
                if previous < 5 {
                    Self::index_existing_pool(&w, &mut m)?;
                    m.insert("network", network_id)?;
                }
                drop(m);
                if previous < 6 {
                    execution::upgrade(&w)?;
                    w.open_table(META)?.insert("schema", 6)?;
                }
                w.commit()?;
            } else {
                r.open_table(NONCES)?;
                r.open_table(HEIGHTS)?;
                r.open_table(proofs::NODES)?;
                execution::check_tip(&r, h)?;
            }
        }
        Ok(store)
    }
    // Older schemas allowed several pending hashes for a payer/nonce. Replay the bounded
    // pending set in admission order; migrate the winner and byte count atomically.
    fn index_existing_pool(
        w: &WriteTransaction,
        meta_table: &mut redb::Table<&str, u64>,
    ) -> NodeResult<()> {
        let mut pool = w.open_table(POOL)?;
        let mut rows = Vec::new();
        for row in pool.iter()? {
            let (hash, entry) = row?;
            let (seq, raw) = entry.value();
            if raw.starts_with(&[0, 0xd3]) {
                let tx = pending_transaction(raw, 0)?;
                if tx.hash != *hash.value() {
                    return Err("pending EIP155 hash mismatch".into());
                }
                rows.push((seq, tx));
            }
        }
        rows.sort_by_key(|v| v.0);
        let mut nonces = w.open_table(NONCES)?;
        let mut size = meta(meta_table, "pool_bytes")?;
        for (_, tx) in rows {
            let k = (&tx.payer, tx.nonce);
            let old = nonces.get(k)?.map(|v| {
                let (h, p) = v.value();
                (*h, p)
            });
            if let Some((hash, price)) = old {
                let replaced = replaces(price, tx.gas_price);
                let loser = if replaced { hash } else { tx.hash };
                let raw = pool
                    .remove(&loser)?
                    .ok_or("missing pending EIP155 transaction")?;
                size = size
                    .checked_sub(raw.value().1.len() as u64)
                    .ok_or("invalid pending bytes")?;
                if !replaced {
                    continue;
                }
            }
            nonces.insert(k, (&tx.hash, tx.gas_price))?;
        }
        meta_table.insert("pool_bytes", size)?;
        Ok(())
    }
    fn write(&self) -> NodeResult<WriteTransaction> {
        let mut w = self.0.begin_write()?;
        w.set_durability(Durability::Immediate)?;
        w.set_two_phase_commit(true);
        Ok(w)
    }
    pub fn for_sync(path: &Path) -> NodeResult<Self> {
        let mut store = Self::open(path, true)?;
        if store.0.begin_read()?.list_tables()?.next().is_none() {
            store.init_genesis()?
        }
        // A previously written database may predate checkpoint validation.
        let read = store.0.begin_read()?;
        let blocks = read.open_table(BLOCKS)?;
        let anchor = blocks.first()?.ok_or("empty ledger")?.0.value();
        let (tip, _) = head(&read)?;
        for cp in crate::network().checkpoints {
            let height = cp.height;
            if (anchor..=tip).contains(&height) {
                let raw = blocks
                    .get(height)?
                    .ok_or("missing network checkpoint block")?;
                let h = crate::read_header(&mut crate::Reader { rest: raw.value() })?;
                if h.height != height {
                    return Err("stored checkpoint height mismatch".into());
                }
                crate::check_header_checkpoint(height, h.hash, h.block_root)?;
            }
        }
        Ok(store)
    }
    pub fn init_genesis(&mut self) -> NodeResult<()> {
        self.init(crate::network().genesis, 0, crate::network().genesis_hash)
    }
    pub fn init(&mut self, raw: &[u8], height: u32, hash: &str) -> NodeResult<()> {
        if crate::network().governance.is_some() && raw != crate::network().genesis {
            return Err("local governance requires its configured genesis anchor".into());
        }
        let block = verify_block(raw)?;
        if block.height != height || display(block.hash) != hash {
            return Err("anchor height or hash mismatch".into());
        }
        let w = self.write()?;
        if w.list_tables()?.next().is_some() {
            let table = w.open_table(BLOCKS)?;
            if table
                .first()?
                .is_some_and(|(h, b)| h.value() == height && b.value() == raw)
            {
                return Ok(());
            }
            return Err("database already has a different anchor".into());
        }
        {
            let mut m = w.open_table(META)?;
            for (k, v) in [
                ("schema", 6),
                ("network", crate::network().id),
                ("revision", 0),
                ("pool_seq", 0),
                ("pool_bytes", 0),
            ] {
                m.insert(k, v)?;
            }
        }
        execution::tables(&w)?;
        if height == 0 && execution::genesis(raw) {
            execution::persist(&w, 0, super::native::block::initial()?)?;
        }
        w.open_table(POOL)?;
        w.open_table(NONCES)?;
        let mut config = w.open_table(CONFIG)?;
        if height == 0 {
            let (h, s) = vbft::anchor_config(raw, raw, hash)?;
            if let Some(state) = stakes::initial(&s)? {
                stakes::write(&w, &serde_json::to_vec(&state)?)?;
            }
            config.insert("initial", (h, s.as_str()))?;
            config.insert("active", (h, s.as_str()))?;
        }
        drop(config);
        Self::insert(&w, &block, raw, &[])?;
        w.commit()?;
        Ok(())
    }
    pub fn tip(&self) -> NodeResult<(u32, String)> {
        let (h, hash) = head(&self.0.begin_read()?)?;
        Ok((h, display(hash)))
    }
    pub fn anchor(&self) -> NodeResult<String> {
        Ok(display(
            *self
                .0
                .begin_read()?
                .open_table(HASHES)?
                .first()?
                .ok_or("empty ledger")?
                .1
                .value(),
        ))
    }
    pub fn context(&self) -> NodeResult<(u32, u32)> {
        let r = self.0.begin_read()?;
        let (h, _) = head(&r)?;
        let blocks = r.open_table(BLOCKS)?;
        let bytes = blocks.get(h)?.ok_or("missing tip")?;
        Ok((
            h,
            u32::from_le_bytes(
                bytes
                    .value()
                    .get(100..104)
                    .ok_or("short header")?
                    .try_into()?,
            ),
        ))
    }
    pub fn enable_vbft(&mut self, raw: &[u8], hash: &str) -> NodeResult<()> {
        let w = self.write()?;
        let blocks = w.open_table(BLOCKS)?;
        if blocks.len()? != 1 {
            return Err("enable VBFT on a fresh anchor".into());
        }
        let (_, b) = blocks.first()?.ok_or("empty ledger")?;
        let (h, s) = vbft::anchor_config(b.value(), raw, hash)?;
        let mut config = w.open_table(CONFIG)?;
        config.insert("initial", (h, s.as_str()))?;
        config.insert("active", (h, s.as_str()))?;
        drop(config);
        drop(b);
        drop(blocks);
        Self::advance_revision(&w)?;
        w.commit()?;
        Ok(())
    }
    fn advance_revision(w: &WriteTransaction) -> NodeResult<()> {
        let mut m = w.open_table(META)?;
        let next = meta(&m, "revision")?
            .checked_add(1)
            .ok_or("revision overflow")?;
        m.insert("revision", next)?;
        Ok(())
    }
    pub(super) fn check_peer_header(&self, height: u32, raw: &[u8]) -> NodeResult<()> {
        let r = self.0.begin_read()?;
        let (tip, _) = head(&r)?;
        if height <= tip {
            return Ok(());
        }
        if tip.checked_add(1) != Some(height) {
            return Err("peer sent unordered block".into());
        }
        let (_, cfg) = active(&r, "active")?.ok_or("missing VBFT committee")?;
        vbft::check_peer_certificate(&cfg, raw)
    }
    pub(super) fn peer_commit_hint(&self, payload: &[u8]) -> NodeResult<Option<(u32, Hash)>> {
        let read = self.0.begin_read()?;
        let next = head(&read)?.0.checked_add(1).ok_or("height overflow")?;
        let (_, cfg) = active(&read, "active")?.ok_or("missing committee")?;
        Ok(vbft::commit_hint(payload, next, &cfg)?.map(|hash| (next, hash)))
    }
    fn parent_config(
        read: &ReadTransaction,
        parent_height: u32,
    ) -> NodeResult<(serde_json::Value, serde_json::Value)> {
        let (initial_height, initial) =
            active(read, "initial")?.ok_or("ledger needs an authenticated VBFT anchor")?;
        let blocks = read.open_table(BLOCKS)?;
        let parent = blocks
            .get(parent_height)?
            .ok_or("parent height outside local ledger")?;
        let payload = |raw: &[u8]| -> NodeResult<serde_json::Value> {
            Ok(serde_json::from_slice(
                crate::read_header(&mut crate::Reader { rest: raw })?.payload,
            )?)
        };
        let previous = payload(parent.value())?;
        let cfg = if !previous["new_chain_config"].is_null() {
            previous["new_chain_config"].clone()
        } else {
            let h = vbft::config_height(&previous)?;
            if h == initial_height {
                serde_json::from_str(&initial)?
            } else {
                if h >= parent_height || h < initial_height {
                    return Err("incorrect parent configuration height".into());
                }
                let block = blocks.get(h)?.ok_or("missing committee configuration")?;
                payload(block.value())?["new_chain_config"].take()
            }
        };
        Ok((previous, cfg))
    }
    fn round_after(read: &ReadTransaction, parent_height: u32) -> NodeResult<vbft::round::Round> {
        let (previous, cfg) = Self::parent_config(read, parent_height)?;
        vbft::round::Round::from_parent(
            parent_height.checked_add(1).ok_or("height overflow")?,
            &previous,
            &cfg,
        )
    }
    pub(super) fn live_context(&self) -> NodeResult<vbft::live::Context> {
        let r = self.0.begin_read()?;
        if (crate::network().governance.is_none() && !r.open_table(INDEX)?.is_empty()?)
            || r.open_table(HASHES)?.first()?.is_none_or(|(height, id)| {
                height.value() != 0 || display(*id.value()) != crate::network().genesis_hash
            })
        {
            return Err("unsupported local validator anchor or transaction history".into());
        }
        let (tip, parent) = head(&r)?;
        let height = tip.checked_add(1).ok_or("height overflow")?;
        let blocks = r.open_table(BLOCKS)?;
        let raw = blocks.get(tip)?.ok_or("missing parent")?;
        let h = crate::read_header(&mut crate::Reader { rest: raw.value() })?;
        let (cfg_height, cfg) = active(&r, "active")?.ok_or("missing committee")?;
        let nodes = r.open_table(proofs::NODES)?;
        if h.hash != parent {
            return Err("invalid parent hash index".into());
        }
        let mut ctx = vbft::live::Context::new(
            height,
            &h,
            cfg_height,
            &cfg,
            || stakes::read(&r),
            |leaf| proofs::candidate_root(&nodes, height, leaf),
        )?;
        if stakes::enabled() {
            ctx.stake_store = Some(self.clone());
        }
        Ok(ctx)
    }
    pub fn next_round(&self) -> NodeResult<serde_json::Value> {
        let read = self.0.begin_read()?;
        Ok(Self::round_after(&read, head(&read)?.0)?.report())
    }
    pub(super) fn certified_commit(
        &self,
        height: u32,
        owner: &[u8],
    ) -> NodeResult<vbft::signer::Commit> {
        let read = self.0.begin_read()?;
        let round = Self::round_after(
            &read,
            height.checked_sub(1).ok_or("genesis has no commit vote")?,
        )?;
        let blocks = read.open_table(BLOCKS)?;
        let block = blocks
            .get(height)?
            .ok_or("commit replay requires a certified local block")?;
        round.commit_decision(block.value(), owner)
    }
    pub fn committee_height(&self) -> NodeResult<Option<u32>> {
        Ok(active(&self.0.begin_read()?, "active")?.map(|v| v.0))
    }
    pub fn append(&mut self, raw: Vec<u8>) -> NodeResult<()> {
        let block = crate::verify_block_body(&raw, crate::BlockUse::Import)?;
        self.commit(Candidate { raw, block })
    }
    pub(super) fn commit(&mut self, candidate: Candidate) -> NodeResult<()> {
        let Candidate { raw, block } = candidate;
        loop {
            let r = self.0.begin_read()?;
            let (tip, hash) = head(&r)?;
            let blocks = r.open_table(BLOCKS)?;
            if block.height <= tip {
                let stored = blocks
                    .get(block.height)?
                    .ok_or("missing block at stored height")?;
                if stored.value() == raw {
                    return Ok(());
                }
                // Honest peers can seal the same header with different quorums.
                // Keep the original certificate and require identical transaction bytes.
                if block.height == 0
                    || r.open_table(HASHES)?
                        .get(block.height)?
                        .is_none_or(|h| h.value() != &block.hash)
                {
                    return Err("conflicting block at stored height".into());
                }
                let (old, old_count) = super::projection::block_transactions(stored.value())?;
                let (new, new_count) = super::projection::block_transactions(&raw)?;
                if old_count != new_count || old.rest != new.rest {
                    return Err("conflicting stored transaction body".into());
                }
                let (_, cfg) = Self::parent_config(&r, block.height - 1)?;
                return vbft::check_certificate(&cfg, &raw);
            }
            if tip.checked_add(1) != Some(block.height) {
                return Err("nonconsecutive block height".into());
            }
            if hash != block.parent {
                return Err("previous block hash mismatch".into());
            }
            let m = r.open_table(META)?;
            let revision = meta(&m, "revision")?;
            if r.open_table(HASHES)?
                .first()?
                .is_some_and(|(h, _)| h.value() == 0)
            {
                proofs::verify_block_root(&r.open_table(proofs::NODES)?, &block)?;
            }
            let mut stake = if block.transactions.is_empty() {
                None
            } else {
                stakes::read(&r)?
            };
            let rotation = match active(&r, "active")? {
                Some((h, cfg)) => {
                    let parent = blocks.get(tip)?.ok_or("missing parent")?;
                    vbft::validate_next(&raw, parent.value(), h, &cfg, &block, stake.as_ref())?
                }
                None if block.governance => {
                    return Err("governance transaction requires a certified block".into())
                }
                None => None,
            };
            let stake_write =
                if let Some(s) = stake.as_mut().filter(|_| !block.transactions.is_empty()) {
                    stakes::execute(s, &block, &raw, rotation.as_deref())?;
                    Some(serde_json::to_vec(s)?)
                } else {
                    None
                };
            let native_writes = execution::prepare(&r, &block, &raw)?;
            let mut expired = Vec::new();
            let transition = block.height.checked_add(1) == Some(crate::network().extra_signers);
            let seq = meta(&m, "pool_seq")?;
            if transition {
                for entry in r.open_table(POOL)?.iter()? {
                    let (id, v) = entry?;
                    if pending_transaction(v.value().1, crate::network().extra_signers).is_err() {
                        expired.push(*id.value());
                    }
                }
            }
            drop(blocks);
            drop(m);
            drop(r);
            let w = self.write()?;
            let m = w.open_table(META)?;
            if meta(&m, "revision")? != revision || (transition && meta(&m, "pool_seq")? != seq) {
                continue;
            }
            drop(m);
            if let Some(changes) = native_writes {
                execution::persist(&w, block.height, changes)?;
            }
            if let Some(bytes) = stake_write {
                stakes::write(&w, &bytes)?;
            }
            if let Some(cfg) = rotation {
                w.open_table(CONFIG)?
                    .insert("active", (block.height, cfg.as_str()))?;
            }
            Self::insert(&w, &block, &raw, &expired)?;
            Self::advance_revision(&w)?;
            #[cfg(test)]
            tests::before_commit();
            w.commit()?;
            #[cfg(test)]
            tests::boundary("after");
            return Ok(());
        }
    }
    fn insert(
        w: &WriteTransaction,
        block: &VerifiedBlock,
        raw: &[u8],
        expired: &[Hash],
    ) -> NodeResult<()> {
        if w.open_table(HEIGHTS)?
            .insert(&block.hash, block.height)?
            .is_some()
            || w.open_table(BLOCKS)?.insert(block.height, raw)?.is_some()
            || w.open_table(HASHES)?
                .insert(block.height, &block.hash)?
                .is_some()
        {
            return Err("duplicate height".into());
        }
        proofs::append(w, block.height, block.root)?;
        let mut index = w.open_table(INDEX)?;
        for (tx, range) in &block.transactions {
            let location = (
                block.height,
                u32::try_from(range.start)?,
                u32::try_from(range.len())?,
            );
            if index.insert(&tx.hash, location)?.is_some() {
                return Err("transaction already confirmed".into());
            }
        }
        let mut pool = w.open_table(POOL)?;
        let mut removed = 0u64;
        let mut nonces = w.open_table(NONCES)?;
        for (tx, _) in &block.transactions {
            if tx.kind != 0xd3 {
                continue;
            }
            // Inclusion consumes every pending nonce up to this one, including competing hashes.
            let mut consumed = Vec::new();
            for entry in nonces.range((&tx.payer, 0)..=(&tx.payer, tx.nonce))? {
                let (k, v) = entry?;
                consumed.push((k.value().1, *v.value().0));
            }
            for (nonce, hash) in consumed {
                nonces.remove((&tx.payer, nonce))?;
                let row = pool
                    .remove(&hash)?
                    .ok_or("missing indexed pending transaction")?;
                removed += row.value().1.len() as u64;
            }
        }
        for id in expired
            .iter()
            .chain(block.transactions.iter().map(|(tx, _)| &tx.hash))
        {
            if let Some(row) = pool.remove(id)? {
                removed += row.value().1.len() as u64;
            }
        }
        if removed > 0 {
            let mut m = w.open_table(META)?;
            let left = meta(&m, "pool_bytes")?
                .checked_sub(removed)
                .ok_or("incorrect pool size")?;
            m.insert("pool_bytes", left)?;
        }
        Ok(())
    }
    pub fn submit(&mut self, raw: &[u8], expected: Option<&str>) -> NodeResult<String> {
        self.submit_with_min_price(raw, expected, 500)
    }
    fn submit_with_min_price(
        &mut self,
        raw: &[u8],
        expected: Option<&str>,
        min_price: u64,
    ) -> NodeResult<String> {
        if raw.len() > 1 << 20 {
            return Err("oversize transaction".into());
        }
        let (tip, _) = self.tip()?;
        let tx = pending_transaction(raw, tip.checked_add(1).ok_or("height overflow")?)?;
        let min_price = if stakes::enabled() {
            self.governance_state()?
                .invoke(super::native::staking::Call::decode(
                    raw,
                    tip.checked_add(1).ok_or("height overflow")?,
                )?)?;
            0
        } else {
            min_price
        };
        let hash = tx.hash;
        let id = display(hash);
        if expected.is_some_and(|s| s != id) {
            return Err("unexpected transaction bytes or hash".into());
        }
        let w = self.write()?;
        if w.open_table(HASHES)?
            .last()?
            .ok_or("empty ledger")?
            .0
            .value()
            != tip
        {
            return Err("tip changed during submission, retry".into());
        }
        if w.open_table(INDEX)?.get(&hash)?.is_some() {
            return Err("already confirmed".into());
        }
        let mut pool = w.open_table(POOL)?;
        if pool.get(&hash)?.is_some() {
            return Ok(id);
        }
        check_pool_fork(tip, tx.kind, tx.witnesses)?;
        check_pool_gas(tx.kind, tx.gas_limit, tx.gas_price, min_price)?;
        let mut m = w.open_table(META)?;
        let mut size = meta(&m, "pool_bytes")?;
        if tx.kind == 0xd3 {
            let mut nonces = w.open_table(NONCES)?;
            if let Some(old) = nonces.insert((&tx.payer, tx.nonce), (&hash, tx.gas_price))? {
                let (old_hash, price) = old.value();
                if !replaces(price, tx.gas_price) {
                    return Err("underpriced same-nonce EIP155 replacement".into());
                }
                let entry = pool
                    .remove(old_hash)?
                    .ok_or("missing indexed pending transaction")?;
                size = size
                    .checked_sub(entry.value().1.len() as u64)
                    .ok_or("invalid pending bytes")?;
            };
        }
        let size = size
            .checked_add(raw.len() as u64)
            .ok_or("pool size overflow")?;
        if pool.len()? >= 4096 || size > 32 << 20 {
            return Err("mempool full".into());
        }
        let seq = meta(&m, "pool_seq")?
            .checked_add(1)
            .ok_or("pool sequence overflow")?;
        pool.insert(&hash, (seq, raw))?;
        m.insert("pool_bytes", size)?;
        m.insert("pool_seq", seq)?;
        drop(m);
        drop(pool);
        w.commit()?;
        Ok(id)
    }
    pub fn pool(&self) -> NodeResult<Vec<String>> {
        let mut entries = Vec::new();
        for row in self.0.begin_read()?.open_table(POOL)?.iter()? {
            let (id, value) = row?;
            entries.push((value.value().0, display(*id.value())));
        }
        entries.sort_by_key(|v| v.0);
        Ok(entries.into_iter().map(|v| v.1).collect())
    }
    pub fn pending(&self, id: &str) -> NodeResult<Option<Vec<u8>>> {
        Ok(self
            .0
            .begin_read()?
            .open_table(POOL)?
            .get(&key(id)?)?
            .map(|v| v.value().1.to_vec()))
    }
    pub fn pending_eip155(&self) -> NodeResult<Vec<Vec<u8>>> {
        let mut txs = Vec::new();
        for row in self.0.begin_read()?.open_table(POOL)?.iter()? {
            let (_, row) = row?;
            let (seq, raw) = row.value();
            if raw.starts_with(&[0, 0xd3]) {
                txs.push((seq, raw.to_vec()))
            }
        }
        txs.sort_by_key(|(seq, _)| *seq);
        Ok(txs.into_iter().map(|(_, raw)| raw).collect())
    }
    pub fn known_tx(&self, id: &str) -> NodeResult<bool> {
        let r = self.0.begin_read()?;
        let id = key(id)?;
        Ok(r.open_table(INDEX)?.get(&id)?.is_some() || r.open_table(POOL)?.get(&id)?.is_some())
    }
    pub fn block_hash(&self, h: u32) -> NodeResult<Option<String>> {
        Ok(self
            .0
            .begin_read()?
            .open_table(HASHES)?
            .get(h)?
            .map(|v| display(*v.value())))
    }
    pub fn block_height(&self, id: &str) -> NodeResult<Option<u32>> {
        Ok(self
            .0
            .begin_read()?
            .open_table(HEIGHTS)?
            .get(&key(id)?)?
            .map(|v| v.value()))
    }
    pub fn tx_height(&self, id: &str) -> NodeResult<Option<u32>> {
        Ok(self
            .0
            .begin_read()?
            .open_table(INDEX)?
            .get(&key(id)?)?
            .map(|v| v.value().0))
    }
    pub(super) fn covered_native_tip(&self) -> NodeResult<Option<u32>> {
        let read = self.0.begin_read()?;
        let height = head(&read)?.0;
        Ok(execution::cursor(&read)?.filter(|h| *h == height))
    }
    pub fn token_balances(
        &self,
        owner: [u8; 20],
        v2: bool,
    ) -> NodeResult<Option<(u32, u128, u128)>> {
        use super::native::token;
        let Some((h, state)) =
            self.native_snapshot([token::account(1, &owner), token::account(2, &owner)])?
        else {
            return Ok(None);
        };
        let (ont, ong) = token::balances(&state, &owner, v2)?;
        Ok(Some((h, ont, ong)))
    }
    pub fn gas_price(&self) -> NodeResult<Option<(u64, u32)>> {
        let read = self.0.begin_read()?;
        let (tip, _) = head(&read)?;
        let blocks = read.open_table(BLOCKS)?;
        for row in blocks.range(tip.saturating_sub(100)..=tip)?.rev() {
            let (h, raw) = row?;
            if let Some(price) = super::projection::average_price(raw.value(), h.value())? {
                return Ok((price != 0).then_some((price, h.value())));
            }
        }
        Ok(None)
    }
    pub fn pool_count(&self) -> NodeResult<u64> {
        Ok(self.0.begin_read()?.open_table(POOL)?.len()?)
    }
    pub(super) fn wire_header(&self, h: u32) -> NodeResult<Option<Vec<u8>>> {
        let read = self.0.begin_read()?;
        let table = read.open_table(BLOCKS)?;
        let Some(raw) = table.get(h)? else {
            return Ok(None);
        };
        let bytes = raw.value();
        let mut r = crate::Reader { rest: bytes };
        super::p2p::wire::header(&mut r)?;
        Ok(Some(bytes[..bytes.len() - r.rest.len()].to_vec()))
    }
    pub fn block(&self, h: u32) -> NodeResult<Option<Vec<u8>>> {
        Ok(self
            .0
            .begin_read()?
            .open_table(BLOCKS)?
            .get(h)?
            .map(|v| v.value().to_vec()))
    }
    pub fn transaction(&self, id: &str) -> NodeResult<Option<Vec<u8>>> {
        Ok(self.transaction_at(id)?.map(|(_, raw)| raw))
    }
    pub fn transaction_at(&self, id: &str) -> NodeResult<Option<(u32, Vec<u8>)>> {
        let r = self.0.begin_read()?;
        let index = r.open_table(INDEX)?;
        let Some(v) = index.get(&key(id)?)? else {
            return Ok(None);
        };
        let (h, start, len) = v.value();
        let blocks = r.open_table(BLOCKS)?;
        let raw = blocks.get(h)?.ok_or("dangling transaction index")?;
        let end = start.checked_add(len).ok_or("invalid offset")?;
        Ok(Some((
            h,
            raw.value()
                .get(start as usize..end as usize)
                .ok_or("invalid transaction index")?
                .to_vec(),
        )))
    }
}

impl Store {
    pub fn status(&self) -> NodeResult<serde_json::Value> {
        let read = self.0.begin_read()?;
        let (height, hash) = head(&read)?;
        Ok(serde_json::json!({"height":height,"hash":display(hash),
            "executed_height":serde_json::Value::Null,"native_state_height":execution::cursor(&read)?,
            "native_write_set_hash":execution::change(&read)?.map(display),
            "anchor_height":read.open_table(HASHES)?.first()?.ok_or("empty ledger")?.0.value(),
            "vbft_config_height":active(&read,"active")?.map(|c|c.0)}))
    }

    // Check the logical contents against the raw blocks in one stable snapshot.
    // Optional NDJSON output uses the same verified ranges as the index checks.
    pub fn inspect(&self, mut output: Option<&mut dyn Write>) -> NodeResult<serde_json::Value> {
        use base64::{engine::general_purpose::STANDARD, Engine};
        let read = self.0.begin_read()?;
        let blocks = read.open_table(BLOCKS)?;
        let hashes = read.open_table(HASHES)?;
        let heights = read.open_table(HEIGHTS)?;
        let nodes = read.open_table(proofs::NODES)?;
        let from_genesis = blocks.first()?.is_some_and(|(h, _)| h.value() == 0);
        let n = blocks.len()?;
        let expected_nodes = if from_genesis {
            2 * n - u64::from(n.count_ones())
        } else {
            0
        };
        if nodes.len()? != expected_nodes {
            return Err("incorrect Merkle index size".into());
        }
        let index = read.open_table(INDEX)?;
        let (tip, tip_hash) = head(&read)?;
        let mut cfg = active(&read, "initial")?;
        let mut stake = match &cfg {
            Some((_, s)) => stakes::initial(s)?,
            None => None,
        };
        let mut parent: Option<(u32, Hash, Vec<u8>)> = None;
        let mut native = execution::Replay::default();
        let mut tx_count = 0u64;
        for entry in blocks.iter()? {
            let (k, b) = entry?;
            let h = k.value();
            let raw = b.value();
            let block = if parent.is_some() {
                crate::verify_block_body(raw, crate::BlockUse::Import)?
            } else {
                verify_block(raw)?
            };
            if from_genesis {
                proofs::check_leaf(&nodes, h, block.root)?;
                proofs::verify_block_root(&nodes, &block)?;
            }
            if heights.get(&block.hash)?.is_none_or(|v| v.value() != h)
                || h != block.height
                || hashes.get(h)?.is_none_or(|v| *v.value() != block.hash)
            {
                return Err(format!("block index mismatch at {h}").into());
            }
            if let Some((previous, hash, bytes)) = parent.as_ref() {
                if previous.checked_add(1) != Some(h) || *hash != block.parent {
                    return Err(format!("broken chain at {h}").into());
                }
                if let Some((ch, c)) = &cfg {
                    let next = vbft::validate_next(raw, bytes, *ch, c, &block, stake.as_ref())?;
                    if let Some(s) = &mut stake {
                        stakes::execute(s, &block, raw, next.as_deref())?;
                    }
                    if let Some(next) = next {
                        cfg = Some((h, next));
                    }
                } else if block.governance {
                    return Err("uncertified governance transaction".into());
                }
            } else if h == 0
                && cfg
                    != Some(vbft::anchor_config(
                        raw,
                        raw,
                        crate::network().genesis_hash,
                    )?)
            {
                return Err("incorrect genesis committee".into());
            }
            let mut ids = Vec::new();
            native.observe(&block, raw)?;
            let mut ranges = Vec::new();
            for (tx, range) in &block.transactions {
                let location = (h, u32::try_from(range.start)?, u32::try_from(range.len())?);
                if index.get(&tx.hash)?.is_none_or(|v| v.value() != location) {
                    return Err(format!("transaction index mismatch at {h}").into());
                }
                if output.is_some() {
                    ids.push(display(tx.hash));
                    ranges.push((range.start, range.len()));
                }
            }
            tx_count += block.transactions.len() as u64;
            if let Some(out) = output.as_mut() {
                let mut row = serde_json::json!({"height":h,"hash":display(block.hash),"raw":STANDARD.encode(raw),"txs":ids,"ranges":ranges});
                if let Some(hash) = native.change_at(h) {
                    row["native_write_set_hash"] = display(hash).into();
                    row["native_receipts"] = serde_json::to_value(native.block_receipts(&block)?)?;
                }
                if h == tip {
                    if let Some((ch, s)) = &cfg {
                        row["ActiveConfig"] = serde_json::from_str(s)?;
                        row["config_height"] = (*ch).into();
                    }
                }
                serde_json::to_writer(&mut **out, &row)?;
                out.write_all(b"\n")?;
            }
            parent = Some((h, block.hash, raw.to_vec()));
        }
        native.check(&read)?;
        if blocks.len()? != heights.len()?
            || blocks.len()? != hashes.len()?
            || tx_count != index.len()?
            || cfg != active(&read, "active")?
            || stake != stakes::read(&read)?
        {
            return Err("ledger counts or active committee mismatch".into());
        }
        let pool = read.open_table(POOL)?;
        let m = read.open_table(META)?;
        let nonces = read.open_table(NONCES)?;
        let mut eips = 0;
        let last_seq = meta(&m, "pool_seq")?;
        let mut seqs = std::collections::HashSet::new();
        let mut size = 0u64;
        for entry in pool.iter()? {
            let (id, v) = entry?;
            let (seq, raw) = v.value();
            let tx = pending_transaction(raw, tip.checked_add(1).ok_or("height overflow")?)?;
            if tx.kind == 0xd3 {
                if nonces
                    .get((&tx.payer, tx.nonce))?
                    .is_none_or(|v| v.value() != (&tx.hash, tx.gas_price))
                {
                    return Err("pending EIP155 index mismatch".into());
                }
                eips += 1;
            }
            if seq == 0
                || seq > last_seq
                || !seqs.insert(seq)
                || index.get(id.value())?.is_some()
                || tx.hash != *id.value()
            {
                return Err("invalid pending transaction".into());
            }
            size += raw.len() as u64;
        }
        if eips != nonces.len()?
            || size != meta(&m, "pool_bytes")?
            || size > 32 << 20
            || pool.len()? > 4096
        {
            return Err("incorrect pool accounting".into());
        }
        Ok(
            serde_json::json!({"height":tip,"hash":display(tip_hash),"blocks":blocks.len()?,"transactions":tx_count,
            "vbft_config_height":cfg.map(|c|c.0),"pending":pool.len()?,"pending_bytes":size}),
        )
    }
}

#[cfg(test)]
mod tests;

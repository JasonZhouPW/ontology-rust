//! The cursor covers a contiguous prefix from a known public genesis.
//! It describes the supported native state only, independently of the header tip.
use super::super::native::block::{execute, initial, Writes};
use super::*;

const ROWS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("executed_native_rows");
const RECEIPTS: TableDefinition<&[u8; 32], &[u8]> =
    TableDefinition::new("executed_native_receipts");
const HEAD_CHANGE: TableDefinition<&str, &[u8; 32]> = TableDefinition::new("native_write_set_tip");
const CURSOR: &str = "native_state_height";

pub(super) fn genesis(raw: &[u8]) -> bool {
    matches!(crate::network().name, "mainnet" | "polaris") && raw == crate::network().genesis
}
pub(super) fn cursor(r: &ReadTransaction) -> NodeResult<Option<u32>> {
    Ok(r.open_table(META)?
        .get(CURSOR)?
        .map(|x| u32::try_from(x.value()))
        .transpose()?)
}
pub(super) fn prepare(
    r: &ReadTransaction,
    block: &VerifiedBlock,
    raw: &[u8],
) -> NodeResult<Option<Writes>> {
    if cursor(r)? != block.height.checked_sub(1) {
        return Ok(None);
    }
    let rows = r.open_table(ROWS)?;
    execute(block, raw, |k| Ok(rows.get(k)?.map(|v| v.value().to_vec())))
}
pub(super) fn tables(w: &WriteTransaction) -> NodeResult<()> {
    w.open_table(ROWS)?;
    w.open_table(RECEIPTS)?;
    w.open_table(HEAD_CHANGE)?;
    Ok(())
}
pub(super) fn check_tip(r: &ReadTransaction, tip: u32) -> NodeResult<()> {
    r.open_table(ROWS)?;
    r.open_table(RECEIPTS)?;
    let h = cursor(r)?;
    if h.is_some_and(|h| h > tip) || change(r)?.is_some() != h.is_some_and(|h| h > 0) {
        return Err("inconsistent native state tip".into());
    }
    Ok(())
}
pub(super) fn change(r: &ReadTransaction) -> NodeResult<Option<Hash>> {
    let t = r.open_table(HEAD_CHANGE)?;
    let v = t.get(CURSOR)?;
    Ok(v.map(|x| *x.value()))
}
pub(super) fn persist(w: &WriteTransaction, height: u32, writes: Writes) -> NodeResult<()> {
    let hash = (height != 0).then(|| writes.change_hash());

    if let Some(hash) = hash {
        w.open_table(HEAD_CHANGE)?.insert(CURSOR, &hash)?;
    }
    let mut rows = w.open_table(ROWS)?;
    for (k, v) in writes.rows {
        if v.is_empty() {
            rows.remove(k.as_slice())?;
        } else {
            rows.insert(k.as_slice(), v.as_slice())?;
        }
    }
    let mut receipts = w.open_table(RECEIPTS)?;
    for (tx, r) in writes.receipts {
        receipts.insert(&tx, serde_json::to_vec(&r)?.as_slice())?;
    }
    w.open_table(META)?.insert(CURSOR, u64::from(height))?;
    Ok(())
}
#[derive(Default)]
pub(super) struct Replay {
    height: Option<u32>,
    writes: Writes,
    change: Option<Hash>,
}
impl Replay {
    pub(super) fn change_at(&self, h: u32) -> Option<Hash> {
        self.change.filter(|_| self.height == Some(h))
    }
    pub(super) fn block_receipts(
        &self,
        block: &VerifiedBlock,
    ) -> NodeResult<Vec<&serde_json::Value>> {
        block
            .transactions
            .iter()
            .map(|(tx, _)| {
                self.writes
                    .receipts
                    .get(&tx.hash)
                    .ok_or_else(|| "missing replayed receipt".into())
            })
            .collect()
    }
    pub(super) fn observe(&mut self, block: &VerifiedBlock, raw: &[u8]) -> NodeResult<()> {
        if block.height == 0 && genesis(raw) {
            self.writes = initial()?;
            self.height = Some(0);
        } else if self.height.is_some() && self.height == block.height.checked_sub(1) {
            if let Some(delta) = execute(block, raw, |k| Ok(self.writes.rows.get(k).cloned()))? {
                self.change = Some(delta.change_hash());
                for (k, v) in delta.rows {
                    if v.is_empty() {
                        self.writes.rows.remove(&k);
                    } else {
                        self.writes.rows.insert(k, v);
                    }
                }
                self.writes.receipts.extend(delta.receipts);
                self.height = Some(block.height);
            }
        }
        Ok(())
    }
    pub(super) fn check(&self, r: &ReadTransaction) -> NodeResult<()> {
        let rows = r.open_table(ROWS)?;
        let receipts = r.open_table(RECEIPTS)?;
        if change(r)? != self.change
            || cursor(r)? != self.height
            || rows.len()? != self.writes.rows.len() as u64
            || receipts.len()? != self.writes.receipts.len() as u64
        {
            return Err("native execution cursor or counts differ from replay".into());
        }
        for (k, v) in &self.writes.rows {
            if rows
                .get(k.as_slice())?
                .is_none_or(|b| b.value() != v.as_slice())
            {
                return Err("native storage differs from replay".into());
            }
        }
        for (tx, receipt) in &self.writes.receipts {
            let bytes = serde_json::to_vec(receipt)?;
            if receipts
                .get(tx)?
                .is_none_or(|b| b.value() != bytes.as_slice())
            {
                return Err("native receipt differs from replay".into());
            }
        }
        Ok(())
    }
}
pub(super) fn upgrade(w: &WriteTransaction) -> NodeResult<()> {
    tables(w)?;
    let blocks = w.open_table(BLOCKS)?;
    let mut previous: Option<u32> = None;
    for row in blocks.iter()? {
        let (h, b) = row?;
        let h = h.value();
        let delta = if h == 0 && genesis(b.value()) {
            initial()?
        } else if previous.is_some() && previous == h.checked_sub(1) {
            let block = crate::verify_block_body(b.value(), crate::BlockUse::Import)?;
            if block.height != h {
                return Err("stored block height mismatch during migration".into());
            }
            let rows = w.open_table(ROWS)?;
            let Some(delta) = execute(&block, b.value(), |k| {
                Ok(rows.get(k)?.map(|v| v.value().to_vec()))
            })?
            else {
                break;
            };
            delta
        } else {
            break;
        };
        persist(w, h, delta)?;
        previous = Some(h);
    }
    Ok(())
}

impl Store {
    pub(in crate::node) fn native_snapshot(
        &self,
        keys: impl IntoIterator<Item = Vec<u8>>,
    ) -> NodeResult<Option<(u32, super::super::native::Storage)>> {
        let r = self.0.begin_read()?;
        let height = head(&r)?.0;
        if cursor(&r)? != Some(height) {
            return Ok(None);
        }
        let rows = r.open_table(ROWS)?;
        let mut state = super::super::native::Storage::new();
        for k in keys {
            if let Some(v) = rows.get(k.as_slice())? {
                state.insert(k, v.value().to_vec());
            }
        }
        Ok(Some((height, state)))
    }

    pub(in crate::node) fn native_storage(
        &self,
        contract: [u8; 20],
        key: &[u8],
    ) -> NodeResult<Option<Option<Vec<u8>>>> {
        let r = self.0.begin_read()?;
        if cursor(&r)? != Some(head(&r)?.0) {
            return Ok(None);
        }
        let mut full = contract.to_vec();
        full.extend(key);
        let rows = r.open_table(ROWS)?;
        let item = rows.get(full.as_slice())?;
        Ok(Some(
            item.map(|v| super::super::native::storage_value(v.value()).map(Vec::from))
                .transpose()?,
        ))
    }
    pub(in crate::node) fn receipts_at(
        &self,
        h: u32,
    ) -> NodeResult<Option<Vec<serde_json::Value>>> {
        let r = self.0.begin_read()?;
        if h == 0 || cursor(&r)?.is_none_or(|last| h > last) {
            return Ok(None);
        }
        let blocks = r.open_table(BLOCKS)?;
        let block = blocks.get(h)?.ok_or("missing executed block")?;
        let (mut body, count) = super::super::projection::block_transactions(block.value())?;
        let receipts = r.open_table(RECEIPTS)?;
        let mut out = Vec::new();
        for _ in 0..count {
            let crate::ParsedTx::Native { tx, .. } = crate::parse_transaction(&mut body, h)? else {
                return Err("unexpected transaction in native receipt index".into());
            };
            let row = receipts.get(&tx.hash)?.ok_or("missing native receipt")?;
            out.push(serde_json::from_slice(row.value())?);
        }
        Ok(Some(out))
    }
    pub(in crate::node) fn native_receipt(
        &self,
        id: &str,
    ) -> NodeResult<Option<serde_json::Value>> {
        let r = self.0.begin_read()?;
        let rows = r.open_table(RECEIPTS)?;
        let row = rows.get(&key(id)?)?;
        Ok(row.map(|v| serde_json::from_slice(v.value())).transpose()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v5_upgrade_recovers_native_state_and_inspect_detects_lost_rows() {
        let path =
            std::env::temp_dir().join(format!("ont-native-migration-{}", std::process::id()));
        let mut db = Store::for_sync(&path).unwrap();
        let one = include_bytes!("../../../testdata/00000001.bin");
        db.append(one.to_vec()).unwrap();
        let expected = db.status().unwrap();
        let w = db.write().unwrap();
        w.delete_table(ROWS).unwrap();
        w.delete_table(RECEIPTS).unwrap();
        w.delete_table(HEAD_CHANGE).unwrap();
        let mut meta = w.open_table(META).unwrap();
        meta.remove(CURSOR).unwrap();
        meta.insert("schema", 5).unwrap();
        drop(meta);
        w.commit().unwrap();
        drop(db);
        let db = Store::open(&path, false).unwrap();
        assert_eq!(db.status().unwrap(), expected);
        db.inspect(None).unwrap();
        let w = db.write().unwrap();
        let mut rows = w.open_table(ROWS).unwrap();
        rows.pop_first().unwrap();
        drop(rows);
        w.commit().unwrap();
        assert!(db.inspect(None).is_err());
        drop(db);
        std::fs::remove_file(path).unwrap();
    }
}

use super::*;
use crate::node::native::staking::{Call, State};

const GOVERNANCE: TableDefinition<&str, &[u8]> = TableDefinition::new("private_governance");

pub(super) fn enabled() -> bool {
    crate::network()
        .governance
        .as_ref()
        .is_some_and(|p| p.dynamic())
}
pub(super) fn initial(config: &str) -> NodeResult<Option<State>> {
    match &crate::network().governance {
        Some(pool) => pool.genesis_state(&serde_json::from_str(config)?),
        None => Ok(None),
    }
}
pub(super) fn read(r: &ReadTransaction) -> NodeResult<Option<State>> {
    if !enabled() {
        return Ok(None);
    }
    let t = r.open_table(GOVERNANCE)?;
    let v = t
        .get("stake")?
        .ok_or("missing committed governance state")?;
    Ok(Some(serde_json::from_slice(v.value())?))
}
pub(super) fn write(w: &WriteTransaction, raw: &[u8]) -> NodeResult<()> {
    w.open_table(GOVERNANCE)?.insert("stake", raw)?;
    Ok(())
}
pub(super) fn execute(
    state: &mut State,
    block: &VerifiedBlock,
    raw: &[u8],
    rotation: Option<&str>,
) -> NodeResult<()> {
    if let Some(cfg) = rotation {
        state.commit_dpos(
            &serde_json::from_str(cfg)?,
            block.height,
            block.transactions[0].0.hash,
        )?;
    } else if let Some((_, range)) = block.transactions.first() {
        state.invoke(Call::decode(&raw[range.clone()], block.height)?)?;
    }
    Ok(())
}

impl Store {
    pub fn governance_state(&self) -> NodeResult<State> {
        read(&self.0.begin_read()?)?.ok_or("local staking is not enabled".into())
    }
    fn stake_parent(&self, height: u32, parent: Hash) -> NodeResult<ReadTransaction> {
        let r = self.0.begin_read()?;
        if head(&r)? != (height.checked_sub(1).ok_or("missing parent")?, parent) {
            return Err("stake proposal parent changed".into());
        }
        Ok(r)
    }
    pub(in crate::node) fn stake_roots(
        &self,
        raw: &[u8],
        height: u32,
        parent: Hash,
    ) -> NodeResult<(Hash, Hash)> {
        let r = self.stake_parent(height, parent)?;
        let mut reader = crate::Reader { rest: raw };
        let tx = crate::transaction(&mut reader, height)?;
        if !reader.rest.is_empty() || r.open_table(INDEX)?.get(&tx.hash)?.is_some() {
            return Err("trailing or confirmed stake transaction".into());
        }
        let call = Call::decode(raw, height)?;
        read(&r)?.ok_or("missing stake state")?.invoke(call)?;
        Ok((
            tx.hash,
            proofs::candidate_root(&r.open_table(proofs::NODES)?, height, tx.hash)?,
        ))
    }
    pub(in crate::node) fn propose_stake(
        &self,
        height: u32,
        parent: Hash,
    ) -> NodeResult<Option<Vec<u8>>> {
        let r = self.stake_parent(height, parent)?;
        let pool = r.open_table(POOL)?;
        if pool.is_empty()? {
            return Ok(None);
        }
        let mut state = read(&r)?.ok_or("missing stake state")?;
        for row in pool.iter()? {
            let (_, v) = row?;
            let raw = v.value().1;
            if Call::decode(raw, height)
                .and_then(|call| state.invoke(call))
                .is_ok()
            {
                return Ok(Some(raw.to_vec()));
            }
        }
        Ok(None)
    }
}

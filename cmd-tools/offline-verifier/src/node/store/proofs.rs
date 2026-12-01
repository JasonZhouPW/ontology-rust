// Complete aligned subtrees of the Go compact Merkle tree. Level zero is
// the transaction root in a block header, including the all-zero empty root.
use super::*;
use sha2::{Digest, Sha256};
pub(super) const NODES: TableDefinition<(u32, u32), &[u8; 32]> =
    TableDefinition::new("block_merkle_nodes");

fn join(left: &Hash, right: &Hash) -> Hash {
    Sha256::new()
        .chain_update([1])
        .chain_update(left)
        .chain_update(right)
        .finalize()
        .into()
}

// Fold the candidate leaf into the compact tree for the preceding heights.
// A non-genesis anchor has no trusted prefix and cannot use this check.
pub(super) fn verify_block_root(
    nodes: &impl ReadableTable<(u32, u32), &'static [u8; 32]>,
    block: &VerifiedBlock,
) -> NodeResult<()> {
    if block.height == 0 {
        return Ok(());
    }
    if candidate_root(nodes, block.height, block.root)? != block.block_root {
        return Err(format!("block root mismatch at height {}", block.height).into());
    }
    Ok(())
}

pub(super) fn candidate_root(
    nodes: &impl ReadableTable<(u32, u32), &'static [u8; 32]>,
    mut start: u32,
    mut root: Hash,
) -> NodeResult<Hash> {
    while start != 0 {
        let level = start.trailing_zeros();
        start &= start - 1;
        let left = nodes
            .get((start, level))?
            .ok_or("missing block-root prefix")?;
        root = join(left.value(), &root);
    }
    Ok(root)
}
pub(super) fn append(w: &WriteTransaction, height: u32, mut root: Hash) -> NodeResult<()> {
    let mut nodes = w.open_table(NODES)?;
    if height != 0 && nodes.is_empty()? {
        return Ok(());
    } // checkpoint lacks the genesis prefix
    let mut start = height;
    for level in 0..=32 {
        if nodes.insert((start, level), &root)?.is_some() {
            return Err("duplicate Merkle subtree".into());
        }
        if level == 32 || (start >> level) & 1 == 0 {
            break;
        }
        start -= 1 << level;
        let left = nodes.get((start, level))?.ok_or("missing Merkle subtree")?;
        root = join(left.value(), &root);
    }
    Ok(())
}
pub(super) fn check_leaf(
    nodes: &impl ReadableTable<(u32, u32), &'static [u8; 32]>,
    height: u32,
    mut root: Hash,
) -> NodeResult<()> {
    let mut start = height;
    for level in 0..=32 {
        if nodes
            .get((start, level))?
            .is_none_or(|v| v.value() != &root)
        {
            return Err(format!("invalid Merkle index at height {height} level {level}").into());
        }
        if level == 32 || (start >> level) & 1 == 0 {
            break;
        }
        start -= 1 << level;
        let left = nodes
            .get((start, level))?
            .ok_or("missing left Merkle subtree")?;
        root = join(left.value(), &root);
    }
    Ok(())
}

fn subtree(
    nodes: &impl ReadableTable<(u32, u32), &'static [u8; 32]>,
    start: u64,
    n: u64,
) -> NodeResult<Hash> {
    if n.is_power_of_two() {
        return Ok(*nodes
            .get((start as u32, n.ilog2()))?
            .ok_or("missing Merkle subtree")?
            .value());
    }
    let k = 1 << n.ilog2();
    Ok(join(
        &subtree(nodes, start, k)?,
        &subtree(nodes, start + k, n - k)?,
    ))
}
impl Store {
    pub fn proof(&self, id: &str) -> NodeResult<Option<serde_json::Value>> {
        let r = self.0.begin_read()?;
        let index = r.open_table(INDEX)?;
        let Some(entry) = index.get(&key(id)?)? else {
            return Ok(None);
        };
        let height = entry.value().0;
        let (tip, _) = head(&r)?;
        let nodes = r.open_table(NODES)?;
        let leaf = subtree(&nodes, u64::from(height), 1)?;
        let blocks = r.open_table(BLOCKS)?;
        let raw = blocks.get(tip)?.ok_or("missing tip")?;
        let header = crate::read_header(&mut crate::Reader { rest: raw.value() })?;
        let (mut start, mut n) = (0u64, u64::from(tip) + 1);
        let mut path = Vec::new();
        while n > 1 {
            let k = 1 << (n - 1).ilog2();
            let left = u64::from(height) < start + k;
            let sibling = if left {
                subtree(&nodes, start + k, n - k)?
            } else {
                subtree(&nodes, start, k)?
            };
            path.push((left, sibling));
            if left {
                n = k
            } else {
                start += k;
                n -= k
            }
        }
        path.reverse();
        let mut root = leaf;
        for (left, sibling) in &path {
            root = if *left {
                join(&root, sibling)
            } else {
                join(sibling, &root)
            }
        }
        // The pinned genesis header predates the block-root commitment.
        if tip != 0 && root != header.block_root {
            return Err("proof does not match tip commitment".into());
        }
        let hashes: Vec<_> = path.into_iter().map(|(_, h)| display(h)).collect();
        Ok(Some(
            serde_json::json!({"Type":"MerkleProof","TransactionsRoot":display(leaf),"BlockHeight":height,
            "CurBlockRoot":display(header.block_root),"CurBlockHeight":tip,"TargetHashes":if hashes.is_empty(){serde_json::Value::Null}else{serde_json::json!(hashes)}}),
        ))
    }
}

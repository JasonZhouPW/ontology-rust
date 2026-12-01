//! Execute the fixed Go NeoVM builder form with its verified transaction witness.
//! Unhandled code stops state coverage without rejecting a certified block.
use super::*;
use crate::{Hash, ParsedTx, VerifiedBlock};

#[derive(Default)]
pub(in crate::node) struct Writes {
    pub rows: BTreeMap<Vec<u8>, Vec<u8>>,
    pub receipts: BTreeMap<Hash, Value>,
}

impl Writes {
    pub(in crate::node) fn change_hash(&self) -> Hash {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for (key, value) in &self.rows {
            digest.update([0x05]); // Go ST_STORAGE physical key prefix.
            digest.update(key);
            digest.update(value);
        }
        digest.finalize().into()
    }
}

pub(in crate::node) fn initial() -> NodeResult<Writes> {
    Ok(Writes {
        rows: genesis_snapshot()?.clone(),
        ..Writes::default()
    })
}

// The NeoVM builder emits a literal struct with APPEND after each field.
// Restrict PACKs to short byte lists with a small integer count, so each
// accepted script stays within the verified execution and gas envelope.
struct LiteralCall<'a> {
    target: Address,
    method: &'a str,
    args: Vec<u8>,
}
fn literal_struct(r: &mut Reader, depth: u8) -> Option<Vec<u8>> {
    if depth > 2 || r.take(3).ok()? != [0, 0xc6, 0x6b] {
        return None;
    }
    let mut args = Vec::new();
    while r.rest.first() != Some(&0x6c) {
        let mut values = Vec::new();
        loop {
            let value = if r.rest.starts_with(&[0, 0xc6, 0x6b]) {
                literal_struct(r, depth + 1)?
            } else if r.rest.first().is_some_and(|v| (1..=75).contains(v)) {
                let mut value = Vec::new();
                varbytes(&mut value, crate::witness::push(r).ok()?);
                value
            } else {
                break;
            };
            values.push(value);
            if values.len() > 16 {
                return None;
            }
        }
        if r.rest.first().is_some_and(|v| (0x51..=0x60).contains(v)) {
            let count = r.byte().ok()? - 0x50;
            varbytes(&mut args, &[count]);
            if r.rest.first() == Some(&0xc1) {
                r.byte().ok()?;
                if usize::from(count) != values.len() {
                    return None;
                }
                for v in values.into_iter().rev() {
                    args.extend(v);
                }
            } else if !values.is_empty() {
                return None;
            }
        } else if values.len() == 1 {
            args.extend(values.pop()?);
        } else {
            return None;
        }
        if r.take(3).ok()? != [0x6a, 0x7c, 0xc8] {
            return None;
        }
    }
    r.byte().ok()?;
    Some(args)
}
fn literal_call(raw: &[u8], h: u32) -> Option<LiteralCall<'_>> {
    let ParsedTx::Native { payload, .. } =
        crate::parse_transaction(&mut Reader { rest: raw }, h).ok()?
    else {
        return None;
    };
    let code = Reader { rest: payload }.blob().ok()?;
    if code.len() > 1024 {
        return None;
    }
    let mut r = Reader { rest: code };
    let args = literal_struct(&mut r, 0)?;
    let method = std::str::from_utf8(crate::witness::push(&mut r).ok()?).ok()?;
    let target = crate::witness::push(&mut r).ok()?.try_into().ok()?;
    (r.rest == b"\x00\x68\x16Ontology.Native.Invoke").then_some(LiteralCall {
        target,
        method,
        args,
    })
}

pub(in crate::node) fn execute(
    block: &VerifiedBlock,
    raw: &[u8],
    mut lookup: impl FnMut(&[u8]) -> NodeResult<Option<Vec<u8>>>,
) -> NodeResult<Option<Writes>> {
    let mut writes = Writes::default();
    if block.transactions.is_empty() {
        return Ok(Some(writes));
    }
    let header = crate::read_header(&mut Reader { rest: raw })?;
    let mut ctx = query_context(block.height, header.timestamp);
    ctx.preexec = false;
    for (index, (tx, range)) in block.transactions.iter().enumerate() {
        if tx.kind != 0xd1
            || tx.witnesses != 1
            || tx.gas_price != 0
            || tx.gas_limit < 20_000
            || block.height >= ctx.network.new_ontid
        {
            return Ok(None);
        }
        let Some(call) = literal_call(&raw[range.clone()], block.height) else {
            return Ok(None);
        };
        let mut args = Reader { rest: &call.args };
        ctx.witnesses.clear();
        ctx.witnesses.insert(tx.payer);
        let mut load = |k: &[u8]| match writes.rows.get(k) {
            Some(v) => Ok((!v.is_empty()).then(|| v.clone())),
            None => lookup(k),
        };
        match (call.target, call.method) {
            (target, "regIDWithPublicKey") if target == address(3) => {
                let (Ok(did), Ok(pk)) = (args.blob(), args.blob()) else {
                    return Ok(None);
                };
                if !args.rest.is_empty()
                    || did.len() != 42
                    || crate::public_key(pk).is_err()
                    || load(&key(3, &[&[did.len() as u8], did]))?.is_some()
                {
                    return Ok(None);
                }
                if invoke(&mut writes.rows, &mut ctx, 3, call.method, &call.args).is_err() {
                    return Ok(None);
                }
            }
            (target, "assignFuncsToRole" | "assignOntIDsToRole") if target == address(6) => {
                let Ok(assignment) = auth::Assignment::decode(call.method, &mut args) else {
                    return Ok(None);
                };
                if !args.rest.is_empty() {
                    return Ok(None);
                }
                let mut state = Storage::new();
                let Ok(keys) = assignment.inputs() else {
                    return Ok(None);
                };
                for k in keys {
                    if let Some(v) = load(&k)? {
                        state.insert(k, v);
                    }
                }
                let Ok((_, delta)) = assignment.apply(&state, &mut ctx) else {
                    return Ok(None);
                };
                writes.rows.extend(delta);
            }
            (target, "transfer" | "transferFrom") if [address(1), address(2)].contains(&target) => {
                let id = target[19];
                let Ok(keys) = token::transfer_keys(id, call.method, &call.args) else {
                    return Ok(None);
                };
                let mut state = Storage::new();
                for k in keys {
                    if let Some(v) = load(&k)? {
                        state.insert(k, v);
                    }
                }
                let Ok(delta) =
                    token::transfer_changes(state, &mut ctx, id, call.method, &call.args)
                else {
                    return Ok(None);
                };
                writes.rows.extend(delta);
            }
            _ => return Ok(None),
        }
        let mut notify = std::mem::take(&mut ctx.events);
        for event in &mut notify {
            event["IsEvm"] = false.into();
        }
        writes.receipts.insert(
            tx.hash,
            json!({
                "TxHash":crate::display(tx.hash),"State":1,"GasConsumed":0,"Notify":if notify.is_empty() { Value::Null } else { Value::Array(notify) },
                "GasStepUsed":0,"TxIndex":index,"CreatedContract":hex::encode([0;20])
            }),
        );
    }
    Ok(Some(writes))
}

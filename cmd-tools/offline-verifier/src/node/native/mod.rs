mod auth;
pub(in crate::node) mod block;
mod header_sync;
mod identity;
mod registry;
mod services;
pub(crate) mod staking;
pub(in crate::node) mod token;

use super::NodeResult;
use crate::{network, Reader};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};

type Address = [u8; 20];
pub(in crate::node) type Storage = BTreeMap<Vec<u8>, Vec<u8>>;
pub(super) fn address(id: u8) -> Address {
    let mut a = [0; 20];
    a[19] = id;
    a
}
pub(super) fn parse_address(s: &str) -> NodeResult<Address> {
    Ok(hex::decode(s)?
        .try_into()
        .map_err(|_| "expected 20-byte wire address")?)
}
fn id(a: Address) -> NodeResult<u8> {
    if a[..19] != [0; 19] || !registry::CONTRACTS.iter().any(|(v, _)| *v == a[19]) {
        return Err("unknown native contract".into());
    }
    Ok(a[19])
}
fn key(id: u8, parts: &[&[u8]]) -> Vec<u8> {
    let mut k = address(id).to_vec();
    for p in parts {
        k.extend_from_slice(p)
    }
    k
}
pub(in crate::node) fn varbytes(out: &mut Vec<u8>, v: &[u8]) {
    let n = v.len();
    match n {
        0..=252 => out.push(n as u8),
        253..=65535 => {
            out.push(253);
            out.extend((n as u16).to_le_bytes())
        }
        _ => {
            out.push(254);
            out.extend((n as u32).to_le_bytes())
        }
    }
    out.extend(v)
}
fn neo(n: u128) -> Vec<u8> {
    let mut b = n.to_le_bytes().to_vec();
    while b.last() == Some(&0) {
        b.pop();
    }
    if b.last().is_some_and(|v| v & 128 != 0) {
        b.push(0)
    }
    b
}
fn magnitude(v: &[u8]) -> NodeResult<&[u8]> {
    if v.last().is_some_and(|x| x & 128 != 0) {
        return Err("negative native amount".into());
    }
    Ok(&v[..v.iter().rposition(|b| *b != 0).map_or(0, |i| i + 1)])
}
fn unsigned(v: &[u8]) -> NodeResult<u128> {
    let v = magnitude(v)?;
    let mut b = [0; 16];
    b.get_mut(..v.len())
        .ok_or("native integer exceeds u128")?
        .copy_from_slice(v);
    Ok(u128::from_le_bytes(b))
}
fn number(r: &mut Reader) -> NodeResult<u64> {
    Ok(unsigned(r.blob()?)?.try_into()?)
}
fn read_addr(r: &mut Reader) -> NodeResult<Address> {
    Ok(r.blob()?.try_into()?)
}
fn item(version: u8, value: &[u8]) -> Vec<u8> {
    let mut v = vec![version];
    varbytes(&mut v, value);
    v
}
fn value(raw: &[u8]) -> NodeResult<(u8, &[u8])> {
    let mut r = Reader { rest: raw };
    let ver = r.byte()?;
    Ok((ver, r.blob()?))
}
pub(in crate::node) fn storage_value(raw: &[u8]) -> NodeResult<&[u8]> {
    Ok(value(raw)?.1)
}
fn stored<'a>(s: &'a Storage, key: &[u8]) -> NodeResult<Option<&'a [u8]>> {
    s.get(key).map(|v| value(v).map(|(_, b)| b)).transpose()
}

struct Context<'a> {
    network: &'a crate::network::Network,
    height: u32,
    time: u32,
    preexec: bool,
    witnesses: BTreeSet<Address>,
    caller: Option<Address>,
    events: Vec<Value>,
    gas: Option<u64>,
    destroyed: BTreeMap<String, u32>,
    tx_hash: Option<[u8; 32]>,
    cross_hashes: Vec<String>,
}
impl Context<'_> {
    fn witness(&self, a: &Address) -> bool {
        self.witnesses.contains(a) || self.caller.as_ref() == Some(a)
    }
    fn require(&self, a: &Address) -> NodeResult<()> {
        if self.witness(a) {
            Ok(())
        } else {
            Err("witness check failed".into())
        }
    }
    fn notify(&mut self, id: u8, states: Value) {
        let mut hash = address(id);
        hash.reverse();
        self.events
            .push(json!({"ContractAddress":hex::encode(hash),"States":states}))
    }
}
fn require_operator(s: &Storage, c: &Context) -> NodeResult<()> {
    let raw = stored(s, &key(4, &[b"operator"]))?.ok_or("missing operator")?;
    c.require(&read_addr(&mut Reader { rest: raw })?)
}
pub fn methods(h: u32, preexec: bool) -> Value {
    let mut result = serde_json::Map::new();
    for &(id, _) in registry::CONTRACTS {
        result.insert(
            hex::encode(address(id)),
            json!(registry::methods(id, network(), h, preexec)),
        );
    }
    Value::Object(result)
}
fn invoke(
    s: &mut Storage,
    c: &mut Context,
    id: u8,
    method: &str,
    input: &[u8],
) -> NodeResult<Vec<u8>> {
    if !registry::methods(id, c.network, c.height, c.preexec).contains(&method) {
        return Err("native method unavailable at this height".into());
    }
    let mut r = Reader { rest: input };
    match id {
        3 if matches!(method, "regIDWithPublicKey" | "getKeyState" | "addProof") => {
            identity::invoke(s, c, method, &mut r)
        }
        6 if matches!(method, "assignFuncsToRole" | "assignOntIDsToRole") => {
            let assignment = auth::Assignment::decode(method, &mut r)?;
            let (answer, delta) = assignment.apply(s, c)?;
            s.extend(delta);
            Ok(vec![u8::from(answer)])
        }
        8 => header_sync::invoke(s, c, method, &mut r),
        1 | 2 => token::invoke(s, c, id, method, &mut r),
        _ => services::invoke(s, c, id, method, &mut r),
    }
}
/// A batch uses one isolated native storage image. Nothing is published on error.
/// Only the local replay interface accepts explicit input state and witness context.
pub fn replay(input: &[u8]) -> NodeResult<Value> {
    let j: Value = serde_json::from_slice(input)?;
    let height = u32::try_from(j["height"].as_u64().ok_or("expected height")?)?;
    let time = u32::try_from(j["timestamp"].as_u64().ok_or("expected timestamp")?)?;
    let mut storage = Storage::new();
    for (k, v) in j["storage"]
        .as_object()
        .ok_or("expected complete storage map")?
    {
        let raw = hex::decode(v.as_str().ok_or("expected raw StorageItem hex")?)?;
        value(&raw)?;
        storage.insert(hex::decode(k)?, raw);
    }
    let mut ctx = Context {
        network: network(),
        height,
        time,
        preexec: j
            .get("preexec")
            .map(|v| v.as_bool().ok_or("expected preexec boolean"))
            .transpose()?
            .unwrap_or(false),
        gas: j
            .get("gas")
            .map(|v| v.as_u64().ok_or("expected gas budget"))
            .transpose()?,
        destroyed: BTreeMap::new(),
        tx_hash: j
            .get("tx_hash")
            .map(|v| -> NodeResult<[u8; 32]> {
                Ok(hex::decode(v.as_str().ok_or("expected wire tx hash")?)?
                    .try_into()
                    .map_err(|_| "expected 32-byte tx hash")?)
            })
            .transpose()?,
        cross_hashes: Vec::new(),
        witnesses: BTreeSet::new(),
        caller: None,
        events: Vec::new(),
    };
    if let Some(entries) = j.get("destroyed") {
        for (k, v) in entries
            .as_object()
            .ok_or("expected destroyed contract map")?
        {
            ctx.destroyed.insert(
                hex::encode(parse_address(k)?),
                v.as_u64().ok_or("expected height")?.try_into()?,
            );
        }
    }
    for v in j["witnesses"].as_array().ok_or("expected witnesses")? {
        ctx.witnesses.insert(parse_address(
            v.as_str().ok_or("expected witness address")?,
        )?);
    }
    let mut results = Vec::new();
    for call in j["calls"].as_array().ok_or("expected calls")? {
        ctx.caller = call
            .get("caller")
            .map(|v| parse_address(v.as_str().ok_or("expected caller address")?))
            .transpose()?;
        let contract = id(parse_address(
            call["contract"]
                .as_str()
                .ok_or("expected contract address")?,
        )?)?;
        let method = call["method"].as_str().ok_or("expected method")?;
        let args = hex::decode(call["args"].as_str().ok_or("expected args hex")?)?;
        results.push(hex::encode(invoke(
            &mut storage,
            &mut ctx,
            contract,
            method,
            &args,
        )?));
    }
    let rows: BTreeMap<_, _> = storage
        .into_iter()
        .map(|(k, v)| (hex::encode(k), hex::encode(v)))
        .collect();
    Ok(
        json!({"results":results,"storage":rows,"notifications":ctx.events,"cross_hashes":ctx.cross_hashes,"destroyed":ctx.destroyed,"gas_left":ctx.gas}),
    )
}

fn query_context(height: u32, time: u32) -> Context<'static> {
    Context {
        network: network(),
        height,
        time,
        preexec: true,
        witnesses: BTreeSet::new(),
        caller: None,
        destroyed: BTreeMap::new(),
        gas: None,
        tx_hash: None,
        events: Vec::new(),
        cross_hashes: Vec::new(),
    }
}

fn genesis_snapshot() -> NodeResult<&'static Storage> {
    static GENESIS: std::sync::OnceLock<Result<Storage, String>> = std::sync::OnceLock::new();
    GENESIS
        .get_or_init(|| {
            genesis_storage(&mut query_context(0, 1_530_316_800)).map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| e.clone().into())
}

/// Read only the rows addressed by this native call, at one committed height.
pub(super) fn ledger_query(
    store: &super::store::Store,
    contract: Address,
    method: &str,
    args: &[u8],
) -> NodeResult<Vec<u8>> {
    let id = id(contract)?;
    let mut r = Reader { rest: args };
    let keys = match (id, method) {
        (1 | 2, "balanceOf" | "balanceOfV2") => vec![token::account(id, &read_addr(&mut r)?)],
        (1 | 2, "allowance" | "allowanceV2") => {
            vec![token::allowance(
                id,
                &read_addr(&mut r)?,
                &read_addr(&mut r)?,
            )]
        }
        (2, "totalSupply" | "totalSupplyV2") => vec![key(2, &[b"totalSupply"])],
        (3, "getKeyState") => {
            let did = r.blob()?;
            let n = u8::try_from(did.len())?;
            vec![key(3, &[&[n], did]), key(3, &[&[n], did, &[1]])]
        }
        _ => {
            let (height, time) = store.context()?;
            return query(contract, method, args, height, time);
        }
    };
    let (height, mut state) = store
        .native_snapshot(keys)?
        .ok_or("native state unavailable at ledger tip")?;
    // These getters read balances and keys independently of the block time.
    invoke(&mut state, &mut query_context(height, 0), id, method, args)
}

/// Metadata reads can run against a verified header without a contract state snapshot.
pub(super) fn query(
    contract: Address,
    method: &str,
    args: &[u8],
    height: u32,
    time: u32,
) -> NodeResult<Vec<u8>> {
    let id = id(contract)?;
    let metadata = matches!(
        (id, method),
        (1 | 2, "name" | "symbol" | "decimals" | "decimalsV2")
            | (1, "totalSupply" | "totalSupplyV2")
    );
    let genesis_read = height == 0
        && matches!(
            (id, method),
            (
                1 | 2,
                "totalSupply"
                    | "totalSupplyV2"
                    | "balanceOf"
                    | "balanceOfV2"
                    | "allowance"
                    | "allowanceV2"
                    | "totalAllowance"
                    | "totalAllowanceV2"
            ) | (4, "getGlobalParam")
        );
    if !metadata && !genesis_read {
        return Err("local VM requires verified execution state for this native call".into());
    }
    let mut c = query_context(height, time);
    let mut state = if genesis_read {
        genesis_snapshot()?.clone()
    } else {
        Storage::new()
    };
    invoke(&mut state, &mut c, id, method, args)
}

// The pinned Go genesis contains six Deploy transactions, three literal native init calls
// and governance initialization. Its stake deposits accrue zero ONG at the genesis timestamp.
fn genesis_storage(c: &mut Context) -> NodeResult<Storage> {
    let raw = c.network.genesis;
    let block = crate::verify_block(raw)?;
    let mut state = Storage::new();
    for (i, id) in [(6, 1), (7, 2), (8, 4), (9, 7)] {
        let (_, range) = block
            .transactions
            .get(i)
            .ok_or("missing genesis initialization")?;
        let crate::ParsedTx::Native { tx, payload, .. } = crate::parse_transaction(
            &mut Reader {
                rest: &raw[range.clone()],
            },
            0,
        )?
        else {
            return Err("invalid genesis transaction type".into());
        };
        if tx.kind != 0xd1 {
            return Err("expected genesis NeoVM invoke".into());
        }
        let mut code = Reader {
            rest: Reader { rest: payload }.blob()?,
        };
        let bytes = if code.rest.first() == Some(&0) {
            code.byte()?;
            &[][..]
        } else {
            crate::witness::push(&mut code)?
        };
        let method: &[u8] = if id == 7 { b"initConfig" } else { b"init" };
        if crate::witness::push(&mut code)? != method
            || crate::witness::push(&mut code)? != address(id)
            || code.rest != b"\x00\x68\x16Ontology.Native.Invoke"
        {
            return Err("unexpected genesis initialization script".into());
        }
        let mut args = Vec::new();
        if id == 7 {
            let mut config = Reader { rest: bytes };
            config.take(9 * 4)?;
            varbytes(&mut args, config.blob()?);
            c.caller = Some(address(7));
            invoke(&mut state, c, 6, "initContractAdmin", &args)?;
            c.caller = None;
        } else {
            varbytes(&mut args, bytes);
            invoke(&mut state, c, id, "init", &args)?;
        }
    }
    Ok(state)
}

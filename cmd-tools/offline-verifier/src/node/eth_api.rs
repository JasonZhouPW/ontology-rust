use super::{
    api::{PeerStatus, VERSION},
    projection,
    store::Store,
    NodeResult,
};
use crate::{display, Reader};
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};

fn error(id: &Value, code: i32, msg: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":msg}})
}
fn quantity(bytes: &[u8]) -> String {
    let digits = hex::encode(bytes);
    let digits = digits.trim_start_matches('0');
    format!("0x{}", if digits.is_empty() { "0" } else { digits })
}
fn eth_id(v: &Value) -> Option<String> {
    let bytes = hex::decode(v.as_str()?.strip_prefix("0x")?).ok()?;
    Some(display(bytes.try_into().ok()?))
}
fn eth_tx(rlp: &[u8], location: Option<(&str, u32, usize)>) -> NodeResult<Value> {
    let tx = crate::ethereum::decode(rlp)?;
    let list = rlp::Rlp::new(rlp);
    let bytes = |i| list.at(i)?.data();
    let hex_data = |b: &[u8]| format!("0x{}", hex::encode(b));
    let to = bytes(3)?;
    let block_hash = location
        .map(|(id, _, _)| -> NodeResult<String> {
            let mut hash = hex::decode(id)?;
            hash.reverse();
            Ok(hex_data(&hash))
        })
        .transpose()?;
    Ok(
        json!({"blockHash":block_hash,"blockNumber":location.map(|(_,h,_)|format!("0x{h:x}")),
        "transactionIndex":location.map(|(_,_,i)|format!("0x{i:x}")),"hash":hex_data(&tx.hash),
        "from":hex_data(&tx.payer),"to":(!to.is_empty()).then(||hex_data(to)),
        "gas":quantity(bytes(2)?),"gasPrice":quantity(bytes(1)?),"nonce":quantity(bytes(0)?),
        "value":quantity(bytes(4)?),"input":hex_data(bytes(5)?),"v":quantity(bytes(6)?),
        "r":quantity(bytes(7)?),"s":quantity(bytes(8)?)}),
    )
}
fn rlp_data(raw: &[u8]) -> Option<&[u8]> {
    Reader {
        rest: raw.strip_prefix(&[0, 0xd3])?,
    }
    .blob()
    .ok()
}
fn signed_envelope(bytes: &[u8]) -> Vec<u8> {
    let size = bytes.len();
    let mut raw = Vec::with_capacity(7 + size);
    raw.extend([0, 0xd3]);
    match size {
        0..=252 => raw.push(size as u8),
        253..=65535 => {
            raw.push(253);
            raw.extend((size as u16).to_le_bytes())
        }
        _ => {
            raw.push(254);
            raw.extend((size as u32).to_le_bytes())
        }
    }
    raw.extend_from_slice(bytes);
    raw
}
fn hex_uint(v: &Value) -> Option<u64> {
    let digits = v.as_str()?.strip_prefix("0x")?;
    if digits.len() > 1 && digits.starts_with('0') {
        return None;
    }
    u64::from_str_radix(digits, 16).ok()
}
fn block_number(v: &Value, tip: u32) -> Option<u32> {
    // Ontology Go uses 0 for latest, 1 for earliest, and -1 for pending.
    match v.as_str()? {
        "earliest" => Some(1),
        "latest" | "pending" | "0x0" => Some(tip),
        _ => hex_uint(v)
            .filter(|n| *n <= i64::MAX as u64)
            .map(|n| n as u32),
    }
}

fn valid_state_selector(v: &Value) -> bool {
    let number = |n: &Value| {
        block_number(n, 0).is_some() || matches!(n.as_str(), Some("safe" | "finalized"))
    };
    if let Some(obj) = v.as_object() {
        if !obj
            .get("requireCanonical")
            .is_none_or(|c| c.is_null() || c.is_boolean())
        {
            return false;
        }
        return match (
            obj.get("blockNumber").filter(|v| !v.is_null()),
            obj.get("blockHash").filter(|v| !v.is_null()),
        ) {
            (Some(n), None) => number(n),
            (None, Some(h)) => eth_id(h).is_some(),
            (None, None) => true,
            _ => false,
        };
    }
    number(v) || eth_id(v).is_some()
}

fn block_info(raw: &[u8], full: bool) -> NodeResult<Option<Value>> {
    let h = crate::read_header(&mut Reader { rest: raw })?;
    let (mut r, n) = projection::block_transactions(raw)?;
    let block_id = display(h.hash);
    let mut txs = Vec::new();
    let mut used = 0i128;
    // Go's fresh mainnet block store starts bloom persistence at this section.
    let bloom_start = crate::network().decimals / 4096 * 4096;
    for i in 0..n {
        if let crate::ParsedTx::Ethereum(rlp) = crate::parse_transaction(&mut r, h.height)? {
            // Only EIP-155 execution produces receipts used by Go's block bloom.
            if h.height >= bloom_start {
                return Ok(None);
            }
            let tx = crate::ethereum::decode(rlp)?;
            used += i128::from(tx.gas_limit as i64);
            txs.push(if full {
                eth_tx(rlp, Some((&block_id, h.height, i as usize)))?
            } else {
                json!(format!("0x{}", hex::encode(tx.hash)))
            });
        }
    }
    let hash = |b: &[u8]| format!("0x{}", hex::encode(b));
    let zero = hash(&[0; 32]);
    let empty_trie = hash(&Keccak256::digest([0x80]));
    let gas = if used < 0 {
        format!("-0x{:x}", -used)
    } else {
        format!("0x{used:x}")
    };
    Ok(Some(
        json!({"number":format!("0x{:x}",h.height),"hash":hash(&h.hash),"parentHash":hash(&h.parent),
        "nonce":hash(&[0;8]),"sha3Uncles":hash(&Keccak256::digest([0xc0])),"logsBloom":hash(&[0;256]),
        "transactionsRoot":if h.root==[0;32]{empty_trie.clone()}else{hash(&h.root)},"stateRoot":zero,"mixHash":zero,
        "miner":hash(&[0;20]),"difficulty":"0x0","totalDifficulty":"0x0","extraData":"0x","size":format!("0x{:x}",raw.len()),
        "gasLimit":"0x0","gasUsed":gas,"timestamp":format!("0x{:x}",h.timestamp),"uncles":[],"transactions":txs,"receiptsRoot":empty_trie}),
    ))
}
fn single(store: &Store, req: &Value, peers: PeerStatus) -> NodeResult<Option<Value>> {
    let id = &req["id"];
    let Some(method) = req["method"].as_str().filter(|_| req["jsonrpc"] == "2.0") else {
        return Ok(Some(error(id, -32600, "invalid request")));
    };
    let reply = |code, msg: &str| Ok(req.get("id").map(|_| error(id, code, msg)));
    let n = match method {
        "eth_blockNumber"
        | "eth_syncing"
        | "eth_chainId"
        | "net_version"
        | "eth_protocolVersion"
        | "eth_mining"
        | "eth_hashrate"
        | "eth_coinbase"
        | "web3_clientVersion"
        | "eth_accounts"
        | "eth_gasPrice"
        | "eth_pendingTransactions" => 0,
        "eth_getBlockTransactionCountByNumber"
        | "eth_getBlockTransactionCountByHash"
        | "eth_getTransactionByHash"
        | "eth_pendingTransactionsByHash"
        | "eth_getUncleCountByBlockHash"
        | "eth_getUncleCountByBlockNumber"
        | "web3_sha3"
        | "eth_sendRawTransaction" => 1,
        "eth_getBlockByNumber"
        | "eth_getBlockByHash"
        | "eth_getUncleByBlockNumberAndIndex"
        | "eth_getUncleByBlockHashAndIndex"
        | "eth_getBalance"
        | "eth_getTransactionCount"
        | "eth_getCode"
        | "eth_sign" => 2,
        "eth_getProof" | "eth_getStorageAt" => 3,
        "eth_sendTransaction" => 1,
        _ => {
            return reply(
                -32601,
                &format!("the method {method} does not exist/is not available"),
            )
        }
    };
    let args = match &req["params"] {
        Value::Null => &[][..],
        Value::Array(a) => a,
        _ => return reply(-32602, "invalid params"),
    };
    if args.len() != n {
        return reply(-32602, "invalid number of arguments");
    }
    let first = args.first().unwrap_or(&Value::Null);
    let result = match method {
        "eth_getBalance" | "eth_getCode" | "eth_getTransactionCount" | "eth_getStorageAt" => {
            let Some(owner) = first
                .as_str()
                .and_then(|s| s.strip_prefix("0x"))
                .and_then(|s| super::native::parse_address(s).ok())
            else {
                return reply(-32602, "invalid address");
            };
            let selector = &args[n - 1];
            let block_ref = if method == "eth_getBalance" {
                valid_state_selector(selector)
            } else {
                block_number(selector, 0).is_some()
            };
            if !block_ref || (method == "eth_getStorageAt" && !args[1].is_string()) {
                return reply(-32602, "invalid state query");
            }
            // Like Go, these methods read current state. Only the unchanged genesis prefix
            // has a known complete token distribution and an empty Ethereum account trie.
            let Some((_, _, ong)) = store.token_balances(owner, true)? else {
                return reply(-32000, "execution state unavailable at ledger tip");
            };
            match method {
                "eth_getBalance" => json!(format!("0x{ong:x}")),
                "eth_getTransactionCount" => json!("0x0"),
                _ => json!("0x"),
            }
        }
        "eth_getBlockByNumber" | "eth_getBlockByHash" => {
            let Some(full) = args[1].as_bool() else {
                return reply(-32602, "expected full transaction flag");
            };
            let h = if method.ends_with("Hash") {
                let Some(hash) = eth_id(first) else {
                    return reply(-32602, "invalid block hash");
                };
                store.block_height(&hash)?
            } else {
                let Some(h) = block_number(first, store.tip()?.0) else {
                    return reply(-32602, "invalid block number");
                };
                Some(h)
            };
            match h.map(|h| store.block(h)).transpose()?.flatten() {
                Some(raw) => match block_info(&raw, full)? {
                    Some(info) => info,
                    None => return reply(-32000, "block receipt bloom unavailable"),
                },
                None => Value::Null,
            }
        }
        "eth_getUncleByBlockNumberAndIndex" | "eth_getUncleByBlockHashAndIndex" => {
            let invalid = if method.contains("ByBlockHash") {
                eth_id(first).is_none()
            } else {
                hex_uint(first).is_none()
            };
            if invalid || hex_uint(&args[1]).is_none() {
                return reply(-32602, "invalid block or index");
            }
            Value::Null
        }
        "eth_sign" | "eth_sendTransaction" | "eth_getProof" => {
            let address = first
                .as_str()
                .and_then(|s| s.strip_prefix("0x"))
                .is_some_and(|s| s.len() == 40 && hex::decode(s).is_ok());
            let valid = match method {
                "eth_sign" => {
                    address
                        && args[1]
                            .as_str()
                            .and_then(|s| s.strip_prefix("0x"))
                            .is_some_and(|s| hex::decode(s).is_ok())
                }
                "eth_sendTransaction" => first.is_object(),
                _ => {
                    address
                        && args[1]
                            .as_array()
                            .is_some_and(|v| v.iter().all(Value::is_string))
                        && block_number(&args[2], store.tip()?.0).is_some()
                }
            };
            if !valid {
                return reply(-32602, "invalid params");
            }
            return reply(-32000, &format!("{method} is not supported"));
        }
        "eth_blockNumber" => json!(format!("0x{:x}", store.tip()?.0)),
        "eth_syncing" => {
            let h = store.tip()?.0;
            if peers.highest <= h {
                json!(false)
            } else {
                json!({"startingBlock":"0x0","currentBlock":format!("0x{h:x}"),"highestBlock":format!("0x{:x}",peers.highest)})
            }
        }
        "eth_chainId" => json!(format!("0x{:x}", crate::network().chain_id)),
        "net_version" => json!(crate::network().chain_id.to_string()),
        "eth_protocolVersion" => json!("0x41"),
        "eth_mining" => json!(false),
        "eth_hashrate" => json!("0x0"),
        "eth_coinbase" => json!("0x0000000000000000000000000000000000000000"),
        "web3_clientVersion" => json!(format!("Ontology-{VERSION}")),
        "eth_accounts" => return reply(-32000, "eth_accounts is not supported"),
        "eth_gasPrice" => match store.gas_price()? {
            Some((p, _)) => json!(format!("0x{:x}", u128::from(p) * 1_000_000_000)),
            None => return reply(-32000, "global gas-price state unavailable"),
        },
        "eth_getBlockTransactionCountByHash"
        | "eth_getBlockTransactionCountByNumber"
        | "eth_getUncleCountByBlockHash"
        | "eth_getUncleCountByBlockNumber" => {
            let height = if method.ends_with("Hash") {
                let Some(id) = eth_id(first) else {
                    return reply(-32602, "invalid block hash");
                };
                store.block_height(&id)?
            } else {
                // Go declares int64 here, so clients pass a JSON number.
                let Some(v) = first.as_i64() else {
                    return reply(-32602, "expected numeric block number");
                };
                Some(v as u32)
            };
            if method.starts_with("eth_getUncleCount") {
                json!("0x0")
            } else if let Some(raw) = height.map(|h| store.block(h)).transpose()?.flatten() {
                json!(format!("0x{:x}", projection::tx_count(&raw)?))
            } else {
                Value::Null
            }
        }
        "eth_pendingTransactions" => {
            let mut list = vec![];
            for raw in store.pending_eip155()? {
                let bytes = rlp_data(&raw).ok_or("invalid pending EIP155 transaction")?;
                list.push(eth_tx(bytes, None)?);
            }
            if list.is_empty() {
                Value::Null
            } else {
                json!(list)
            }
        }
        "eth_getTransactionByHash" | "eth_pendingTransactionsByHash" => {
            let Some(id) = eth_id(first) else {
                return reply(-32602, "invalid transaction hash");
            };
            if method == "eth_pendingTransactionsByHash" {
                match store.pending(&id)?.as_deref().and_then(rlp_data) {
                    Some(b) => eth_tx(b, None)?,
                    None => Value::Null,
                }
            } else if let Some((h, raw)) = store.transaction_at(&id)? {
                let Some(rlp) = rlp_data(&raw) else {
                    return reply(-32000, "not a EIP155 tx");
                };
                let raw = store.block(h)?.ok_or("missing indexed block")?;
                let ids = projection::block(&raw, true)?;
                let index = ids["Transactions"]
                    .as_array()
                    .and_then(|a| a.iter().position(|v| v == &id))
                    .ok_or("transaction index mismatch")?;
                eth_tx(
                    rlp,
                    Some((ids["Hash"].as_str().ok_or("missing hash")?, h, index)),
                )?
            } else {
                Value::Null
            }
        }
        "web3_sha3" | "eth_sendRawTransaction" => {
            let Some(bytes) = first
                .as_str()
                .and_then(|s| s.strip_prefix("0x"))
                .and_then(|s| hex::decode(s).ok())
            else {
                return reply(-32602, "invalid hex data");
            };
            if method == "eth_sendRawTransaction" {
                if let Err(e) = store.clone().submit(&signed_envelope(&bytes), None) {
                    return reply(-32000, &e.to_string());
                }
            }
            json!(format!("0x{}", hex::encode(Keccak256::digest(bytes))))
        }
        _ => unreachable!(),
    };
    Ok(req
        .get("id")
        .map(|_| json!({"jsonrpc":"2.0","id":id,"result":result})))
}
pub(super) fn dispatch(store: &Store, body: &[u8], peers: PeerStatus) -> NodeResult<Value> {
    let Ok(req) = serde_json::from_slice::<Value>(body) else {
        return Ok(error(&Value::Null, -32700, "parse error"));
    };
    if let Some(batch) = req.as_array() {
        if batch.is_empty() || batch.len() > 128 {
            return Ok(error(&Value::Null, -32600, "invalid batch"));
        }
        let mut replies = Vec::new();
        let mut response_bytes = 0;
        for req in batch {
            if let Some(reply) = single(store, req, peers)? {
                response_bytes += serde_json::to_vec(&reply)?.len();
                if response_bytes > crate::MAX_INPUT {
                    return Ok(error(&Value::Null, -32000, "batch response too large"));
                }
                replies.push(reply)
            }
        }
        if replies.is_empty() {
            return Ok(Value::Null);
        }
        Ok(json!(replies))
    } else {
        Ok(single(store, &req, peers)?.unwrap_or_default())
    }
}

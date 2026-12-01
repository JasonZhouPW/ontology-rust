use super::{projection, store::Store, NodeResult};
use serde_json::{json, Value};

pub(super) const VERSION: &str = concat!("ontology-rust/", env!("CARGO_PKG_VERSION"));

#[derive(Clone, Copy, Default)]
pub(super) struct PeerStatus {
    pub count: usize,
    pub highest: u32,
}

pub(super) struct Reply(pub u32, pub Value);
fn desc(code: u32) -> &'static str {
    match code {
        0 => "SUCCESS",
        41003 => "ILLEGAL DATAFORMAT",
        42001 => "INVALID METHOD",
        42002 => "INVALID PARAMS",
        43001 => "INVALID TRANSACTION",
        44001 => "UNKNOWN TRANSACTION",
        44003 => "UNKNOWN BLOCK",
        44004 => "UNKNOWN CONTRACT",
        47001 => "SMARTCODE EXEC ERROR",
        _ => "INTERNAL ERROR",
    }
}
impl Reply {
    pub fn rest(self, action: &str) -> Value {
        json!({"Action":action,"Result":self.1,"Error":self.0,"Desc":desc(self.0),"Version":"1.0.0"})
    }
}
pub(super) fn valid_id(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|v| v.is_ascii_hexdigit())
}
fn unavailable() -> Option<Reply> {
    Some(Reply(45001, json!("token execution state unavailable")))
}

pub(super) fn query(
    store: &Store,
    peers: PeerStatus,
    method: &str,
    args: &[Value],
) -> NodeResult<Option<Reply>> {
    use super::native::token;
    let first = args.first().unwrap_or(&Value::Null);
    let invalid = || {
        Reply(
            42002,
            if args.is_empty() {
                Value::Null
            } else {
                json!("")
            },
        )
    };
    let height = first.as_u64().and_then(|v| u32::try_from(v).ok());
    let id = first.as_str().filter(|v| valid_id(v));
    let verbose = args.get(1).map_or(Some(0), Value::as_u64);
    let result = match method {
        "getblockheight" => json!(store.tip()?.0),
        "getblockcount" => json!(u64::from(store.tip()?.0) + 1),
        "getbestblockhash" => json!(store.tip()?.1),
        "getnetworkid" => json!(crate::network().id),
        "getversion" => json!(VERSION),
        "getconnectioncount" => json!(peers.count),
        "getsyncstatus" => {
            json!({"CurrentBlockHeight":store.tip()?.0,"ConnectCount":peers.count,"MaxPeerBlockHeight":peers.highest})
        }
        "getmempooltxcount" => json!([store.pool_count()?, 0]),
        "getmempooltxhashlist" => {
            let mut ids = Vec::new();
            for id in store.pool()? {
                let mut bytes = hex::decode(id)?;
                bytes.reverse();
                ids.push(bytes);
            }
            json!(ids)
        }
        "getblockhash" => {
            let Some(h) = height else {
                return Ok(Some(invalid()));
            };
            let Some(id) = store.block_hash(h)? else {
                return Ok(Some(Reply(44003, json!(""))));
            };
            json!(id)
        }
        "getblock" | "getblocktxsbyheight" => {
            let h = match (height, id) {
                (Some(h), _) => h,
                (_, Some(id)) if method == "getblock" => match store.block_height(id)? {
                    Some(h) => h,
                    None => return Ok(Some(Reply(44003, json!("unknown block")))),
                },
                _ => return Ok(Some(invalid())),
            };
            let Some(raw) = store.block(h)? else {
                return Ok(Some(invalid()));
            };
            if method == "getblocktxsbyheight" {
                projection::block(&raw, true)?
            } else {
                match verbose {
                    Some(1) => projection::block(&raw, false)?,
                    Some(_) => json!(hex::encode(raw)),
                    None => return Ok(Some(invalid())),
                }
            }
        }
        "getblockheightbytxhash" => {
            let Some(id) = id else {
                return Ok(Some(invalid()));
            };
            let Some(h) = store.tx_height(id)? else {
                return Ok(Some(invalid()));
            };
            json!(h)
        }
        "getcontractstate" => {
            let Some(addr) = first.as_str().and_then(projection::client_address) else {
                return Ok(Some(invalid()));
            };
            if store.covered_native_tip()?.is_none() {
                return Ok(Some(Reply(45001, json!("contract registry unavailable"))));
            }
            let Some(deploy) = projection::genesis_contract(addr, verbose == Some(1))? else {
                return Ok(Some(Reply(44004, json!("UNKNOWN CONTRACT"))));
            };
            if verbose.is_none() {
                return Ok(Some(invalid()));
            }
            deploy
        }
        "getstorage" => {
            if args.len() < 2 {
                return Ok(Some(Reply(42002, Value::Null)));
            }
            let contract = first.as_str().and_then(projection::client_address);
            let k = args[1].as_str().and_then(|s| hex::decode(s).ok());
            let (Some(contract), Some(k)) = (contract, k) else {
                return Ok(Some(Reply(42002, json!(""))));
            };
            if ![1, 2, 3, 6]
                .into_iter()
                .any(|id| super::native::address(id) == contract)
            {
                return Ok(Some(Reply(45001, json!("contract storage unavailable"))));
            }
            match store.native_storage(contract, &k)? {
                Some(v) => json!(v.map(hex::encode)),
                None => return Ok(Some(Reply(45001, json!("contract storage unavailable")))),
            }
        }
        "getsmartcodeevent" => {
            if let Some(id) = id {
                match store.native_receipt(id)? {
                    Some(event) => event,
                    None if store.tx_height(id)?.is_none() => Value::Null,
                    None => return Ok(Some(Reply(45001, json!("receipt unavailable")))),
                }
            } else if let Some(h) = height {
                match store.receipts_at(h)? {
                    Some(events) => json!(events),
                    None if store.block_hash(h)?.is_none() => Value::Null,
                    None => return Ok(Some(Reply(45001, json!("receipts unavailable")))),
                }
            } else {
                return Ok(Some(invalid()));
            }
        }
        "getallowance" | "getallowancev2" => {
            let address = |i: usize| args.get(i)?.as_str().and_then(projection::client_address);
            let (Some(asset), Some(from), Some(to)) = (first.as_str(), address(1), address(2))
            else {
                return Ok(Some(Reply(42002, json!(""))));
            };
            let id = if asset.eq_ignore_ascii_case("ont") {
                1
            } else if asset.eq_ignore_ascii_case("ong") {
                2
            } else {
                return Ok(Some(Reply(42002, json!(""))));
            };
            let Some((_, state)) = store.native_snapshot([token::allowance(id, &from, &to)])?
            else {
                return Ok(unavailable());
            };
            json!(
                token::allowance_amount(&state, id, &from, &to, method == "getallowancev2")?
                    .to_string()
            )
        }
        "getunboundong" | "getgrantong" => {
            let Some(owner) = first.as_str().and_then(projection::client_address) else {
                return Ok(Some(Reply(42002, json!(""))));
            };
            let reserve = super::native::address(1);
            let value = if method == "getgrantong" {
                let Some((_, s)) = store
                    .native_snapshot([token::account(1, &owner), token::offset_key(&owner)])?
                else {
                    return Ok(unavailable());
                };
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)?
                    .as_secs();
                token::grant(&s, &owner, now)?
            } else {
                let Some((_, s)) =
                    store.native_snapshot([token::allowance(2, &reserve, &owner)])?
                else {
                    return Ok(unavailable());
                };
                token::allowance_amount(&s, 2, &reserve, &owner, false)?
            };
            json!(value.to_string())
        }
        "getbalancesv2" => {
            if args.is_empty() || args.len() > 1024 {
                return Ok(Some(Reply(42002, json!(""))));
            }
            let mut owners = Vec::with_capacity(args.len());
            for arg in args {
                let Some(addr) = arg.as_str() else {
                    return Ok(Some(Reply(42002, json!("invalid address type"))));
                };
                let Some(owner) = projection::base58_address(addr) else {
                    return Ok(Some(Reply(42002, json!(""))));
                };
                owners.push((addr, owner));
            }
            let keys = owners
                .iter()
                .flat_map(|(_, owner)| [token::account(1, owner), token::account(2, owner)]);
            let Some((height, state)) = store.native_snapshot(keys)? else {
                return Ok(Some(Reply(
                    45001,
                    json!("token execution state unavailable"),
                )));
            };
            let mut rows = Vec::with_capacity(owners.len());
            for (addr, owner) in owners {
                let (ont, ong) = token::balances(&state, &owner, true)?;
                rows.push(json!({"addr":addr,"ont":ont.to_string(),"ong":ong.to_string()}));
            }
            json!({"height":height.to_string(),"native_tokens":rows})
        }
        "getbalance" | "getbalancev2" => {
            let Some(addr) = first.as_str().and_then(projection::base58_address) else {
                return Ok(Some(Reply(42002, json!(""))));
            };
            let Some((height, ont, ong)) = store.token_balances(addr, method == "getbalancev2")?
            else {
                return Ok(Some(Reply(
                    45001,
                    json!("token execution state unavailable"),
                )));
            };
            json!({"height":height.to_string(),"ont":ont.to_string(),"ong":ong.to_string()})
        }
        "getgasprice" => match store.gas_price()? {
            Some((price, h)) => json!({"gasprice":price,"height":h}),
            None => {
                return Ok(Some(Reply(
                    45001,
                    json!("global gas-price state unavailable"),
                )))
            }
        },
        "getmerkleproof" => {
            let Some(id) = id else {
                return Ok(Some(Reply(42002, json!(""))));
            };
            match store.proof(id) {
                Ok(Some(proof)) => proof,
                Ok(None) => return Ok(Some(Reply(42002, json!("")))),
                Err(_) => return Ok(Some(Reply(45001, json!("")))),
            }
        }
        "getmempooltxstate" => {
            let Some(id) = id else {
                return Ok(Some(invalid()));
            };
            let Some(raw) = store.pending(id)? else {
                return Ok(Some(Reply(44001, json!("unknown transaction"))));
            };
            // Rust currently performs only stateless admission.
            json!({"State":[{"Height":0,"Type":0,"ErrCode":0}],"Raw":hex::encode(raw)})
        }
        "getrawtransaction" => {
            let Some(id) = id else {
                return Ok(Some(invalid()));
            };
            let Some((h, raw)) = store.transaction_at(id)? else {
                return Ok(Some(Reply(44001, json!("unknown transaction"))));
            };
            match verbose {
                Some(1) => projection::transaction(&raw, h)?,
                Some(_) => json!(hex::encode(raw)),
                None => return Ok(Some(invalid())),
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(Reply(0, result)))
}

pub(super) fn submit(store: &mut Store, data: &Value, preexec: bool) -> Reply {
    let Some(raw) = data.as_str().and_then(|s| hex::decode(s).ok()) else {
        return Reply(42002, json!(""));
    };
    if preexec {
        return Reply(47001, json!("native contract pre-execution unavailable"));
    }
    match store.submit(&raw, None) {
        Ok(id) => Reply(0, json!(id)),
        Err(_) => Reply(43001, json!("")),
    }
}
pub(super) fn rpc(store: &mut Store, peers: PeerStatus, body: &[u8]) -> NodeResult<(u16, Value)> {
    let parsed = serde_json::from_slice::<Value>(body).ok();
    let req = parsed.as_ref().unwrap_or(&Value::Null);
    let id = &req["id"];
    let method = req["method"].as_str();
    if parsed.is_none()
        || !(req.is_object() || req.is_null())
        || (!req["jsonrpc"].is_null() && !req["jsonrpc"].is_string())
        || (!req["method"].is_null() && method.is_none())
        || !(req["params"].is_null() || req["params"].is_array())
    {
        return Ok((
            400,
            json!({"jsonrpc":"2.0","error":{"code":-32700,"message":"Parse error"},"id":id}),
        ));
    }
    let method = method.unwrap_or_default();
    if method.is_empty() {
        return Ok((200, Value::Null));
    }
    let args = req["params"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let reply = match method {
        "sendrawtransaction" if args.is_empty() => Some(Reply(42002, Value::Null)),
        "sendrawtransaction" => Some(submit(store, &args[0], args.get(1).is_some_and(|v| v != 0))),
        // Go JSON-RPC routes its V2 name to the legacy-unit allowance function.
        "getallowancev2" => query(store, peers, "getallowance", args)?,
        "getunboundong" | "getgrantong"
            if args
                .first()
                .and_then(Value::as_str)
                .and_then(projection::base58_address)
                .is_none() =>
        {
            Some(Reply(42002, json!("")))
        }
        "getblockheight" => None, // REST-only name
        _ => query(store, peers, method, args)?,
    };
    Ok((
        200,
        match reply {
            Some(Reply(code, result)) => {
                json!({"jsonrpc":"2.0","error":code,"desc":desc(code),"result":result,"id":id})
            }
            None => {
                json!({"error":42001,"result":{"code":-32601,"message":"Method not found","data":"The called method was not found on the server"},"id":id})
            }
        },
    ))
}

// Fields use the Go REST route parameter names. WS supplies the same fields in JSON.
const ROUTES: &[(&str, &str)] = &[
    ("block/height", "getblockheight"),
    ("block/hash/:height", "getblockhash"),
    ("block/details/height/:height", "getblockbyheight"),
    ("block/details/hash/:hash", "getblockbyhash"),
    ("block/transactions/height/:height", "getblocktxsbyheight"),
    ("block/height/txhash/:hash", "getblockheightbytxhash"),
    ("transaction/:hash", "gettransaction"),
    ("node/connectioncount", "getconnectioncount"),
    ("node/syncstatus", "getsyncstatus"),
    ("balance/:addr", "getbalance"),
    ("balancev2/:addr", "getbalancev2"),
    ("allowance/:asset/:from/:to", "getallowance"),
    ("allowancev2/:asset/:from/:to", "getallowancev2"),
    ("unboundong/:addr", "getunboundong"),
    ("grantong/:addr", "getgrantong"),
    ("storage/:hash/:key", "getstorage"),
    ("contract/:hash", "getcontract"),
    (
        "smartcode/event/transactions/:height",
        "getsmartcodeeventbyheight",
    ),
    ("smartcode/event/txhash/:hash", "getsmartcodeeventbyhash"),
    ("gasprice", "getgasprice"),
    ("merkleproof/:hash", "getmerkleproof"),
    ("version", "getversion"),
    ("networkid", "getnetworkid"),
    ("mempool/txcount", "getmempooltxcount"),
    ("mempool/txstate/:hash", "getmempooltxstate"),
    ("mempool/txhashlist", "getmempooltxhashlist"),
];
pub(super) fn rest(store: &Store, peers: PeerStatus, url: &str) -> NodeResult<Option<Value>> {
    let (path, querystr) = url.split_once('?').unwrap_or((url, ""));
    if path == "/api/v1" {
        let mut names = vec![String::from(path)];
        names.extend(ROUTES.iter().map(|(s, _)| format!("/api/v1/{s}")));
        return Ok(Some(Reply(0, json!(names)).rest("getallapi")));
    }
    let Some(path) = path.strip_prefix("/api/v1/") else {
        return Ok(None);
    };
    for &(route, action) in ROUTES {
        let mut parts = path.split('/');
        let mut req = json!({});
        let matches = route.split('/').all(|s| match (s, parts.next()) {
            (":height", Some(h)) => {
                req["Height"] = json!(h);
                true
            }
            (":addr" | ":asset" | ":from" | ":to", Some(value)) => {
                let field = match s {
                    ":addr" => "Addr",
                    ":asset" => "Asset",
                    ":from" => "From",
                    _ => "To",
                };
                req[field] = json!(value);
                true
            }
            (":key", Some(k)) => {
                req["Key"] = json!(k);
                true
            }
            (":hash", Some(id)) => {
                req["Hash"] = json!(id);
                true
            }
            (_, part) => part == Some(s),
        });
        if matches && parts.next().is_none() {
            if let Some((_, v)) =
                url::form_urlencoded::parse(querystr.as_bytes()).find(|(k, _)| k == "raw")
            {
                req["Raw"] = json!(v);
            }
            // Go's REST path matcher selects the legacy handler for /allowancev2/.
            // WebSocket dispatch instead uses the exact action name.
            let action = if action == "getallowancev2" {
                "getallowance"
            } else {
                action
            };
            return rest_action(store, peers, action, &req);
        }
    }
    Ok(None)
}
pub(super) fn rest_action(
    store: &Store,
    peers: PeerStatus,
    action: &str,
    req: &Value,
) -> NodeResult<Option<Value>> {
    if !ROUTES.iter().any(|(_, a)| *a == action) {
        return Ok(None);
    }
    let height = match &req["Height"] {
        Value::String(s) => s.parse::<i64>().ok().map(|v| v as u32),
        v => v.as_u64().and_then(|v| u32::try_from(v).ok()),
    };
    let verbose = json!(u8::from(req["Raw"] != "1" && req["Raw"] != 1));
    let id = &req["Hash"];
    let (method, args) = match action {
        "getblockbyheight" => ("getblock", vec![json!(height), verbose]),
        "getblockbyhash" if !id.is_string() => {
            return Ok(Some(Reply(42002, json!("")).rest(action)))
        }
        "getblockbyhash" => ("getblock", vec![id.clone(), verbose]),
        "getblockhash" | "getblocktxsbyheight" => (action, vec![json!(height)]),
        "getblockheightbytxhash" | "getmempooltxstate" | "getmerkleproof" => {
            (action, vec![id.clone()])
        }
        "getbalance" | "getbalancev2" | "getunboundong" | "getgrantong" => {
            (action, vec![req["Addr"].clone()])
        }
        "getallowance" | "getallowancev2" => (
            action,
            vec![req["Asset"].clone(), req["From"].clone(), req["To"].clone()],
        ),
        "getcontract" => (
            "getcontractstate",
            vec![id.clone(), json!(u8::from(req["Raw"] != "1"))],
        ),
        "getstorage" => (action, vec![id.clone(), req["Key"].clone()]),
        "getsmartcodeeventbyheight" => ("getsmartcodeevent", vec![json!(height)]),
        "getsmartcodeeventbyhash" => ("getsmartcodeevent", vec![id.clone()]),
        "gettransaction" => ("getrawtransaction", vec![id.clone(), verbose]),
        _ => (action, vec![]),
    };
    let Some(mut reply) = query(store, peers, method, &args)? else {
        return Ok(None);
    };
    if reply.1.is_null()
        && matches!(
            action,
            "getstorage" | "getsmartcodeeventbyheight" | "getsmartcodeeventbyhash"
        )
    {
        reply.1 = json!("");
    }
    if reply.0 != 0 {
        reply.1 = json!("");
        match action {
            "getcontract" if reply.0 == 44004 => reply.0 = 45001,
            "getblockbyheight" if !args[0].is_null() => reply.0 = 44003,
            "getblockbyhash" if reply.0 == 44003 => reply.1 = Value::Null,
            "getblockheightbytxhash" if args[0].as_str().is_some_and(valid_id) => reply.0 = 45001,
            _ => (),
        }
    }
    Ok(Some(reply.rest(action)))
}

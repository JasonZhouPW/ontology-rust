use super::{
    api::{self, Reply},
    projection,
    store::Store,
    NodeResult,
};
use serde_json::{json, Value};
use std::{
    io::ErrorKind,
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use tungstenite::{accept_hdr_with_config, protocol::WebSocketConfig, Message, WebSocket};

pub(super) fn listen(
    store: Store,
    addr: SocketAddr,
    peers: Arc<Mutex<super::p2p::Directory>>,
) -> NodeResult<SocketAddr> {
    let listener = TcpListener::bind(addr)?;
    let address = listener.local_addr()?;
    let count = Arc::new(AtomicUsize::new(0));
    thread::Builder::new()
        .name("ws-listener".into())
        .spawn(move || {
            for client in listener.incoming().flatten() {
                if count.load(Ordering::Relaxed) >= 32 {
                    continue;
                }
                count.fetch_add(1, Ordering::Relaxed);
                let sessions = count.clone();
                let peers = peers.clone();
                let store = store.clone();
                if thread::Builder::new()
                    .name("ws-session".into())
                    .spawn(move || {
                        let _ = session(client, store, &peers, &sessions);
                        sessions.fetch_sub(1, Ordering::Relaxed);
                    })
                    .is_err()
                {
                    count.fetch_sub(1, Ordering::Relaxed);
                }
            }
        })?;
    Ok(address)
}

fn send(ws: &mut WebSocket<TcpStream>, value: Value) -> NodeResult<()> {
    ws.send(Message::Text(value.to_string().into()))?;
    Ok(())
}
fn event_matches(filters: &Value, receipt: &Value) -> bool {
    let Some(filters) = filters.as_array().filter(|v| !v.is_empty()) else {
        return true;
    };
    receipt["Notify"].as_array().is_some_and(|events| {
        events
            .iter()
            .any(|event| filters.contains(&event["ContractAddress"]))
    })
}

fn session(
    client: TcpStream,
    mut store: Store,
    peers: &Mutex<super::p2p::Directory>,
    count: &AtomicUsize,
) -> NodeResult<()> {
    client.set_read_timeout(Some(Duration::from_secs(5)))?;
    client.set_write_timeout(Some(Duration::from_secs(5)))?;
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(1 << 20))
        .max_frame_size(Some(1 << 20));
    let mut ws = accept_hdr_with_config(
        client,
        |req: &tungstenite::handshake::server::Request, resp| {
            if req
                .headers()
                .get_all("Host")
                .iter()
                .any(|v| v.to_str().map_or(true, |s| !super::http::local_host(s)))
                || req
                    .headers()
                    .get_all("Origin")
                    .iter()
                    .any(|v| v.to_str().map_or(true, |s| !super::http::local_origin(s)))
            {
                Err(tungstenite::http::Response::builder()
                    .status(403)
                    .body(None)
                    .unwrap())
            } else {
                Ok(resp)
            }
        },
        Some(cfg),
    )?;
    ws.get_ref()
        .set_read_timeout(Some(Duration::from_millis(250)))?;
    let mut sub = json!({"SubscribeEvent":false,"SubscribeJsonBlock":false,"SubscribeRawBlock":false,"SubscribeBlockTxHashs":false,"ContractsFilter":null});
    let mut height = store.tip()?.0;
    let mut last = Instant::now();
    loop {
        let msg = match ws.read() {
            Ok(Message::Text(v)) => Some(v.as_bytes().to_vec()),
            Ok(Message::Binary(v)) => Some(v.to_vec()),
            Ok(Message::Close(_)) => {
                let _ = ws.flush();
                return Ok(());
            }
            Ok(_) => {
                ws.flush()?;
                None
            }
            Err(tungstenite::Error::Io(e))
                if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) =>
            {
                None
            }
            Err(e) => return Err(e.into()),
        };
        if last.elapsed() > Duration::from_secs(300) {
            ws.close(None)?;
            return Ok(());
        }
        // Snapshot the tip before applying subscription changes. Deliver pending
        // notifications under the subscription which was active at commit time.
        let tip = store.tip()?.0;
        if sub["SubscribeEvent"] == true
            || sub["SubscribeRawBlock"] == true
            || sub["SubscribeJsonBlock"] == true
            || sub["SubscribeBlockTxHashs"] == true
        {
            if tip - height > 256 {
                ws.close(None)?;
                return Ok(());
            }
            while height < tip {
                height += 1;
                if sub["SubscribeEvent"] == true {
                    if let Some(receipts) = store.receipts_at(height)? {
                        for receipt in receipts {
                            if event_matches(&sub["ContractsFilter"], &receipt) {
                                send(&mut ws, Reply(0, receipt).rest("Notify"))?;
                            }
                        }
                    } else {
                        send(
                            &mut ws,
                            Reply(45001, json!("receipts unavailable")).rest("Notify"),
                        )?;
                        sub["SubscribeEvent"] = false.into();
                    }
                }
                if ![
                    "SubscribeRawBlock",
                    "SubscribeJsonBlock",
                    "SubscribeBlockTxHashs",
                ]
                .iter()
                .any(|&flag| sub[flag] == true)
                {
                    continue;
                }
                let raw = store.block(height)?.ok_or("missing committed block")?;
                for (flag, action) in [
                    ("SubscribeRawBlock", "sendrawblock"),
                    ("SubscribeJsonBlock", "sendjsonblock"),
                    ("SubscribeBlockTxHashs", "sendblocktxhashs"),
                ] {
                    if sub[flag] == true {
                        let v = if flag == "SubscribeRawBlock" {
                            json!(hex::encode(&raw))
                        } else {
                            projection::block(&raw, flag == "SubscribeBlockTxHashs")?
                        };
                        send(&mut ws, Reply(0, v).rest(action))?;
                    }
                }
            }
        }
        height = tip;
        let Some(bytes) = msg else { continue };
        last = Instant::now();
        let Ok(req) = serde_json::from_slice::<Value>(&bytes) else {
            send(&mut ws, Reply(41003, json!("")).rest(""))?;
            continue;
        };
        let action = req["Action"].as_str().unwrap_or_default();
        let mut reply = match action {
            "heartbeat" => Reply(0, sub.clone()).rest(action),
            "getsessioncount" => Reply(0, json!(count.load(Ordering::Relaxed))).rest(action),
            "subscribe"
                if req["SubscribeEvent"] == true && store.covered_native_tip()?.is_none() =>
            {
                Reply(45001, json!("execution events unavailable")).rest(action)
            }
            "subscribe" => {
                for key in [
                    "SubscribeEvent",
                    "SubscribeJsonBlock",
                    "SubscribeRawBlock",
                    "SubscribeBlockTxHashs",
                ] {
                    if req[key].is_boolean() {
                        sub[key] = req[key].clone()
                    }
                }
                if let Some(filters) = req["ContractsFilter"].as_array() {
                    sub["ContractsFilter"] =
                        json!(filters.iter().filter_map(Value::as_str).collect::<Vec<_>>());
                }
                Reply(0, sub.clone()).rest(action)
            }
            "sendrawtransaction" => api::submit(
                &mut store,
                &req["Data"],
                req.get("PreExec").is_some_and(|v| v != 0 && v != "0"),
            )
            .rest(action),
            _ => {
                let online = peers.lock().unwrap().status();
                let Some(v) = api::rest_action(&store, online, action, &req)? else {
                    send(&mut ws, Reply(42001, json!("")).rest(""))?;
                    continue;
                };
                v
            }
        };
        reply["Id"] = req["Id"].clone();
        send(&mut ws, reply)?;
    }
}

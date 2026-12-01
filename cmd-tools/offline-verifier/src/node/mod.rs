mod api;
mod eth_api;
mod graphql;
mod http;
mod native;
mod p2p;
mod projection;
mod store;
pub(super) mod vbft;
mod vm;
mod vrf;
mod websocket;

use crate::{Hash, MAX_INPUT};
use std::{error::Error, ffi::OsString, fs::File, io::Read, net::SocketAddr, path::Path};
use store::Store;

type NodeResult<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
const USAGE: &str = "Usage: ont-offline-verify [--network mainnet|polaris|local:GENESIS.bin] node COMMAND
  forks HEIGHT TIMESTAMP
  native-methods HEIGHT [--preexec]
  native-replay REQUEST.json
  native-call DB WIRE_CONTRACT METHOD ARGS_HEX
  init DB [HEIGHT BLOCK_HASH BLOCK.bin]
  import DB BLOCK.bin ...
  check DB
  export DB
  hash DB HEIGHT
  tip DB
  sync DB LOOPBACK_PEER:PORT
  vbft-local-keygen NEW_PRIVATE_KEY.raw
  vbft-local-genesis TIMESTAMP ROTATION_INTERVAL [--governance POOL.json] PUBLIC_KEY_HEX ...  (binary genesis on stdout)
  governance-state DB
  vbft-round DB
  vbft-journal-init JOURNAL COMPRESSED_PUBLIC_KEY_HEX
  vbft-commit-replay DB JOURNAL HEIGHT  (32 raw signing key bytes on stdin)
  enable-vbft DB CONFIG_BLOCK.bin TRUSTED_CONFIG_HASH
  status DB
  submit DB SIGNED_TX.bin
  pool DB
  preexec DB MODULE.wasm INPUT_HEX
  call DB DEPLOY_TX_HASH INPUT_HEX
  p2p-key
  serve DB LOOPBACK_BIND:PORT [--ws LOOPBACK_BIND:PORT] [--eth LOOPBACK_BIND:PORT] [--p2p BIND:PORT] [--p2p-seed IP:PORT] [--p2p-key PUBLIC_KEY_HEX] [--vbft-validator JOURNAL] [LOOPBACK_PEER:PORT ...]";

fn local(value: &str) -> NodeResult<SocketAddr> {
    let addr: SocketAddr = value.parse()?;
    if !addr.ip().is_loopback() {
        return Err("expected a loopback IP address".into());
    }
    Ok(addr)
}
fn read_block(path: &Path) -> NodeResult<Vec<u8>> {
    let mut raw = Vec::new();
    File::open(path)?
        .take(MAX_INPUT as u64 + 1)
        .read_to_end(&mut raw)?;
    if raw.len() > MAX_INPUT {
        return Err("oversize block".into());
    }
    Ok(raw)
}
pub fn run(args: &[OsString]) -> NodeResult<()> {
    let args: Vec<&str> = args
        .iter()
        .map(|v| v.to_str().ok_or("expected UTF-8 arguments"))
        .collect::<Result<_, _>>()?;
    match args.as_slice() {
        ["help" | "--help"] => println!("{USAGE}"),
        ["vbft-local-keygen", path] => println!("{}", vbft::signer::local_keygen(Path::new(path))?),
        ["vbft-local-genesis", time, interval, keys @ ..] => {
            use std::io::Write;
            let (pool, keys) = match keys {
                ["--governance", file, rest @ ..] => {
                    let file = File::open(file)?;
                    if file.metadata()?.len() > 64 * 1024 {
                        return Err("oversize governance pool".into());
                    }
                    (
                        Some(serde_json::from_reader(file.take(64 * 1024 + 1))?),
                        rest,
                    )
                }
                _ => (None, keys),
            };
            std::io::stdout().lock().write_all(&vbft::live::genesis(
                time.parse()?,
                interval.parse()?,
                keys,
                pool,
            )?)?;
        }
        ["governance-state", db] => println!(
            "{}",
            serde_json::to_string(&Store::open(Path::new(db), false)?.governance_state()?)?
        ),
        ["forks", h, t] => println!("{}", crate::network().rules(h.parse()?, t.parse()?)),
        ["native-methods", h] => println!("{}", native::methods(h.parse()?, false)),
        ["native-methods", h, "--preexec"] => println!("{}", native::methods(h.parse()?, true)),
        ["native-replay", path] => println!("{}", native::replay(&read_block(Path::new(path))?)?),
        ["native-call", db, contract, method, args] => {
            let store = Store::open(Path::new(db), false)?;
            let addr = native::parse_address(contract)?;
            let input = hex::decode(args)?;
            let output = if crate::network()
                .governance
                .as_ref()
                .is_some_and(|p| p.dynamic())
                && addr == native::address(7)
                && matches!(*method, "getView" | "getAuthorizeInfo")
            {
                store.governance_state()?.read_abi(method, &input)?
            } else {
                let (height, time) = store.context()?;
                native::query(addr, method, &input, height, time)?
            };
            println!("{}", hex::encode(output));
        }
        ["init", db] => {
            let mut store = Store::open(Path::new(db), true)?;
            store.init_genesis()?;
            show_tip(&store)?;
        }
        ["init", db, height, hash, file] => {
            let digest: Hash = hex::decode(hash)?
                .try_into()
                .map_err(|_| "expected 32-byte hash")?;
            let height = height.parse()?;
            let raw = read_block(Path::new(file))?;
            Store::open(Path::new(db), true)?.init(&raw, height, &hex::encode(digest))?;
            println!("anchor {height} {hash}");
        }
        ["import", db, files @ ..] if !files.is_empty() => {
            let mut store = Store::open(Path::new(db), false)?;
            for file in files {
                store.append(read_block(Path::new(file))?)?;
            }
            show_tip(&store)?;
        }
        ["tip", db] => show_tip(&Store::open(Path::new(db), false)?)?,
        ["sync", db, peer] => {
            let peer = local(peer)?;
            let mut store = Store::for_sync(Path::new(db))?;
            http::sync(&mut store, &http::agent(), peer)?;
            show_tip(&store)?;
        }
        ["vbft-round", db] => println!("{}", Store::open(Path::new(db), false)?.next_round()?),
        ["vbft-journal-init", path, key] => {
            vbft::signer::init(Path::new(path), &hex::decode(key)?)?
        }
        ["vbft-commit-replay", db, journal, h] => {
            let store = Store::open(Path::new(db), false)?;
            println!(
                "{}",
                vbft::signer::replay(
                    &store,
                    Path::new(journal),
                    h.parse()?,
                    std::io::stdin().lock()
                )?
            );
        }
        ["enable-vbft", db, file, hash] => {
            Store::open(Path::new(db), false)?.enable_vbft(&read_block(Path::new(file))?, hash)?;
            println!("VBFT certificate checks enabled");
        }
        ["status", db] => println!("{}", Store::open(Path::new(db), false)?.status()?),
        ["check", db] => println!("{}", Store::check(Path::new(db))?),
        ["export", db] => {
            let mut out = std::io::BufWriter::new(std::io::stdout().lock());
            Store::open(Path::new(db), false)?.inspect(Some(&mut out))?;
            std::io::Write::flush(&mut out)?;
        }
        ["hash", db, h] => println!(
            "{}",
            Store::open(Path::new(db), false)?
                .block_hash(h.parse()?)?
                .ok_or("unknown height")?
        ),
        ["submit", db, file] => println!(
            "{}",
            Store::open(Path::new(db), false)?.submit(&read_block(Path::new(file))?, None)?
        ),
        ["pool", db] => println!(
            "{}",
            serde_json::to_string(&Store::open(Path::new(db), false)?.pool()?)?
        ),
        ["preexec", db, file, input] => {
            let context = Store::open(Path::new(db), false)?.context()?;
            println!(
                "{}",
                vm::execute(&read_block(Path::new(file))?, hex::decode(input)?, context)?
            );
        }
        ["call", db, hash, input] => {
            let store = Store::open(Path::new(db), false)?;
            let tx = store
                .transaction(hash)?
                .ok_or("unknown deployment transaction")?;
            println!(
                "{}",
                vm::execute(
                    vm::deployed_code(&tx)?,
                    hex::decode(input)?,
                    store.context()?
                )?
            );
        }
        ["p2p-key"] => println!("{}", p2p::dht::generate_key()?),
        ["serve", db, bind, seeds @ ..] => {
            let mut args = seeds.iter().copied();
            let (mut ws, mut eth) = (None, None);
            let mut seeds = Vec::new();
            let mut transport = None;
            let mut journal = None;
            let mut wire_key = None;
            let mut wire_seeds = Vec::new();
            while let Some(arg) = args.next() {
                match arg {
                    "--ws" if ws.is_none() => ws = Some(local(args.next().ok_or(USAGE)?)?),
                    "--eth" if eth.is_none() => eth = Some(local(args.next().ok_or(USAGE)?)?),
                    "--p2p" if transport.is_none() => {
                        transport = Some(args.next().ok_or(USAGE)?.parse()?)
                    }
                    "--vbft-validator" if journal.is_none() => {
                        journal = Some(std::path::PathBuf::from(args.next().ok_or(USAGE)?))
                    }
                    "--p2p-key" if wire_key.is_none() => {
                        wire_key = Some(hex::decode(args.next().ok_or(USAGE)?)?)
                    }
                    "--p2p-seed" => wire_seeds.push(args.next().ok_or(USAGE)?.parse()?),
                    _ => seeds.push(local(arg)?),
                }
            }
            if (!wire_seeds.is_empty() || wire_key.is_some() || journal.is_some())
                && transport.is_none()
            {
                return Err("P2P options require --p2p".into());
            }
            http::serve(
                Path::new(db),
                local(bind)?,
                seeds,
                ws,
                eth,
                transport.map(|a| p2p::Config {
                    bind: a,
                    seeds: wire_seeds,
                    key: wire_key,
                    journal,
                }),
            )?;
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}
fn show_tip(store: &Store) -> NodeResult<()> {
    let (h, hash) = store.tip()?;
    println!("{h} {hash}");
    Ok(())
}

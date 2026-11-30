#![forbid(unsafe_code)]
use p256::ecdsa::{signature::Verifier, Signature, VerifyingKey};
mod bench;
mod deploy;
mod ethereum;
mod network;
use network::network;
mod node;
mod witness;
use rayon::prelude::*;
use sha2::{Digest, Sha256};
use std::{collections::HashSet, env, fs::File, io::Read, process::ExitCode};

type Result<T> = std::result::Result<T, &'static str>;
type Hash = [u8; 32];
const MAINNET_GENESIS: &[u8] = include_bytes!("../node-testdata/00000000.bin");
const MAINNET_GENESIS_HASH: &str =
    "1b8fa7f242d0eeb4395f89cbb59e4c29634047e33245c4914306e78a88e14ce5";
#[cfg(test)]
const EXTRA_SIGNERS_MAINNET: u32 = network::MAINNET.extra_signers;
const MAX_INPUT: usize = 32 << 20;

struct Reader<'a> {
    rest: &'a [u8],
}
impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (v, rest) = self.rest.split_at_checked(n).ok_or("truncated input")?;
        self.rest = rest;
        Ok(v)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn length(&mut self) -> Result<usize> {
        let (n, min) = match self.byte()? {
            253 => (
                u16::from_le_bytes(self.take(2)?.try_into().unwrap()) as u64,
                253,
            ),
            254 => (self.u32()? as u64, 65536),
            255 => (
                u64::from_le_bytes(self.take(8)?.try_into().unwrap()),
                1 << 32,
            ),
            v => return Ok(v as usize),
        };
        if n < min {
            return Err("noncanonical length");
        }
        usize::try_from(n).map_err(|_| "length overflow")
    }
    fn blob(&mut self) -> Result<&'a [u8]> {
        let n = self.length()?;
        self.take(n)
    }
}
fn hash(data: &[u8]) -> Hash {
    Sha256::digest(Sha256::digest(data)).into()
}
fn display(mut hash: Hash) -> String {
    hash.reverse();
    hex::encode(hash)
}
fn public_key(key: &[u8]) -> Result<VerifyingKey> {
    if key.len() != 33 || !matches!(key[0], 2 | 3) {
        return Err("unsupported public key");
    }
    VerifyingKey::from_sec1_bytes(key).map_err(|_| "invalid P-256 key")
}
fn signature(key: &VerifyingKey, message: &Hash, bytes: &[u8]) -> Result<()> {
    let raw = match bytes {
        [1, rest @ ..] if rest.len() == 64 => rest,
        s if s.len() == 64 => s,
        _ => return Err("unsupported signature encoding"),
    };
    let sig = Signature::from_slice(raw).map_err(|_| "invalid ECDSA signature")?;
    key.verify(message, &sig)
        .map_err(|_| "signature verification failed")
}

struct Transaction {
    category: &'static str,
    thresholds: Vec<String>,
    hash: Hash,
    witnesses: usize,
    kind: u8,
    nonce: u32,
    gas_price: u64,
    gas_limit: u64,
    payer: [u8; 20],
}

fn transaction(reader: &mut Reader, height: u32) -> Result<Transaction> {
    parse_transaction(reader, height)?.verify(height, false)
}

// The wire format has no overall length for native transactions. Frame witnesses
// while reading the block once, then verify independent borrowed slices.
enum ParsedTx<'a> {
    Ethereum(&'a [u8]),
    Native {
        tx: Transaction,
        payload: &'a [u8],
        extra_signers: &'a [u8],
        witnesses: &'a [u8],
        wasm: Option<&'a [u8]>,
    },
}
fn parse_transaction<'a>(reader: &mut Reader<'a>, height: u32) -> Result<ParsedTx<'a>> {
    let start = reader.rest;
    if reader.byte()? != 0 {
        return Err("unsupported transaction version");
    }
    let kind = reader.byte()?;
    if kind == 0xd3 {
        let raw = reader.blob()?;
        if start.len() - reader.rest.len() > 1 << 20 {
            return Err("oversize EIP155 transaction");
        }
        return Ok(ParsedTx::Ethereum(raw));
    }
    let nonce = reader.u32()?;
    let gas_price = reader.u64()?;
    let gas_limit = reader.u64()?;
    let payer = reader.take(20)?;
    let payload_start = reader.rest;
    let (category, wasm_code) = match kind {
        0xd0 => deploy::decode(reader)?,
        0xd1 | 0xd2 => {
            reader.blob()?;
            if kind == 0xd1 {
                ("invoke-neo", None)
            } else {
                ("invoke-wasm", None)
            }
        }
        _ => return Err("unsupported transaction type"),
    };
    let payload = &payload_start[..payload_start.len() - reader.rest.len()];
    let extras = reader.length()?;
    if extras >= 16 || (height < network().extra_signers && extras != 0) {
        return Err("invalid extra signer count");
    }
    let extra_signers = reader.take(20 * extras)?;
    for (i, signer) in extra_signers.chunks_exact(20).enumerate() {
        if signer == payer
            || extra_signers[..i * 20]
                .chunks_exact(20)
                .any(|other| other == signer)
        {
            return Err("duplicate extra signer");
        }
    }
    let tx_hash = hash(&start[..start.len() - reader.rest.len()]);
    let count = reader.length()?;
    if count > 16 {
        return Err("too many witnesses");
    }
    let witnesses_start = reader.rest;
    for _ in 0..count {
        reader.blob()?;
        reader.blob()?;
    }
    if start.len() - reader.rest.len() > 1 << 20 {
        return Err("oversize transaction");
    }
    Ok(ParsedTx::Native {
        tx: Transaction {
            category,
            thresholds: Vec::new(),
            hash: tx_hash,
            witnesses: count,
            kind,
            nonce,
            gas_price,
            gas_limit,
            payer: payer.try_into().unwrap(),
        },
        payload,
        extra_signers,
        witnesses: &witnesses_start[..witnesses_start.len() - reader.rest.len()],
        wasm: wasm_code,
    })
}

impl ParsedTx<'_> {
    fn verify(self, height: u32, pinned_genesis: bool) -> Result<Transaction> {
        let (mut tx, extra_signers, witnesses, wasm) = match self {
            Self::Ethereum(raw) => return ethereum::decode(raw),
            Self::Native {
                tx,
                extra_signers,
                witnesses,
                wasm,
                ..
            } => (tx, extra_signers, witnesses, wasm),
        };
        let mut r = Reader { rest: witnesses };
        let mut verified = HashSet::new();
        for _ in 0..tx.witnesses {
            let (address, m, n) = witness::verify(&mut r, &tx.hash)?;
            verified.insert(address);
            if n > 1 {
                tx.thresholds.push(format!("{m}of{n}"));
            }
        }
        if !pinned_genesis
            && (!verified.contains(&tx.payer)
                || !extra_signers
                    .chunks_exact(20)
                    .all(|addr| verified.contains(addr))
                || (height >= network().extra_signers
                    && 1 + extra_signers.len() / 20 != verified.len()))
        {
            return Err("signer set mismatch");
        }
        if let Some(code) = wasm {
            deploy::validate_wasm(code)?;
        }
        Ok(tx)
    }
}

fn merkle(mut hashes: Vec<Hash>) -> Hash {
    while hashes.len() > 1 {
        let len = hashes.len();
        for i in 0..len.div_ceil(2) {
            let mut pair = [0; 64];
            pair[..32].copy_from_slice(&hashes[2 * i]);
            pair[32..].copy_from_slice(&hashes[(2 * i + 1).min(len - 1)]);
            hashes[i] = hash(&pair);
        }
        hashes.truncate(len.div_ceil(2));
    }
    hashes.first().copied().unwrap_or_default()
}

struct VerifiedBlock {
    block_root: Hash,
    parent: Hash,
    governance: bool,
    height: u32,
    hash: Hash,
    root: Hash,
    key_count: usize,
    transactions: Vec<(Transaction, std::ops::Range<usize>)>,
}

struct Header<'a> {
    version: u32,
    block_root: Hash,
    consensus: u64,
    next: &'a [u8],
    height: u32,
    timestamp: u32,
    parent: Hash,
    root: Hash,
    payload: &'a [u8],
    hash: Hash,
}
fn read_header<'a>(r: &mut Reader<'a>) -> Result<Header<'a>> {
    let start = r.rest;
    let version = r.u32()?;
    let parent = r.take(32)?.try_into().unwrap();
    let root = r.take(32)?.try_into().unwrap();
    let block_root = r.take(32)?.try_into().unwrap();
    let timestamp = r.u32()?;
    let height = r.u32()?;
    let consensus = r.u64()?;
    let payload = r.blob()?;
    let next = r.take(20)?;
    Ok(Header {
        version,
        block_root,
        consensus,
        next,
        height,
        timestamp,
        parent,
        root,
        payload,
        hash: hash(&start[..start.len() - r.rest.len()]),
    })
}

fn verify_block(raw: &[u8]) -> Result<VerifiedBlock> {
    verify_block_body(raw, BlockUse::Offline)
}
fn check_header_checkpoint(height: u32, hash: Hash, block_root: Hash) -> Result<()> {
    let Some(cp) = network().checkpoints.iter().find(|cp| cp.height == height) else {
        return Ok(());
    };
    if display(hash) != cp.block_hash || display(block_root) != cp.block_root {
        return Err("network header checkpoint mismatch");
    }
    Ok(())
}
#[derive(Clone, Copy, PartialEq)]
enum BlockUse {
    Offline,
    Import,
    Sync(u32),
}
fn verify_block_body(raw: &[u8], mode: BlockUse) -> Result<VerifiedBlock> {
    if raw.len() > MAX_INPUT {
        return Err("oversize block");
    }
    let mut r = Reader { rest: raw };
    let Header {
        parent,
        height,
        root,
        block_root,
        hash: header_hash,
        ..
    } = read_header(&mut r)?;
    check_header_checkpoint(height, header_hash, block_root)?;
    if matches!(mode,BlockUse::Sync(expected) if height!=expected) {
        return Err("peer returned wrong height");
    }
    let pinned_genesis = height == 0;
    if pinned_genesis
        && (raw != network().genesis || display(header_hash) != network().genesis_hash)
    {
        return Err("unexpected genesis block for network");
    }
    let key_count = r.length()?;
    let mut keys = Vec::new();
    for _ in 0..key_count {
        let key = r.blob()?;
        if key.len() != 33 {
            return Err("unsupported header key");
        }
        keys.push(key);
    }
    if (key_count == 0 && !pinned_genesis) || r.length()? != key_count {
        return Err("header signature count mismatch");
    }
    for key in keys {
        signature(&public_key(key)?, &header_hash, r.blob()?)?
    }
    let count = r.u32()?;
    let mut transactions = Vec::new();
    let mut governance = false;
    if mode != BlockUse::Offline && count == 1 {
        let mut probe = Reader { rest: r.rest };
        if let Ok(tx) = node::vbft::governance_transaction(&mut probe, height) {
            transactions.push((tx, raw.len() - r.rest.len()..raw.len() - probe.rest.len()));
            governance = true;
            r = probe;
        }
    }
    let mut remaining = if governance { 0 } else { count };
    while remaining > 0 {
        // Cap temporary framing/verification metadata even for a dense block.
        let n = remaining.min(256);
        let mut batch = Vec::with_capacity(n as usize);
        for _ in 0..n {
            let start = raw.len() - r.rest.len();
            let parsed = parse_transaction(&mut r, height)?;
            batch.push((parsed, start..raw.len() - r.rest.len()));
        }
        let verify = |(parsed, range): (ParsedTx<'_>, _)| {
            Ok((parsed.verify(height, pinned_genesis)?, range))
        };
        if matches!(mode, BlockUse::Sync(_)) && n >= 16 {
            let verified: Result<Vec<_>> = batch.into_par_iter().map(verify).collect();
            transactions.extend(verified?);
        } else {
            for item in batch {
                transactions.push(verify(item)?);
            }
        }
        remaining -= n;
    }
    let mut seen = HashSet::new();
    let mut hashes = Vec::with_capacity(transactions.len());
    for (tx, _) in &transactions {
        if !seen.insert(tx.hash) {
            return Err("duplicate transaction");
        }
        hashes.push(tx.hash);
    }
    if !r.rest.is_empty() {
        return Err("trailing bytes");
    }
    if root != merkle(hashes) {
        return Err("mismatched transaction root");
    }
    Ok(VerifiedBlock {
        block_root,
        parent,
        governance,
        height,
        hash: header_hash,
        root,
        key_count,
        transactions,
    })
}

fn verify(raw: &[u8]) -> Result<String> {
    let b = verify_block(raw)?;
    let mut result = format!(
        "{} {} {} {} {}",
        b.height,
        display(b.hash),
        display(b.root),
        b.key_count,
        b.transactions.len()
    );
    for (tx, range) in b.transactions {
        let tx_hash = tx.hash;
        let size = range.len();
        result.push_str(&format!(
            " {}/{}/{:02x}/{}/{}/{}/{}/{}/{}/{size}",
            display(tx_hash),
            tx.witnesses,
            tx.kind,
            tx.nonce,
            tx.gas_price,
            tx.gas_limit,
            hex::encode(tx.payer),
            tx.category,
            tx.thresholds.join("+")
        ));
    }
    Ok(result)
}

fn main() -> ExitCode {
    let mut args = env::args_os().skip(1).peekable();
    if args.peek().is_some_and(|arg| arg == "--network") {
        args.next();
        let selected = args.next();
        if let Err(e) = network::select(selected.as_deref().and_then(|n| n.to_str())) {
            eprintln!("{e}");
            return ExitCode::from(2);
        }
    }
    let paths: Vec<_> = args.collect();
    if paths.first().is_some_and(|p| p == "node") {
        return match node::run(&paths[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("node: {err}");
                ExitCode::FAILURE
            }
        };
    }
    if paths.first().is_some_and(|p| p == "--modules") {
        if paths.len() == 1 {
            eprintln!("expected module files");
            return ExitCode::FAILURE;
        }
        for path in &paths[1..] {
            let mut data = Vec::new();
            if let Err(e) =
                File::open(path).and_then(|file| file.take(512 * 1024 + 1).read_to_end(&mut data))
            {
                eprintln!("{path:?}: {e}");
                return ExitCode::FAILURE;
            }
            if data.len() > 512 * 1024 {
                eprintln!("outside the deployment envelope");
                return ExitCode::FAILURE;
            }
            let start = std::time::Instant::now();
            let verdict = if deploy::validate_wasm(&data).is_ok() {
                "accept"
            } else {
                "reject"
            };
            let elapsed = start.elapsed().as_nanos();
            println!("{} {verdict} {elapsed}", hex::encode(Sha256::digest(&data)));
        }
        return ExitCode::SUCCESS;
    }
    if paths.first().is_some_and(|p| p == "--bench") {
        return match bench::run(&paths[1..]) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("{e}");
                ExitCode::FAILURE
            }
        };
    }
    if paths.is_empty() {
        eprintln!("usage: ont-offline-verify BLOCK.bin ...");
        return ExitCode::from(2);
    }
    for path in paths {
        let mut raw = Vec::new();
        let outcome = File::open(&path)
            .and_then(|file| file.take(MAX_INPUT as u64 + 1).read_to_end(&mut raw))
            .map_err(|e| e.to_string())
            .and_then(|_| {
                if raw.len() > MAX_INPUT {
                    Err("input exceeds prototype limit".into())
                } else {
                    verify(&raw).map_err(str::to_owned)
                }
            });
        match outcome {
            Ok(line) => println!("{line}"),
            Err(err) => {
                eprintln!("{path:?}: {err}");
                return ExitCode::FAILURE;
            }
        }
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_header_checkpoints() {
        for raw in [
            include_bytes!("../testdata/20942351.bin").as_slice(),
            include_bytes!("../testdata/20951014.bin").as_slice(),
        ] {
            let h = read_header(&mut Reader { rest: raw }).unwrap();
            check_header_checkpoint(h.height, h.hash, h.block_root).unwrap();
            assert!(check_header_checkpoint(h.height, [0; 32], h.block_root).is_err());
            assert!(check_header_checkpoint(h.height, h.hash, [0; 32]).is_err());
        }
    }
    use p256::ecdsa::{signature::Signer, SigningKey};
    use ripemd::Ripemd160;

    // Two deterministic public test identities. Build a correctly signed tx on
    // each side of the rule change, so failure is attributable to signer policy.
    fn signed_invoke(declare_second: bool) -> Vec<u8> {
        let keys = [1u8, 2].map(|n| SigningKey::from_bytes(&[n; 32].into()).unwrap());
        let programs = keys.each_ref().map(|k| {
            let mut program = vec![33];
            program.extend(k.verifying_key().to_encoded_point(true).as_bytes());
            program.push(0xac);
            program
        });
        let addresses = programs
            .each_ref()
            .map(|p| Ripemd160::digest(Sha256::digest(p)));
        let mut raw = vec![0, 0xd1];
        raw.extend([0; 20]);
        raw.extend(addresses[0]);
        raw.push(0); // empty invocation
        raw.push(u8::from(declare_second));
        if declare_second {
            raw.extend(addresses[1]);
        }
        let msg = hash(&raw);
        raw.push(2);
        for (key, program) in keys.iter().zip(programs) {
            let sig: Signature = key.sign(&msg);
            raw.extend([65, 64]);
            raw.extend(sig.to_bytes());
            raw.push(program.len() as u8);
            raw.extend(program);
        }
        raw
    }

    #[test]
    fn signer_activation_boundary() {
        for declare in [false, true] {
            let raw = signed_invoke(declare);
            for (height, expected) in [
                (EXTRA_SIGNERS_MAINNET - 1, !declare),
                (EXTRA_SIGNERS_MAINNET, declare),
            ] {
                assert_eq!(
                    transaction(&mut Reader { rest: &raw }, height).is_ok(),
                    expected
                );
            }
        }
    }
}

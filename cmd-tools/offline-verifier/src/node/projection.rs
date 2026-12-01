// JSON representations shared by the Ontology client transports.
use crate::{
    display, ethereum, hash, parse_transaction, read_header, witness, ParsedTx, Reader, Result,
};
use serde_json::{json, Value};
use sha3::{Digest, Keccak256};

const ALPHABET: &[u8] = b"123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";

pub(super) fn address(raw: &[u8]) -> String {
    let mut bytes = [0u8; 25];
    bytes[0] = 23;
    bytes[1..21].copy_from_slice(raw);
    let checksum = hash(&bytes[..21]);
    bytes[21..].copy_from_slice(&checksum[..4]);
    let mut digits = Vec::with_capacity(35);
    for byte in bytes {
        let mut carry = u16::from(byte);
        for digit in &mut digits {
            carry += 256 * u16::from(*digit);
            *digit = (carry % 58) as u8;
            carry /= 58;
        }
        while carry > 0 {
            digits.push((carry % 58) as u8);
            carry /= 58;
        }
    }
    digits
        .iter()
        .rev()
        .map(|d| ALPHABET[*d as usize] as char)
        .collect()
}

pub(super) fn decode_checked(digits: &[u8]) -> Option<[u8; 25]> {
    let mut bytes = [0u8; 25];
    for d in digits {
        let index = ALPHABET.iter().position(|v| v == d)?;
        let mut carry = index as u16;
        for byte in bytes.iter_mut().rev() {
            carry += u16::from(*byte) * 58;
            *byte = carry as u8;
            carry >>= 8;
        }
        if carry != 0 {
            return None;
        }
    }
    (bytes[0] != 0 && hash(&bytes[..21])[..4] == bytes[21..]).then_some(bytes)
}

pub(super) fn base58_address(text: &str) -> Option<[u8; 20]> {
    if text.len() != 34 {
        return None;
    }
    let bytes = decode_checked(text.as_bytes())?;
    (bytes[0] == 23).then(|| bytes[1..21].try_into().unwrap())
}

/// Go GetAddress accepts Base58 or the 40-character, reversed display hex.
pub(super) fn client_address(text: &str) -> Option<[u8; 20]> {
    if text.len() != 40 {
        return base58_address(text);
    }
    let mut address = [0; 20];
    hex::decode_to_slice(text, &mut address).ok()?;
    address.reverse();
    Some(address)
}

// Supported native calls leave the pinned genesis deployment registry intact.
// Go accepts either a native alias or the hash of its genesis deployment code.
pub(super) fn genesis_contract(addr: [u8; 20], verbose: bool) -> Result<Option<Value>> {
    let (mut r, n) = block_transactions(crate::network().genesis)?;
    for _ in 0..n {
        let ParsedTx::Native {
            tx, payload: raw, ..
        } = parse_transaction(&mut r, 0)?
        else {
            continue;
        };
        if tx.kind != 0xd0 {
            continue;
        }
        let code = Reader { rest: raw }.blob()?;
        let hash: [u8; 20] = ripemd::Ripemd160::digest(sha2::Sha256::digest(code)).into();
        if code == addr || hash == addr {
            return Ok(Some(if verbose {
                payload(0xd0, raw)?
            } else {
                json!(hex::encode(raw))
            }));
        }
    }
    Ok(None)
}
fn payload(kind: u8, data: &[u8]) -> Result<Value> {
    let mut r = Reader { rest: data };
    let code = hex::encode(r.blob()?);
    if kind != 0xd0 {
        return Ok(json!({"Code":code}));
    }
    let vm = r.byte()?;
    let mut field = || r.blob().map(String::from_utf8_lossy);
    Ok(json!({"Code":code,"VmType":if vm==0 {1} else {vm},
        "Name":field()?,"CodeVersion":field()?,"Author":field()?,"Email":field()?,"Description":field()?}))
}

fn tx_info(parsed: ParsedTx<'_>, height: u32) -> Result<Value> {
    let mut attributes = Vec::new();
    let mut signatures = Vec::new();
    let (tx, body) = match parsed {
        ParsedTx::Ethereum(rlp) => (ethereum::decode(rlp)?, json!(hex::encode(rlp))),
        ParsedTx::Native {
            tx,
            payload: data,
            extra_signers,
            witnesses,
            ..
        } => {
            attributes.extend(extra_signers.chunks_exact(20).map(address));
            let mut pairs = Reader { rest: witnesses };
            for _ in 0..tx.witnesses {
                let mut invoke = Reader {
                    rest: pairs.blob()?,
                };
                let (_, m, keys) = witness::program(pairs.blob()?)?;
                let keys: Vec<_> = keys.iter().map(|(_, raw)| hex::encode(raw)).collect();
                let mut sigs = Vec::new();
                while !invoke.rest.is_empty() {
                    sigs.push(hex::encode(witness::push(&mut invoke)?));
                }
                signatures.push(json!({"M":m,"PubKeys":keys,"SigData":if sigs.is_empty(){Value::Null}else{json!(sigs)}}));
            }
            let body = payload(tx.kind, data)?;
            (tx, body)
        }
    };
    Ok(
        json!({"Version":0,"Nonce":tx.nonce,"GasPrice":tx.gas_price,"GasLimit":tx.gas_limit,
        "Payer":address(&tx.payer),"TxType":tx.kind,"Payload":body,"Attributes":attributes,
        "Sigs":signatures,"Hash":display(tx.hash),"Height":height}),
    )
}

pub(super) fn transaction(raw: &[u8], height: u32) -> Result<Value> {
    let mut r = Reader { rest: raw };
    let info = tx_info(parse_transaction(&mut r, height)?, height)?;
    if !r.rest.is_empty() {
        return Err("transaction index length mismatch");
    }
    Ok(info)
}

pub(super) fn block(raw: &[u8], ids_only: bool) -> Result<Value> {
    let mut r = Reader { rest: raw };
    let h = read_header(&mut r)?;
    let mut list = || -> Result<Vec<String>> {
        (0..r.length()?)
            .map(|_| r.blob().map(hex::encode))
            .collect()
    };
    let keys = list()?;
    let signatures = list()?;
    let mut transactions = Vec::new();
    for _ in 0..r.u32()? {
        let parsed = parse_transaction(&mut r, h.height)?;
        let entry = if ids_only {
            let id = match parsed {
                ParsedTx::Ethereum(bytes) => Keccak256::digest(bytes).into(),
                ParsedTx::Native { tx, .. } => tx.hash,
            };
            json!(display(id))
        } else {
            tx_info(parsed, h.height)?
        };
        transactions.push(entry);
    }
    if !r.rest.is_empty() {
        return Err("block has trailing bytes");
    }
    let id = display(h.hash);
    if ids_only {
        return Ok(json!({"Hash":id,"Height":h.height,"Transactions":transactions}));
    }
    Ok(
        json!({"Hash":id,"Size":raw.len(),"Transactions":transactions,"Header":{
        "Version":h.version,"PrevBlockHash":display(h.parent),"TransactionsRoot":display(h.root),
        "BlockRoot":display(h.block_root),"Timestamp":h.timestamp,"Height":h.height,
        "ConsensusData":h.consensus,"ConsensusPayload":hex::encode(h.payload),"NextBookkeeper":address(h.next),
        "Bookkeepers":keys,"SigData":signatures,"Hash":id}}),
    )
}

pub(super) fn block_transactions(raw: &[u8]) -> Result<(Reader<'_>, u32)> {
    let mut r = Reader { rest: raw };
    read_header(&mut r)?;
    for _ in 0..2 {
        for _ in 0..r.length()? {
            r.blob()?;
        }
    }
    let n = r.u32()?;
    Ok((r, n))
}
pub(super) fn tx_count(raw: &[u8]) -> Result<u32> {
    Ok(block_transactions(raw)?.1)
}
pub(super) fn average_price(raw: &[u8], height: u32) -> Result<Option<u64>> {
    let (mut r, n) = block_transactions(raw)?;
    if n == 0 {
        return Ok(None);
    }
    let mut total = 0u64;
    for _ in 0..n {
        let price = match parse_transaction(&mut r, height)? {
            ParsedTx::Ethereum(rlp) => ethereum::decode(rlp)?.gas_price,
            ParsedTx::Native { tx, .. } => tx.gas_price,
        };
        total = total.wrapping_add(price);
    }
    Ok(Some(total / u64::from(n)))
}

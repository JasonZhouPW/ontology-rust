use super::public_key;
use super::{signature, Hash, Reader, Result};
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;

pub(crate) enum WitnessKey {
    P256(p256::ecdsa::VerifyingKey),
    Ed25519(ed25519_dalek::VerifyingKey),
}

impl WitnessKey {
    pub(crate) fn parse(raw: &[u8]) -> Result<Self> {
        if let [0x14, 0x19, bytes @ ..] = raw {
            let bytes = bytes.try_into().map_err(|_| "invalid Ed25519 key length")?;
            return ed25519_dalek::VerifyingKey::from_bytes(bytes)
                .map(Self::Ed25519)
                .map_err(|_| "invalid Ed25519 key");
        }
        public_key(raw).map(Self::P256)
    }

    pub(crate) fn verifies(&self, hash: &Hash, sig: &[u8]) -> bool {
        match self {
            Self::P256(key) => signature(key, hash, sig).is_ok(),
            Self::Ed25519(key) => {
                use ed25519_dalek::Verifier;
                let [0x0a, bytes @ ..] = sig else {
                    return false;
                };
                ed25519_dalek::Signature::from_slice(bytes)
                    .is_ok_and(|s| key.verify(hash, &s).is_ok())
            }
        }
    }

    fn compare(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::P256(a), Self::P256(b)) => a
                .to_encoded_point(false)
                .as_bytes()
                .cmp(b.to_encoded_point(false).as_bytes()),
            (Self::Ed25519(a), Self::Ed25519(b)) => a.as_bytes().cmp(b.as_bytes()),
            (Self::P256(_), Self::Ed25519(_)) => Ordering::Less,
            (Self::Ed25519(_), Self::P256(_)) => Ordering::Greater,
        }
    }
}

pub(crate) fn push<'a>(r: &mut Reader<'a>) -> Result<&'a [u8]> {
    let n = match r.byte()? {
        n @ 1..=75 => usize::from(n),
        76 => usize::from(r.byte()?),
        77 => usize::from(u16::from_le_bytes(r.take(2)?.try_into().unwrap())),
        78 => r.u32()? as usize,
        _ => return Err("expected data push"),
    };
    r.take(n)
}
type WitnessKeys<'a> = Vec<(WitnessKey, &'a [u8])>;
pub(crate) fn program(script: &[u8]) -> Result<(u8, usize, WitnessKeys<'_>)> {
    let (op, body) = script.split_last().ok_or("empty witness")?;
    let mut program = Reader { rest: body };
    let m = match op {
        0xac => 1,
        0xae => match program.byte()? {
            v @ 0x51..=0x60 => usize::from(v - 0x50),
            _ => return Err("invalid multisig threshold"),
        },
        _ => return Err("unknown witness opcode"),
    };
    let mut keys = Vec::new();
    let mut declared = None;
    while !program.rest.is_empty() {
        // The final operand of CHECKMULTISIG encodes the key count.
        if *op == 0xae && program.rest.len() == 1 && matches!(program.rest[0], 0x51..=0x60) {
            declared = Some(usize::from(program.byte()? - 0x50));
            break;
        }
        let bytes = push(&mut program)?;
        if *op == 0xae && program.rest.is_empty() {
            // The reference interprets the last pushed byte string as a big-endian count.
            declared = Some(
                bytes
                    .iter()
                    .try_fold(0usize, |n, b| {
                        n.checked_mul(256)?.checked_add(usize::from(*b))
                    })
                    .ok_or("invalid key count")?,
            );
            break;
        }
        if keys.len() == 16 {
            return Err("too many public keys");
        }
        keys.push((WitnessKey::parse(bytes)?, bytes));
    }
    let n = keys.len();
    if (*op == 0xac && n != 1) || (*op == 0xae && (n < 2 || declared != Some(n) || m > n)) {
        return Err("invalid signature threshold");
    }
    // Go sorts by key algorithm first, then by that algorithm's public key order.
    keys.sort_by(|a, b| a.0.compare(&b.0));
    Ok((*op, m, keys))
}
pub fn verify(reader: &mut Reader, hash: &Hash) -> Result<([u8; 20], usize, usize)> {
    let mut invoke = Reader {
        rest: reader.blob()?,
    };
    let (op, m, keys) = program(reader.blob()?)?;
    let n = keys.len();
    let mut used = [false; 16];
    for _ in 0..m {
        let sig = push(&mut invoke)?;
        let index = keys
            .iter()
            .enumerate()
            .position(|(i, (key, _))| !used[i] && key.verifies(hash, sig))
            .ok_or("signature threshold not satisfied")?;
        used[index] = true;
    }
    while !invoke.rest.is_empty() {
        push(&mut invoke)?;
    }
    let mut canonical = Vec::new();
    if op == 0xae {
        canonical.push(0x50 + m as u8)
    }
    for (_, key) in keys {
        canonical.push(key.len() as u8);
        canonical.extend(key)
    }
    if op == 0xae {
        canonical.push(0x50 + n as u8)
    }
    canonical.push(op);
    Ok((Ripemd160::digest(Sha256::digest(canonical)).into(), m, n))
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::{signature::Signer, Signature, SigningKey};

    #[test]
    fn ed25519_witness_binds_scheme_and_message() {
        let key = ed25519_dalek::SigningKey::from_bytes(&[7; 32]);
        let mut raw = vec![0x14, 0x19];
        raw.extend(key.verifying_key().as_bytes());
        let parsed = WitnessKey::parse(&raw).unwrap();
        let msg = [5; 32];
        let mut sig = vec![0x0a];
        sig.extend(key.sign(&msg).to_bytes());
        assert!(parsed.verifies(&msg, &sig));
        assert!(!parsed.verifies(&[6; 32], &sig));
        assert!(!parsed.verifies(&msg, &sig[1..]));
        sig[0] = 1;
        assert!(!parsed.verifies(&msg, &sig));
    }

    #[test]
    fn two_of_three_uses_distinct_keys_and_canonical_address() {
        let message = [7; 32];
        let keys = [1u8, 2, 3].map(|n| SigningKey::from_bytes(&[n; 32].into()).unwrap());
        let signatures: Vec<Signature> = keys.iter().map(|k| k.sign(&message)).collect();
        let check = |order: [usize; 3], signers: [usize; 2]| {
            let mut invoke = Vec::new();
            for index in signers {
                invoke.push(64);
                invoke.extend(signatures[index].to_bytes());
            }
            let mut script = vec![0x52];
            for index in order {
                script.push(33);
                script.extend(
                    keys[index]
                        .verifying_key()
                        .to_encoded_point(true)
                        .as_bytes(),
                );
            }
            script.extend([0x53, 0xae]);
            let mut bytes = vec![invoke.len() as u8];
            bytes.extend(invoke);
            bytes.push(script.len() as u8);
            bytes.extend(script);
            verify(&mut Reader { rest: &bytes }, &message)
        };
        let expected = check([0, 1, 2], [0, 2]).unwrap();
        assert_eq!(check([2, 0, 1], [2, 0]).unwrap(), expected);
        assert!(check([0, 1, 2], [0, 0]).is_err());
    }
}

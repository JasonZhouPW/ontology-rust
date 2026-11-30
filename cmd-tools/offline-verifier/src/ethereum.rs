use super::{Result, Transaction};
use k256::ecdsa::{RecoveryId, Signature, VerifyingKey};
use rlp::{Rlp, RlpStream};
use sha3::{Digest, Keccak256};

fn integer(bytes: &[u8]) -> Result<u64> {
    if bytes.first() == Some(&0) || bytes.len() > 8 {
        return Err("invalid RLP integer");
    }
    Ok(bytes.iter().fold(0, |v, b| (v << 8) | u64::from(*b)))
}

pub fn decode(raw: &[u8]) -> Result<Transaction> {
    let tx = Rlp::new(raw);
    if !tx.is_list() || tx.item_count() != Ok(9) {
        return Err("expected legacy Ethereum transaction");
    }
    let mut fields = Vec::with_capacity(9);
    let mut canonical = RlpStream::new_list(9);
    for i in 0..9 {
        let item = tx.at(i).map_err(|_| "missing RLP field")?;
        if !item.is_data() {
            return Err("nested RLP field");
        }
        let field = item.data().map_err(|_| "invalid RLP field")?;
        canonical.append(&field);
        fields.push(field);
    }
    if canonical.out().as_ref() != raw {
        return Err("noncanonical RLP");
    }
    let nonce = u32::try_from(integer(fields[0])?).map_err(|_| "nonce overflow")?;
    let wei = integer(fields[1])?;
    let gas_limit = integer(fields[2])?;
    if wei % 1_000_000_000 != 0
        || !matches!(fields[3].len(), 0 | 20)
        || fields[4].first() == Some(&0)
    {
        return Err("invalid legacy transaction fields");
    }
    let v = integer(fields[6])?;
    let chain_id = crate::network().chain_id;
    let parity = v
        .checked_sub(35 + 2 * chain_id)
        .filter(|p| *p <= 1)
        .ok_or("unexpected EIP-155 chain ID")?;
    let mut unsigned = RlpStream::new_list(9);
    for f in &fields[..6] {
        unsigned.append(f);
    }
    unsigned
        .append(&chain_id)
        .append_empty_data()
        .append_empty_data();
    let mut sig = [0; 64];
    for (i, field) in fields[7..].iter().enumerate() {
        if field.is_empty() || field.len() > 32 || field[0] == 0 {
            return Err("invalid signature scalar");
        }
        let end = 32 * (i + 1);
        sig[end - field.len()..end].copy_from_slice(field);
    }
    let sig = Signature::from_slice(&sig).map_err(|_| "invalid signature")?;
    if sig.normalize_s().is_some() {
        return Err("noncanonical high-s signature");
    }
    let digest = Keccak256::digest(unsigned.out());
    let key =
        VerifyingKey::recover_from_prehash(&digest, &sig, RecoveryId::new(parity == 1, false))
            .map_err(|_| "invalid recoverable signature")?;
    let address = Keccak256::digest(&key.to_encoded_point(false).as_bytes()[1..]);
    Ok(Transaction {
        kind: 0xd3,
        nonce,
        gas_price: wei / 1_000_000_000,
        gas_limit,
        payer: address[12..].try_into().unwrap(),
        hash: Keccak256::digest(raw).into(),
        witnesses: 0,
        category: "eip155",
        thresholds: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use k256::ecdsa::SigningKey;

    #[test]
    fn legacy_contract_creation_recovers_signer_and_checks_network() {
        let key = SigningKey::from_bytes(&[2; 32].into()).unwrap();
        let fields = [
            vec![1],
            1_000_000_000u32.to_be_bytes().to_vec(),
            vec![0x52, 0x08],
            vec![],
            vec![],
            vec![1, 2, 3],
        ];
        let prefix = || {
            let mut stream = RlpStream::new_list(9);
            for f in &fields {
                stream.append(&f.as_slice());
            }
            stream
        };
        let mut unsigned = prefix();
        unsigned
            .append(&58u64)
            .append_empty_data()
            .append_empty_data();
        let (sig, id) = key
            .sign_digest_recoverable(Keccak256::new_with_prefix(unsigned.out()))
            .unwrap();
        let signed = |chain: u64| {
            let mut stream = prefix();
            stream.append(&(chain * 2 + 35 + u64::from(id.to_byte())));
            for scalar in sig.to_bytes().chunks_exact(32) {
                let first = scalar.iter().position(|b| *b != 0).unwrap();
                stream.append(&&scalar[first..]);
            }
            stream.out()
        };
        let tx = decode(&signed(58)).unwrap();
        let public = key.verifying_key().to_encoded_point(false);
        assert_eq!(&tx.payer, &Keccak256::digest(&public.as_bytes()[1..])[12..]);
        assert_eq!((tx.nonce, tx.gas_price, tx.gas_limit), (1, 1, 21000));
        assert!(decode(&signed(5851)).is_err());
    }
}

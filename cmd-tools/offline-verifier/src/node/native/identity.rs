use super::*;
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};

pub(super) fn invoke(
    s: &mut Storage,
    c: &mut Context,
    m: &str,
    r: &mut Reader,
) -> NodeResult<Vec<u8>> {
    if m == "addProof" {
        return Err("property proof in OntID document is unsupported by protocol".into());
    }
    let did = r.blob()?;
    if did.is_empty() || did.len() > 255 {
        return Err("invalid OntID length".into());
    }
    let k = key(3, &[&[did.len() as u8], did]);
    let state = stored(s, &k)?.and_then(|b| b.first().copied()).unwrap_or(0);
    let mut pk_key = k.clone();
    pk_key.push(1);
    match m {
        "regIDWithPublicKey" => {
            if !services::valid_did(did) || state != 0 {
                return Err("invalid or previously registered OntID".into());
            }
            let pk = r.blob()?;
            crate::witness::WitnessKey::parse(pk)?;
            let mut program = vec![u8::try_from(pk.len())?];
            program.extend(pk);
            program.push(0xac);
            c.require(&Ripemd160::digest(Sha256::digest(program)).into())?;
            if s.contains_key(&pk_key) {
                return Err("inconsistent pre-existing OntID owner record".into());
            }
            let modern = c.height >= c.network.new_ontid;
            let mut owner = Vec::new();
            varbytes(&mut owner, pk);
            owner.push(0);
            if modern {
                varbytes(&mut owner, did);
                owner.extend([1, 1]);
                let mut time_key = k.clone();
                time_key.push(6);
                s.insert(time_key, item(0, &c.time.to_le_bytes()));
            }
            s.insert(pk_key, item(u8::from(modern), &owner));
            s.insert(k, item(0, &[1]));
            c.notify(3, json!(["Register", std::str::from_utf8(did)?]));
            Ok(vec![1])
        }
        "getKeyState" => {
            let index = number(r)? as u32;
            if state != 1 {
                return Ok(Vec::new());
            }
            let (version, bytes) = value(s.get(&pk_key).ok_or("missing owner record")?)?;
            if version > 1 {
                return Err("unknown owner record version".into());
            }
            let mut r = Reader { rest: bytes };
            let mut result = None;
            let mut i = 0u32;
            while !r.rest.is_empty() {
                r.blob()?;
                let revoked = boolean(&mut r)?;
                if version == 1 {
                    r.blob()?;
                    boolean(&mut r)?;
                    boolean(&mut r)?;
                }
                i += 1;
                if i == index {
                    result = Some(revoked);
                }
            }
            Ok(if result.ok_or("invalid owner index")? {
                b"revoked".to_vec()
            } else {
                b"in use".to_vec()
            })
        }
        _ => Err(format!("native handler pending: OntID/{m}").into()),
    }
}
fn boolean(r: &mut Reader) -> NodeResult<bool> {
    match r.byte()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err("invalid boolean".into()),
    }
}

use super::*;
use ripemd::Ripemd160;
use sha2::{Digest, Sha256};

/// Native Auth roles. Keys use the wire-order contract address followed by the role namespace.
pub(super) struct Assignment<'a> {
    method: &'a str,
    target: Address,
    admin: &'a [u8],
    role: &'a [u8],
    entries: Vec<&'a [u8]>,
    owner: u32,
}

impl<'a> Assignment<'a> {
    pub(super) fn decode(method: &'a str, r: &mut Reader<'a>) -> NodeResult<Self> {
        let target = read_addr(r)?;
        let admin = r.blob()?;
        let role = r.blob()?;
        let mut entries = Vec::new();
        for _ in 0..number(r)? {
            let entry = r.blob()?;
            if method == "assignOntIDsToRole" && !services::valid_did(entry) {
                return Err("invalid role member OntID".into());
            }
            entries.push(entry);
        }
        Ok(Self {
            method,
            target,
            admin,
            role,
            entries,
            owner: number(r)? as u32,
        })
    }
    fn auth_key(&self, kind: u8, suffix: &[u8]) -> Vec<u8> {
        key(6, &[&self.target, &[kind], suffix])
    }
    fn did_key(&self) -> NodeResult<Vec<u8>> {
        Ok(key(3, &[&[u8::try_from(self.admin.len())?], self.admin]))
    }
    pub(super) fn inputs(&self) -> NodeResult<Vec<Vec<u8>>> {
        let did = self.did_key()?;
        let mut pk = did.clone();
        pk.push(1);
        let mut keys = vec![self.auth_key(1, &[]), did, pk];
        if self.method == "assignFuncsToRole" {
            keys.push(self.auth_key(2, self.role));
        } else {
            for person in &self.entries {
                keys.push(self.auth_key(3, person));
                keys.push(self.auth_key(4, person));
            }
        }
        Ok(keys)
    }
    fn verify_owner(&self, s: &Storage, c: &Context) -> NodeResult<()> {
        let mut k = self.did_key()?;
        if stored(s, &k)? != Some(&[1][..]) {
            return Err("unregistered role administrator".into());
        }
        k.push(1);
        let (version, owners) = value(s.get(&k).ok_or("missing OntID owner list")?)?;
        let mut r = Reader { rest: owners };
        for index in 1..=self.owner {
            let pk = r.blob()?;
            let revoked = r.byte()?;
            match version {
                0 => (),
                1 => {
                    r.blob()?;
                    r.take(2)?;
                }
                _ => return Err("unknown OntID owner version".into()),
            }
            if index == self.owner && revoked == 0 {
                crate::public_key(pk)?;
                let mut program = vec![33];
                program.extend(pk);
                program.push(0xac);
                let signer: Address = Ripemd160::digest(Sha256::digest(program)).into();
                // Inside OntID.verifySignature the immediate caller is Auth.
                if c.witnesses.contains(&signer) || signer == address(6) {
                    return Ok(());
                }
                return Err("administrator witness missing".into());
            }
        }
        Err("invalid or revoked OntID owner".into())
    }
    pub(super) fn apply(&self, s: &Storage, c: &mut Context) -> NodeResult<(bool, Storage)> {
        let mut delta = Storage::new();
        let admin = stored(s, &self.auth_key(1, &[]))?.ok_or("missing contract admin")?;
        let granted = admin == self.admin;
        if granted {
            self.verify_owner(s, c)?;
            if self.method == "assignFuncsToRole" {
                let k = self.auth_key(2, self.role);
                let mut names = BTreeSet::new();
                if let Some(raw) = stored(s, &k)? {
                    let mut r = Reader { rest: raw };
                    for _ in 0..r.u32()? {
                        names.insert(r.blob()?);
                    }
                }
                names.extend(self.entries.iter().copied());
                names.remove(&[][..]);
                let mut bytes = u32::try_from(names.len())?.to_le_bytes().to_vec();
                for name in names {
                    varbytes(&mut bytes, name);
                }
                delta.insert(k, item(0, &bytes));
            } else {
                for person in &self.entries {
                    let k = self.auth_key(3, person);
                    if delta.contains_key(&k) {
                        continue;
                    }
                    let previous = stored(s, &k)?;
                    let mut previous_count = 0u32;
                    let mut tokens = &[][..];
                    if let Some(raw) = previous {
                        let mut r = Reader { rest: raw };
                        previous_count = r.u32()?;
                        tokens = r.rest;
                        let mut has_role = false;
                        for _ in 0..previous_count {
                            has_role |= r.blob()? == self.role;
                            r.take(5)?;
                        }
                        if !r.rest.is_empty() {
                            return Err("invalid role tokens".into());
                        }
                        if has_role || self.delegated(s, person, c.time)? {
                            continue;
                        }
                    }
                    let mut bytes = previous_count
                        .checked_add(1)
                        .ok_or("role token count overflow")?
                        .to_le_bytes()
                        .to_vec();
                    bytes.extend(tokens);
                    varbytes(&mut bytes, self.role);
                    bytes.extend(4_102_488_000u32.to_le_bytes()); // 2100-01-01 12:00 UTC
                    bytes.push(2);
                    delta.insert(k, item(0, &bytes));
                }
            }
        }
        let mut target = self.target;
        target.reverse();
        c.notify(6, json!([self.method, hex::encode(target), granted]));
        Ok((granted, delta))
    }
    fn delegated(&self, s: &Storage, person: &[u8], now: u32) -> NodeResult<bool> {
        if let Some(raw) = stored(s, &self.auth_key(4, person))? {
            let mut r = Reader { rest: raw };
            for _ in 0..r.u32()? {
                r.blob()?;
                let role = r.blob()?;
                let expiry = r.u32()?;
                r.byte()?;
                if role == self.role && now < expiry {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

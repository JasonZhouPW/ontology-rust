use super::*;
use crate::witness::WitnessKey;

struct Header<'a> {
    chain: u64,
    height: u32,
    hash: crate::Hash,
    payload: &'a [u8],
    keys: Vec<(&'a [u8], WitnessKey)>,
    signatures: Vec<&'a [u8]>,
}
impl<'a> Header<'a> {
    fn decode(raw: &'a [u8]) -> NodeResult<Self> {
        let mut r = Reader { rest: raw };
        if r.u32()? != 0 {
            return Err("unsupported cross-chain header version".into());
        }
        let chain = r.u64()?;
        r.take(4 * 32 + 4)?;
        let height = r.u32()?;
        r.u64()?;
        let payload = r.blob()?;
        r.take(20)?;
        let hash = crate::hash(&raw[..raw.len() - r.rest.len()]);
        let mut keys = Vec::new();
        for _ in 0..r.length()? {
            let k = r.blob()?;
            keys.push((k, WitnessKey::parse(k)?));
        }
        let mut signatures = Vec::new();
        for _ in 0..r.length()? {
            signatures.push(r.blob()?);
        }
        Ok(Self {
            chain,
            height,
            hash,
            payload,
            keys,
            signatures,
        })
    }
    fn key(&self, prefix: &[u8], suffix: &[u8]) -> Vec<u8> {
        key(8, &[prefix, &self.chain.to_le_bytes(), suffix])
    }
    fn key_heights(&self, s: &Storage) -> NodeResult<Vec<u32>> {
        let mut heights = Vec::new();
        if let Some(b) = stored(s, &self.key(b"keyHeights", &[]))? {
            let mut r = Reader { rest: b };
            for _ in 0..number(&mut r)? {
                heights.push(number(&mut r)?.try_into()?)
            }
        }
        Ok(heights)
    }
    fn verify(&self, s: &Storage) -> NodeResult<()> {
        let h = self
            .key_heights(s)?
            .into_iter()
            .find(|h| *h < self.height)
            .ok_or("missing previous cross-chain committee height")?;
        let v = stored(s, &self.key(b"consensusPeer", &h.to_le_bytes()))?
            .ok_or("missing cross-chain committee")?;
        let mut r = Reader { rest: v };
        number(&mut r)?;
        u32::try_from(number(&mut r)?)?;
        let mut peers = BTreeSet::new();
        for _ in 0..number(&mut r)? {
            u32::try_from(number(&mut r)?)?;
            peers.insert(r.blob()?);
        }
        let mut seen = BTreeSet::new();
        for (raw, _) in &self.keys {
            if !peers.contains(hex::encode(raw).as_bytes()) || !seen.insert(*raw) {
                return Err("unknown or repeated cross-chain signer".into());
            }
        }
        let n = self.keys.len();
        if n == 0 || 3 * n < 2 * peers.len() || self.signatures.len() < n {
            return Err("incomplete cross-chain certificate".into());
        }
        let mut unmatched: Vec<_> = self.keys.iter().map(|(_, key)| key).collect();
        for sig in &self.signatures[..n] {
            let pos = unmatched
                .iter()
                .position(|key| key.verifies(&self.hash, sig))
                .ok_or("invalid cross-chain signature")?;
            unmatched.remove(pos);
        }
        Ok(())
    }
    fn save(&self, s: &mut Storage, c: &mut Context, raw: &[u8]) -> NodeResult<()> {
        let info: Value = serde_json::from_slice(self.payload)?;
        validate_block_info(&info)?;
        let height = self.height.to_le_bytes();
        s.insert(self.key(b"blockHeader", &self.hash), item(0, raw));
        s.insert(self.key(b"headerIndex", &height), item(0, &self.hash));
        s.insert(self.key(b"currentHeight", &[]), item(0, &height));
        c.notify(
            8,
            json!([self.chain, self.height, crate::display(self.hash), c.height]),
        );
        if let Some(cfg) = info.get("new_chain_config").filter(|v| !v.is_null()) {
            let mut peers = BTreeMap::new();
            for p in cfg["peers"]
                .as_array()
                .ok_or("missing cross-chain peer list")?
            {
                peers.insert(
                    p["id"].as_str().ok_or("missing peer id")?,
                    u32::try_from(p["index"].as_u64().ok_or("missing peer index")?)?,
                );
            }
            let mut out = Vec::new();
            for n in [
                u128::from(self.chain),
                u128::from(self.height),
                peers.len() as u128,
            ] {
                varbytes(&mut out, &neo(n))
            }
            for (pk, index) in peers.into_iter().rev() {
                varbytes(&mut out, &neo(index.into()));
                varbytes(&mut out, pk.as_bytes())
            }
            s.insert(self.key(b"consensusPeer", &height), item(0, &out));
            let mut heights = self.key_heights(s)?;
            heights.push(self.height);
            heights.sort_unstable_by(|a, b| b.cmp(a));
            out.clear();
            varbytes(&mut out, &neo(heights.len() as u128));
            for h in heights {
                varbytes(&mut out, &neo(h.into()))
            }
            s.insert(self.key(b"keyHeights", &[]), item(0, &out));
        }
        Ok(())
    }
}

pub(super) fn invoke(
    s: &mut Storage,
    c: &mut Context,
    m: &str,
    r: &mut Reader,
) -> NodeResult<Vec<u8>> {
    match m {
        "syncGenesisHeader" => {
            let raw = r.blob()?;
            require_operator(s, c)?;
            Header::decode(raw)?.save(s, c, raw)?;
        }
        "syncBlockHeader" => {
            read_addr(r)?;
            for _ in 0..number(r)? {
                let raw = r.blob()?;
                let header = Header::decode(raw)?;
                if let Some(existing) =
                    stored(s, &header.key(b"headerIndex", &header.height.to_le_bytes()))?
                {
                    if let Some(bytes) = stored(s, &header.key(b"blockHeader", existing))? {
                        Header::decode(bytes)?;
                        continue;
                    }
                }
                header.verify(s)?;
                header.save(s, c, raw)?;
            }
        }
        _ => return Err("unknown HeaderSync method".into()),
    }
    Ok(vec![1])
}

// Go decodes the whole VBFT payload before applying a committee update.
// Validate the typed fields even when this header carries no new committee.
fn validate_block_info(v: &Value) -> NodeResult<()> {
    use base64::{engine::general_purpose::STANDARD, Engine};
    if !v.is_object() {
        return Err("invalid cross-chain consensus payload".into());
    }
    let uint = |v: &Value| -> NodeResult<()> {
        if !v.is_null() {
            u32::try_from(v.as_u64().ok_or("invalid VBFT integer")?)?;
        }
        Ok(())
    };
    for name in ["leader", "last_config_block_num"] {
        uint(&v[name])?
    }
    for name in ["vrf_value", "vrf_proof"] {
        if !v[name].is_null() {
            let data = v[name].as_str().ok_or("invalid encoded VRF bytes")?;
            STANDARD.decode(data)?;
        }
    }
    let cfg = &v["new_chain_config"];
    if cfg.is_null() {
        return Ok(());
    }
    if !cfg.is_object() {
        return Err("invalid cross-chain config".into());
    }
    for name in ["version", "view", "n", "c", "MaxBlockChangeView"] {
        uint(&cfg[name])?
    }
    for name in [
        "block_msg_delay",
        "hash_msg_delay",
        "peer_handshake_timeout",
    ] {
        if !cfg[name].is_null() && cfg[name].as_i64().is_none() {
            return Err("invalid VBFT duration".into());
        }
    }
    if !cfg["pos_table"].is_null() {
        for n in cfg["pos_table"]
            .as_array()
            .ok_or("invalid position table")?
        {
            uint(n)?
        }
    }
    Ok(())
}

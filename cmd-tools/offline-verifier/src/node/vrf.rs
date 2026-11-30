// Ontology P-256 VRF verification; transcript ordering matches ontology-crypto/vrf.
use super::NodeResult;
use base64::{engine::general_purpose::STANDARD, Engine};
use p256::{
    elliptic_curve::{sec1::ToEncodedPoint, PrimeField},
    ProjectivePoint as Point, PublicKey, Scalar,
};
use serde_json::Value;
use sha2::{Digest, Sha256, Sha512};

fn point(bytes: &[u8]) -> NodeResult<Point> {
    Ok(Point::from(
        *PublicKey::from_sec1_bytes(bytes)
            .map_err(|_| "invalid VRF point")?
            .as_affine(),
    ))
}

fn field(payload: &Value, name: &str, len: usize) -> NodeResult<Vec<u8>> {
    let encoded = payload[name].as_str().ok_or("missing VRF field")?;
    if encoded.len() != len.div_ceil(3) * 4 {
        return Err("invalid VRF field size".into());
    }
    let bytes = STANDARD.decode(encoded)?;
    if bytes.len() != len {
        return Err("invalid VRF byte length".into());
    }
    Ok(bytes)
}

pub(super) fn verify(key: &[u8], height: u32, previous: &Value, current: &Value) -> NodeResult<()> {
    let prev = field(previous, "vrf_value", 65)?;
    let message = serde_json::to_vec(
        &serde_json::json!({"block_num":height,"prev_vrf":STANDARD.encode(prev)}),
    )?;
    let pk = point(key)?;
    let output = field(current, "vrf_value", 65)?;
    if output[0] != 4 {
        return Err("expected uncompressed VRF point".into());
    }
    let gamma = point(&output)?;
    let proof = field(current, "vrf_proof", 64)?;
    let scalar = |bytes: &[u8]| -> NodeResult<Scalar> {
        let repr: [u8; 32] = bytes.try_into()?;
        Option::from(Scalar::from_repr(repr.into())).ok_or_else(|| "invalid VRF scalar".into())
    };
    let s = scalar(&proof[..32])?;
    let t = scalar(&proof[32..])?;
    if Suite::Ontology.matches(&message, pk, gamma, s, t)?
        || (height < crate::network().quorum
            && Suite::Genesis.matches(&message, pk, gamma, s, t)?)
    {
        return Ok(());
    }
    Err("VBFT VRF mismatch".into())
}

// Historical block sync in Go authenticates the certificate. Also verify the
// proposal proof against the implementations used by the historical nodes.
enum Suite {
    Ontology,
    Genesis,
}
impl Suite {
    fn digest(&self, counter: u32, bytes: &[u8]) -> [u8; 32] {
        match self {
            Self::Ontology => Sha256::new()
                .chain_update(counter.to_be_bytes())
                .chain_update(bytes)
                .finalize()
                .into(),
            Self::Genesis => Sha512::new()
                .chain_update(counter.to_be_bytes())
                .chain_update(bytes)
                .finalize()[..32]
                .try_into()
                .unwrap(),
        }
    }
    fn matches(
        &self,
        message: &[u8],
        pk: Point,
        gamma: Point,
        s: Scalar,
        t: Scalar,
    ) -> NodeResult<bool> {
        let mut seed = match self {
            Self::Ontology => pk.to_affine().to_encoded_point(false).as_bytes().to_vec(),
            Self::Genesis => Vec::new(),
        };
        seed.extend_from_slice(message);
        let h = (0..100u32)
            .find_map(|counter| {
                let digest = self.digest(counter, &seed);
                let mut compressed = [2u8; 33];
                compressed[1..].copy_from_slice(&digest);
                point(&compressed).ok()
            })
            .ok_or("VRF hash to curve failed")?;
        let g = Point::GENERATOR;
        let mut transcript = Vec::with_capacity(6 * 65);
        for p in [g, h, pk, gamma, g * t + pk * s, h * t + gamma * s] {
            let bytes = p.to_affine().to_encoded_point(false);
            if bytes.as_bytes().len() != 65 {
                return Err("identity in VRF transcript".into());
            }
            transcript.extend_from_slice(bytes.as_bytes());
        }
        for i in 0..100u32 {
            let digest = self.digest(i, &transcript);
            if let Some(k) = Option::<Scalar>::from(Scalar::from_repr(digest.into())) {
                let challenge = k + Scalar::ONE;
                if challenge != Scalar::ZERO {
                    return Ok(challenge == s);
                }
            }
        }
        Err("VRF challenge limit".into())
    }
}

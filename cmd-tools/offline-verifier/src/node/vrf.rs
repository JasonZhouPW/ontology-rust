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
        let h = self.hash_point(message, pk)?;
        let g = Point::GENERATOR;
        Ok(self.challenge(h, pk, gamma, g * t + pk * s, h * t + gamma * s)? == s)
    }
    fn hash_point(&self, message: &[u8], pk: Point) -> NodeResult<Point> {
        let mut seed = match self {
            Self::Ontology => pk.to_affine().to_encoded_point(false).as_bytes().to_vec(),
            Self::Genesis => Vec::new(),
        };
        seed.extend_from_slice(message);
        (0..100u32)
            .find_map(|counter| {
                let digest = self.digest(counter, &seed);
                let mut compressed = [2u8; 33];
                compressed[1..].copy_from_slice(&digest);
                point(&compressed).ok()
            })
            .ok_or_else(|| "VRF hash to curve failed".into())
    }
    fn challenge(
        &self,
        h: Point,
        pk: Point,
        gamma: Point,
        u: Point,
        v: Point,
    ) -> NodeResult<Scalar> {
        let g = Point::GENERATOR;
        let mut transcript = Vec::with_capacity(6 * 65);
        for p in [g, h, pk, gamma, u, v] {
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
                    return Ok(challenge);
                }
            }
        }
        Err("VRF challenge limit".into())
    }
}

// Domain separation keeps the deterministic VRF nonce independent of ECDSA.
// Rebuilding the same local proposal after a crash must reproduce the proof.
pub(super) fn prove(
    key: &p256::ecdsa::SigningKey,
    height: u32,
    parent_vrf: &str,
) -> NodeResult<(Vec<u8>, Vec<u8>)> {
    use p256::elliptic_curve::{Curve, FieldBytesEncoding};
    use zeroize::Zeroizing;
    let msg = serde_json::to_vec(&serde_json::json!({"block_num":height,"prev_vrf":parent_vrf}))?;
    let pk = Point::from(*key.verifying_key().as_affine());
    let suite = Suite::Ontology;
    let h = suite.hash_point(&msg, pk)?;
    let secret = key.as_nonzero_scalar().as_ref();
    let gamma = h * secret;
    let secret_bytes = Zeroizing::new(key.to_bytes());
    let nonce_bytes = Zeroizing::new(rfc6979::generate_k::<Sha256, _>(
        &secret_bytes,
        &FieldBytesEncoding::<p256::NistP256>::encode_field_bytes(&p256::NistP256::ORDER),
        &Sha256::digest(&msg),
        b"Ontology Rust local VBFT VRF v1",
    ));
    let nonce = Zeroizing::new(
        Option::<Scalar>::from(Scalar::from_repr(*nonce_bytes)).ok_or("invalid VRF nonce")?,
    );
    let c = suite.challenge(h, pk, gamma, Point::GENERATOR * *nonce, h * *nonce)?;
    let response = *nonce - c * secret;
    let mut proof = c.to_bytes().to_vec();
    proof.extend(response.to_bytes());
    Ok((
        gamma
            .to_affine()
            .to_encoded_point(false)
            .as_bytes()
            .to_vec(),
        proof,
    ))
}

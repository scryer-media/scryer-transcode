//! Identities, signatures, fingerprints and checksums.
//!
//! ML-DSA-87 (FIPS 204) for identities, BLAKE3 for fingerprints and key
//! derivation, CRC64-NVMe for block integrity. No curves.

use ml_dsa::{EncodedSignature, EncodedVerifyingKey, MlDsa87, Signature, SigningKey, VerifyingKey};
use zeroize::Zeroizing;

/// ML-DSA context string for every signature on the link.
pub(crate) const SIG_CTX: &[u8] = b"scryer-transcode-link/1";

/// Bytes from the operating system's random source.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).expect("system random source");
    b
}

pub fn hex(b: &[u8]) -> String {
    const D: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(b.len() * 2);
    for x in b {
        s.push(D[(x >> 4) as usize] as char);
        s.push(D[(x & 15) as usize] as char);
    }
    s
}

pub fn unhex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim();
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// BLAKE3 fingerprint of an ML-DSA public key, lower-case hex.
pub fn fingerprint(public: &[u8]) -> String {
    blake3::hash(public).to_hex().to_string()
}

/// A worker's id at the core: the fingerprint of its public key.
pub fn worker_id(public: &[u8]) -> String {
    fingerprint(public)
}

/// Whether two secrets (enrolment tokens) are equal, in time that depends
/// only on their lengths: both are hashed and the digests compared in
/// constant time.
pub fn secret_eq(a: &[u8], b: &[u8]) -> bool {
    blake3::hash(a) == blake3::hash(b)
}

/// CRC64-NVMe of a block (READ answers, uploads, the CRC exchange).
pub fn crc64(data: &[u8]) -> u64 {
    crc_turbo::crc64_nvme(data)
}

/// An ML-DSA-87 identity. The private key is its 32-byte seed (FIPS 204 ξ).
pub struct Identity {
    seed: Zeroizing<[u8; 32]>,
    sk: SigningKey<MlDsa87>,
    public: Vec<u8>,
}

impl Identity {
    pub fn generate() -> Self {
        Self::from_seed(random())
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        let sk = SigningKey::<MlDsa87>::from_seed(&seed.into());
        let public = sk.expanded_key().verifying_key().encode().to_vec();
        Self { seed: Zeroizing::new(seed), sk, public }
    }

    /// The private key. Store it only where the owner alone can read it.
    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn public(&self) -> &[u8] {
        &self.public
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(&self.public)
    }

    /// ML-DSA-87, deterministic variant (FIPS 204 §3.4), with the link's
    /// context, over the concatenation of `parts`.
    pub fn sign(&self, parts: &[&[u8]]) -> Vec<u8> {
        let msg = parts.concat();
        self.sk.expanded_key().sign_deterministic(&msg, SIG_CTX).expect("ML-DSA sign").encode().to_vec()
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").field("fingerprint", &self.fingerprint()).finish_non_exhaustive()
    }
}

/// Verify an ML-DSA-87 signature made by [`Identity::sign`].
pub fn verify(public: &[u8], parts: &[&[u8]], sig: &[u8]) -> bool {
    let Ok(pk) = EncodedVerifyingKey::<MlDsa87>::try_from(public) else { return false };
    let Ok(es) = EncodedSignature::<MlDsa87>::try_from(sig) else { return false };
    let Some(sig) = Signature::<MlDsa87>::decode(&es) else { return false };
    VerifyingKey::<MlDsa87>::decode(&pk).verify_with_context(&parts.concat(), SIG_CTX, &sig)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signatures_verify_only_for_their_key_and_message() {
        let a = Identity::generate();
        let b = Identity::generate();
        let sig = a.sign(&[b"one", b"two"]);
        assert!(verify(a.public(), &[b"onetwo"], &sig));
        assert!(!verify(b.public(), &[b"onetwo"], &sig));
        assert!(!verify(a.public(), &[b"onetwo!"], &sig));
        assert!(!verify(a.public(), &[b"onetwo"], &sig[1..]));
        assert!(!verify(&a.public()[1..], &[b"onetwo"], &sig));
    }

    #[test]
    fn a_seed_restores_the_same_identity() {
        let a = Identity::generate();
        let b = Identity::from_seed(*a.seed());
        assert_eq!(a.public(), b.public());
        assert_eq!(a.fingerprint().len(), 64);
    }

    #[test]
    fn hex_round_trips() {
        let b = random::<33>();
        assert_eq!(unhex(&hex(&b)).unwrap(), b);
        assert_eq!(unhex("abc"), None);
        assert_eq!(unhex("zz"), None);
    }

    #[test]
    fn crc64_is_nvme() {
        // The CRC-64/NVME check value.
        assert_eq!(crc64(b"123456789"), 0xae8b_1486_0a79_9888);
    }
}

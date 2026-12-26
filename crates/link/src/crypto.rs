//! Identities, signatures, fingerprints and checksums.
//!
//! ML-DSA-87 (FIPS 204) for identities, BLAKE3 for fingerprints and key
//! derivation, CRC64-NVMe for block integrity. No curves.

use aws_lc_rs::signature::{KeyPair, ML_DSA_87, ML_DSA_87_SIGNING, ParsedPublicKey, PqdsaKeyPair};
use zeroize::Zeroizing;

/// What every signature on the link is for. It leads the bytes that are
/// signed, behind its own length, so that a signature made for anything else
/// with the same key is not one of the link's.
pub(crate) const SIG_CTX: &[u8] = b"scryer-transcode-link/1";

/// The bytes a signature over `parts` is made on.
fn signed(purpose: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(1 + purpose.len() + parts.iter().map(|part| part.len()).sum::<usize>());
    bytes.push(purpose.len() as u8);
    bytes.extend_from_slice(purpose);
    parts.iter().for_each(|part| bytes.extend_from_slice(part));
    bytes
}

/// Bytes from the operating system's random source.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0u8; N];
    aws_lc_rs::rand::fill(&mut b).expect("system random source");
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
    pair: PqdsaKeyPair,
}

impl Identity {
    pub fn generate() -> Self {
        Self::from_seed(random())
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        let seed = Zeroizing::new(seed);
        let pair = PqdsaKeyPair::from_seed(&ML_DSA_87_SIGNING, &seed[..]).expect("an ML-DSA-87 key from its 32-byte seed");
        Self { seed, pair }
    }

    /// The private key. Store it only where the owner alone can read it.
    pub fn seed(&self) -> &[u8; 32] {
        &self.seed
    }

    pub fn public(&self) -> &[u8] {
        self.pair.public_key().as_ref()
    }

    pub fn fingerprint(&self) -> String {
        fingerprint(self.public())
    }

    /// ML-DSA-87, hedged variant (FIPS 204 §3.4), over what the link signs
    /// for and the concatenation of `parts`. Two signatures over the same parts
    /// differ; each verifies.
    pub fn sign(&self, parts: &[&[u8]]) -> Vec<u8> {
        let mut sig = vec![0; ML_DSA_87_SIGNING.signature_len()];
        self.pair.sign(&signed(SIG_CTX, parts), &mut sig).expect("ML-DSA sign");
        sig
    }
}

impl std::fmt::Debug for Identity {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Identity").field("fingerprint", &self.fingerprint()).finish_non_exhaustive()
    }
}

/// Verify an ML-DSA-87 signature made by [`Identity::sign`].
pub fn verify(public: &[u8], parts: &[&[u8]], sig: &[u8]) -> bool {
    // The parser takes an X.509 encoding too; on the link a key is only ever
    // its raw bytes, which its fingerprint is made of.
    if public.len() != ML_DSA_87_SIGNING.public_key_len() {
        return false;
    }
    let Ok(key) = ParsedPublicKey::new(&ML_DSA_87, public) else { return false };
    key.verify_sig(&signed(SIG_CTX, parts), sig).is_ok()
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

    /// A saved seed gives the key its peers pinned, and a signature made
    /// before still verifies.
    #[test]
    fn a_fixed_seed_gives_the_known_key_and_its_signature_verifies() {
        let id = Identity::from_seed([7; 32]);
        assert_eq!(id.public().len(), 2592);
        assert_eq!(id.fingerprint(), "a0d56642299d27b57f6dfea55da9fedd68d6e11fff14e775c01ce260a13dae93");
        let sig = unhex(crate::vectors::ML_DSA_87_SIGNATURE).unwrap();
        assert_eq!(sig.len(), 4627);
        assert!(verify(id.public(), &[b"one", b"two"], &sig));
        assert!(!verify(id.public(), &[b"one", b"tow"], &sig));
        assert_eq!(id.sign(&[b"onetwo"]).len(), sig.len());
    }

    #[test]
    fn a_signature_made_for_something_else_does_not_verify() {
        let id = Identity::generate();
        for message in [signed(b"", &[b"onetwo"]), signed(b"scryer-transcode-link/2", &[b"onetwo"]), b"onetwo".to_vec()] {
            let mut sig = vec![0; ML_DSA_87_SIGNING.signature_len()];
            id.pair.sign(&message, &mut sig).unwrap();
            assert!(!verify(id.public(), &[b"onetwo"], &sig));
        }
    }

    #[test]
    fn a_public_key_is_taken_only_as_its_raw_bytes() {
        use aws_lc_rs::encoding::{AsDer, PublicKeyX509Der};
        let id = Identity::generate();
        let sig = id.sign(&[b"onetwo"]);
        let der: PublicKeyX509Der<'_> = id.pair.public_key().as_der().unwrap();
        assert!(!verify(der.as_ref(), &[b"onetwo"], &sig));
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

//! Pairing: how an applicant the core does not know yet asks to be let in. A
//! worker without an enrolment string is one [`Kind`] of applicant.
//!
//! The two keys are pinned by a short code both sides work out and a person
//! compares, so neither has to trust the network between them. The applicant
//! first sends a [`commitment`] to its nonce, then hears the core's nonce,
//! and only then shows its own: neither side can pick its nonce after it
//! saw the other's, so one in the middle has a single guess at the code.
//! The exchange itself runs over the core's ordinary web address and is not
//! part of the link.

use std::fmt;

/// The version of the exchange this build speaks.
pub const PAIRING_PROTOCOL: u32 = 1;

/// What is asking to pair. Each kind hashes under labels of its own, so a
/// commitment or code made for one kind does not stand for another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A transcode worker asking for its enrolment.
    TranscodeWorker,
    /// An app on a television or phone asking for a session.
    Device,
}

impl Kind {
    /// Every kind.
    pub const ALL: [Self; 2] = [Self::TranscodeWorker, Self::Device];

    const fn commitment_label(self) -> &'static str {
        match self {
            Self::TranscodeWorker => "scryer transcode pairing v1 commitment",
            Self::Device => "scryer device pairing v1 commitment",
        }
    }

    const fn code_label(self) -> &'static str {
        match self {
            Self::TranscodeWorker => "scryer transcode pairing v1 code",
            Self::Device => "scryer device pairing v1 code",
        }
    }
}

/// Codes there are.
const CODES: u64 = 1_000_000;

fn derive(context: &str, parts: &[&[u8; 32]]) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new_derive_key(context);
    for part in parts {
        hasher.update(*part);
    }
    *hasher.finalize().as_bytes()
}

/// What the applicant sends before it shows `nonce`. `key` is the
/// fingerprint of its identity.
pub fn commitment(kind: Kind, key: &[u8; 32], nonce: &[u8; 32]) -> [u8; 32] {
    derive(kind.commitment_label(), &[key, nonce])
}

/// The code both sides show: six digits, in two groups of three.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Code(u32);

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:03} {:03}", self.0 / 1000, self.0 % 1000)
    }
}

/// The code for these two keys, each the fingerprint of an identity, and the
/// two nonces.
pub fn code(kind: Kind, key: &[u8; 32], core_key: &[u8; 32], nonce: &[u8; 32], core_nonce: &[u8; 32]) -> Code {
    let [a, b, c, d, e, f, g, h, ..] = derive(kind.code_label(), &[key, core_key, nonce, core_nonce]);
    // Below a million, so it fits.
    Code((u64::from_be_bytes([a, b, c, d, e, f, g, h]) % CODES) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::{hex, unhex};

    /// Worked out with BLAKE3's own tool, and shared with Scryer's side.
    #[test]
    fn the_fixed_vectors_come_out() {
        let run = |from: u8| std::array::from_fn::<u8, 32, _>(|at| from + at as u8);
        let mut last = [0; 32];
        last[31] = 0x0d;
        for ([worker, core, worker_nonce, core_nonce], committed, shown) in [
            ([run(0), run(0x20), run(0x40), run(0x60)], "917447d7c1467df720f77c582ca64046aa8eecec8f45c1dfd27c43958a932f6a", "954 108"),
            ([[0xff; 32], [0xaa; 32], [0x55; 32], last], "695ac69eced3c2ed4698c10467192a236738b28d828f41aa251c3c9d945b685a", "095 692"),
        ] {
            assert_eq!(hex(&commitment(Kind::TranscodeWorker, &worker, &worker_nonce)), committed);
            assert_eq!(code(Kind::TranscodeWorker, &worker, &core, &worker_nonce, &core_nonce).to_string(), shown);
        }
        assert_eq!(unhex(&hex(&run(0))).as_deref(), Some(&run(0)[..]));
    }

    #[test]
    fn a_code_keeps_its_leading_zeros() {
        assert_eq!(Code(0).to_string(), "000 000");
        assert_eq!(Code(7_042).to_string(), "007 042");
        assert_eq!(Code(999_999).to_string(), "999 999");
    }

    #[test]
    fn every_part_counts_and_so_does_its_place() {
        let (a, b, c, d) = ([1; 32], [2; 32], [3; 32], [4; 32]);
        let worker = Kind::TranscodeWorker;
        let one = code(worker, &a, &b, &c, &d);
        for other in [code(worker, &b, &a, &c, &d), code(worker, &a, &b, &d, &c), code(worker, &a, &b, &c, &[5; 32])] {
            assert_ne!(one, other);
        }
        assert_ne!(commitment(worker, &a, &c), commitment(worker, &c, &a));
        assert_ne!(commitment(worker, &a, &c), derive(worker.code_label(), &[&a, &c]));
    }

    #[test]
    fn no_two_kinds_share_a_label() {
        let labels: std::collections::HashSet<_> = Kind::ALL.iter().flat_map(|k| [k.commitment_label(), k.code_label()]).collect();
        assert_eq!(labels.len(), Kind::ALL.len() * 2);
    }

    /// The same keys and nonces under another kind, worked out with BLAKE3's
    /// own tool.
    #[test]
    fn a_kind_has_its_own_commitment_and_code() {
        let run = |from: u8| std::array::from_fn::<u8, 32, _>(|at| from + at as u8);
        let (key, core, nonce, core_nonce) = (run(0), run(0x20), run(0x40), run(0x60));
        assert_eq!(hex(&commitment(Kind::Device, &key, &nonce)), "dda9e4fedee8359f464460fbf39ce02bed206607a27a9c6fad709dc5412920a2");
        assert_eq!(code(Kind::Device, &key, &core, &nonce, &core_nonce).to_string(), "541 570");
        assert_ne!(commitment(Kind::Device, &key, &nonce), commitment(Kind::TranscodeWorker, &key, &nonce));
    }
}

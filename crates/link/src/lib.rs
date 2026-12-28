//! The worker link between Scryer (the core) and a transcode worker.
//!
//! One TCP connection, dialled by the worker. A post-quantum handshake
//! ([`handshake`]) sets up an AES-256-GCM record stream ([`record`]); HTTP/2
//! runs over it with the worker as the client ([`api`], [`body`]). The core
//! pushes work down one long-lived stream ([`messages`]); a pass may name its
//! source as a file on the worker's host ([`mapped`]). The worker checks
//! in after the handshake and sends heartbeats ([`checkin`]) and its log
//! records ([`log`]); what its ffmpeg lists is read by [`listings`]; the
//! protocol and worker versions are judged with [`version`]. The
//! operator's own disc key files reach workers through [`keys`]; why a disc
//! read did not end done is a [`read_cause`], what the worker found in the bytes
//! it wrote is its [`evidence`], and what failed in a look at
//! the disc's navigation a [`navigation_fault`]. The files of a disc read can
//! go up in chunks that outlive the run and the job ([`chunks`]). A disc's
//! menu arrives finished, as its pages ([`menu_pages`]), ahead of a read or
//! at its end; the files it is drawn from stay on the worker's host
//! ([`menu_clips`]).
//!
//! A program on the worker's own machine that started the worker speaks to
//! it over another channel, with messages of its own ([`control`]). How a
//! worker with no enrolment asks a core for one by a short code, outside the
//! link, is in [`pairing`].
//!
//! Both ends also assemble Matroska files from encoded pieces, with the same
//! code: [`join`].
//!
//! Both ends use this crate: the worker calls [`handshake::client_handshake`],
//! the core calls [`handshake::server_handshake`] with its own
//! [`handshake::ServerPolicy`]. Every error carries an [`ErrorKind`] with a
//! stable code.

pub mod accept;
pub mod api;
pub mod attachments;
pub mod body;
pub mod capabilities;
pub mod checkin;
pub mod chunks;
pub mod clip_ranges;
pub mod control;
pub mod crypto;
pub mod early_previews;
pub mod enrol;
pub mod error;
pub mod evidence;
pub mod exit;
pub mod handshake;
pub mod join;
pub mod kept;
pub mod kept_title;
pub mod keys;
pub mod listings;
pub mod log;
pub mod mapped;
pub mod menu_clips;
pub mod menu_pages;
pub mod messages;
pub mod metrics;
pub mod navigation;
pub mod navigation_fault;
pub mod pairing;
pub mod park;
pub mod pass;
pub mod read_cause;
pub mod record;
pub mod text;
pub mod titles;
#[cfg(test)]
mod vectors;
pub mod version;

pub use crypto::{Identity, crc64, fingerprint, worker_id};
pub use error::{ErrorKind, LinkError};
pub use version::{MIN_PROTOCOL_VERSION, PROTOCOL_VERSION};

/// Digest of the complete file payload for a checked upload.
pub fn blake3_digest(bytes: &[u8]) -> [u8; 32] {
    *blake3::hash(bytes).as_bytes()
}

//! The worker link between Scryer (the core) and a transcode worker.
//!
//! One TCP connection, dialled by the worker. A post-quantum handshake
//! ([`handshake`]) sets up an AES-256-GCM record stream ([`record`]); HTTP/2
//! runs over it with the worker as the client ([`api`], [`body`]). The core
//! pushes work down one long-lived stream ([`messages`]).
//!
//! Both ends use this crate: the worker calls [`handshake::client_handshake`],
//! the core calls [`handshake::server_handshake`] with its own
//! [`handshake::ServerPolicy`]. Every error carries an [`ErrorKind`] with a
//! stable code.

pub mod api;
pub mod body;
pub mod crypto;
pub mod enrol;
pub mod error;
pub mod handshake;
pub mod messages;
pub mod record;

pub use crypto::{Identity, crc64, fingerprint, worker_id};
pub use error::{ErrorKind, LinkError};

/// The link's protocol version, carried in every hello and reply as
/// [`handshake::PROTO`].
pub const PROTOCOL_VERSION: u32 = 1;

#[cfg(test)]
mod tests {
    #[test]
    fn the_protocol_name_carries_the_version() {
        assert!(crate::handshake::PROTO.ends_with(&format!("/{}", crate::PROTOCOL_VERSION)));
    }
}

//! The worker's FreeMKV disc reader.
//!
//! `scryer-optical-freemkv --device <drive> --into <folder> [--keydb <file>]...`
//! copies the disc in one drive to a decrypted file tree under one empty
//! folder with libfreemkv's tree extraction, and writes one JSON line per
//! [`wire::Event`] to standard output. The worker starts it as a child and
//! decides the pass from those events alone.
//!
//! The helper takes nothing from its environment, reads no configuration,
//! never calls the library's update check or profile sharing and opens no
//! network connection.
//!
//! - [`wire`]: the events, shared with the worker's adapter.
//! - [`helper`]: the arguments and the run, over a [`helper::Library`] seam.
//! - `freemkv` (feature `library`): the seam over libfreemkv, with
//!   freemkv-keysources' key-file source over each `--keydb`, in order.

#[cfg(feature = "library")]
pub mod freemkv;
pub mod helper;
pub mod wire;

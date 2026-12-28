//! Runs the Java menu of a Blu-ray disc and reports the screens it
//! shows, what each key does on them, and which playlists they play.
//!
//! The disc's code runs in a bytecode interpreter that is also its sandbox:
//! it can do only what the platform classes in this crate implement. It
//! reads the files of the tree the caller hands over, plays playlists that
//! exist only as numbers and times, draws into a list of drawn things, and
//! waits on a clock that is not the real one. Everything else is refused
//! with the Java exception a player would throw, and counted.
//!
//! ```no_run
//! use scryer_transcode_bdj::{Limits, MemoryDisc, WalkLimits, walk_menu};
//! use std::rc::Rc;
//!
//! let disc = Rc::new(MemoryDisc::new());
//! let map = walk_menu(disc, Limits::default(), &WalkLimits::default())?;
//! for list in &map.playlists {
//!     println!("{:05}: {} ways", list.playlist, list.paths.len());
//! }
//! # Ok::<(), scryer_transcode_bdj::BdjError>(())
//! ```
//!
//! # Determinism
//!
//! Java threads are turns of one host thread. The clock moves by a fixed
//! amount per instruction and jumps to the next event when every thread
//! waits. Hash codes and `Math.random` come from counters. The same disc,
//! limits and keys give the same record on every host.
//!
//! # What grows, and what bounds it
//!
//! Nothing is reserved at the size of a limit; every structure starts empty.
//! What is held outside of Java objects counts against `heap_bytes` too: it is
//! charged when it grows and counted afresh at each collection.
//!
//! | Collection | Grows with | Bound |
//! |---|---|---|
//! | Java heap | live objects | `heap_bytes`, `heap_objects`; collected when it doubles |
//! | classes, code, constants, names | classes the disc loads or asks for | `classes`, `jar_entry_bytes`, `heap_bytes` |
//! | JAR and file cache, playlists | files the disc reads | `disc_bytes`, `file_bytes`, `heap_bytes` |
//! | frames and operand stacks | call depth | `call_depth`, `threads`, `heap_bytes` |
//! | event queues, timers, listeners | undelivered events, what the disc registers | `heap_bytes` |
//! | native calls within native calls | how deep objects hold each other | `call_depth`, and a fixed depth that fits a small host stack |
//! | screen and off-screen buffers | draws still visible | `surface_items` per surface, `drawn_text_units` per text |
//! | written files, their names | what the disc stores | `storage_bytes`, `heap_bytes` |
//! | event record | what the disc does | `events` |
//! | screens a walk reports | different screens found and what is on them | `WalkLimits::screens`, `WalkLimits::labels`, `WalkLimits::all_labels`, `WalkLimits::label_bytes` |
//! | what a key played | playlists started after it | `WalkLimits::plays_per_step`, `WalkLimits::paths_per_playlist` |
//! | snapshots of the walk | screens not yet tried | `WalkLimits::snapshot_bytes`; past it a screen is reached again from the start |
//!
//! The Java heap gives slots back to itself, not to the host, until the run
//! is dropped.
//!
//! The library does no input or output of its own and has no unsafe code.

#![forbid(unsafe_code)]

mod bytes;
mod classfile;
mod code;
mod disc;
mod draw;
mod error;
mod files;
mod jar;
mod limits;
mod machine;
mod platform;
mod player;
mod record;
mod shape;
mod vm;
mod walk;

#[cfg(test)]
mod tests;

pub use disc::{DiscEntry, DiscTree, EntryKind, MemoryDisc, ReadFault};
pub use error::{BdjError, ClassFault, CodeFault, DiscFileKind, FileFault};
pub use files::image_resource;
pub use limits::{LimitKind, Limits};
pub use machine::{Machine, Step, run_script};
pub use player::keys::RemoteKey;
pub use record::{
    Detail, DiscSelected, DrawSurface, EventKind, KeySelected, MissingMember, PlayListSelection, Rect, Refusal, Register, RunEnd, RunEvent, RunRecord,
    StreamChoice, StreamKind, Usage,
};
pub use walk::{
    KeyLed, KeyWait, Label, Labelled, MenuKey, MenuMap, MenuPath, MenuPlayList, MenuScreen, MenuStep, Played, Untried, WalkFault, WalkFaultKind, WalkLimits,
    WalkStop, walk_menu, walk_menu_until,
};

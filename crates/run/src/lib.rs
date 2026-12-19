//! Running one transcode pass's ffmpeg where its caller decides: the parts
//! every executor does the same way.
//!
//! - [`process`]: start ffmpeg with a cleared environment, at a lower
//!   priority when asked, tied to its parent ([`child`]).
//! - [`supervise`]: wait for ffmpeg's end, stopping it on a cancel, an
//!   abort or a stall, and mark the pass's watch when it has ended. Work
//!   that is not a child (a blocking device read, a disc reader's task) is
//!   supervised the same way through [`supervise::Work`].
//! - [`segments`]: take each segment ffmpeg has closed, through a
//!   [`segments::SegmentSite`] that says where they are and what taking one
//!   means, and stop the pass when the scratch falls below its floor.
//! - [`stderr`]: read ffmpeg's standard error into progress, log lines and
//!   a bounded tail.
//! - [`side`]: copy the side stream into a writer, with its CRC and the
//!   attachments it carries.
//! - [`trial`]: run a short trial of Expert arguments.
//!
//! What a caller keeps for itself: where the source comes from, where the
//! segments and the side stream go, how log lines are forwarded, and how
//! the pass's end is reported.

pub mod child;
pub mod process;
pub mod segments;
pub mod side;
pub mod stderr;
pub mod supervise;
pub mod trial;

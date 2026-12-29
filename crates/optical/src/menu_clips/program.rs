//! Which program the worker starts to read a disc's menu, samples and clips
//! ([`Program`]), and what that program does ([`main`]). It loads MakeMKV's
//! library for a Blu-ray; what reads a protected DVD is part of it
//! (`super::descrambled`).

use std::ffi::OsString;
use std::iter::Peekable;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use super::{helper, ranges, samples};

/// The program that reads the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Program {
    /// The worker's own executable, started again.
    Worker,
    /// A program of this name beside the worker's executable.
    Beside(&'static str),
}

impl Program {
    /// A static program, which cannot load a library, is what the worker is
    /// on Linux.
    const LINUX: Self = Self::Beside("scryer-optical-makemkv");
    /// This system's.
    pub const HERE: Self = if cfg!(target_os = "linux") { Self::LINUX } else { Self::Worker };

    /// Where it is, by `worker`, the running worker's own executable.
    pub fn path(self, worker: &Path) -> PathBuf {
        match self {
            Self::Worker => worker.to_path_buf(),
            Self::Beside(name) => worker.with_file_name(name),
        }
    }
}

/// Do what the first of `args`, the arguments after the program's name, asks
/// of the helper: [`helper::SUBCOMMAND`], [`samples::SUBCOMMAND`] or
/// [`ranges::SUBCOMMAND`]. `None`, with `args` as they were, when it is none
/// of them.
pub fn main(args: &mut Peekable<impl Iterator<Item = OsString>>) -> Option<ExitCode> {
    if args.next_if(|first| first == helper::SUBCOMMAND).is_some() {
        return Some(helper::main(args));
    }
    if args.next_if(|first| first == samples::SUBCOMMAND).is_some() {
        return Some(samples::main(args));
    }
    if args.next_if(|first| first == ranges::SUBCOMMAND).is_some() {
        return Some(ranges::main(args));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_program_is_the_worker_or_beside_it() {
        let worker = Path::new("/synthetic/bin/scryer-transcode-worker");
        assert_eq!(Program::Worker.path(worker), worker);
        assert_eq!(Program::LINUX.path(worker), Path::new("/synthetic/bin/scryer-optical-makemkv"));
        assert_eq!(Program::HERE == Program::Worker, !cfg!(target_os = "linux"));
    }

    #[test]
    fn other_arguments_are_left_for_the_worker() {
        let mut args = ["--version", "--state"].map(OsString::from).into_iter().peekable();
        assert!(main(&mut args).is_none());
        assert_eq!(args.collect::<Vec<_>>(), ["--version", "--state"]);
    }
}

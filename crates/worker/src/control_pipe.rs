//! The worker's standard input as the control channel's incoming bytes
//! (`--control-stdio`).
//!
//! The pipe is read on a thread of its own, on every platform: a blocked
//! read of a pipe cannot be cancelled everywhere, and a thread of the async
//! runtime blocked in one would hold up the worker's end. The thread ends
//! when the pipe closes, when nobody takes what it reads, or with the
//! process.
//!
//! An enrolment string comes in here, so the bytes pass through no buffer
//! that is not zeroed: the thread reads a duplicate of the handle, past the
//! buffer the standard library keeps for standard input.

use std::fs::File;
use std::io::{self, Read};

use tokio::sync::mpsc;
use zeroize::Zeroizing;

/// Most bytes read at once.
const READ: usize = 4096;
/// Reads waiting to be taken. With it full the pipe is not read, so its
/// writer waits.
const WAITING: usize = 1;

/// Bytes read from standard input, in order; the channel ends when standard
/// input does. Standard input must not be read by anything else.
pub fn read_stdin() -> io::Result<mpsc::Receiver<Zeroizing<Vec<u8>>>> {
    let mut input = stdin_file()?;
    let (tx, rx) = mpsc::channel(WAITING);
    std::thread::Builder::new().name("control-in".into()).spawn(move || {
        let mut buf = Zeroizing::new([0u8; READ]);
        loop {
            let read = match input.read(&mut *buf) {
                Ok(0) => return,
                Ok(n) => n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                // A pipe that cannot be read is a pipe that closed.
                Err(_) => return,
            };
            let Some(bytes) = buf.get(..read) else { return };
            if tx.blocking_send(Zeroizing::new(bytes.to_vec())).is_err() {
                return;
            }
        }
    })?;
    Ok(rx)
}

#[cfg(unix)]
fn stdin_file() -> io::Result<File> {
    use std::os::fd::AsFd;
    Ok(File::from(io::stdin().as_fd().try_clone_to_owned()?))
}

#[cfg(windows)]
fn stdin_file() -> io::Result<File> {
    use std::os::windows::io::AsHandle;
    Ok(File::from(io::stdin().as_handle().try_clone_to_owned()?))
}

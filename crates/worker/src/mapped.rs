//! Opening a pass's mapped source: the job's source file on this host's
//! own mount of the core's storage (see
//! [`scryer_transcode_link::mapped`]).
//!
//! Before ffmpeg starts, [`open`] opens the file for reading once, asks the
//! open handle what it is (one `fstat`, no directory walk), refuses a size
//! that differs without reading, and otherwise reads the head and tail
//! sample windows through one bounded buffer and compares their BLAKE3 with
//! the core's. Any difference refuses the file with a code and the pass
//! reads over the link. After ffmpeg ends, [`Opened::still_whole`] asks the same
//! handle again whether the file was removed or changed size meanwhile.
//!
//! The file is the operator's library file. The worker only ever reads it:
//! it is opened read-only and never written, renamed, truncated or deleted,
//! and a path inside the worker's scratch folder (which the worker deletes
//! from) is refused. Both checks are plain blocking calls; the caller runs
//! them off the async runtime.

use std::fs::File;
use std::path::{Path, PathBuf};

use scryer_transcode_link::mapped::{MAX_PATH_BYTES, MappedSource, codes, read_sample, sample_bytes};

/// The buffer the sample windows are read through: the only part of the
/// file held in memory.
pub const SAMPLE_BUFFER: usize = 256 * 1024;

/// Why the mapped source is not used: one of
/// [`scryer_transcode_link::mapped::codes`] and a sentence for people. The
/// sentence never holds the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub code: &'static str,
    pub detail: String,
}

fn no<T>(code: &'static str, detail: impl Into<String>) -> Result<T, Refused> {
    Err(Refused { code, detail: detail.into() })
}

/// A mapped source that passed its check, held open for the pass.
#[derive(Debug)]
pub struct Opened {
    file: File,
    path: String,
    size: u64,
}

impl Opened {
    /// The path ffmpeg is given.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The file is still the one checked: the handle still answers, the
    /// file is still linked into a folder (Unix), and its size has not
    /// changed. Asks the open handle only; the path is not looked up again.
    pub fn still_whole(&self) -> Result<(), Refused> {
        let meta = match self.file.metadata() {
            Ok(m) => m,
            Err(e) => return no(codes::READ_FAILED, format!("the file no longer answers ({:?})", e.kind())),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() == 0 {
                return no(codes::READ_FAILED, "the file was removed during the pass");
            }
        }
        if meta.len() != self.size {
            return no(codes::READ_FAILED, format!("the file changed size during the pass ({} bytes, was {})", meta.len(), self.size));
        }
        Ok(())
    }
}

/// An absolute path on this OS, with no `.` or `..` parts, no NUL, and at
/// most [`MAX_PATH_BYTES`] bytes.
pub fn usable_path(p: &str) -> bool {
    !p.is_empty()
        && p.len() <= MAX_PATH_BYTES
        && !p.contains('\0')
        && Path::new(p).is_absolute()
        // Split by hand: `components` drops an inner `.` silently.
        && !p.split(std::path::is_separator).any(|part| part == "." || part == "..")
}

/// Whether `p` lies inside one of `roots` (each the scratch folder in one
/// of its spellings), compared part by part as written.
pub fn in_scratch(p: &Path, roots: &[PathBuf]) -> bool {
    roots.iter().any(|r| p.starts_with(r))
}

/// What opening the file failed with, as a code: the OS's error kind, not
/// its message.
fn open_error(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind::*;
    match kind {
        NotFound | NotADirectory => codes::NOT_FOUND,
        PermissionDenied => codes::PERMISSION_DENIED,
        IsADirectory => codes::NOT_A_FILE,
        _ => codes::IO_ERROR,
    }
}

/// Open `m` for reading and check it is the job's source of `job_size`
/// bytes: a regular file of exactly that size whose sample windows have
/// the BLAKE3 the core sent. `scratch_roots` are the spellings of the
/// worker's scratch folder.
pub fn open(m: &MappedSource, job_size: u64, scratch_roots: &[PathBuf]) -> Result<Opened, Refused> {
    if !usable_path(&m.path) {
        return no(codes::INVALID, "the path is not an absolute path on this worker's OS");
    }
    if m.size_bytes != job_size {
        return no(codes::INVALID, format!("the mapped source names {} bytes; the job's source is {job_size}", m.size_bytes));
    }
    if m.sample_bytes != sample_bytes(job_size) {
        return no(
            codes::INVALID,
            format!("the mapped source's sample covers {} bytes; a file of {job_size} bytes gives {}", m.sample_bytes, sample_bytes(job_size)),
        );
    }
    if in_scratch(Path::new(&m.path), scratch_roots) {
        return no(codes::IN_SCRATCH, "the path lies inside the worker's scratch folder");
    }
    let mut o = std::fs::OpenOptions::new();
    o.read(true);
    // A FIFO or device would block the open, or the read, forever; with
    // O_NONBLOCK the open returns and the type check below refuses it.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut o, libc::O_NONBLOCK | libc::O_NOCTTY);
    // Windows refuses to open a folder without this flag, with the same
    // error as a file the worker may not read; with it the open succeeds and
    // the type check below refuses the folder. It grants no access the
    // worker's token does not already have enabled.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::custom_flags(&mut o, windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS);
    let mut file = match o.open(&m.path) {
        Ok(f) => f,
        Err(e) => return no(open_error(e.kind()), format!("the file could not be opened ({:?})", e.kind())),
    };
    let meta = match file.metadata() {
        Ok(x) => x,
        Err(e) => return no(codes::IO_ERROR, format!("the file could not be examined ({:?})", e.kind())),
    };
    if !meta.is_file() {
        return no(codes::NOT_A_FILE, "the path is not a regular file");
    }
    if meta.len() != job_size {
        return no(codes::SIZE_DIFFERS, format!("the file is {} bytes; the source is {job_size}", meta.len()));
    }
    let mut buf = vec![0u8; SAMPLE_BUFFER];
    let (_, digest) = match read_sample(&mut file, job_size, &mut buf) {
        Ok(s) => s,
        // The file got shorter after its size was read.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return no(codes::SIZE_DIFFERS, "the file ended before its size"),
        Err(e) => return no(codes::IO_ERROR, format!("the file could not be read ({:?})", e.kind())),
    };
    if digest != m.sample_blake3 {
        return no(codes::SAMPLE_DIFFERS, "the BLAKE3 of the file's sample windows differs from the source's");
    }
    Ok(Opened { file, path: m.path.clone(), size: job_size })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp;
    use scryer_transcode_link::mapped::SAMPLE_WINDOW;

    fn describe(p: &Path) -> MappedSource {
        let mut f = File::open(p).unwrap();
        let size = f.metadata().unwrap().len();
        let (sample_bytes, sample_blake3) = read_sample(&mut f, size, &mut [0u8; 4096]).unwrap();
        MappedSource { path: p.to_str().unwrap().to_string(), size_bytes: size, sample_bytes, sample_blake3 }
    }

    fn data(n: u64) -> Vec<u8> {
        (0..n).map(|i| (i * 7 % 253) as u8).collect()
    }

    #[test]
    fn a_matching_file_opens_and_stays_whole() {
        let d = temp("mapped-ok");
        for n in [1, 1000, SAMPLE_WINDOW, 3 * SAMPLE_WINDOW + 5] {
            let p = d.join(format!("src {n}.mkv"));
            std::fs::write(&p, data(n)).unwrap();
            let m = describe(&p);
            let o = open(&m, n, &[d.join("scratch")]).unwrap();
            assert_eq!(o.path(), m.path);
            assert_eq!(o.still_whole(), Ok(()));
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Every way the file can differ from what the core sent has its own
    /// code; the file is never changed by the check.
    #[test]
    fn each_difference_has_its_code() {
        let d = temp("mapped-codes");
        let n = 2 * SAMPLE_WINDOW + 17;
        let p = d.join("src.mkv");
        let bytes = data(n);
        std::fs::write(&p, &bytes).unwrap();
        let m = describe(&p);
        let code = |m: &MappedSource, size: u64, roots: &[PathBuf]| open(m, size, roots).unwrap_err().code;
        let with = |path: &str| MappedSource { path: path.into(), ..m.clone() };

        for bad in ["", "relative/src.mkv", "/a/../src.mkv", "/a/./src.mkv", "/a/\0b"] {
            assert_eq!(code(&with(bad), n, &[]), codes::INVALID, "{bad:?}");
        }
        assert_eq!(code(&with(&"/a".repeat(MAX_PATH_BYTES)), n, &[]), codes::INVALID);
        assert_eq!(code(&m, n + 1, &[]), codes::INVALID, "the job's size is the truth");
        assert_eq!(code(&m, n, std::slice::from_ref(&d)), codes::IN_SCRATCH);
        assert_eq!(code(&with(d.join("gone.mkv").to_str().unwrap()), n, &[]), codes::NOT_FOUND);
        assert_eq!(code(&with(p.join("under-a-file").to_str().unwrap()), n, &[]), codes::NOT_FOUND);
        let sub = d.join("a-folder");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(code(&with(sub.to_str().unwrap()), n, &[]), codes::NOT_A_FILE);
        assert_eq!(code(&MappedSource { sample_bytes: m.sample_bytes - 1, ..m.clone() }, n, &[]), codes::INVALID);
        let mut wrong = m.clone();
        wrong.sample_blake3[7] ^= 1;
        assert_eq!(code(&wrong, n, &[]), codes::SAMPLE_DIFFERS);
        // Same size, one byte changed in the last window.
        let q = d.join("changed.mkv");
        let mut changed = bytes.clone();
        changed[(n - 3) as usize] ^= 0xff;
        std::fs::write(&q, &changed).unwrap();
        assert_eq!(code(&with(q.to_str().unwrap()), n, &[]), codes::SAMPLE_DIFFERS);
        // Same size and head, a different tail.
        let t = d.join("other-tail.mkv");
        let mut other = bytes.clone();
        other[(n - SAMPLE_WINDOW) as usize..].fill(0);
        std::fs::write(&t, &other).unwrap();
        assert_eq!(code(&with(t.to_str().unwrap()), n, &[]), codes::SAMPLE_DIFFERS);
        // The stated limit of the proof: a change only between the head and
        // tail windows is not seen, and the file is accepted.
        let mid = d.join("other-middle.mkv");
        let mut between = bytes.clone();
        between[(SAMPLE_WINDOW + 5) as usize] ^= 0xff;
        std::fs::write(&mid, &between).unwrap();
        assert!(open(&with(mid.to_str().unwrap()), n, &[]).is_ok());
        let r = d.join("short.mkv");
        std::fs::write(&r, &bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(code(&with(r.to_str().unwrap()), n, &[]), codes::SIZE_DIFFERS);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = d.join("locked.mkv");
            std::fs::write(&locked, &bytes).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // A user that reads everything (root) opens it anyway.
            if File::open(&locked).is_err() {
                assert_eq!(code(&with(locked.to_str().unwrap()), n, &[]), codes::PERMISSION_DENIED);
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
            // A FIFO is refused without blocking.
            let fifo = d.join("fifo.mkv");
            let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert_eq!(code(&with(fifo.to_str().unwrap()), n, &[]), codes::NOT_A_FILE);
        }
        assert_eq!(std::fs::read(&p).unwrap(), bytes, "the source is untouched");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_file_removed_or_resized_after_the_check_is_not_whole() {
        let d = temp("mapped-after");
        let p = d.join("src.mkv");
        std::fs::write(&p, data(5000)).unwrap();
        let o = open(&describe(&p), 5000, &[]).unwrap();
        // Opened to write, not to append: on Windows a handle opened to
        // append may not change the file's length.
        std::fs::OpenOptions::new().write(true).open(&p).unwrap().set_len(4000).unwrap();
        assert_eq!(o.still_whole().unwrap_err().code, codes::READ_FAILED);
        #[cfg(unix)]
        {
            std::fs::write(&p, data(5000)).unwrap();
            let o = open(&describe(&p), 5000, &[]).unwrap();
            std::fs::remove_file(&p).unwrap();
            assert_eq!(o.still_whole().unwrap_err().code, codes::READ_FAILED);
        }
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn scratch_is_compared_by_whole_parts() {
        let roots = [PathBuf::from("/srv/scratch/w")];
        assert!(in_scratch(Path::new("/srv/scratch/w/jobs/x.mkv"), &roots));
        assert!(in_scratch(Path::new("/srv/scratch/w"), &roots));
        assert!(!in_scratch(Path::new("/srv/scratch/wx/a.mkv"), &roots));
        assert!(!in_scratch(Path::new("/srv/media/a.mkv"), &roots));
    }
}

//! Opening a pass's mapped source: the job's source file on this host's
//! own mount of the core's storage (see
//! [`scryer_transcode_link::mapped`]).
//!
//! Before ffmpeg starts, [`open`] opens the file for reading once, asks the
//! open handle what it is (one `fstat`, no directory walk), refuses a size
//! that differs without reading, and otherwise reads the head and tail
//! sample windows through one bounded buffer and compares their BLAKE3 with
//! the core's. Any difference refuses the file with a code and the pass
//! reads over the link. Once ffmpeg has opened the path,
//! [`Opened::still_named`] asks whether it still leads to the file that was
//! checked. After ffmpeg ends, [`Opened::still_whole`] asks the same handle
//! again whether the file was removed or changed size meanwhile.
//!
//! The file is the operator's library file. The worker only ever reads it:
//! it is opened read-only and never written, renamed, truncated or deleted,
//! and a path inside the worker's scratch folder (which the worker deletes
//! from) is refused. Both checks are plain blocking calls; the caller runs
//! them off the async runtime.

use std::fs::File;
use std::path::{Path, PathBuf};

use scryer_transcode_link::mapped::{MAX_PATH_BYTES, MappedFault, MappedSource, read_sample, sample_bytes};

/// The buffer the sample windows are read through: the only part of the
/// file held in memory.
pub const SAMPLE_BUFFER: usize = 256 * 1024;

/// Why the mapped source is not used, and a sentence for people. The
/// sentence never holds the path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub fault: MappedFault,
    pub detail: String,
}

fn no<T>(fault: MappedFault, detail: impl Into<String>) -> Result<T, Refused> {
    Err(Refused { fault, detail: detail.into() })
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
            Err(e) => return no(MappedFault::ReadFailed, format!("the file no longer answers ({:?})", e.kind())),
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if meta.nlink() == 0 {
                return no(MappedFault::ReadFailed, "the file was removed during the pass");
            }
        }
        if meta.len() != self.size {
            return no(MappedFault::ReadFailed, format!("the file changed size during the pass ({} bytes, was {})", meta.len(), self.size));
        }
        Ok(())
    }
}

impl Opened {
    /// The path still leads to the file that was checked: what opens it now,
    /// or opened it since the check, has the same file.
    pub fn still_named(&self) -> Result<(), Refused> {
        let of =
            |file: std::io::Result<Identity>| file.or_else(|e| no(MappedFault::ReadFailed, format!("the file could not be looked up again ({:?})", e.kind())));
        if of(Identity::of(&self.file))? != of(Identity::at(Path::new(&self.path)))? {
            return no(MappedFault::ReadFailed, "another file took the path after the check");
        }
        Ok(())
    }
}

/// Which file on this host a file is, whatever its name.
#[derive(Debug, PartialEq, Eq)]
struct Identity {
    /// The device it is on; on Windows, the volume's serial number.
    volume: u64,
    /// Its inode; on Windows, its file index.
    file: u64,
}

#[cfg(unix)]
impl Identity {
    fn of(file: &File) -> std::io::Result<Self> {
        file.metadata().map(|meta| Self::from_metadata(&meta))
    }

    fn at(path: &Path) -> std::io::Result<Self> {
        std::fs::metadata(path).map(|meta| Self::from_metadata(&meta))
    }

    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        use std::os::unix::fs::MetadataExt;
        Self { volume: meta.dev(), file: meta.ino() }
    }
}

#[cfg(windows)]
impl Identity {
    fn of(file: &File) -> std::io::Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
        let mut told = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `file` is open for the length of the call, and `told` is a
        // BY_HANDLE_FILE_INFORMATION to write.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut told) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { volume: u64::from(told.dwVolumeSerialNumber), file: (u64::from(told.nFileIndexHigh) << 32) | u64::from(told.nFileIndexLow) })
    }

    /// Opened only to ask what it is: with no access to its data.
    fn at(path: &Path) -> std::io::Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        Self::of(&std::fs::OpenOptions::new().access_mode(0).custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS).open(path)?)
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

/// What opening the file failed with: the OS's error kind, not its message.
fn open_error(kind: std::io::ErrorKind) -> MappedFault {
    use std::io::ErrorKind::*;
    match kind {
        NotFound | NotADirectory => MappedFault::NotFound,
        PermissionDenied => MappedFault::PermissionDenied,
        IsADirectory => MappedFault::NotAFile,
        _ => MappedFault::IoError,
    }
}

/// Open `m` for reading and check it is the job's source of `job_size`
/// bytes: a regular file of exactly that size whose sample windows have
/// the BLAKE3 the core sent. `scratch_roots` are the spellings of the
/// worker's scratch folder.
pub fn open(m: &MappedSource, job_size: u64, scratch_roots: &[PathBuf]) -> Result<Opened, Refused> {
    if !usable_path(&m.path) {
        return no(MappedFault::Invalid, "the path is not an absolute path on this worker's OS");
    }
    if m.size_bytes != job_size {
        return no(MappedFault::Invalid, format!("the mapped source names {} bytes; the job's source is {job_size}", m.size_bytes));
    }
    if m.sample_bytes != sample_bytes(job_size) {
        return no(
            MappedFault::Invalid,
            format!("the mapped source's sample covers {} bytes; a file of {job_size} bytes gives {}", m.sample_bytes, sample_bytes(job_size)),
        );
    }
    if in_scratch(Path::new(&m.path), scratch_roots) {
        return no(MappedFault::InScratch, "the path lies inside the worker's scratch folder");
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
        Err(e) => return no(MappedFault::IoError, format!("the file could not be examined ({:?})", e.kind())),
    };
    if !meta.is_file() {
        return no(MappedFault::NotAFile, "the path is not a regular file");
    }
    if meta.len() != job_size {
        return no(MappedFault::SizeDiffers, format!("the file is {} bytes; the source is {job_size}", meta.len()));
    }
    let mut buf = vec![0u8; SAMPLE_BUFFER];
    let (_, digest) = match read_sample(&mut file, job_size, &mut buf) {
        Ok(s) => s,
        // The file got shorter after its size was read.
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return no(MappedFault::SizeDiffers, "the file ended before its size"),
        Err(e) => return no(MappedFault::IoError, format!("the file could not be read ({:?})", e.kind())),
    };
    if digest != m.sample_blake3 {
        return no(MappedFault::SampleDiffers, "the BLAKE3 of the file's sample windows differs from the source's");
    }
    Ok(Opened { file, path: m.path.clone(), size: job_size })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::testutil::temp;
    use scryer_transcode_link::mapped::SAMPLE_WINDOW;

    pub(crate) fn describe(p: &Path) -> MappedSource {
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

    /// Another file at the path is told from the one that was checked, even
    /// one with the same bytes; the handle alone cannot tell.
    #[test]
    fn another_file_at_the_path_is_told() {
        let d = temp("mapped-named");
        let (p, other) = (d.join("src.mkv"), d.join("other.mkv"));
        std::fs::write(&p, data(1000)).unwrap();
        std::fs::write(&other, data(1000)).unwrap();
        let o = open(&describe(&p), 1000, &[]).unwrap();
        assert_eq!(o.still_named(), Ok(()));
        // The checked file goes on under another name.
        std::fs::rename(&p, d.join("moved.mkv")).unwrap();
        assert_eq!(o.still_named().unwrap_err().fault, MappedFault::ReadFailed);
        std::fs::rename(&other, &p).unwrap();
        assert_eq!(o.still_named().unwrap_err().fault, MappedFault::ReadFailed);
        assert_eq!(o.still_whole(), Ok(()));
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
        let fault = |m: &MappedSource, size: u64, roots: &[PathBuf]| open(m, size, roots).unwrap_err().fault;
        let with = |path: &str| MappedSource { path: path.into(), ..m.clone() };

        for bad in ["", "relative/src.mkv", "/a/../src.mkv", "/a/./src.mkv", "/a/\0b"] {
            assert_eq!(fault(&with(bad), n, &[]), MappedFault::Invalid, "{bad:?}");
        }
        assert_eq!(fault(&with(&"/a".repeat(MAX_PATH_BYTES)), n, &[]), MappedFault::Invalid);
        assert_eq!(fault(&m, n + 1, &[]), MappedFault::Invalid, "the job's size is the truth");
        assert_eq!(fault(&m, n, std::slice::from_ref(&d)), MappedFault::InScratch);
        assert_eq!(fault(&with(d.join("gone.mkv").to_str().unwrap()), n, &[]), MappedFault::NotFound);
        assert_eq!(fault(&with(p.join("under-a-file").to_str().unwrap()), n, &[]), MappedFault::NotFound);
        let sub = d.join("a-folder");
        std::fs::create_dir(&sub).unwrap();
        assert_eq!(fault(&with(sub.to_str().unwrap()), n, &[]), MappedFault::NotAFile);
        assert_eq!(fault(&MappedSource { sample_bytes: m.sample_bytes - 1, ..m.clone() }, n, &[]), MappedFault::Invalid);
        let mut wrong = m.clone();
        wrong.sample_blake3[7] ^= 1;
        assert_eq!(fault(&wrong, n, &[]), MappedFault::SampleDiffers);
        // Same size, one byte changed in the last window.
        let q = d.join("changed.mkv");
        let mut changed = bytes.clone();
        changed[(n - 3) as usize] ^= 0xff;
        std::fs::write(&q, &changed).unwrap();
        assert_eq!(fault(&with(q.to_str().unwrap()), n, &[]), MappedFault::SampleDiffers);
        // Same size and head, a different tail.
        let t = d.join("other-tail.mkv");
        let mut other = bytes.clone();
        other[(n - SAMPLE_WINDOW) as usize..].fill(0);
        std::fs::write(&t, &other).unwrap();
        assert_eq!(fault(&with(t.to_str().unwrap()), n, &[]), MappedFault::SampleDiffers);
        // The stated limit of the proof: a change only between the head and
        // tail windows is not seen, and the file is accepted.
        let mid = d.join("other-middle.mkv");
        let mut between = bytes.clone();
        between[(SAMPLE_WINDOW + 5) as usize] ^= 0xff;
        std::fs::write(&mid, &between).unwrap();
        assert!(open(&with(mid.to_str().unwrap()), n, &[]).is_ok());
        let r = d.join("short.mkv");
        std::fs::write(&r, &bytes[..bytes.len() - 1]).unwrap();
        assert_eq!(fault(&with(r.to_str().unwrap()), n, &[]), MappedFault::SizeDiffers);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = d.join("locked.mkv");
            std::fs::write(&locked, &bytes).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
            // A user that reads everything (root) opens it anyway.
            if File::open(&locked).is_err() {
                assert_eq!(fault(&with(locked.to_str().unwrap()), n, &[]), MappedFault::PermissionDenied);
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
            // A FIFO is refused without blocking.
            let fifo = d.join("fifo.mkv");
            let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
            assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
            assert_eq!(fault(&with(fifo.to_str().unwrap()), n, &[]), MappedFault::NotAFile);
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
        assert_eq!(o.still_whole().unwrap_err().fault, MappedFault::ReadFailed);
        #[cfg(unix)]
        {
            std::fs::write(&p, data(5000)).unwrap();
            let o = open(&describe(&p), 5000, &[]).unwrap();
            std::fs::remove_file(&p).unwrap();
            assert_eq!(o.still_whole().unwrap_err().fault, MappedFault::ReadFailed);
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

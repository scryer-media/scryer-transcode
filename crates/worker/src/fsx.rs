//! Files and folders private to the worker's own user.
//!
//! Unix: folders are 0700 and files 0600. Windows: a folder gets a protected
//! DACL that grants full control to the worker's user and to SYSTEM only,
//! inherited by everything created in it; nothing is inherited from above.
//!
//! A private folder is never reached through a symbolic link (or a Windows
//! junction) and, on Unix, is owned by the worker's user: an existing one
//! that is not is refused, never adopted or re-permissioned. On Windows the
//! state folder and what is in it are held to that too
//! ([`check_trusted_owner`]). The operator's
//! scratch root is never re-permissioned: the worker works in a folder of
//! its own inside it ([`work_dir`]).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The worker's own folder inside the operator's scratch root.
pub const WORK_DIR: &str = "scryer-transcode";

fn refused(dir: &Path, why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, format!("{}: {why}", dir.display()))
}

/// Create `dir` if missing (its parents with default permissions) and make
/// it private. An existing `dir` must be a real folder (not a link) owned by
/// this user; otherwise it is refused and left as it is.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    match std::fs::symlink_metadata(dir) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if let Some(p) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
                std::fs::create_dir_all(p)?;
            }
            match std::fs::create_dir(dir) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e),
            }
        }
        Err(e) => return Err(e),
    }
    restrict_dir(dir)
}

/// Check, without changing anything, that `dir` is a real folder (not a
/// link or junction) and, on Unix, owned by this user.
pub fn check_owned_dir(dir: &Path) -> io::Result<()> {
    let m = std::fs::symlink_metadata(dir)?;
    if !m.is_dir() {
        return Err(refused(dir, "not a folder (a link or a file)"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions.
        if m.uid() != unsafe { libc::geteuid() } {
            return Err(refused(dir, "owned by another user"));
        }
    }
    Ok(())
}

/// [`check_owned_dir`], and on Unix no group or other bits. Used on a
/// folder found from an earlier process before anything in it is trusted.
pub fn check_private_dir(dir: &Path) -> io::Result<()> {
    check_owned_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if std::fs::symlink_metadata(dir)?.permissions().mode() & 0o077 != 0 {
            return Err(refused(dir, "open to other users"));
        }
    }
    Ok(())
}

/// Check that `path` belongs to this user, the administrators or the system.
/// Another account that owns a file or folder can give itself access to it
/// again whatever its DACL says, and may have put there what it holds.
#[cfg(windows)]
pub fn check_trusted_owner(path: &Path) -> io::Result<()> {
    if windows_acl::is_trusted(&windows_acl::owner_sid(path)?, &windows_acl::user_sid()?) { Ok(()) } else { Err(refused(path, "owned by another user")) }
}

/// A private folder held open: names in it are reached relative to the
/// handle, so a folder on the way swapped for a link after it was checked
/// is never followed.
#[cfg(unix)]
pub struct HeldDir {
    dir: File,
    path: PathBuf,
}

#[cfg(unix)]
impl HeldDir {
    /// Open `dir` without following a link in its last component and check
    /// the folder opened as [`check_private_dir`] does: a real folder, owned
    /// by this user, no group or other bits.
    pub fn open(dir: &Path) -> io::Result<Self> {
        use std::os::unix::fs::OpenOptionsExt;
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(dir)
            .map_err(|e| Self::not_a_folder(dir, e))?;
        Self::checked(f, dir.to_path_buf())
    }

    /// The folder `name` in this one, opened and checked the same way.
    pub fn open_dir(&self, name: &std::ffi::CStr) -> io::Result<Self> {
        use std::os::fd::{AsRawFd, FromRawFd};
        let path = self.path.join(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name.to_bytes()));
        // SAFETY: `self.dir` is an open folder and `name` is NUL-terminated.
        let fd = unsafe { libc::openat(self.dir.as_raw_fd(), name.as_ptr(), libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_DIRECTORY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(Self::not_a_folder(&path, io::Error::last_os_error()));
        }
        // SAFETY: `fd` was just opened and nothing else owns it.
        let f = unsafe { File::from_raw_fd(fd) };
        Self::checked(f, path)
    }

    /// Remove the entry `name` in this folder that is not a folder. A link
    /// is removed itself, never followed.
    pub fn remove_file(&self, name: &std::ffi::CStr) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        // SAFETY: `self.dir` is an open folder and `name` is NUL-terminated.
        if unsafe { libc::unlinkat(self.dir.as_raw_fd(), name.as_ptr(), 0) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Sync the folder, so a removal in it is on the disk ([`sync_parent`]).
    pub fn sync(&self) -> io::Result<()> {
        match self.dir.sync_all() {
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
            r => r,
        }
    }

    fn checked(dir: File, path: PathBuf) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let m = dir.metadata()?;
        if !m.is_dir() {
            return Err(refused(&path, "not a folder (a link or a file)"));
        }
        // SAFETY: geteuid has no preconditions.
        if m.uid() != unsafe { libc::geteuid() } {
            return Err(refused(&path, "owned by another user"));
        }
        if m.mode() & 0o077 != 0 {
            return Err(refused(&path, "open to other users"));
        }
        Ok(Self { dir, path })
    }

    fn not_a_folder(path: &Path, e: io::Error) -> io::Error {
        if e.raw_os_error() == Some(libc::ELOOP) || e.raw_os_error() == Some(libc::ENOTDIR) { refused(path, "not a folder (a link or a file)") } else { e }
    }
}

/// Who besides the owner of a folder can rename or replace what others put
/// in it.
#[cfg(any(unix, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Replaceable {
    ByNobody,
    ByGroup,
    ByEveryone,
}

#[cfg(any(unix, test))]
impl Replaceable {
    /// For a folder with these Unix mode bits.
    fn of(mode: u32) -> Self {
        if mode & 0o1000 != 0 {
            Self::ByNobody
        } else if mode & 0o002 != 0 {
            Self::ByEveryone
        } else if mode & 0o020 != 0 {
            Self::ByGroup
        } else {
            Self::ByNobody
        }
    }
}

/// The worker's folder ([`work_dir`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkDir {
    pub path: PathBuf,
    /// The root's group may write to it and it has no sticky bit: a member
    /// can replace this folder. Known on Unix only; the root's access list
    /// is not read on Windows.
    pub group_writable: bool,
}

/// The worker's folder inside the operator's scratch `root`, created and
/// made private. The root itself is created when missing but never
/// re-permissioned. A root other users may write to is used only when it
/// has the sticky bit (so nobody else can rename or replace this folder);
/// one only its group may write to is used without it too, and
/// [`WorkDir::group_writable`] says so. Either way the folder must be this
/// user's own.
pub fn work_dir(root: &Path) -> io::Result<WorkDir> {
    std::fs::create_dir_all(root)?;
    let m = std::fs::metadata(root)?;
    if !m.is_dir() {
        return Err(refused(root, "not a folder"));
    }
    #[cfg(unix)]
    let group_writable = {
        use std::os::unix::fs::PermissionsExt;
        match Replaceable::of(m.permissions().mode()) {
            Replaceable::ByNobody => false,
            Replaceable::ByGroup => true,
            Replaceable::ByEveryone => return Err(refused(root, "writable by every user without the sticky bit")),
        }
    };
    #[cfg(not(unix))]
    let group_writable = false;
    let path = root.join(WORK_DIR);
    private_dir(&path)?;
    Ok(WorkDir { path, group_writable })
}

#[cfg(unix)]
fn restrict_dir(dir: &Path) -> io::Result<()> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    // O_NOFOLLOW: a link in the last component fails to open (ELOOP), so the
    // checks and the chmod below act on the very folder that was opened.
    let f = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY).open(dir).map_err(|e| {
        if e.raw_os_error() == Some(libc::ELOOP) || e.raw_os_error() == Some(libc::ENOTDIR) { refused(dir, "not a folder (a link or a file)") } else { e }
    })?;
    let m = f.metadata()?;
    // SAFETY: geteuid has no preconditions.
    if !m.is_dir() || m.uid() != unsafe { libc::geteuid() } {
        return Err(refused(dir, "owned by another user"));
    }
    if m.mode() & 0o777 != 0o700 {
        f.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

#[cfg(windows)]
fn restrict_dir(dir: &Path) -> io::Result<()> {
    // `is_symlink` is true for every name-surrogate reparse point,
    // junctions included.
    if !std::fs::symlink_metadata(dir)?.is_dir() {
        return Err(refused(dir, "not a folder (a link or a file)"));
    }
    windows_acl::protect(dir)
}

#[cfg(not(any(unix, windows)))]
fn restrict_dir(_dir: &Path) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "no private folders on this platform"))
}

/// Options for a new private file: 0600 on Unix; on Windows the folder's
/// inherited DACL applies.
pub fn private_options() -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// Replace `path` atomically with `data` (a private temporary file, synced,
/// then renamed into place). On Unix the folder is synced after the rename,
/// so the new name survives a power loss.
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut f = private_options().create_new(true).open(&tmp)?;
    f.write_all(data)?;
    f.sync_all()?;
    drop(f);
    std::fs::rename(&tmp, path)?;
    sync_parent(path)
}

/// Sync the folder holding `path`, so a rename into it is on the disk. Some
/// file systems cannot sync a folder and say so with `EINVAL`; that is not
/// an error here. Nothing to do on other platforms.
pub fn sync_parent(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let d = File::open(dir)?;
        match d.sync_all() {
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => Ok(()),
            r => r,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

pub fn read_optional(path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(t) => Ok(Some(t)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Fill `buf` from `offset`.
pub fn read_exact_at(file: &File, buf: &mut [u8], offset: u64) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::FileExt::read_exact_at(file, buf, offset)
    }
    #[cfg(windows)]
    {
        let mut done = 0usize;
        while done < buf.len() {
            let n = std::os::windows::fs::FileExt::seek_read(file, &mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
}

/// Total and free bytes of the volume holding `dir` (free: what this user
/// may still write).
pub fn volume_space(dir: &Path) -> io::Result<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: `c` is a valid NUL-terminated path and `s` a valid out-pointer.
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let unit = s.f_frsize as u64;
        Ok((s.f_blocks as u64 * unit, s.f_bavail as u64 * unit))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let wide: Vec<u16> = dir.as_os_str().encode_wide().chain(Some(0)).collect();
        let (mut free, mut total, mut all_free) = (0u64, 0u64, 0u64);
        // SAFETY: `wide` is NUL-terminated; the out-pointers are valid.
        let ok = unsafe { windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(wide.as_ptr(), &mut free, &mut total, &mut all_free) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((total, free))
    }
}

#[cfg(windows)]
mod windows_acl {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
        SetNamedSecurityInfoW,
    };
    use windows_sys::Win32::Security::{
        ACL, DACL_SECURITY_INFORMATION, GetSecurityDescriptorDacl, GetTokenInformation, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(Some(0)).collect()
    }

    /// `sid` as text (`S-1-5-21-...`).
    ///
    /// # Safety
    /// `sid` must point to a valid SID.
    unsafe fn sid_text(sid: PSID) -> io::Result<String> {
        // SAFETY: the caller's SID is valid; the text the call allocates is
        // NUL-ended and freed with LocalFree as the API requires.
        unsafe {
            let mut text: windows_sys::core::PWSTR = std::ptr::null_mut();
            if ConvertSidToStringSidW(sid, &mut text) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut n = 0usize;
            while *text.add(n) != 0 {
                n += 1;
            }
            let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
            Ok(sid)
        }
    }

    /// Whether what `owner` owns is as good as the user's own: theirs, the
    /// administrators' group's (which owns what an elevated program makes)
    /// or the system's.
    pub fn is_trusted(owner: &str, user: &str) -> bool {
        const SYSTEM: &str = "S-1-5-18";
        const ADMINISTRATORS: &str = "S-1-5-32-544";
        owner == user || owner == SYSTEM || owner == ADMINISTRATORS
    }

    /// The SID of the owner of the file or folder at `path`, as text.
    pub fn owner_sid(path: &Path) -> io::Result<String> {
        let path = wide(path.as_os_str());
        let mut owner: PSID = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `path` is NUL-terminated and the out-pointers valid; the
        // owner lies in the security descriptor, which is freed with
        // LocalFree only after it was read.
        unsafe {
            let e = GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            );
            if e != 0 {
                return Err(io::Error::from_raw_os_error(e as i32));
            }
            let text = if owner.is_null() { Err(io::ErrorKind::InvalidData.into()) } else { sid_text(owner) };
            LocalFree(sd.cast());
            text
        }
    }

    /// The current user's SID as text (`S-1-5-21-...`).
    pub fn user_sid() -> io::Result<String> {
        // SAFETY: plain Win32 calls with valid out-pointers; every handle and
        // allocation is released before returning.
        unsafe {
            let mut token: HANDLE = std::ptr::null_mut();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
                return Err(io::Error::last_os_error());
            }
            let mut len = 0u32;
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len);
            // u64 storage keeps TOKEN_USER aligned.
            let mut buf = vec![0u64; (len as usize).div_ceil(8).max(1)];
            let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), (buf.len() * 8) as u32, &mut len);
            CloseHandle(token);
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            sid_text(user.User.Sid)
        }
    }

    pub fn protect(dir: &Path) -> io::Result<()> {
        let sid = user_sid()?;
        let sddl = wide(std::ffi::OsStr::new(&format!("D:P(A;OICI;FA;;;{sid})(A;OICI;FA;;;SY)")));
        let path = wide(dir.as_os_str());
        // SAFETY: valid NUL-terminated strings and out-pointers; the security
        // descriptor is freed with LocalFree as the API requires.
        unsafe {
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), SDDL_REVISION_1, &mut sd, std::ptr::null_mut()) == 0 {
                return Err(io::Error::last_os_error());
            }
            let (mut present, mut defaulted) = (0, 0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let got = GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted);
            let r = if got == 0 || present == 0 {
                Err(io::Error::last_os_error())
            } else {
                let e = SetNamedSecurityInfoW(
                    path.as_ptr(),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    dacl,
                    std::ptr::null(),
                );
                if e == 0 { Ok(()) } else { Err(io::Error::from_raw_os_error(e as i32)) }
            };
            LocalFree(sd.cast());
            r
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp;

    #[test]
    fn who_can_replace_a_folder_in_a_root_follows_its_mode() {
        for (mode, by) in [
            (0o700, Replaceable::ByNobody),
            (0o755, Replaceable::ByNobody),
            (0o770, Replaceable::ByGroup),
            (0o775, Replaceable::ByGroup),
            (0o2775, Replaceable::ByGroup),
            (0o777, Replaceable::ByEveryone),
            (0o702, Replaceable::ByEveryone),
            (0o1770, Replaceable::ByNobody),
            (0o1777, Replaceable::ByNobody),
        ] {
            assert_eq!(Replaceable::of(mode), by, "{mode:o}");
        }
    }

    /// The folder's DACL is protected and names only this user and SYSTEM
    /// (read back with `icacls`); files in it inherit that; a junction is
    /// refused and its target left alone.
    #[cfg(windows)]
    #[test]
    fn private_folders_grant_only_this_user_and_system() {
        let icacls = |p: &Path| {
            let out = std::process::Command::new("icacls").arg(p).output().unwrap();
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        let d = temp("fsx-win");
        let root = d.join("root");
        let w = work_dir(&root).unwrap().path;
        assert_eq!(w, root.join(WORK_DIR));
        write_private(&w.join("f"), b"x").unwrap();
        let user = std::env::var("USERNAME").unwrap().to_lowercase();
        for p in [w.clone(), w.join("f")] {
            let acl = icacls(&p).to_lowercase();
            let shown = p.display().to_string().to_lowercase();
            let entries: Vec<&str> = acl.lines().filter(|l| l.contains(":(")).collect();
            assert!(!entries.is_empty(), "{acl}");
            for e in &entries {
                let who = e.trim().trim_start_matches(&*shown).trim();
                assert!(who.contains(&user) || who.starts_with("nt authority\\system"), "{p:?} grants {who:?}:\n{acl}");
            }
            if p == w {
                assert!(!acl.contains("(i)"), "the folder inherits nothing from above:\n{acl}");
            }
        }
        // A junction to another folder is refused, and the target untouched.
        let target = d.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let before = icacls(&target);
        let j = d.join("junction");
        let ok = std::process::Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&j).arg(&target).output().unwrap().status.success();
        assert!(ok);
        assert_eq!(private_dir(&j).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(check_private_dir(&j).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(icacls(&target), before);
        let _ = std::fs::remove_dir(&j);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// What this user made is trusted, and what the administrators or the
    /// system own; another account's is not. The system's own folder belongs
    /// to its installer, which is none of them.
    #[cfg(windows)]
    #[test]
    fn a_folder_of_another_account_is_not_trusted() {
        let me = "S-1-5-21-1-2-3-1001";
        for (owner, trusted) in
            [(me, true), ("S-1-5-18", true), ("S-1-5-32-544", true), ("S-1-5-21-1-2-3-1002", false), ("S-1-5-32-545", false), ("S-1-1-0", false)]
        {
            assert_eq!(windows_acl::is_trusted(owner, me), trusted, "{owner}");
        }
        let d = temp("fsx-owner");
        std::fs::create_dir_all(&d).unwrap();
        check_trusted_owner(&d).unwrap();
        let system = std::env::var_os("SystemRoot").unwrap();
        assert_eq!(check_trusted_owner(Path::new(&system)).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn private_files_and_folders_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp("fsx");
        let p = d.join("inner");
        private_dir(&p).unwrap();
        assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o700);
        write_private(&p.join("f"), b"x").unwrap();
        assert_eq!(std::fs::metadata(p.join("f")).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(read_optional(&p.join("f")).unwrap().as_deref(), Some("x"));
        assert_eq!(read_optional(&p.join("g")).unwrap(), None);
        let (total, free) = volume_space(&p).unwrap();
        assert!(total > 0 && free <= total);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A held folder acts on the folder it opened: one swapped for a link
    /// after it was opened sends a removal nowhere else. Opening refuses a
    /// link, a folder open to other users, and a file.
    #[cfg(unix)]
    #[test]
    fn a_held_folder_is_the_one_opened() {
        use std::os::unix::fs::PermissionsExt;
        let d = temp("fsx-held");
        let (inner, elsewhere) = (d.join("inner"), d.join("elsewhere"));
        for p in [&d, &inner, &elsewhere] {
            private_dir(p).unwrap();
        }
        std::fs::write(inner.join("f"), b"mine").unwrap();
        std::fs::write(elsewhere.join("f"), b"theirs").unwrap();
        let held = HeldDir::open(&d).unwrap().open_dir(c"inner").unwrap();
        std::fs::rename(&inner, d.join("moved")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &inner).unwrap();
        held.remove_file(c"f").unwrap();
        assert!(!d.join("moved").join("f").exists());
        assert_eq!(std::fs::read(elsewhere.join("f")).unwrap(), b"theirs");
        held.sync().unwrap();

        assert_eq!(HeldDir::open(&d).unwrap().open_dir(c"inner").err().map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));
        assert_eq!(HeldDir::open(&inner).err().map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));
        assert_eq!(HeldDir::open(&elsewhere.join("f")).err().map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));
        std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o750)).unwrap();
        assert_eq!(HeldDir::open(&elsewhere).err().map(|e| e.kind()), Some(io::ErrorKind::PermissionDenied));
        assert_eq!(HeldDir::open(&d).unwrap().open_dir(c"absent").err().map(|e| e.kind()), Some(io::ErrorKind::NotFound));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A replace syncs the folder it renamed into; the folder must exist,
    /// and a second replace leaves the new bytes and no temporary file.
    #[cfg(unix)]
    #[test]
    fn a_replace_syncs_its_folder() {
        let d = temp("fsx-sync");
        sync_parent(&d.join("f")).unwrap();
        assert_eq!(sync_parent(&d.join("absent").join("f")).unwrap_err().kind(), io::ErrorKind::NotFound);
        write_private(&d.join("f"), b"one").unwrap();
        write_private(&d.join("f"), b"two").unwrap();
        assert_eq!(read_optional(&d.join("f")).unwrap().as_deref(), Some("two"));
        assert!(!d.join("f.tmp").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A link is refused, not followed or re-permissioned; an open folder is
    /// tightened only when it is ours; the scratch root keeps its mode.
    #[cfg(unix)]
    #[test]
    fn links_and_foreign_folders_are_refused_and_the_root_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777;
        let d = temp("fsx-refuse");
        let target = d.join("elsewhere");
        std::fs::create_dir_all(&target).unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755)).unwrap();
        let link = d.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(private_dir(&link).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(check_private_dir(&link).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(mode(&target), 0o755, "the link's target was not touched");
        // A link to a file, too.
        std::fs::write(d.join("file"), b"x").unwrap();
        std::os::unix::fs::symlink(d.join("file"), d.join("flink")).unwrap();
        assert!(private_dir(&d.join("flink")).is_err());
        // An existing folder of ours that is open gets tightened; the check
        // alone refuses it until then.
        assert!(check_private_dir(&target).is_err());
        private_dir(&target).unwrap();
        assert_eq!(mode(&target), 0o700);
        check_private_dir(&target).unwrap();

        // The root: its mode stays; the worker's folder inside is private.
        let root = d.join("root");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o750)).unwrap();
        let WorkDir { path: w, group_writable } = work_dir(&root).unwrap();
        assert_eq!(w, root.join(WORK_DIR));
        assert!(!group_writable);
        assert_eq!(mode(&root), 0o750);
        assert_eq!(mode(&w), 0o700);
        // Writable by its group: used as it is, and said.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(work_dir(&root).unwrap(), WorkDir { path: w.clone(), group_writable: true });
        assert_eq!(mode(&root), 0o770);
        // Writable by all without the sticky bit: refused; with it: used.
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o777)).unwrap();
        assert_eq!(work_dir(&root).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(!work_dir(&root).unwrap().group_writable);
        assert_eq!(mode(&root), 0o1777);
        // The worker's folder replaced by a link: refused.
        std::fs::remove_dir(&w).unwrap();
        std::os::unix::fs::symlink(&target, &w).unwrap();
        assert!(work_dir(&root).is_err());
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let _ = std::fs::remove_dir_all(&d);
    }
}

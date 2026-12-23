//! Facts about the machine for the check-in, and the scratch write test.
//!
//! Each fact is read from the operating system's own interface and left
//! `None` when that read fails; nothing is guessed. No fact names the host,
//! a user, a path or an address.
//!
//! Container detection, per platform, and what it proves:
//! - all platforms: the all-in-one image's entry point passes `--image`,
//!   which is reliable for that image and says nothing about any other.
//! - Linux: `/.dockerenv` (Docker) and `/run/.containerenv` (Podman) are
//!   created by those runtimes in every container. Their absence proves
//!   nothing (containerd, Kubernetes and LXC create neither), so the answer
//!   is then `Unknown`, not `Native`.
//! - macOS: no container runtime runs macOS programs, so a macOS build runs
//!   natively.
//! - Windows: Windows containers leave no marker the worker can read
//!   without extra privileges, so the answer is `Unknown` unless
//!   `--image` said so.

use std::io::{Read, Write};
use std::path::Path;

use scryer_transcode_link::checkin::{IoKind, MAX_TEXT, Runtime, RuntimeEvidence, RuntimeKind, System, WriteFailure, WriteStage};
use scryer_transcode_link::version::Platform;

fn cut(mut s: String) -> Option<String> {
    let t = s.trim();
    if t.is_empty() {
        return None;
    }
    s = t.to_string();
    if s.len() > MAX_TEXT {
        let mut n = MAX_TEXT;
        while !s.is_char_boundary(n) {
            n -= 1;
        }
        s.truncate(n);
    }
    Some(s)
}

/// Whether this process runs in a container. `launcher_image` is set by the
/// all-in-one image's entry point.
pub fn runtime(launcher_image: bool) -> Runtime {
    if launcher_image {
        return Runtime { kind: RuntimeKind::Container, evidence: RuntimeEvidence::ContainerImage };
    }
    if cfg!(target_os = "macos") {
        return Runtime { kind: RuntimeKind::Native, evidence: RuntimeEvidence::DarwinHost };
    }
    if cfg!(target_os = "linux") {
        if Path::new("/.dockerenv").exists() {
            return Runtime { kind: RuntimeKind::Container, evidence: RuntimeEvidence::DockerEnvFile };
        }
        if Path::new("/run/.containerenv").exists() {
            return Runtime { kind: RuntimeKind::Container, evidence: RuntimeEvidence::PodmanEnvFile };
        }
    }
    Runtime { kind: RuntimeKind::Unknown, evidence: RuntimeEvidence::None }
}

/// Threads this process may run on: the affinity mask and, on Linux, the
/// cgroup CPU quota applied.
fn cpu_threads() -> u32 {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(u32::MAX as usize) as u32)
}

pub fn system() -> System {
    let p = Platform::this_build();
    let mut s = System {
        os: p.os,
        os_name: None,
        os_version: None,
        kernel: None,
        arch: p.arch,
        cpu_model: None,
        cpu_threads: cpu_threads(),
        memory_total_bytes: None,
        memory_limit_bytes: None,
    };
    imp::fill(&mut s);
    s
}

/// Memory the system could give this process now, in bytes.
pub fn memory_available() -> Option<u64> {
    imp::memory_available()
}

/// Total and free bytes of the volume holding `dir`; free is what an
/// unprivileged process may use.
pub fn disk_space(dir: &Path) -> Option<(u64, u64)> {
    #[cfg(any(test, feature = "fault-injection"))]
    if let Some(free) = crate::fault::free(dir) {
        return Some((free, free));
    }
    crate::fsx::volume_space(dir).ok()
}

/// The write test's file name in the scratch folder for this process.
fn write_test_name() -> String {
    format!(".write-test-{}", std::process::id())
}

/// Remove this process's own write-test file left in `dir` by a start that
/// was stopped mid-test (in a container the worker's pid is the same on
/// every start). Only the exact name, and only a regular file: a link or a
/// folder under that name is left alone, and the test then fails to create
/// its file.
fn remove_leftover(path: &Path) {
    if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file()) {
        let _ = std::fs::remove_file(path);
    }
}

/// The scratch write test: create, write, fsync, read back and delete a
/// small file in `dir`. Run at start, on the slow recheck interval and on
/// demand; never per heartbeat.
pub fn write_test(dir: &Path) -> Result<(), WriteFailure> {
    let fail = |stage| move |e: std::io::Error| WriteFailure { stage, io: IoKind::from(e.kind()) };
    let path = dir.join(write_test_name());
    remove_leftover(&path);
    let payload: Vec<u8> = (0..4096u32).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
    // Only a file this call created is removed afterwards.
    let created = std::fs::OpenOptions::new().write(true).create_new(true).open(&path).map_err(fail(WriteStage::Create));
    let Ok(mut f) = created else { return created.map(drop) };
    let result = (|| {
        f.write_all(&payload).map_err(fail(WriteStage::Write))?;
        f.sync_all().map_err(fail(WriteStage::Sync))?;
        drop(f);
        let mut back = Vec::new();
        std::fs::File::open(&path).and_then(|mut f| f.read_to_end(&mut back)).map_err(fail(WriteStage::ReadBack))?;
        if back != payload {
            return Err(WriteFailure { stage: WriteStage::Mismatch, io: IoKind::Other });
        }
        Ok(())
    })();
    let removed = std::fs::remove_file(&path);
    match (result, removed) {
        (Err(e), _) => Err(e),
        (Ok(()), Err(e)) => Err(fail(WriteStage::Remove)(e)),
        (Ok(()), Ok(())) => Ok(()),
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    fn kv(text: &str, key: &str, sep: char) -> Option<String> {
        text.lines().find_map(|l| {
            let (k, v) = l.split_once(sep)?;
            (k.trim() == key).then(|| v.trim().trim_matches('"').to_string())
        })
    }

    fn meminfo(key: &str) -> Option<u64> {
        let t = std::fs::read_to_string("/proc/meminfo").ok()?;
        let v = kv(&t, key, ':')?;
        v.strip_suffix("kB")?.trim().parse::<u64>().ok()?.checked_mul(1024)
    }

    /// The cgroup v2 limit, then v1; `None` when unlimited.
    fn cgroup_limit() -> Option<u64> {
        let v2 = std::fs::read_to_string("/sys/fs/cgroup/memory.max").ok();
        let v1 = || std::fs::read_to_string("/sys/fs/cgroup/memory/memory.limit_in_bytes").ok();
        v2.or_else(v1)?.trim().parse().ok()
    }

    pub fn fill(s: &mut System) {
        if let Ok(t) = std::fs::read_to_string("/etc/os-release") {
            s.os_name = kv(&t, "NAME", '=').and_then(cut);
            s.os_version = kv(&t, "VERSION_ID", '=').and_then(cut);
        }
        s.kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").ok().and_then(cut);
        // x86 kernels give "model name"; most arm64 kernels give no model.
        s.cpu_model = std::fs::read_to_string("/proc/cpuinfo").ok().and_then(|t| kv(&t, "model name", ':')).and_then(cut);
        s.memory_total_bytes = meminfo("MemTotal");
        s.memory_limit_bytes = cgroup_limit().filter(|l| s.memory_total_bytes.is_none_or(|t| *l < t));
    }

    pub fn memory_available() -> Option<u64> {
        let avail = meminfo("MemAvailable")?;
        let used = std::fs::read_to_string("/sys/fs/cgroup/memory.current").ok().and_then(|t| t.trim().parse::<u64>().ok());
        match (cgroup_limit(), used) {
            (Some(l), Some(u)) => Some(avail.min(l.saturating_sub(u))),
            _ => Some(avail),
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    fn sysctl_bytes(name: &str) -> Option<Vec<u8>> {
        let c = std::ffi::CString::new(name).ok()?;
        let mut len: libc::size_t = 0;
        // SAFETY: a size query with a null buffer.
        if unsafe { libc::sysctlbyname(c.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) } != 0 || len == 0 || len > 4096 {
            return None;
        }
        let mut buf = vec![0u8; len];
        // SAFETY: `buf` holds `len` bytes.
        if unsafe { libc::sysctlbyname(c.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) } != 0 {
            return None;
        }
        buf.truncate(len);
        Some(buf)
    }

    fn sysctl_string(name: &str) -> Option<String> {
        let b = sysctl_bytes(name)?;
        let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
        cut(String::from_utf8_lossy(&b[..end]).into_owned())
    }

    pub fn fill(s: &mut System) {
        s.os_name = Some("macOS".into());
        s.os_version = sysctl_string("kern.osproductversion");
        s.kernel = sysctl_string("kern.osrelease");
        s.cpu_model = sysctl_string("machdep.cpu.brand_string");
        s.memory_total_bytes = sysctl_bytes("hw.memsize").and_then(|b| <[u8; 8]>::try_from(b.as_slice()).ok()).map(u64::from_ne_bytes);
    }

    /// Free, inactive and purgeable pages: memory the system can hand out
    /// without swapping or compressing.
    pub fn memory_available() -> Option<u64> {
        let mut st: libc::vm_statistics64 = unsafe { std::mem::zeroed() };
        let mut count = libc::HOST_VM_INFO64_COUNT;
        #[allow(deprecated)]
        // SAFETY: `st` is a vm_statistics64 and `count` its size in integers.
        let kr = unsafe { libc::host_statistics64(libc::mach_host_self(), libc::HOST_VM_INFO64, (&mut st as *mut libc::vm_statistics64).cast(), &mut count) };
        if kr != libc::KERN_SUCCESS {
            return None;
        }
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let pages = st.free_count as u64 + st.inactive_count as u64 + st.purgeable_count as u64;
        (page > 0).then(|| pages.saturating_mul(page as u64))
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(Some(0)).collect()
    }

    fn reg_string(key: &str, value: &str) -> Option<String> {
        let (k, v) = (wide(key), wide(value));
        let mut buf = vec![0u16; 512];
        let mut len = (buf.len() * 2) as u32;
        // SAFETY: the key and value are NUL-terminated; `buf` holds `len` bytes.
        let rc = unsafe { RegGetValueW(HKEY_LOCAL_MACHINE, k.as_ptr(), v.as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr().cast(), &mut len) };
        if rc != 0 {
            return None;
        }
        let n = (len as usize / 2).min(buf.len());
        let end = buf[..n].iter().position(|&c| c == 0).unwrap_or(n);
        cut(String::from_utf16_lossy(&buf[..end]))
    }

    fn status() -> Option<MEMORYSTATUSEX> {
        let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
        m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        // SAFETY: `m` is a MEMORYSTATUSEX with its length set.
        (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some(m)
    }

    pub fn fill(s: &mut System) {
        const NT: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
        s.kernel = reg_string(NT, "CurrentBuild");
        s.os_name = reg_string(NT, "ProductName").map(|n| windows_product_name(n, s.kernel.as_deref()));
        s.os_version = reg_string(NT, "DisplayVersion");
        s.cpu_model = reg_string("HARDWARE\\DESCRIPTION\\System\\CentralProcessor\\0", "ProcessorNameString");
        s.memory_total_bytes = status().map(|m| m.ullTotalPhys);
    }

    pub fn memory_available() -> Option<u64> {
        status().map(|m| m.ullAvailPhys)
    }
}

/// Windows 11 still writes "Windows 10 …" as its registry product name; build
/// 22000 and later is Windows 11.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_product_name(name: String, build: Option<&str>) -> String {
    let eleven = build.and_then(|b| b.trim().parse::<u32>().ok()).is_some_and(|b| b >= 22000);
    match name.strip_prefix("Windows 10") {
        Some(rest) if eleven => format!("Windows 11{rest}"),
        _ => name,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use super::*;
    pub fn fill(_: &mut System) {}
    pub fn memory_available() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::temp;

    #[test]
    fn this_system_is_described() {
        let s = system();
        assert!(s.cpu_threads >= 1);
        assert!(s.memory_total_bytes.is_some_and(|t| t > 0));
        assert!(memory_available().is_some_and(|a| a > 0 && a <= s.memory_total_bytes.unwrap()));
        if cfg!(target_os = "macos") {
            assert_eq!(runtime(false).kind, RuntimeKind::Native);
            assert!(s.os_version.is_some() && s.cpu_model.is_some());
        }
        assert_eq!(runtime(true).evidence, RuntimeEvidence::ContainerImage);
    }

    #[test]
    fn windows_11_is_named_by_its_build() {
        let name = |n: &str, b: Option<&str>| windows_product_name(n.into(), b);
        assert_eq!(name("Windows 10 Pro", Some("26100")), "Windows 11 Pro");
        assert_eq!(name("Windows 10 Pro", Some("22000")), "Windows 11 Pro");
        assert_eq!(name("Windows 10 Pro", Some("19045")), "Windows 10 Pro");
        assert_eq!(name("Windows 10 Pro", None), "Windows 10 Pro");
        assert_eq!(name("Windows Server 2025 Datacenter", Some("26100")), "Windows Server 2025 Datacenter");
    }

    #[test]
    fn the_write_test_passes_and_leaves_nothing() {
        let d = temp("write-test");
        write_test(&d).unwrap();
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        let (total, free) = disk_space(&d).unwrap();
        assert!(total > 0 && free <= total);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A file left under this process's own test name by a stopped start
    /// does not fail later tests; other files, and a link under that name
    /// with its target, are left alone.
    #[test]
    fn the_write_test_survives_its_own_leftover_and_touches_nothing_else() {
        let d = temp("write-test-leftover");
        let mine = d.join(write_test_name());
        std::fs::write(&mine, b"left by a stopped start").unwrap();
        let others = [d.join(".write-test-other"), d.join(format!("{}.keep", write_test_name())), d.join("data.mkv")];
        for o in &others {
            std::fs::write(o, b"not the test's").unwrap();
        }
        write_test(&d).unwrap();
        assert!(!mine.exists(), "the test removes its own file when done");
        for o in &others {
            assert_eq!(std::fs::read(o).unwrap(), b"not the test's", "{o:?} untouched");
        }
        #[cfg(unix)]
        {
            let target = d.join("target");
            std::fs::write(&target, b"the link's target").unwrap();
            std::os::unix::fs::symlink(&target, &mine).unwrap();
            assert_eq!(write_test(&d).unwrap_err(), WriteFailure { stage: WriteStage::Create, io: IoKind::from(std::io::ErrorKind::AlreadyExists) });
            assert!(std::fs::symlink_metadata(&mine).unwrap().file_type().is_symlink(), "the link stays");
            assert_eq!(std::fs::read(&target).unwrap(), b"the link's target");
        }
        // A folder under the name stays too.
        let _ = std::fs::remove_file(&mine);
        std::fs::create_dir(&mine).unwrap();
        std::fs::write(mine.join("inner"), b"x").unwrap();
        assert!(write_test(&d).is_err());
        assert!(mine.join("inner").exists());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_write_test_types_its_failure() {
        let d = temp("write-test-missing");
        let f = write_test(&d.join("absent")).unwrap_err();
        assert_eq!(f, WriteFailure { stage: WriteStage::Create, io: IoKind::NotFound });
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let ro = d.join("ro");
            std::fs::create_dir(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o500)).unwrap();
            // Root ignores the mode; the check holds for everyone else.
            if unsafe { libc::geteuid() } != 0 {
                assert_eq!(write_test(&ro).unwrap_err(), WriteFailure { stage: WriteStage::Create, io: IoKind::PermissionDenied });
            }
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}

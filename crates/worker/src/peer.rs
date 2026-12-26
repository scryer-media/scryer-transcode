//! Which process owns the other end of a loopback connection.
//!
//! The loopback server serves a pass's source only to the ffmpeg the worker
//! started for that pass: it asks the operating system which process owns
//! the connecting socket and compares it with the pid of that ffmpeg. The
//! URL in ffmpeg's arguments names a route but carries no secret, so a
//! process listing reveals nothing that opens the source.
//!
//! - Linux: the connecting socket's inode from `/proc/net/tcp`, then the
//!   ffmpeg's `/proc/<pid>/fd` links (`socket:[inode]`).
//! - macOS: the ffmpeg's socket descriptors from `proc_pidinfo` and each
//!   one's TCP addresses from `proc_pidfdinfo`.
//! - Windows: the owning pid of the connection's row in
//!   `GetExtendedTcpTable(TCP_TABLE_OWNER_PID_ALL)`.
//!
//! [`self_test`] runs the check on a connection the worker makes to itself;
//! when it fails the check is unusable here and the worker refuses jobs.

use std::net::{Ipv4Addr, SocketAddrV4};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The connecting socket belongs to the expected process.
    Owner,
    /// The connection was found and belongs to another process.
    NotOwner,
    /// No such connection was found.
    NotFound,
    /// The check could not be made on this system.
    Unavailable,
}

/// Whether the socket at `peer`, connected to our listener on
/// 127.0.0.1:`port`, belongs to process `pid`. Blocking.
pub fn check(port: u16, peer: SocketAddrV4, pid: u32) -> Verdict {
    if *peer.ip() != Ipv4Addr::LOCALHOST {
        return Verdict::NotOwner;
    }
    imp::check(port, peer, pid)
}

/// Which of `pids` owns the socket at `peer`, connected to our listener on
/// 127.0.0.1:`port`: the same answer as calling [`check`] for each pid in
/// turn and taking the first `Owner`, with the system's connection table
/// read once for all of them where the check reads one. Blocking.
pub fn find_owner(port: u16, peer: SocketAddrV4, pids: &[u32]) -> Option<usize> {
    if *peer.ip() != Ipv4Addr::LOCALHOST || pids.is_empty() {
        return None;
    }
    imp::find_owner(port, peer, pids)
}

/// Connect to a listener of our own and check that the connection is ours,
/// and that a wrong port is not found. Blocking.
pub fn self_test() -> bool {
    let Ok(l) = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)) else { return false };
    let Ok(port) = l.local_addr().map(|a| a.port()) else { return false };
    let Ok(s) = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)) else { return false };
    let Ok(std::net::SocketAddr::V4(me)) = s.local_addr() else { return false };
    let Ok(_accepted) = l.accept() else { return false };
    let own = check(port, me, std::process::id());
    let wrong_port = check(port.wrapping_add(1).max(1), me, std::process::id());
    own == Verdict::Owner && wrong_port != Verdict::Owner
}

/// `/proc/net/tcp`: the inode of the socket at `peer` connected to
/// 127.0.0.1:`port`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn linux_inode(table: &str, port: u16, peer: SocketAddrV4) -> Option<u64> {
    let ours = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
    let addr = |s: &str| -> Option<SocketAddrV4> {
        let (ip, port) = s.split_once(':')?;
        // The kernel prints the network-order address as a native u32.
        let ip = u32::from_str_radix(ip, 16).ok()?;
        Some(SocketAddrV4::new(Ipv4Addr::from(ip.to_ne_bytes()), u16::from_str_radix(port, 16).ok()?))
    };
    for line in table.lines().skip(1) {
        // sl local rem st tx:rx tr:when retrnsmt uid timeout inode ...
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 10 || !f[0].ends_with(':') {
            continue;
        }
        if addr(f[1]) == Some(peer) && addr(f[2]) == Some(ours) {
            return f[9].parse().ok().filter(|i| *i != 0);
        }
    }
    None
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;

    /// Times the table is read before a connection counts as not found.
    const TABLE_READS: usize = 4;

    /// The kernel writes the table out over several reads and takes no
    /// snapshot of it: while other connections open and close, one that is
    /// established can be left out of a read. The connection asked about
    /// was just accepted, so a table without it is read again.
    fn inode(port: u16, peer: SocketAddrV4) -> Result<u64, Verdict> {
        for _ in 0..TABLE_READS {
            let Ok(table) = std::fs::read_to_string("/proc/net/tcp") else { return Err(Verdict::Unavailable) };
            if let Some(inode) = linux_inode(&table, port, peer) {
                return Ok(inode);
            }
        }
        Err(Verdict::NotFound)
    }

    fn holds(pid: u32, want: &str) -> bool {
        let Ok(rd) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return false };
        rd.flatten().any(|e| std::fs::read_link(e.path()).is_ok_and(|t| t.as_os_str() == want))
    }

    pub fn check(port: u16, peer: SocketAddrV4, pid: u32) -> Verdict {
        let inode = match inode(port, peer) {
            Ok(i) => i,
            Err(v) => return v,
        };
        if holds(pid, &format!("socket:[{inode}]")) { Verdict::Owner } else { Verdict::NotOwner }
    }

    pub fn find_owner(port: u16, peer: SocketAddrV4, pids: &[u32]) -> Option<usize> {
        let want = format!("socket:[{}]", inode(port, peer).ok()?);
        pids.iter().position(|pid| holds(*pid, &want))
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::*;

    /// `struct socket_fdinfo` from `<sys/proc_info.h>`: its size and the
    /// offsets this check reads, measured with the system headers. libc
    /// does not define the struct; [`self_test`] proves the layout at start.
    const SOCKET_FDINFO: usize = 792;
    const SOI_KIND: usize = 256;
    const SOCKINFO_TCP: i32 = 2;
    const INSI_FPORT: usize = 264;
    const INSI_LPORT: usize = 268;
    const INSI_VFLAG: usize = 288;
    const INI_IPV4: u8 = 1;
    const INSI_FADDR4: usize = 308;
    const INSI_LADDR4: usize = 324;
    const PROC_PIDFDSOCKETINFO: i32 = 3;

    fn i32_at(b: &[u8], at: usize) -> i32 {
        i32::from_ne_bytes(b[at..at + 4].try_into().unwrap())
    }

    fn ipv4_at(b: &[u8], at: usize) -> Ipv4Addr {
        Ipv4Addr::new(b[at], b[at + 1], b[at + 2], b[at + 3])
    }

    pub fn check(port: u16, peer: SocketAddrV4, pid: u32) -> Verdict {
        let Ok(pid) = i32::try_from(pid) else { return Verdict::NotOwner };
        let fd_size = std::mem::size_of::<libc::proc_fdinfo>();
        // SAFETY: a null buffer asks for the size needed.
        let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if need <= 0 {
            return Verdict::NotOwner;
        }
        // Room for descriptors opened between the two calls.
        let mut fds: Vec<libc::proc_fdinfo> = Vec::with_capacity(need as usize / fd_size + 32);
        let cap = (fds.capacity() * fd_size) as i32;
        // SAFETY: the buffer holds `cap` bytes of proc_fdinfo.
        let got = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), cap) };
        if got <= 0 {
            return Verdict::NotOwner;
        }
        // SAFETY: the kernel filled `got` bytes of whole entries.
        unsafe { fds.set_len((got as usize / fd_size).min(fds.capacity())) };
        let mut buf = [0u64; SOCKET_FDINFO / 8];
        for fd in fds.iter().filter(|f| f.proc_fdtype as i32 == libc::PROX_FDTYPE_SOCKET) {
            // SAFETY: `buf` holds SOCKET_FDINFO bytes, 8-byte aligned.
            let n = unsafe { libc::proc_pidfdinfo(pid, fd.proc_fd, PROC_PIDFDSOCKETINFO, buf.as_mut_ptr().cast(), SOCKET_FDINFO as i32) };
            if n as usize != SOCKET_FDINFO {
                continue;
            }
            // SAFETY: plain bytes of the u64 buffer.
            let b: &[u8] = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast(), SOCKET_FDINFO) };
            if i32_at(b, SOI_KIND) != SOCKINFO_TCP || b[INSI_VFLAG] & INI_IPV4 == 0 {
                continue;
            }
            // Ports are network-order u16 widened to int.
            let fport = u16::from_be(i32_at(b, INSI_FPORT) as u16);
            let lport = u16::from_be(i32_at(b, INSI_LPORT) as u16);
            if lport == peer.port() && fport == port && ipv4_at(b, INSI_LADDR4) == *peer.ip() && ipv4_at(b, INSI_FADDR4) == Ipv4Addr::LOCALHOST {
                return Verdict::Owner;
            }
        }
        Verdict::NotOwner
    }

    pub fn find_owner(port: u16, peer: SocketAddrV4, pids: &[u32]) -> Option<usize> {
        pids.iter().position(|pid| check(port, peer, *pid) == Verdict::Owner)
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, TCP_TABLE_OWNER_PID_ALL};
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

    pub fn check(port: u16, peer: SocketAddrV4, pid: u32) -> Verdict {
        match owner_of(port, peer) {
            Ok(owner) if owner == pid => Verdict::Owner,
            Ok(_) => Verdict::NotOwner,
            Err(v) => v,
        }
    }

    pub fn find_owner(port: u16, peer: SocketAddrV4, pids: &[u32]) -> Option<usize> {
        let owner = owner_of(port, peer).ok()?;
        pids.iter().position(|pid| *pid == owner)
    }

    /// The pid owning the connection's row in the TCP table.
    fn owner_of(port: u16, peer: SocketAddrV4) -> Result<u32, Verdict> {
        let mut size = 0u32;
        let mut buf: Vec<u32> = Vec::new();
        for _ in 0..4 {
            // SAFETY: `buf` holds `size` bytes (u32-aligned); a null buffer asks for the size.
            let r = unsafe {
                GetExtendedTcpTable(
                    if buf.is_empty() { std::ptr::null_mut() } else { buf.as_mut_ptr().cast() },
                    &mut size,
                    0,
                    AF_INET as u32,
                    TCP_TABLE_OWNER_PID_ALL,
                    0,
                )
            };
            if r == 0 && !buf.is_empty() {
                break;
            }
            if r != ERROR_INSUFFICIENT_BUFFER && r != 0 {
                return Err(Verdict::Unavailable);
            }
            buf = vec![0u32; (size as usize).div_ceil(4) + 64];
            size = (buf.len() * 4) as u32;
        }
        if buf.is_empty() {
            return Err(Verdict::Unavailable);
        }
        let n = buf[0] as usize;
        let row_words = std::mem::size_of::<MIB_TCPROW_OWNER_PID>() / 4;
        let lo = u32::from_ne_bytes(Ipv4Addr::LOCALHOST.octets());
        let peer_ip = u32::from_ne_bytes(peer.ip().octets());
        for i in 0..n {
            let at = 1 + i * row_words;
            let Some(w) = buf.get(at..at + row_words) else { return Err(Verdict::Unavailable) };
            // dwState, dwLocalAddr, dwLocalPort, dwRemoteAddr, dwRemotePort, dwOwningPid
            let (laddr, lport, raddr, rport, owner) = (w[1], u16::from_be(w[2] as u16), w[3], u16::from_be(w[4] as u16), w[5]);
            if laddr == peer_ip && lport == peer.port() && raddr == lo && rport == port {
                return Ok(owner);
            }
        }
        Err(Verdict::NotFound)
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod imp {
    use super::*;

    pub fn check(_port: u16, _peer: SocketAddrV4, _pid: u32) -> Verdict {
        Verdict::Unavailable
    }

    pub fn find_owner(_port: u16, _peer: SocketAddrV4, _pids: &[u32]) -> Option<usize> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The check proves its own connections on this system and refuses a
    /// connection made by another process.
    #[test]
    fn the_self_test_passes_and_another_process_is_not_the_owner() {
        assert!(self_test(), "peer check self-test on {}", std::env::consts::OS);
        let l = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = l.local_addr().unwrap().port();
        let s = std::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        let std::net::SocketAddr::V4(me) = s.local_addr().unwrap() else { panic!() };
        let _a = l.accept().unwrap();
        // A process that surely does not own it: a child that sleeps.
        let mut child = std::process::Command::new(if cfg!(windows) { "cmd" } else { "sleep" })
            .args(if cfg!(windows) { &["/C", "timeout", "/T", "5"][..] } else { &["5"][..] })
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let other = check(port, me, child.id());
        // One lookup for several pids gives what checking each one gives.
        let own = std::process::id();
        let found = [find_owner(port, me, &[child.id(), own]), find_owner(port, me, &[own, child.id()]), find_owner(port, me, &[child.id()])];
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(other, Verdict::NotOwner);
        assert_eq!(check(port, me, own), Verdict::Owner);
        assert_eq!(found, [Some(1), Some(0), None]);
        assert_eq!(find_owner(port, me, &[]), None);
        assert_eq!(find_owner(port.wrapping_add(1).max(1), me, &[own]), None, "a wrong port is not found");
    }

    #[test]
    fn the_linux_table_names_the_inode() {
        let lo = if cfg!(target_endian = "little") { "0100007F" } else { "7F000001" };
        let table = [
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode".to_string(),
            format!("   0: {lo}:A112 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 11111 1 0 100 0 0 10 0"),
            format!("   1: {lo}:C350 {lo}:A112 01 00000000:00000000 00:00000000 00000000  1000        0 22222 1 0 20 4 30 10 -1"),
            format!("   2: {lo}:A112 {lo}:C350 01 00000000:00000000 00:00000000 00000000  1000        0 33333 1 0 20 4 30 10 -1"),
            "   3: zz:1 00:0 0A x".to_string(),
        ]
        .join("\n");
        let peer = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50000);
        assert_eq!(linux_inode(&table, 41234, peer), Some(22222));
        assert_eq!(linux_inode(&table, 41235, peer), None);
        assert_eq!(linux_inode(&table, 41234, SocketAddrV4::new(Ipv4Addr::LOCALHOST, 50001)), None);
    }
}

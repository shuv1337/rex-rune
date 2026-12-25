//! One local TCP forward. A host keeps this future alive across Rex reconnects.
use super::{Target, apply_agent_std, auth_problem, drain, key_problem};
use crate::{
    platform::group::Group,
    ports::{PortForwardState as State, preferred_local_port},
};
use std::{
    io,
    net::{Ipv4Addr, TcpListener},
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
use tokio::net::TcpStream;
use tokio::{
    process::ChildStderr,
    sync::{oneshot, watch},
    time::{Instant, sleep, timeout},
};

const LOOPBACK: Ipv4Addr = Ipv4Addr::LOCALHOST;
const POLL: Duration = Duration::from_millis(100);
const READY: Duration = Duration::from_secs(20);
const STABLE: Duration = Duration::from_secs(60);
const BACKOFF: [u64; 6] = [1, 2, 4, 8, 16, 30];
const TAKEN: &str = "Local port in use";

fn reconnect(attempt: usize, uptime: Option<Duration>) -> Option<(usize, Duration)> {
    let used = if uptime.is_some_and(|time| time >= STABLE) {
        0
    } else {
        attempt
    };
    Some((used + 1, Duration::from_secs(*BACKOFF.get(used)?)))
}

pub(crate) struct Forward {
    pub target: Target,
    pub program: PathBuf,
    pub agent: watch::Receiver<Option<PathBuf>>,
    pub remote: u16,
}

#[derive(Debug, PartialEq)]
enum Failure {
    Bind,
    Transient,
    Permanent(&'static str),
}

// Never put SSH diagnostics (which can include a remote banner) in the popover.
fn failure(stderr: &str, was_active: bool) -> Failure {
    let lower = stderr.to_ascii_lowercase();
    if key_problem(stderr).is_some() || lower.contains("host key verification failed") {
        Failure::Permanent("SSH host key rejected")
    } else if auth_problem(stderr)
        || lower.contains("permission denied")
        || lower.contains("authentication failed")
    {
        Failure::Permanent("SSH authentication failed")
    } else if lower.contains("address already in use") {
        Failure::Bind
    } else if lower.contains("bad configuration")
        || lower.contains("configuration option")
        || lower.contains("bad local forwarding specification")
        || lower.contains("unknown option")
    {
        Failure::Permanent("Invalid SSH configuration")
    } else if was_active
        || [
            "connection refused",
            "connection reset",
            "connection closed",
            "timed out",
            "unreachable",
            "no route to host",
            "resolve hostname",
            "broken pipe",
        ]
        .iter()
        .any(|s| lower.contains(s))
    {
        Failure::Transient
    } else {
        Failure::Permanent("SSH exited before forwarding")
    }
}

fn candidate(
    remote: u16,
    assigned: Option<u16>,
    conflicts: usize,
) -> Result<TcpListener, &'static str> {
    let preferred = assigned.unwrap_or_else(|| {
        if conflicts == 0 {
            preferred_local_port(remote)
        } else {
            0
        }
    });
    match TcpListener::bind((LOOPBACK, preferred)) {
        Ok(socket) => Ok(socket),
        Err(e) if e.kind() == io::ErrorKind::AddrInUse => {
            if assigned.is_some() {
                return Err(TAKEN);
            }
            TcpListener::bind((LOOPBACK, 0)).map_err(|_| TAKEN)
        }
        Err(_) => Err("Cannot bind local port"),
    }
}

impl Forward {
    fn spawn(&self, probe: TcpListener, local: u16) -> Result<Group, &'static str> {
        let mut command = Command::new(&self.program);
        apply_agent_std(&mut command, self.agent.borrow().as_deref());
        command
            .env("LC_ALL", "C") // failure() classifies the SSH diagnostics.
            .args(self.target.options())
            .args([
                "-N",
                "-T",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "GatewayPorts=no",
                "-o",
                "ForkAfterAuthentication=no",
                "-L",
            ])
            .arg(format!("127.0.0.1:{local}:127.0.0.1:{}", self.remote))
            .arg("--")
            .arg(self.target.destination())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        drop(probe);
        Group::spawn(&mut command).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => "SSH executable not found",
            io::ErrorKind::Unsupported => "SSH forwarding unavailable",
            _ => "Could not start SSH",
        })
    }

    /// `None` means stopped by the person. A failure stays visible until Retry or Dismiss.
    pub async fn run(
        self,
        mut stop: oneshot::Receiver<()>,
        report: impl Fn(State),
    ) -> Option<&'static str> {
        let mut assigned = None;
        let mut attempt = 0;
        let mut conflicts = 0;
        loop {
            if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                return None;
            }
            let probe = match candidate(self.remote, assigned, conflicts) {
                Ok(probe) => probe,
                Err(reason) => return Some(reason),
            };
            let local = probe.local_addr().ok().map(|a| a.port());
            let Some(local) = local else {
                return Some("Cannot read local port");
            };
            let mut child = match self.spawn(probe, local) {
                Ok(child) => child,
                Err(reason) => return Some(reason),
            };
            let Ok(pipe) = ChildStderr::from_std(child.0.stderr.take().expect("piped stderr"))
            else {
                return Some("Cannot read SSH errors");
            };
            let stderr = Arc::new(Mutex::new(String::new()));
            let mut reader = tokio::spawn(drain(pipe, stderr.clone()));
            let mut active = None;
            let result = tokio::select! {
                biased;
                _ = &mut stop => {
                    child.terminate();
                    let _ = timeout(Duration::from_millis(250), async {
                        while !child.exited().unwrap_or(true) {
                            sleep(Duration::from_millis(10)).await;
                        }
                    }).await;
                    reader.abort();
                    return None;
                }
                result = monitor(&child, local, &mut active, &report) => result,
            };
            drop(child);
            if timeout(POLL, &mut reader).await.is_err() {
                reader.abort();
            }
            if active.is_some() {
                assigned = Some(local);
            }
            let error = result
                .err()
                .unwrap_or_else(|| failure(&stderr.lock().expect("ssh stderr"), active.is_some()));
            match error {
                Failure::Bind if assigned.is_none() && conflicts < 3 => {
                    conflicts += 1;
                    continue;
                }
                Failure::Bind => return Some(TAKEN),
                Failure::Permanent(reason) => return Some(reason),
                Failure::Transient => {}
            }
            let Some((next, delay)) = reconnect(attempt, active.map(|since| since.elapsed()))
            else {
                return Some("SSH reconnect limit reached");
            };
            attempt = next;
            report(State::Reconnecting { local, attempt });
            tokio::select! {
                _ = &mut stop => return None,
                _ = sleep(delay) => {}
            }
        }
    }
}

async fn monitor(
    child: &Group,
    local: u16,
    active: &mut Option<Instant>,
    report: impl Fn(State),
) -> Result<(), Failure> {
    let deadline = Instant::now() + READY;
    let exited = || {
        child
            .exited()
            .map_err(|_| Failure::Permanent("Cannot monitor SSH"))
    };
    loop {
        if exited()? {
            return Ok(());
        }
        if active.is_none() {
            if Instant::now() >= deadline {
                return Err(Failure::Transient);
            }
            if listener_ready(child, local).await {
                // Re-verify the child is still alive after confirming ownership so an exit
                // or late ExitOnForwardFailure cannot mark the forward Active.
                if exited()? {
                    return Ok(());
                }
                *active = Some(Instant::now());
                report(State::Active { local });
            }
        }
        sleep(if active.is_some() {
            Duration::from_millis(500)
        } else {
            POLL
        })
        .await;
    }
}

#[cfg(target_os = "linux")]
async fn listener_ready(child: &Group, local: u16) -> bool {
    linux_proc::owns_loopback_listener(child.0.id(), local)
}

#[cfg(target_os = "macos")]
async fn listener_ready(child: &Group, local: u16) -> bool {
    macos_proc::owns_loopback_listener(child.0.id(), local)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
async fn listener_ready(_child: &Group, local: u16) -> bool {
    if matches!(
        timeout(POLL, TcpStream::connect((LOOPBACK, local))).await,
        Ok(Ok(_))
    ) {
        // ExitOnForwardFailure may still be settling a bind conflict.
        sleep(POLL).await;
        true
    } else {
        false
    }
}

#[cfg(any(target_os = "linux", test))]
mod linux_proc {
    use std::{
        collections::HashSet,
        io::BufRead,
        net::{Ipv4Addr, Ipv6Addr},
    };

    #[cfg(target_os = "linux")]
    const MAX_PROC_FDS: usize = 4096;
    const MAX_PROC_NET_LINES: usize = 65_536;

    pub(super) fn parse_socket_inode(target: &str) -> Option<u64> {
        let inner = target.strip_prefix("socket:[")?.strip_suffix(']')?;
        if inner.is_empty() || !inner.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let inode = inner.parse::<u64>().ok()?;
        (inode != 0).then_some(inode)
    }

    fn parse_ipv4_hex(hex: &str) -> Option<Ipv4Addr> {
        if hex.len() != 8 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let raw = u32::from_str_radix(hex, 16).ok()?;
        Some(Ipv4Addr::from(raw.to_ne_bytes()))
    }

    fn parse_ipv6_hex(hex: &str) -> Option<Ipv6Addr> {
        if hex.len() != 32 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let mut bytes = [0u8; 16];
        let (chunks, remainder) = hex.as_bytes().as_chunks::<8>();
        if !remainder.is_empty() {
            return None;
        }
        for (i, chunk) in chunks.iter().enumerate() {
            let word = u32::from_str_radix(std::str::from_utf8(chunk).ok()?, 16).ok()?;
            bytes[i * 4..(i + 1) * 4].copy_from_slice(&word.to_ne_bytes());
        }
        Some(Ipv6Addr::from(bytes))
    }

    pub(super) fn line_matches_loopback_listener(
        line: &str,
        ipv6: bool,
        port: u16,
        inodes: &HashSet<u64>,
    ) -> bool {
        let mut cols = line.split_ascii_whitespace();
        let Some(sl) = cols.next() else {
            return false;
        };
        if !sl.ends_with(':') {
            return false;
        }
        let Some(local_addr) = cols.next() else {
            return false;
        };
        let Some(_rem_addr) = cols.next() else {
            return false;
        };
        let Some(state) = cols.next() else {
            return false;
        };
        // TCP_LISTEN is 0x0A in Linux /proc/net/tcp{,6}.
        if state.len() != 2 || !state.eq_ignore_ascii_case("0A") {
            return false;
        }
        let Some((addr_hex, port_hex)) = local_addr.split_once(':') else {
            return false;
        };
        if port_hex.len() != 4 || !port_hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        let Ok(parsed_port) = u16::from_str_radix(port_hex, 16) else {
            return false;
        };
        if parsed_port != port {
            return false;
        }
        let is_loopback = if ipv6 {
            parse_ipv6_hex(addr_hex).is_some_and(|ip| {
                ip == Ipv6Addr::LOCALHOST || ip.to_ipv4_mapped() == Some(Ipv4Addr::LOCALHOST)
            })
        } else {
            parse_ipv4_hex(addr_hex) == Some(Ipv4Addr::LOCALHOST)
        };
        if !is_loopback {
            return false;
        }
        // Remaining columns: tx:rx (4), tr:tm->when (5), retrnsmt (6), uid (7), timeout (8), inode (9).
        let Some(inode_str) = cols.nth(5) else {
            return false;
        };
        if inode_str.is_empty() || !inode_str.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        let Ok(inode) = inode_str.parse::<u64>() else {
            return false;
        };
        inode != 0 && inodes.contains(&inode)
    }

    pub(super) fn table_has_owned_listener<R: BufRead>(
        reader: R,
        ipv6: bool,
        port: u16,
        inodes: &HashSet<u64>,
    ) -> bool {
        if inodes.is_empty() {
            return false;
        }
        for line in reader.lines().take(MAX_PROC_NET_LINES) {
            let Ok(line) = line else {
                break;
            };
            if line_matches_loopback_listener(&line, ipv6, port, inodes) {
                return true;
            }
        }
        false
    }

    #[cfg(target_os = "linux")]
    fn read_socket_inodes(pid: u32) -> HashSet<u64> {
        let mut inodes = HashSet::new();
        if pid == 0 {
            return inodes;
        }
        let Ok(entries) = std::fs::read_dir(format!("/proc/{pid}/fd")) else {
            return inodes;
        };
        for entry in entries.take(MAX_PROC_FDS) {
            let Ok(entry) = entry else {
                continue;
            };
            let Ok(target) = std::fs::read_link(entry.path()) else {
                continue;
            };
            if let Some(inode) = target.to_str().and_then(parse_socket_inode) {
                inodes.insert(inode);
            }
        }
        inodes
    }

    #[cfg(target_os = "linux")]
    fn file_has_owned_listener(path: &str, ipv6: bool, port: u16, inodes: &HashSet<u64>) -> bool {
        let Ok(file) = std::fs::File::open(path) else {
            return false;
        };
        table_has_owned_listener(std::io::BufReader::new(file), ipv6, port, inodes)
    }

    #[cfg(target_os = "linux")]
    pub(super) fn owns_loopback_listener(pid: u32, local: u16) -> bool {
        let inodes = read_socket_inodes(pid);
        if inodes.is_empty() {
            return false;
        }
        file_has_owned_listener("/proc/net/tcp", false, local, &inodes)
            || file_has_owned_listener("/proc/net/tcp6", true, local, &inodes)
    }
}

#[cfg(any(target_os = "macos", test))]
#[allow(dead_code)]
mod macos_proc {
    use std::net::{Ipv4Addr, Ipv6Addr};

    // XNU `<sys/proc_info.h>` constants and ABI layouts for `PROC_PIDFDSOCKETINFO`.
    pub(super) const PROC_PIDFDSOCKETINFO: i32 = 3;
    pub(super) const SOCKINFO_TCP: i32 = 2;
    pub(super) const TSI_S_LISTEN: i32 = 1;
    pub(super) const INI_IPV4: u8 = 0x1;
    pub(super) const INI_IPV6: u8 = 0x2;
    #[cfg(target_os = "macos")]
    const MAX_PROC_FDS: usize = 4096;

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct ProcFileInfo {
        pub fi_openflags: u32,
        pub fi_status: u32,
        pub fi_offset: i64,
        pub fi_type: i32,
        pub fi_guardflags: u32,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct VinfoStat {
        pub vst_dev: u32,
        pub vst_mode: u16,
        pub vst_nlink: u16,
        pub vst_ino: u64,
        pub vst_uid: u32,
        pub vst_gid: u32,
        pub vst_atime: i64,
        pub vst_atimensec: i64,
        pub vst_mtime: i64,
        pub vst_mtimensec: i64,
        pub vst_ctime: i64,
        pub vst_ctimensec: i64,
        pub vst_birthtime: i64,
        pub vst_birthtimensec: i64,
        pub vst_size: i64,
        pub vst_blocks: i64,
        pub vst_blksize: i32,
        pub vst_flags: u32,
        pub vst_gen: u32,
        pub vst_rdev: u32,
        pub vst_qspare: [i64; 2],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct SockbufInfo {
        pub sbi_cc: u32,
        pub sbi_hiwat: u32,
        pub sbi_mbcnt: u32,
        pub sbi_mbmax: u32,
        pub sbi_lowat: u32,
        pub sbi_flags: i16,
        pub sbi_timeo: i16,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct In4In6Addr {
        pub i46a_pad32: [u32; 3],
        pub i46a_addr4: [u8; 4],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) union InAddrUnion {
        pub ina_46: In4In6Addr,
        pub ina_6: [u8; 16],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct InSockInfoV4 {
        pub in4_tos: u8,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct InSockInfoV6 {
        pub in6_hlim: u8,
        pub in6_cksum: i32,
        pub in6_ifindex: u16,
        pub in6_hops: i16,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct InSockInfo {
        pub insi_fport: i32,
        pub insi_lport: i32,
        pub insi_gencnt: u64,
        pub insi_flags: u32,
        pub insi_flow: u32,
        pub insi_vflag: u8,
        pub insi_ip_ttl: u8,
        pub rfu_1: u32,
        pub insi_faddr: InAddrUnion,
        pub insi_laddr: InAddrUnion,
        pub insi_v4: InSockInfoV4,
        pub insi_v6: InSockInfoV6,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct TcpSockInfo {
        pub tcpsi_ini: InSockInfo,
        pub tcpsi_state: i32,
        pub tcpsi_timer: [i32; 4],
        pub tcpsi_mss: i32,
        pub tcpsi_flags: u32,
        pub rfu_1: u32,
        pub tcpsi_tp: u64,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) union SoiProto {
        pub pri_tcp: TcpSockInfo,
        // Largest member of XNU's `soi_proto` is `struct un_sockinfo` (528 bytes, align 8).
        pub _pad: [u64; 528 / 8],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct SocketInfo {
        pub soi_stat: VinfoStat,
        pub soi_so: u64,
        pub soi_pcb: u64,
        pub soi_type: i32,
        pub soi_protocol: i32,
        pub soi_family: i32,
        pub soi_options: i16,
        pub soi_linger: i16,
        pub soi_state: i16,
        pub soi_qlen: i16,
        pub soi_incqlen: i16,
        pub soi_qlimit: i16,
        pub soi_timeo: i16,
        pub soi_error: u16,
        pub soi_oobmark: u32,
        pub soi_rcv: SockbufInfo,
        pub soi_snd: SockbufInfo,
        pub soi_kind: i32,
        pub rfu_1: u32,
        pub soi_proto: SoiProto,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    pub(super) struct SocketFdInfo {
        pub pfi: ProcFileInfo,
        pub psi: SocketInfo,
    }

    const _: () = {
        assert!(std::mem::size_of::<ProcFileInfo>() == 24);
        assert!(std::mem::size_of::<VinfoStat>() == 136);
        assert!(std::mem::size_of::<SockbufInfo>() == 24);
        assert!(std::mem::size_of::<InSockInfo>() == 80);
        assert!(std::mem::size_of::<TcpSockInfo>() == 120);
        assert!(std::mem::size_of::<SoiProto>() == 528);
        assert!(std::mem::size_of::<SocketInfo>() == 768);
        assert!(std::mem::size_of::<SocketFdInfo>() == 792);
        assert!(std::mem::offset_of!(SocketFdInfo, psi) == 24);
        assert!(std::mem::offset_of!(SocketInfo, soi_type) == 152);
        assert!(std::mem::offset_of!(SocketInfo, soi_family) == 160);
        assert!(std::mem::offset_of!(SocketInfo, soi_kind) == 232);
        assert!(std::mem::offset_of!(SocketInfo, soi_proto) == 240);
        assert!(std::mem::offset_of!(InSockInfo, insi_lport) == 4);
        assert!(std::mem::offset_of!(InSockInfo, insi_vflag) == 24);
        assert!(std::mem::offset_of!(InSockInfo, insi_laddr) == 48);
        assert!(std::mem::offset_of!(TcpSockInfo, tcpsi_state) == 80);
    };

    pub(super) fn socket_fdinfo_matches_loopback_listener(
        info: &SocketFdInfo,
        local: u16,
        af_inet: i32,
        af_inet6: i32,
        sock_stream: i32,
    ) -> bool {
        let psi = &info.psi;
        if psi.soi_kind != SOCKINFO_TCP || psi.soi_type != sock_stream {
            return false;
        }
        // SAFETY: `soi_kind == SOCKINFO_TCP` selects `pri_tcp`.
        let tcp = unsafe { &psi.soi_proto.pri_tcp };
        if tcp.tcpsi_state != TSI_S_LISTEN {
            return false;
        }
        let Ok(raw_port) = u16::try_from(tcp.tcpsi_ini.insi_lport) else {
            return false;
        };
        if u16::from_be(raw_port) != local {
            return false;
        }
        if psi.soi_family == af_inet {
            if (tcp.tcpsi_ini.insi_vflag & INI_IPV4) == 0 {
                return false;
            }
            // SAFETY: `AF_INET` + `INI_IPV4` selects `ina_46`.
            let addr4 = unsafe { tcp.tcpsi_ini.insi_laddr.ina_46.i46a_addr4 };
            Ipv4Addr::from(addr4) == Ipv4Addr::LOCALHOST
        } else if psi.soi_family == af_inet6 {
            if (tcp.tcpsi_ini.insi_vflag & INI_IPV6) == 0 {
                return false;
            }
            // SAFETY: `AF_INET6` + `INI_IPV6` selects `ina_6`.
            let addr6 = unsafe { tcp.tcpsi_ini.insi_laddr.ina_6 };
            let ip = Ipv6Addr::from(addr6);
            ip == Ipv6Addr::LOCALHOST || ip.to_ipv4_mapped() == Some(Ipv4Addr::LOCALHOST)
        } else {
            false
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) fn owns_loopback_listener(pid: u32, local: u16) -> bool {
        let Ok(pid) = libc::c_int::try_from(pid) else {
            return false;
        };
        if pid <= 0 {
            return false;
        }
        let needed =
            unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if needed <= 0 {
            return false;
        }
        let fd_size = std::mem::size_of::<libc::proc_fdinfo>();
        let count = (needed as usize / fd_size)
            .saturating_add(32)
            .min(MAX_PROC_FDS);
        let Some(buf_bytes) = count
            .checked_mul(fd_size)
            .and_then(|n| libc::c_int::try_from(n).ok())
        else {
            return false;
        };
        let mut fds = Vec::<libc::proc_fdinfo>::with_capacity(count);
        fds.resize_with(count, || unsafe { std::mem::zeroed() });
        let written = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                buf_bytes,
            )
        };
        if written <= 0 {
            return false;
        }
        let returned = (written as usize / fd_size).min(fds.len());
        let info_size = std::mem::size_of::<SocketFdInfo>() as libc::c_int;
        for fd in &fds[..returned] {
            if fd.proc_fdtype != libc::PROX_FDTYPE_SOCKET as u32 {
                continue;
            }
            let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
            let got = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    (&raw mut info).cast(),
                    info_size,
                )
            };
            if got == info_size
                && socket_fdinfo_matches_loopback_listener(
                    &info,
                    local,
                    libc::AF_INET,
                    libc::AF_INET6,
                    libc::SOCK_STREAM,
                )
            {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn encode_proc_ipv4(ip: std::net::Ipv4Addr) -> String {
        format!("{:08X}", u32::from_ne_bytes(ip.octets()))
    }

    fn encode_proc_ipv6(ip: std::net::Ipv6Addr) -> String {
        let octets = ip.octets();
        let mut out = String::with_capacity(32);
        for &chunk in octets.as_chunks::<4>().0 {
            let word = u32::from_ne_bytes(chunk);
            out.push_str(&format!("{word:08X}"));
        }
        out
    }

    fn proc_line(sl: &str, addr: &str, port: &str, state: &str, inode: &str) -> String {
        format!(
            "  {sl} {addr}:{port} 00000000:0000 {state} 00000000:00000000 00:00000000 00000000 1000 0 {inode} 1 0000000000000000 100 0 0 10 0"
        )
    }

    #[test]
    fn managed_forward_limits_reconnects_and_never_retries_permanent_errors() {
        for (used, seconds) in [1, 2, 4, 8, 16, 30].into_iter().enumerate() {
            assert_eq!(
                reconnect(used, None),
                Some((used + 1, Duration::from_secs(seconds)))
            );
        }
        assert_eq!(reconnect(6, Some(Duration::from_secs(59))), None);
        assert_eq!(
            reconnect(6, Some(Duration::from_secs(60))),
            reconnect(0, None)
        );
        for stderr in [
            "Host key verification failed.",
            "Permission denied (publickey).",
            "Bad configuration option: BadKey",
        ] {
            assert!(matches!(failure(stderr, false), Failure::Permanent(_)));
        }
        assert_eq!(
            failure("Connection reset by peer", false),
            Failure::Transient
        );
        assert_eq!(failure("", true), Failure::Transient);
    }

    #[test]
    fn parse_socket_inode_rejects_zero_and_malformed_links() {
        use linux_proc::parse_socket_inode;

        assert_eq!(parse_socket_inode("socket:[12345]"), Some(12345));
        assert_eq!(parse_socket_inode("socket:[1]"), Some(1));
        assert_eq!(parse_socket_inode("socket:[0]"), None);
        for bad in [
            "",
            "socket:[]",
            "socket:[-1]",
            "socket:[+1]",
            "socket:[12a]",
            "socket:[123]extra",
            "pipe:[12345]",
            "anon_inode:[eventpoll]",
            "/dev/null",
        ] {
            assert_eq!(parse_socket_inode(bad), None, "should reject {bad:?}");
        }
    }

    #[test]
    fn proc_net_tcp_parser_checks_loopback_state_port_and_inode() {
        use linux_proc::{line_matches_loopback_listener, table_has_owned_listener};

        let loopback_hex = encode_proc_ipv4(Ipv4Addr::LOCALHOST);
        #[cfg(target_endian = "little")]
        assert_eq!(loopback_hex, "0100007F");

        let owned: HashSet<u64> = [42_424].into_iter().collect();

        // Exact IPv4 loopback, TCP_LISTEN (0A), non-palindromic port 8080 (0x1F90).
        let valid = proc_line("0:", &loopback_hex, "1F90", "0A", "42424");
        assert!(line_matches_loopback_listener(&valid, false, 8080, &owned));
        // Lowercase hex is accepted too.
        let valid_lower = proc_line("1:", &loopback_hex.to_lowercase(), "1f90", "0a", "42424");
        assert!(line_matches_loopback_listener(
            &valid_lower,
            false,
            8080,
            &owned
        ));

        // Port hex endianness: 1F90 is 8080, never byte-swapped 0x901F (36895).
        assert!(!line_matches_loopback_listener(
            &valid, false, 0x901F, &owned
        ));
        let port80 = proc_line("0:", &loopback_hex, "0050", "0A", "42424");
        assert!(line_matches_loopback_listener(&port80, false, 80, &owned));
        assert!(!line_matches_loopback_listener(
            &port80, false, 0x5000, &owned
        ));

        // Non-loopback and other 127/8 addresses are rejected.
        for other_ip in [
            Ipv4Addr::UNSPECIFIED,
            Ipv4Addr::new(127, 0, 0, 2),
            Ipv4Addr::new(127, 0, 2, 2),
            Ipv4Addr::new(192, 168, 1, 10),
        ] {
            let line = proc_line("0:", &encode_proc_ipv4(other_ip), "1F90", "0A", "42424");
            assert!(
                !line_matches_loopback_listener(&line, false, 8080, &owned),
                "should reject {other_ip}"
            );
        }

        // Non-LISTEN states are rejected.
        for state in ["00", "01", "02", "03", "04", "06", "07", "0B", "A", "00A"] {
            let line = proc_line("0:", &loopback_hex, "1F90", state, "42424");
            assert!(
                !line_matches_loopback_listener(&line, false, 8080, &owned),
                "should reject state {state}"
            );
        }

        // Zero inode is always rejected, even if 0 were present in the set.
        let zero_set: HashSet<u64> = [0, 42_424].into_iter().collect();
        let zero_inode = proc_line("0:", &loopback_hex, "1F90", "0A", "0");
        assert!(!line_matches_loopback_listener(
            &zero_inode,
            false,
            8080,
            &zero_set
        ));

        // Wrong inode is rejected.
        let wrong_inode = proc_line("0:", &loopback_hex, "1F90", "0A", "99999");
        assert!(!line_matches_loopback_listener(
            &wrong_inode,
            false,
            8080,
            &owned
        ));

        // Malformed lines are rejected without panicking.
        for bad in [
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode",
            "",
            "0 0100007F:1F90 00000000:0000 0A 0:0 0:0 0 1000 0 42424",
            "0: 0100007F1F90 00000000:0000 0A 0:0 0:0 0 1000 0 42424",
            "0: 0100007:1F90 00000000:0000 0A 0:0 0:0 0 1000 0 42424",
            "0: 0100007F:+F90 00000000:0000 0A 0:0 0:0 0 1000 0 42424",
            "0: 0100007F:1F9 00000000:0000 0A 0:0 0:0 0 1000 0 42424",
            "0: 0100007F:1F90 00000000:0000 0A 0:0 0:0 0 1000 0",
            "0: 0100007F:1F90 00000000:0000 0A 0:0 0:0 0 1000 0 notaninode",
            "0: 0100007F:1F90 00000000:0000 0A 0:0 0:0 0 1000 0 +42424",
        ] {
            assert!(
                !line_matches_loopback_listener(bad, false, 8080, &owned),
                "should reject malformed line {bad:?}"
            );
        }

        // Table scan skips header and non-matching entries and finds owned row.
        let table = format!(
            "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode\n\
             {wrong_inode}\n\
             {zero_inode}\n\
             {valid}\n"
        );
        assert!(table_has_owned_listener(
            table.as_bytes(),
            false,
            8080,
            &owned
        ));
        assert!(!table_has_owned_listener(
            table.as_bytes(),
            false,
            8080,
            &HashSet::new()
        ));
    }

    #[test]
    fn proc_net_tcp6_parser_checks_ipv6_loopback_and_rejects_wildcards() {
        use linux_proc::line_matches_loopback_listener;
        use std::net::Ipv6Addr;

        let lo6 = encode_proc_ipv6(Ipv6Addr::LOCALHOST);
        #[cfg(target_endian = "little")]
        assert_eq!(lo6, "00000000000000000000000001000000");

        let mapped_lo = encode_proc_ipv6(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        #[cfg(target_endian = "little")]
        assert_eq!(mapped_lo, "0000000000000000FFFF00000100007F");

        let owned: HashSet<u64> = [77_777].into_iter().collect();

        let valid_v6 = proc_line("0:", &lo6, "1F90", "0A", "77777");
        assert!(line_matches_loopback_listener(
            &valid_v6, true, 8080, &owned
        ));
        assert!(!line_matches_loopback_listener(
            &valid_v6, true, 0x901F, &owned
        ));

        let valid_mapped = proc_line("1:", &mapped_lo, "1F90", "0A", "77777");
        assert!(line_matches_loopback_listener(
            &valid_mapped,
            true,
            8080,
            &owned
        ));

        for other_ip in [
            Ipv6Addr::UNSPECIFIED,
            Ipv4Addr::UNSPECIFIED.to_ipv6_mapped(),
            Ipv6Addr::new(0, 0, 0, 0, 0, 0, 0, 2),
            Ipv6Addr::new(0xfe80, 0, 0, 0, 0, 0, 0, 1),
        ] {
            let line = proc_line("0:", &encode_proc_ipv6(other_ip), "1F90", "0A", "77777");
            assert!(
                !line_matches_loopback_listener(&line, true, 8080, &owned),
                "should reject {other_ip}"
            );
        }

        let established = proc_line("0:", &lo6, "1F90", "01", "77777");
        assert!(!line_matches_loopback_listener(
            &established,
            true,
            8080,
            &owned
        ));
        let zero_inode = proc_line("0:", &lo6, "1F90", "0A", "0");
        assert!(!line_matches_loopback_listener(
            &zero_inode,
            true,
            8080,
            &[0, 77_777].into_iter().collect()
        ));
    }

    #[test]
    fn macos_socket_fdinfo_matcher_checks_loopback_listen_and_port_endianness() {
        use macos_proc::{
            INI_IPV4, INI_IPV6, SOCKINFO_TCP, SocketFdInfo, TSI_S_LISTEN,
            socket_fdinfo_matches_loopback_listener,
        };

        const AF_INET: i32 = 2;
        const AF_INET6: i32 = 30;
        const SOCK_STREAM: i32 = 1;

        let make_tcp_v4 = |addr: [u8; 4], port_be: i32, state: i32| -> SocketFdInfo {
            let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
            info.psi.soi_kind = SOCKINFO_TCP;
            info.psi.soi_type = SOCK_STREAM;
            info.psi.soi_family = AF_INET;
            info.psi.soi_proto.pri_tcp.tcpsi_state = state;
            info.psi.soi_proto.pri_tcp.tcpsi_ini.insi_vflag = INI_IPV4;
            info.psi.soi_proto.pri_tcp.tcpsi_ini.insi_lport = port_be;
            info.psi
                .soi_proto
                .pri_tcp
                .tcpsi_ini
                .insi_laddr
                .ina_46
                .i46a_addr4 = addr;
            info
        };

        let port_be = i32::from(8080u16.to_be());
        let valid_v4 = make_tcp_v4([127, 0, 0, 1], port_be, TSI_S_LISTEN);
        assert!(socket_fdinfo_matches_loopback_listener(
            &valid_v4,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
        // Wrong port / byte-swapped port rejected.
        assert!(!socket_fdinfo_matches_loopback_listener(
            &valid_v4,
            8080u16.swap_bytes(),
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
        // Negative / out-of-range insi_lport rejected.
        let neg_port = make_tcp_v4([127, 0, 0, 1], -1, TSI_S_LISTEN);
        assert!(!socket_fdinfo_matches_loopback_listener(
            &neg_port,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
        // Non-loopback IPv4 rejected.
        for addr in [[0, 0, 0, 0], [127, 0, 0, 2], [192, 168, 1, 1]] {
            let bad = make_tcp_v4(addr, port_be, TSI_S_LISTEN);
            assert!(!socket_fdinfo_matches_loopback_listener(
                &bad,
                8080,
                AF_INET,
                AF_INET6,
                SOCK_STREAM
            ));
        }
        // Non-LISTEN state rejected.
        let established = make_tcp_v4([127, 0, 0, 1], port_be, 4);
        assert!(!socket_fdinfo_matches_loopback_listener(
            &established,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
        // Non-TCP kind and non-STREAM type rejected.
        let mut not_tcp = valid_v4;
        not_tcp.psi.soi_kind = 1;
        assert!(!socket_fdinfo_matches_loopback_listener(
            &not_tcp,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
        let mut not_stream = valid_v4;
        not_stream.psi.soi_type = 2;
        assert!(!socket_fdinfo_matches_loopback_listener(
            &not_stream,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));

        // IPv6 ::1 and IPv4-mapped ::ffff:127.0.0.1 accepted; wildcard :: rejected.
        let make_tcp_v6 = |addr: [u8; 16]| -> SocketFdInfo {
            let mut info: SocketFdInfo = unsafe { std::mem::zeroed() };
            info.psi.soi_kind = SOCKINFO_TCP;
            info.psi.soi_type = SOCK_STREAM;
            info.psi.soi_family = AF_INET6;
            info.psi.soi_proto.pri_tcp.tcpsi_state = TSI_S_LISTEN;
            info.psi.soi_proto.pri_tcp.tcpsi_ini.insi_vflag = INI_IPV6;
            info.psi.soi_proto.pri_tcp.tcpsi_ini.insi_lport = port_be;
            info.psi.soi_proto.pri_tcp.tcpsi_ini.insi_laddr.ina_6 = addr;
            info
        };
        let lo6 = make_tcp_v6(std::net::Ipv6Addr::LOCALHOST.octets());
        assert!(socket_fdinfo_matches_loopback_listener(
            &lo6,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
        let mapped = make_tcp_v6(Ipv4Addr::LOCALHOST.to_ipv6_mapped().octets());
        assert!(socket_fdinfo_matches_loopback_listener(
            &mapped,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
        let any6 = make_tcp_v6(std::net::Ipv6Addr::UNSPECIFIED.octets());
        assert!(!socket_fdinfo_matches_loopback_listener(
            &any6,
            8080,
            AF_INET,
            AF_INET6,
            SOCK_STREAM
        ));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn owns_listener_now(pid: u32, port: u16) -> bool {
        #[cfg(target_os = "linux")]
        {
            linux_proc::owns_loopback_listener(pid, port)
        }
        #[cfg(target_os = "macos")]
        {
            macos_proc::owns_loopback_listener(pid, port)
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn listener_ownership_rejects_foreign_listener_without_probing() {
        let imposter = TcpListener::bind((LOOPBACK, 0)).unwrap();
        imposter.set_nonblocking(true).unwrap();
        let port = imposter.local_addr().unwrap().port();

        // Sanity check: our own process does own the listener, without connecting to it.
        assert!(owns_listener_now(std::process::id(), port));
        assert_eq!(
            imposter.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!owns_listener_now(0, port));

        // A separate child process that never bound `port` must NOT be seen as owner.
        let mut cmd = Command::new("sleep");
        cmd.arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = Group::spawn(&mut cmd).unwrap();
        let child_pid = child.0.id();
        assert!(!owns_listener_now(child_pid, port));

        let mut active = None;
        let reported = Arc::new(Mutex::new(Vec::new()));
        let reported_sink = reported.clone();
        let poll = timeout(
            Duration::from_millis(300),
            monitor(&child, port, &mut active, move |state| {
                reported_sink.lock().unwrap().push(state);
            }),
        )
        .await;
        assert!(
            poll.is_err(),
            "monitor must stay pending when another process holds the port"
        );
        assert!(active.is_none());
        assert!(reported.lock().unwrap().is_empty());
        assert_eq!(
            imposter.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "ownership check must never open a TCP connection to the listener"
        );

        drop(child);
        assert!(!owns_listener_now(child_pid, port));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn listener_ownership_confirms_child_listener_without_probing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let probe = TcpListener::bind((LOOPBACK, 0)).unwrap();
        let port = probe.local_addr().unwrap().port();
        let script = crate::ssh::fake_tool::write(
            &root.join("child-listener"),
            r#"
exec python3 - "$@" <<'PY'
import pathlib, select, socket, sys
port = int(sys.argv[1])
s = socket.socket()
s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
s.bind(('127.0.0.1', port))
s.listen()
pathlib.Path('bound').write_text('ok')
while not pathlib.Path('stop').exists():
    readable, _, _ = select.select([s], [], [], 0.01)
    if readable:
        conn, _ = s.accept()
        conn.close()
        pathlib.Path('probed').write_text('unexpected')
s.close()
PY
"#,
        );
        drop(probe);
        let mut cmd = Command::new(&script);
        cmd.arg(port.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = Group::spawn(&mut cmd).unwrap();
        let child_pid = child.0.id();

        let mut active = None;
        let (tx, rx) = oneshot::channel();
        let tx = Mutex::new(Some(tx));
        let wait_active = tokio::select! {
            res = monitor(&child, port, &mut active, |state| {
                if let State::Active { local } = state
                    && let Some(sender) = tx.lock().unwrap().take()
                {
                    let _ = sender.send(local);
                }
            }) => panic!("monitor exited early: {res:?}"),
            res = timeout(Duration::from_secs(5), rx) => res.expect("timed out waiting for Active").unwrap(),
        };
        assert_eq!(wait_active, port);
        assert!(active.is_some());
        assert!(!child.exited().unwrap());
        assert!(
            !root.join("probed").exists(),
            "readiness check must not open a TCP probe connection"
        );

        std::fs::write(root.join("stop"), "").unwrap();
        timeout(Duration::from_secs(3), async {
            while !child.exited().unwrap_or(true) {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("child should exit");
        assert!(!owns_listener_now(child_pid, port));
        assert!(!root.join("probed").exists());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn managed_forward_ignores_stolen_port_and_retries_without_probing() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let fake_ssh = crate::ssh::fake_tool::write(
            &root.join("ssh"),
            r#"
exec python3 - "$@" <<'PY'
import pathlib, select, socket, sys, time
args = sys.argv[1:]
spec = args[args.index('-L') + 1].split(':')
local_port = int(spec[1])
p1 = pathlib.Path('port1')
if not p1.exists():
    tmp = pathlib.Path('port1.tmp')
    tmp.write_text(str(local_port))
    tmp.rename(p1)
    while not pathlib.Path('proceed').exists():
        time.sleep(0.01)
    print('bind: Address already in use', file=sys.stderr)
    sys.exit(255)
s = socket.socket()
s.bind(('127.0.0.1', local_port))
s.listen()
while True:
    readable, _, _ = select.select([s], [], [], 0.01)
    if readable:
        conn, _ = s.accept()
        conn.close()
        pathlib.Path('probed').write_text('unexpected')
PY
"#,
        );
        let (_agent_tx, agent_rx) = watch::channel(None);
        let (stop_tx, stop_rx) = oneshot::channel();
        let (active_tx, active_rx) = oneshot::channel();
        let active_tx = Arc::new(Mutex::new(Some(active_tx)));
        let states = Arc::new(Mutex::new(Vec::new()));
        let states_sink = states.clone();
        let active_sink = active_tx.clone();

        let forward = Forward {
            target: Target::parse("ssh://fixture").unwrap().unwrap(),
            program: fake_ssh,
            agent: agent_rx,
            remote: 9425,
        };
        let task = tokio::spawn(async move {
            forward
                .run(stop_rx, move |state| {
                    states_sink.lock().unwrap().push(state);
                    if let State::Active { local } = state
                        && let Some(tx) = active_sink.lock().unwrap().take()
                    {
                        let _ = tx.send(local);
                    }
                })
                .await
        });

        // Wait for attempt 1 to announce its candidate port, then steal that port in our process.
        timeout(Duration::from_secs(5), async {
            while !root.join("port1").exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed out waiting for attempt 1");
        let stolen_port: u16 = std::fs::read_to_string(root.join("port1"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let imposter = TcpListener::bind((LOOPBACK, stolen_port)).unwrap();
        imposter.set_nonblocking(true).unwrap();

        // Let multiple monitor polls run while attempt 1 is still authenticating and imposter holds the port.
        sleep(Duration::from_millis(300)).await;
        assert!(
            states.lock().unwrap().is_empty(),
            "stolen port must never be reported Active: {:?}",
            states.lock().unwrap()
        );
        assert_eq!(
            imposter.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "monitor must never open a TCP probe connection to the imposter"
        );

        // Release attempt 1 so it exits with EADDRINUSE; Forward::run must retry on a new port.
        std::fs::write(root.join("proceed"), "").unwrap();
        let active_port = timeout(Duration::from_secs(6), active_rx)
            .await
            .expect("timed out waiting for retry Active")
            .unwrap();
        assert_ne!(active_port, stolen_port);
        assert_eq!(
            imposter.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!root.join("probed").exists());

        stop_tx.send(()).unwrap();
        let result = timeout(Duration::from_secs(3), task)
            .await
            .expect("forward task should stop")
            .unwrap();
        assert_eq!(result, None);
        assert!(!root.join("probed").exists());
    }
}

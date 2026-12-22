//! Akses jaringan tingkat rendah: daftar adapter fisik, default gateway, ICMP ping, cek HTTP.

use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::Duration;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, GetIpForwardTable2, ICMP_ECHO_REPLY, ICMPV6_ECHO_REPLY_LH, Icmp6CreateFile,
    Icmp6SendEcho2, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho, MIB_IF_TABLE2, MIB_IPFORWARD_TABLE2,
    MIB_IPNET_ROW2, ResolveIpNetEntry2, SendARP,
};
use windows_sys::Win32::NetworkManagement::Ndis::{
    IfOperStatusUp, MediaConnectStateConnected, NET_IF_ADMIN_STATUS_UP,
};
use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN6};
use windows_sys::core::GUID;

const IF_TYPE_ETHERNET: u32 = 6;
const IF_TYPE_IEEE80211: u32 = 71;
const NDIS_PHYSICAL_MEDIUM_BLUETOOTH: i32 = 10;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterKind {
    Ethernet,
    Wifi,
}

#[derive(Clone)]
pub struct Adapter {
    pub index: u32,
    pub alias: String,
    pub guid: GUID,
    pub kind: AdapterKind,
    /// Operasional "Up" dan media tersambung.
    pub connected: bool,
    /// Tidak dinonaktifkan oleh pengguna.
    pub enabled: bool,
}

impl std::fmt::Debug for Adapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} (#{}, {:?}, {})",
            self.alias,
            self.index,
            self.kind,
            if self.connected { "terhubung" } else { "tidak terhubung" }
        )
    }
}

pub fn wide_to_string(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Adapter Ethernet & Wi-Fi fisik (tanpa adapter virtual, filter driver, Bluetooth PAN).
pub fn physical_adapters() -> Vec<Adapter> {
    let mut out = Vec::new();
    let mut table: *mut MIB_IF_TABLE2 = std::ptr::null_mut();
    // SAFETY: GetIfTable2 mengalokasikan tabel yang kita bebaskan dengan FreeMibTable.
    unsafe {
        if GetIfTable2(&mut table) != 0 || table.is_null() {
            return out;
        }
        let rows =
            std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        for r in rows {
            let kind = match r.Type {
                IF_TYPE_ETHERNET => AdapterKind::Ethernet,
                IF_TYPE_IEEE80211 => AdapterKind::Wifi,
                _ => continue,
            };
            let flags = r.InterfaceAndOperStatusFlags._bitfield;
            let hardware = flags & 0b0001 != 0;
            let filter = flags & 0b0010 != 0;
            let connector = flags & 0b0100 != 0;
            if !hardware || filter || !connector || r.PhysicalMediumType == NDIS_PHYSICAL_MEDIUM_BLUETOOTH {
                continue;
            }
            out.push(Adapter {
                index: r.InterfaceIndex,
                alias: wide_to_string(&r.Alias),
                guid: r.InterfaceGuid,
                kind,
                connected: r.OperStatus == IfOperStatusUp
                    && r.MediaConnectState == MediaConnectStateConnected,
                enabled: r.AdminStatus == NET_IF_ADMIN_STATUS_UP,
            });
        }
        FreeMibTable(table as *const _);
    }
    out
}

/// Default gateway beserta interface-nya (gateway IPv6 biasanya alamat link-local `fe80::`,
/// yang hanya bisa dihubungi lewat interface tersebut).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Gateway {
    pub ip: IpAddr,
    pub ifindex: u32,
}

impl std::fmt::Display for Gateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.ip {
            IpAddr::V6(ip) if ip.is_unicast_link_local() => write!(f, "{ip}%{}", self.ifindex),
            ip => write!(f, "{ip}"),
        }
    }
}

/// Default gateway IPv4 & IPv6 (rute 0.0.0.0/0 dan ::/0) milik interface di `indices`;
/// IPv4 lebih dulu.
pub fn default_gateways(indices: &[u32]) -> Vec<Gateway> {
    let mut out = Vec::new();
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    // SAFETY: sama seperti di atas; union alamat dibaca sesuai family-nya.
    unsafe {
        if GetIpForwardTable2(AF_UNSPEC, &mut table) != 0 || table.is_null() {
            return out;
        }
        let rows =
            std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        for r in rows {
            if r.DestinationPrefix.PrefixLength != 0 || !indices.contains(&r.InterfaceIndex) {
                continue;
            }
            let ip = match r.NextHop.si_family {
                AF_INET => IpAddr::from(r.NextHop.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes()),
                AF_INET6 => IpAddr::from(r.NextHop.Ipv6.sin6_addr.u.Byte),
                _ => continue,
            };
            let gw = Gateway { ip, ifindex: r.InterfaceIndex };
            if !ip.is_unspecified() && !out.contains(&gw) {
                out.push(gw);
            }
        }
        FreeMibTable(table as *const _);
    }
    out.sort_by_key(|g| g.ip.is_ipv6());
    out
}

const PING_DATA: &[u8] = b"net-watchdog";

/// Satu ICMP echo; `true` bila ada balasan sukses dalam batas waktu.
pub fn ping(ip: IpAddr, timeout_ms: u32) -> bool {
    match ip {
        IpAddr::V4(ip) => ping4(ip, timeout_ms),
        IpAddr::V6(ip) => ping6(ip, 0, timeout_ms),
    }
}

/// Ping ke gateway; alamat link-local IPv6 perlu interface-nya (scope id).
pub fn ping_gateway(gw: Gateway, timeout_ms: u32) -> bool {
    match gw.ip {
        IpAddr::V4(ip) => ping4(ip, timeout_ms),
        IpAddr::V6(ip) => ping6(ip, gw.ifindex, timeout_ms),
    }
}

/// Target mana yang menjawab ping, per keluarga alamat.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reach {
    pub v4: bool,
    pub v6: bool,
}

/// Ping semua target sekaligus (paralel). Selesai begitu ada target IPv4 yang menjawab,
/// atau setelah semua target dijawab/timeout.
pub fn ping_all(targets: &[IpAddr], timeout_ms: u32) -> Reach {
    let (tx, rx) = mpsc::channel();
    for &t in targets {
        let tx = tx.clone();
        // Thread dilepas: yang belum selesai berhenti sendiri setelah timeout.
        std::thread::spawn(move || {
            let _ = tx.send((t, ping(t, timeout_ms)));
        });
    }
    drop(tx);
    let mut reach = Reach::default();
    for (t, ok) in rx {
        if ok {
            match t {
                IpAddr::V4(_) => {
                    reach.v4 = true;
                    break;
                }
                IpAddr::V6(_) => reach.v6 = true,
            }
        }
    }
    reach
}

fn ping4(ip: Ipv4Addr, timeout_ms: u32) -> bool {
    const DATA: &[u8] = PING_DATA;
    // Buffer u64 agar alignment ICMP_ECHO_REPLY terpenuhi.
    let mut reply = [0u64; 32];
    // SAFETY: handle ditutup di akhir; buffer cukup untuk reply + data + 8 byte ICMP error.
    unsafe {
        let h = IcmpCreateFile();
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return false;
        }
        let n = IcmpSendEcho(
            h,
            u32::from_ne_bytes(ip.octets()),
            DATA.as_ptr() as *const _,
            DATA.len() as u16,
            std::ptr::null(),
            reply.as_mut_ptr() as *mut _,
            std::mem::size_of_val(&reply) as u32,
            timeout_ms,
        );
        let ok = n > 0 && (*(reply.as_ptr() as *const ICMP_ECHO_REPLY)).Status == 0;
        IcmpCloseHandle(h);
        ok
    }
}

/// Apakah host di LAN menjawab ARP. Dipakai untuk router yang tidak membalas ping:
/// balasan ARP berarti link PC↔router masih berfungsi.
/// (Entri cache ARP yang masih "reachable" bisa dijawab dari cache, tapi itu kedaluwarsa
/// dalam hitungan detik, jadi tidak menunda deteksi lebih dari satu-dua cek.)
fn arp_reachable(ip: Ipv4Addr) -> bool {
    let mut mac = [0u8; 8];
    let mut len = mac.len() as u32;
    // SAFETY: buffer MAC 8 byte sesuai `len`.
    let rc = unsafe { SendARP(u32::from_ne_bytes(ip.octets()), 0, mac.as_mut_ptr() as *mut _, &mut len) };
    rc == 0 && len > 0
}

fn sockaddr6(ip: Ipv6Addr, scope: u32) -> SOCKADDR_IN6 {
    // SAFETY: SOCKADDR_IN6 adalah data biasa; semua-nol = alamat :: tanpa port/scope.
    let mut sa: SOCKADDR_IN6 = unsafe { std::mem::zeroed() };
    sa.sin6_family = AF_INET6;
    sa.sin6_addr.u.Byte = ip.octets();
    sa.Anonymous.sin6_scope_id = scope;
    sa
}

/// ICMPv6 echo; `scope` = indeks interface untuk alamat link-local (0 untuk alamat global).
fn ping6(ip: Ipv6Addr, scope: u32, timeout_ms: u32) -> bool {
    let src = sockaddr6(Ipv6Addr::UNSPECIFIED, 0);
    let dst = sockaddr6(ip, scope);
    // Buffer u64 agar alignment ICMPV6_ECHO_REPLY terpenuhi; cukup untuk reply + data + 8 byte.
    let mut reply = [0u64; 32];
    // SAFETY: handle ditutup di akhir; tanpa event/APC sehingga panggilan sinkron.
    unsafe {
        let h = Icmp6CreateFile();
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            return false;
        }
        let n = Icmp6SendEcho2(
            h,
            std::ptr::null_mut(),
            None,
            std::ptr::null(),
            &src,
            &dst,
            PING_DATA.as_ptr() as *const _,
            PING_DATA.len() as u16,
            std::ptr::null(),
            reply.as_mut_ptr() as *mut _,
            std::mem::size_of_val(&reply) as u32,
            timeout_ms,
        );
        let ok = n > 0 && (*(reply.as_ptr() as *const ICMPV6_ECHO_REPLY_LH)).Status == 0;
        IcmpCloseHandle(h);
        ok
    }
}

/// Padanan `arp_reachable` untuk IPv6 (Neighbor Discovery) lewat interface tertentu.
fn ndp_reachable(ip: Ipv6Addr, ifindex: u32) -> bool {
    // SAFETY: MIB_IPNET_ROW2 data biasa; cukup alamat + interface yang diisi.
    let mut row: MIB_IPNET_ROW2 = unsafe { std::mem::zeroed() };
    row.Address.Ipv6 = sockaddr6(ip, ifindex);
    row.InterfaceIndex = ifindex;
    // SAFETY: row valid; sumber null = pilih alamat sumber otomatis.
    let rc = unsafe { ResolveIpNetEntry2(&mut row, std::ptr::null()) };
    rc == 0 && row.PhysicalAddressLength > 0
}

/// Apakah gateway menjawab di lapisan link (ARP untuk IPv4, Neighbor Discovery untuk IPv6).
pub fn neighbor_reachable(gw: Gateway) -> bool {
    match gw.ip {
        IpAddr::V4(ip) => arp_reachable(ip),
        IpAddr::V6(ip) => ndp_reachable(ip, gw.ifindex),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpResult {
    /// Respons 200 dengan isi yang diharapkan.
    Ok,
    /// Ada respons HTTP tapi isinya lain (captive portal / proxy).
    Unexpected,
    /// Gagal DNS / koneksi / timeout.
    Failed,
}

pub fn http_check(host: &str, path: &str, expect: &str, timeout: Duration) -> HttpResult {
    let Ok(addrs) = (host, 80).to_socket_addrs() else {
        return HttpResult::Failed;
    };
    let addrs: Vec<SocketAddr> = addrs.collect();
    let Some(mut stream) = addrs
        .iter()
        .find_map(|a| TcpStream::connect_timeout(a, timeout).ok())
    else {
        return HttpResult::Failed;
    };
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: net-watchdog\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return HttpResult::Failed;
    }
    let mut buf = Vec::new();
    let _ = stream.take(64 * 1024).read_to_end(&mut buf);
    classify_http(&String::from_utf8_lossy(&buf), expect)
}

fn classify_http(resp: &str, expect: &str) -> HttpResult {
    if !resp.starts_with("HTTP/") {
        return HttpResult::Failed;
    }
    let status_ok = resp.lines().next().is_some_and(|l| l.split_whitespace().nth(1) == Some("200"));
    let body = resp.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");
    if status_ok && body.contains(expect) {
        HttpResult::Ok
    } else {
        HttpResult::Unexpected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_classification() {
        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 22\r\n\r\nMicrosoft Connect Test";
        assert_eq!(classify_http(ok, "Microsoft Connect Test"), HttpResult::Ok);
        let portal = "HTTP/1.1 302 Found\r\nLocation: http://login.portal/\r\n\r\n";
        assert_eq!(classify_http(portal, "Microsoft Connect Test"), HttpResult::Unexpected);
        let other = "HTTP/1.1 200 OK\r\n\r\n<html>Login</html>";
        assert_eq!(classify_http(other, "Microsoft Connect Test"), HttpResult::Unexpected);
        assert_eq!(classify_http("", "x"), HttpResult::Failed);
    }

    /// Butuh jaringan sungguhan: `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn unreachable_targets_fail() {
        // Blok dokumentasi (RFC 3849 / RFC 5737): tidak pernah dirutekan.
        assert!(!ping("2001:db8::1".parse().unwrap(), 1000));
        assert!(!ping("192.0.2.1".parse().unwrap(), 1000));
        let gw = Gateway { ip: "fe80::dead:beef".parse().unwrap(), ifindex: 1 };
        assert!(!ping_gateway(gw, 1000));
        assert_eq!(ping_all(&["2001:db8::1".parse().unwrap(), "192.0.2.1".parse().unwrap()], 1000), Reach::default());
    }

    #[test]
    fn gateway_display_adds_scope_for_link_local() {
        let gw = |s: &str| Gateway { ip: s.parse().unwrap(), ifindex: 3 }.to_string();
        assert_eq!(gw("fe80::1"), "fe80::1%3");
        assert_eq!(gw("2001:db8::1"), "2001:db8::1");
        assert_eq!(gw("10.0.0.1"), "10.0.0.1");
    }

    #[test]
    fn wide_string_stops_at_nul() {
        let mut buf = [0u16; 8];
        for (i, c) in "Wi-Fi".encode_utf16().enumerate() {
            buf[i] = c;
        }
        assert_eq!(wide_to_string(&buf), "Wi-Fi");
    }
}

//! Akses jaringan tingkat rendah: daftar adapter fisik, default gateway, ICMP ping, cek HTTP.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    FreeMibTable, GetIfTable2, GetIpForwardTable2, ICMP_ECHO_REPLY, IcmpCloseHandle,
    IcmpCreateFile, IcmpSendEcho, MIB_IF_TABLE2, MIB_IPFORWARD_TABLE2, SendARP,
};
use windows_sys::Win32::NetworkManagement::Ndis::{
    IfOperStatusUp, MediaConnectStateConnected, NET_IF_ADMIN_STATUS_UP,
};
use windows_sys::Win32::Networking::WinSock::AF_INET;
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
            if self.connected {
                "terhubung"
            } else {
                "tidak terhubung"
            }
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
            if !hardware
                || filter
                || !connector
                || r.PhysicalMediumType == NDIS_PHYSICAL_MEDIUM_BLUETOOTH
            {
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

/// Default gateway IPv4 (rute 0.0.0.0/0) milik interface di `indices`.
pub fn default_gateways(indices: &[u32]) -> Vec<Ipv4Addr> {
    let mut out = Vec::new();
    let mut table: *mut MIB_IPFORWARD_TABLE2 = std::ptr::null_mut();
    // SAFETY: sama seperti di atas; union dibaca sebagai IPv4 karena family = AF_INET.
    unsafe {
        if GetIpForwardTable2(AF_INET, &mut table) != 0 || table.is_null() {
            return out;
        }
        let rows =
            std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        for r in rows {
            if r.DestinationPrefix.PrefixLength != 0 || !indices.contains(&r.InterfaceIndex) {
                continue;
            }
            let addr = r.NextHop.Ipv4.sin_addr.S_un.S_addr;
            let ip = Ipv4Addr::from(addr.to_ne_bytes());
            if !ip.is_unspecified() && !out.contains(&ip) {
                out.push(ip);
            }
        }
        FreeMibTable(table as *const _);
    }
    out
}

/// Satu ICMP echo; `true` bila ada balasan sukses dalam batas waktu.
pub fn ping(ip: Ipv4Addr, timeout_ms: u32) -> bool {
    const DATA: &[u8] = b"net-watchdog";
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
pub fn arp_reachable(ip: Ipv4Addr) -> bool {
    let mut mac = [0u8; 8];
    let mut len = mac.len() as u32;
    // SAFETY: buffer MAC 8 byte sesuai `len`.
    let rc = unsafe {
        SendARP(
            u32::from_ne_bytes(ip.octets()),
            0,
            mac.as_mut_ptr() as *mut _,
            &mut len,
        )
    };
    rc == 0 && len > 0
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
    let status_ok = resp
        .lines()
        .next()
        .is_some_and(|l| l.split_whitespace().nth(1) == Some("200"));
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
        assert_eq!(
            classify_http(portal, "Microsoft Connect Test"),
            HttpResult::Unexpected
        );
        let other = "HTTP/1.1 200 OK\r\n\r\n<html>Login</html>";
        assert_eq!(
            classify_http(other, "Microsoft Connect Test"),
            HttpResult::Unexpected
        );
        assert_eq!(classify_http("", "x"), HttpResult::Failed);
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

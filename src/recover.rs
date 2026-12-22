//! Tindakan pemulihan: renew DHCP, restart adapter, reconnect Wi-Fi.

use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

use windows_sys::Win32::NetworkManagement::IpHelper::{
    GetInterfaceInfo, IP_ADAPTER_INDEX_MAP, IP_INTERFACE_INFO, IpReleaseAddress, IpRenewAddress,
};

use crate::config;
use crate::logln;
use crate::net::{Adapter, AdapterKind};
use crate::wifi::{Wlan, guid_key};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

/// Menjalankan program sistem tanpa jendela dan tanpa output; `true` bila exit code 0.
pub fn run_quiet(program: &str, raw_args: &str) -> bool {
    Command::new(program)
        .raw_arg(raw_args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .is_ok_and(|s| s.success())
}

/// Kutip argumen untuk netsh (`name="..."`). Nama yang mengandung `"` ditolak.
pub fn netsh_quote(s: &str) -> Option<String> {
    (!s.contains('"')).then(|| format!("\"{s}\""))
}

pub struct Recovery {
    pub dry_run: bool,
    /// Profil Wi-Fi terakhir yang tersambung saat internet normal, per interface.
    last_wifi_profile: HashMap<u128, String>,
}

impl Recovery {
    pub fn new(dry_run: bool) -> Self {
        Self {
            dry_run,
            last_wifi_profile: HashMap::new(),
        }
    }

    /// Dipanggil saat online: ingat profil Wi-Fi yang sedang dipakai.
    pub fn remember_wifi(&mut self) {
        let Some(wlan) = Wlan::open() else { return };
        for i in wlan.interfaces() {
            if let Some(p) = i.connected_profile {
                self.last_wifi_profile.insert(guid_key(&i.guid), p);
            }
        }
    }

    pub fn renew_dhcp(&self, adapters: &[Adapter]) {
        let targets: Vec<&Adapter> = adapters.iter().filter(|a| a.connected).collect();
        if targets.is_empty() {
            logln!("  renew DHCP dilewati: tidak ada adapter fisik yang terhubung");
        }
        for a in &targets {
            if self.dry_run {
                logln!("  [dry-run] release/renew DHCP: {}", a.alias);
                continue;
            }
            match find_index_map(a.index) {
                Some(map) => {
                    // SAFETY: `map` adalah entri valid dari GetInterfaceInfo.
                    let (rel, ren) = unsafe { (IpReleaseAddress(&map), IpRenewAddress(&map)) };
                    if ren == 0 {
                        logln!("  renew DHCP {}: OK", a.alias);
                    } else {
                        logln!(
                            "  renew DHCP {}: gagal (release={rel}, renew={ren})",
                            a.alias
                        );
                    }
                }
                None => logln!("  renew DHCP {}: interface tidak ditemukan", a.alias),
            }
        }
        if self.dry_run {
            logln!("  [dry-run] flush DNS");
        } else {
            run_quiet("ipconfig", "/flushdns");
        }
    }

    /// Nonaktifkan lalu aktifkan kembali adapter (setara cabut-pasang kabel).
    /// Tidak bisa diinterupsi di tengah jalan agar adapter tidak tertinggal nonaktif.
    pub fn restart_adapters(&self, adapters: &[Adapter]) {
        let targets: Vec<&Adapter> = adapters.iter().filter(|a| a.enabled).collect();
        if targets.is_empty() {
            logln!("  restart adapter dilewati: tidak ada adapter fisik yang aktif");
            return;
        }
        let names: Vec<String> = targets.iter().map(|a| a.alias.clone()).collect();
        if self.dry_run {
            logln!("  [dry-run] restart adapter: {}", names.join(", "));
            return;
        }
        // Catat dulu, supaya adapter tetap bisa dipulihkan jika proses mati di tengah jalan.
        let pending = config::pending_enable_path();
        let _ = std::fs::create_dir_all(config::data_dir());
        let _ = std::fs::write(&pending, names.join("\n"));
        for n in &names {
            if !set_adapter_enabled(n, false) {
                logln!("  gagal menonaktifkan {n}");
            }
        }
        std::thread::sleep(Duration::from_secs(3));
        let mut all_ok = true;
        for n in &names {
            let ok = enable_with_retry(n);
            all_ok &= ok;
            logln!(
                "  restart {n}: {}",
                if ok {
                    "OK"
                } else {
                    "GAGAL mengaktifkan kembali"
                }
            );
        }
        if all_ok {
            let _ = std::fs::remove_file(&pending);
        }
    }

    /// Sambung ulang Wi-Fi yang tidak tersambung ke profil terakhir (atau prioritas tertinggi).
    pub fn reconnect_wifi(&self, adapters: &[Adapter]) {
        // Hanya adapter Wi-Fi fisik yang aktif; yang dinonaktifkan pengguna dibiarkan.
        let wifi: Vec<u128> = adapters
            .iter()
            .filter(|a| a.kind == AdapterKind::Wifi && a.enabled)
            .map(|a| guid_key(&a.guid))
            .collect();
        if wifi.is_empty() {
            return;
        }
        let Some(wlan) = Wlan::open() else {
            logln!("  reconnect Wi-Fi dilewati: layanan WLAN tidak tersedia");
            return;
        };
        for i in wlan.interfaces() {
            if i.connected_profile.is_some() || !wifi.contains(&guid_key(&i.guid)) {
                continue;
            }
            let profile = self
                .last_wifi_profile
                .get(&guid_key(&i.guid))
                .cloned()
                .or_else(|| wlan.profiles(&i.guid).into_iter().next());
            let Some(profile) = profile else {
                logln!(
                    "  reconnect Wi-Fi {}: tidak ada profil tersimpan",
                    i.description
                );
                continue;
            };
            if self.dry_run {
                logln!("  [dry-run] reconnect Wi-Fi ke profil \"{profile}\"");
                continue;
            }
            match wlan.connect(&i.guid, &profile) {
                Ok(()) => logln!("  reconnect Wi-Fi ke \"{profile}\": diminta"),
                Err(e) => logln!("  reconnect Wi-Fi ke \"{profile}\": gagal (kode {e})"),
            }
        }
    }
}

fn set_adapter_enabled(alias: &str, enabled: bool) -> bool {
    let Some(name) = netsh_quote(alias) else {
        return false;
    };
    let state = if enabled { "enabled" } else { "disabled" };
    run_quiet(
        "netsh",
        &format!("interface set interface name={name} admin={state}"),
    )
}

fn enable_with_retry(alias: &str) -> bool {
    for attempt in 0..3 {
        if set_adapter_enabled(alias, true) {
            return true;
        }
        std::thread::sleep(Duration::from_secs(2 << attempt));
    }
    false
}

/// Aktifkan kembali adapter yang tercatat di `pending-enable.txt` (sisa restart yang terputus).
pub fn restore_pending_adapters() {
    let path = config::pending_enable_path();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return;
    };
    let mut all_ok = true;
    for name in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let ok = enable_with_retry(name);
        all_ok &= ok;
        logln!(
            "Memulihkan adapter {name} dari restart yang terputus: {}",
            if ok { "OK" } else { "gagal" }
        );
    }
    if all_ok {
        let _ = std::fs::remove_file(&path);
    }
}

fn find_index_map(if_index: u32) -> Option<IP_ADAPTER_INDEX_MAP> {
    let mut size = 0u32;
    // SAFETY: panggilan pertama hanya menanyakan ukuran buffer.
    let rc = unsafe { GetInterfaceInfo(std::ptr::null_mut(), &mut size) };
    if rc != ERROR_INSUFFICIENT_BUFFER || size == 0 {
        return None;
    }
    let mut buf = vec![0u64; (size as usize).div_ceil(8)];
    let info = buf.as_mut_ptr() as *mut IP_INTERFACE_INFO;
    // SAFETY: buffer berukuran `size` dan ter-align 8 byte.
    unsafe {
        if GetInterfaceInfo(info, &mut size) != 0 {
            return None;
        }
        let n = (*info).NumAdapters.max(0) as usize;
        let maps = std::slice::from_raw_parts((*info).Adapter.as_ptr(), n);
        maps.iter().find(|m| m.Index == if_index).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(netsh_quote("Wi-Fi 2").as_deref(), Some("\"Wi-Fi 2\""));
        assert_eq!(netsh_quote("bad\"name"), None);
    }
}

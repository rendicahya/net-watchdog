//! Konfigurasi dari `%ProgramData%\NetWatchdog\config.toml` (semua field opsional).

use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Deserialize;

use crate::logln;

pub const SERVICE_NAME: &str = "NetWatchdog";

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Jeda antar pengecekan.
    pub interval_secs: u64,
    /// Host yang di-ping untuk menguji internet (IPv4 dan/atau IPv6, di-ping bersamaan).
    pub ping_targets: Vec<IpAddr>,
    pub ping_timeout_ms: u32,
    /// Cek cadangan via HTTP bila semua ping gagal (jaringan yang memblokir ICMP).
    pub http_check: bool,
    pub http_host: String,
    pub http_path: String,
    pub http_expect: String,
    pub http_timeout_ms: u64,
    /// Jumlah cek gagal berturut-turut (masalah lokal) sebelum renew DHCP.
    pub renew_after_fails: u32,
    /// Jeda setelah renew DHCP sebelum restart adapter pertama.
    pub first_restart_after_secs: u64,
    /// Jeda antar restart adapter berikutnya; nilai terakhir dipakai terus.
    pub restart_backoff_secs: Vec<u64>,
    /// `false` = hanya renew DHCP & reconnect Wi-Fi, tanpa restart adapter.
    pub restart_adapters: bool,
    /// Sambung ulang Wi-Fi segera saat terlepas, tanpa menunggu jadwal pemulihan.
    pub wifi_quick_reconnect: bool,
    /// Notifikasi Windows saat internet putus dan pulih.
    pub notify: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            interval_secs: 20,
            ping_targets: ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111", "2001:4860:4860::8888"]
                .iter()
                .map(|s| s.parse().unwrap())
                .collect(),
            ping_timeout_ms: 2000,
            http_check: true,
            http_host: "www.msftconnecttest.com".into(),
            http_path: "/connecttest.txt".into(),
            http_expect: "Microsoft Connect Test".into(),
            http_timeout_ms: 5000,
            renew_after_fails: 2,
            first_restart_after_secs: 40,
            restart_backoff_secs: vec![150, 300, 600, 900],
            restart_adapters: true,
            wifi_quick_reconnect: true,
            notify: true,
        }
    }
}

impl Config {
    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_secs.max(5))
    }

    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        let mut cfg: Config = toml::from_str(text)?;
        if cfg.restart_backoff_secs.is_empty() {
            cfg.restart_backoff_secs = Config::default().restart_backoff_secs;
        }
        cfg.renew_after_fails = cfg.renew_after_fails.max(1);
        Ok(cfg)
    }

    /// Membaca config; file yang tidak ada berarti semua nilai default.
    pub fn read(path: &Path) -> Result<Self, String> {
        match std::fs::read_to_string(path) {
            Ok(text) => Config::parse(&text).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Config::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn load(path: &Path) -> Self {
        Config::read(path).unwrap_or_else(|e| {
            logln!("Config {} tidak valid, pakai default: {e}", path.display());
            Config::default()
        })
    }
}

/// File config yang dipantau: perubahan dibaca ulang tanpa restart service.
pub struct ConfigFile {
    path: PathBuf,
    stamp: Option<(SystemTime, u64)>,
}

impl ConfigFile {
    pub fn new(path: PathBuf) -> Self {
        Self { path, stamp: None }
    }

    fn current_stamp(&self) -> Option<(SystemTime, u64)> {
        let m = std::fs::metadata(&self.path).ok()?;
        Some((m.modified().ok()?, m.len()))
    }

    pub fn load(&mut self) -> Config {
        self.stamp = self.current_stamp();
        Config::load(&self.path)
    }

    /// Config baru bila file berubah sejak dibaca terakhir. Config yang tidak valid
    /// dilaporkan dan diabaikan: config yang sedang berjalan tetap dipakai.
    pub fn reload_if_changed(&mut self) -> Option<Config> {
        let stamp = self.current_stamp();
        if stamp == self.stamp {
            return None;
        }
        self.stamp = stamp;
        match Config::read(&self.path) {
            Ok(cfg) => Some(cfg),
            Err(e) => {
                logln!("Config {} tidak valid, tetap pakai config sebelumnya: {e}", self.path.display());
                None
            }
        }
    }
}

pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("ProgramData").unwrap_or_else(|| r"C:\ProgramData".into());
    PathBuf::from(base).join(SERVICE_NAME)
}

pub fn install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramFiles").unwrap_or_else(|| r"C:\Program Files".into());
    PathBuf::from(base).join(SERVICE_NAME)
}

pub fn config_path() -> PathBuf {
    data_dir().join("config.toml")
}

pub fn log_path() -> PathBuf {
    data_dir().join("net-watchdog.log")
}

/// Daftar adapter yang sedang dinonaktifkan watchdog; dipakai untuk memulihkan
/// adapter jika proses berhenti di tengah restart.
pub fn pending_enable_path() -> PathBuf {
    data_dir().join("pending-enable.txt")
}

pub const DEFAULT_CONFIG_TOML: &str = r#"# Konfigurasi NetWatchdog. Hapus tanda # untuk mengubah nilai default.
# Perubahan dibaca otomatis pada pengecekan berikutnya, tanpa restart service.

# interval_secs = 20
# ping_targets = ["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111", "2001:4860:4860::8888"]
# ping_timeout_ms = 2000

# Cek cadangan via HTTP jika semua ping gagal (untuk jaringan yang memblokir ping).
# http_check = true
# http_host = "www.msftconnecttest.com"
# http_path = "/connecttest.txt"
# http_expect = "Microsoft Connect Test"
# http_timeout_ms = 5000

# Pemulihan (hanya jika masalahnya lokal, mis. gateway/router tidak terjangkau):
# renew_after_fails = 2              # cek gagal berturut-turut sebelum renew DHCP
# first_restart_after_secs = 40      # jeda sebelum restart adapter pertama
# restart_backoff_secs = [150, 300, 600, 900]
# restart_adapters = true

# Sambung ulang Wi-Fi segera (±5 detik) saat terlepas, tanpa menunggu jadwal pemulihan.
# Matikan jika Anda sering memutus Wi-Fi dengan sengaja (Disconnect) dan ingin tetap terputus.
# wifi_quick_reconnect = true

# Notifikasi Windows saat internet putus (setelah 2 cek gagal) dan saat pulih.
# notify = true
"#;

/// Komentar template versi lama yang sudah tidak berlaku.
const OBSOLETE_LINES: &[(&str, &str)] = &[
    (
        "# Restart service setelah mengubah file ini:  sc stop NetWatchdog && sc start NetWatchdog",
        "# Perubahan dibaca otomatis pada pengecekan berikutnya, tanpa restart service.",
    ),
    // Default sebelum v0.4.0 (tanpa target IPv6).
    (
        "# ping_targets = [\"1.1.1.1\", \"8.8.8.8\"]",
        "# ping_targets = [\"1.1.1.1\", \"8.8.8.8\", \"2606:4700:4700::1111\", \"2001:4860:4860::8888\"]",
    ),
];

/// Nama opsi pada baris `key = ...` atau `# key = ...`.
fn option_key(line: &str) -> Option<&str> {
    let s = line.trim_start().trim_start_matches('#').trim_start();
    let (key, _) = s.split_once('=')?;
    let key = key.trim_end();
    (!key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase() || c == '_')).then_some(key)
}

/// Melengkapi config yang sudah ada dengan opsi baru dari template (sebagai komentar,
/// jadi nilainya tetap default) dan memperbarui komentar usang. Nilai pengguna tidak disentuh.
/// Mengembalikan isi baru dan nama opsi yang ditambahkan, atau `None` bila tidak ada perubahan.
pub fn upgrade(existing: &str) -> Option<(String, Vec<String>)> {
    let nl = if existing.contains("\r\n") { "\r\n" } else { "\n" };
    let known: Vec<&str> = existing.lines().filter_map(option_key).collect();

    let mut added = Vec::new();
    let mut block: Vec<&str> = Vec::new();
    let mut desc: Vec<&str> = Vec::new();
    for line in DEFAULT_CONFIG_TOML.lines() {
        match option_key(line) {
            Some(key) => {
                if !known.contains(&key) {
                    if !desc.is_empty() {
                        block.push("");
                        block.append(&mut desc);
                    }
                    block.push(line);
                    added.push(key.to_string());
                }
                desc.clear();
            }
            None if line.trim().is_empty() => desc.clear(),
            None => desc.push(line),
        }
    }

    let mut text = existing.to_string();
    for (old, new) in OBSOLETE_LINES {
        text = text.replace(old, new);
    }
    if !added.is_empty() {
        if !text.is_empty() && !text.ends_with('\n') {
            text.push_str(nl);
        }
        text.push_str(nl);
        text.push_str(&format!("# --- Opsi baru di v{} ---", env!("CARGO_PKG_VERSION")));
        text.push_str(nl);
        for l in block.iter().skip_while(|l| l.is_empty()) {
            text.push_str(l);
            text.push_str(nl);
        }
    }
    (text != existing).then_some((text, added))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_parses_to_defaults() {
        let cfg = Config::parse(DEFAULT_CONFIG_TOML).unwrap();
        assert_eq!(cfg.interval_secs, 20);
        assert_eq!(cfg.ping_targets, Config::default().ping_targets);
        assert_eq!(cfg.ping_targets.len(), 4);
    }

    #[test]
    fn partial_config_keeps_other_defaults() {
        let cfg = Config::parse("interval_secs = 30\nping_targets = [\"9.9.9.9\"]").unwrap();
        assert_eq!(cfg.interval_secs, 30);
        assert_eq!(cfg.ping_targets, vec![IpAddr::from([9, 9, 9, 9])]);
        assert_eq!(cfg.renew_after_fails, 2);
    }

    #[test]
    fn unknown_field_rejected() {
        assert!(Config::parse("intervall = 3").is_err());
    }

    #[test]
    fn reload_detects_changes_and_keeps_old_on_error() {
        let dir = std::env::temp_dir().join(format!("nwd-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        std::fs::write(&path, "interval_secs = 30").unwrap();
        let mut file = ConfigFile::new(path.clone());
        assert_eq!(file.load().interval_secs, 30);
        assert!(file.reload_if_changed().is_none());

        std::fs::write(&path, "interval_secs = 45\n").unwrap();
        assert_eq!(file.reload_if_changed().unwrap().interval_secs, 45);

        std::fs::write(&path, "intervall = 3\n").unwrap();
        assert!(file.reload_if_changed().is_none());

        std::fs::remove_file(&path).unwrap();
        assert_eq!(file.reload_if_changed().unwrap().interval_secs, 20);
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn upgrade_adds_missing_options_only() {
        let v03 = DEFAULT_CONFIG_TOML
            .replace(
                "# Perubahan dibaca otomatis pada pengecekan berikutnya, tanpa restart service.",
                OBSOLETE_LINES[0].0,
            )
            .replace("# Notifikasi Windows saat internet putus (setelah 2 cek gagal) dan saat pulih.\n# notify = true\n", "")
            .replace("# interval_secs = 20", "interval_secs = 30")
            .replace('\n', "\r\n");
        let (text, added) = upgrade(&v03).unwrap();
        assert_eq!(added, vec!["notify"]);
        assert!(text.contains("interval_secs = 30\r\n"));
        assert!(text.contains("# Notifikasi Windows saat internet putus (setelah 2 cek gagal) dan saat pulih.\r\n# notify = true\r\n"));
        assert!(!text.contains("sc stop"));
        assert!(!text.replace("\r\n", "").contains('\n'), "line endings preserved");
        assert_eq!(Config::parse(&text).unwrap().interval_secs, 30);
        // Sekali di-upgrade, tidak berubah lagi.
        assert!(upgrade(&text).is_none());
        assert!(upgrade(DEFAULT_CONFIG_TOML).is_none());
    }

    #[test]
    fn upgrade_respects_options_already_set() {
        let (text, added) = upgrade("notify = false").unwrap();
        assert!(!added.contains(&"notify".to_string()));
        assert!(added.contains(&"interval_secs".to_string()));
        assert!(text.starts_with("notify = false\n\n# --- Opsi baru"));
        assert!(!Config::parse(&text).unwrap().notify);
    }

    #[test]
    fn upgrade_adds_wifi_quick_reconnect_with_comment() {
        let v040 = DEFAULT_CONFIG_TOML.replace(
            "\n# Sambung ulang Wi-Fi segera (±5 detik) saat terlepas, tanpa menunggu jadwal pemulihan.\n\
             # Matikan jika Anda sering memutus Wi-Fi dengan sengaja (Disconnect) dan ingin tetap terputus.\n\
             # wifi_quick_reconnect = true\n",
            "",
        );
        assert_ne!(v040, DEFAULT_CONFIG_TOML);
        let (text, added) = upgrade(&v040).unwrap();
        assert_eq!(added, vec!["wifi_quick_reconnect"]);
        assert!(text.contains("# Matikan jika Anda sering memutus Wi-Fi dengan sengaja (Disconnect) dan ingin tetap terputus.\n# wifi_quick_reconnect = true\n"));
        assert!(!Config::parse("wifi_quick_reconnect = false").unwrap().wifi_quick_reconnect);
    }

    #[test]
    fn upgrade_updates_old_ping_targets_comment_but_not_user_value() {
        let old = "# ping_targets = [\"1.1.1.1\", \"8.8.8.8\"]\r\n";
        let (text, _) = upgrade(old).unwrap();
        assert!(text.starts_with(
            "# ping_targets = [\"1.1.1.1\", \"8.8.8.8\", \"2606:4700:4700::1111\", \"2001:4860:4860::8888\"]\r\n"
        ));
        let mine = "ping_targets = [\"1.1.1.1\", \"8.8.8.8\"]\n";
        assert!(upgrade(mine).unwrap().0.starts_with(mine));
        assert!(Config::parse("ping_targets = [\"2606:4700:4700::1111\"]").unwrap().ping_targets[0].is_ipv6());
    }

    #[test]
    fn empty_backoff_falls_back() {
        let cfg = Config::parse("restart_backoff_secs = []").unwrap();
        assert!(!cfg.restart_backoff_secs.is_empty());
    }
}

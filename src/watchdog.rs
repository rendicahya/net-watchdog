//! Loop utama: cek koneksi, klasifikasi masalah, dan jalankan pemulihan bertahap.

use std::net::Ipv4Addr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{Config, ConfigFile};
use crate::logln;
use crate::net::{self, Adapter, AdapterKind, HttpResult};
use crate::notify::{self, Kind, Origin};
use crate::recover::{self, Recovery};

/// Hasil satu kali pengecekan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Online,
    /// Ping gagal tapi HTTP berhasil (ICMP kemungkinan diblokir).
    OnlineHttpOnly,
    /// HTTP menjawab dengan isi lain: captive portal / login hotspot.
    Captive,
    /// Gateway lokal menjawab tapi internet tidak: masalah di modem/ISP.
    UpstreamDown { gateway: Ipv4Addr },
    /// Masalah di sisi PC/LAN/Wi-Fi: layak dipulihkan.
    LocalDown { reason: String },
}

impl Status {
    fn is_online(&self) -> bool {
        matches!(self, Status::Online | Status::OnlineHttpOnly)
    }

    fn describe(&self) -> String {
        match self {
            Status::Online => "online".into(),
            Status::OnlineHttpOnly => "online (ping diblokir, HTTP OK)".into(),
            Status::Captive => "respons HTTP tidak sesuai, kemungkinan captive portal/login hotspot".into(),
            Status::UpstreamDown { gateway } => {
                format!("gateway {gateway} merespons tapi internet tidak; kemungkinan gangguan modem/ISP")
            }
            Status::LocalDown { reason } => reason.clone(),
        }
    }

    fn same_kind(&self, other: &Status) -> bool {
        std::mem::discriminant(self) == std::mem::discriminant(other)
    }
}

pub fn probe(cfg: &Config, adapters: &[Adapter]) -> Status {
    if cfg.ping_targets.iter().any(|&t| net::ping(t, cfg.ping_timeout_ms)) {
        return Status::Online;
    }
    if cfg.http_check {
        let timeout = Duration::from_millis(cfg.http_timeout_ms);
        match net::http_check(&cfg.http_host, &cfg.http_path, &cfg.http_expect, timeout) {
            HttpResult::Ok => return Status::OnlineHttpOnly,
            HttpResult::Unexpected => return Status::Captive,
            HttpResult::Failed => {}
        }
    }
    let connected: Vec<u32> = adapters.iter().filter(|a| a.connected).map(|a| a.index).collect();
    if connected.is_empty() {
        return Status::LocalDown { reason: "tidak ada adapter Ethernet/Wi-Fi yang terhubung".into() };
    }
    let gateways = net::default_gateways(&connected);
    if gateways.is_empty() {
        return Status::LocalDown { reason: "adapter terhubung tapi tidak punya default gateway (DHCP?)".into() };
    }
    // Router yang memblokir ping tetap harus menjawab ARP; tanpa ini gangguan ISP
    // akan salah terbaca sebagai masalah lokal dan memicu restart adapter yang sia-sia.
    let reachable = |g: Ipv4Addr| net::ping(g, cfg.ping_timeout_ms) || net::arp_reachable(g);
    match gateways.iter().find(|&&g| reachable(g)) {
        Some(&gateway) => Status::UpstreamDown { gateway },
        None => Status::LocalDown {
            reason: format!(
                "gateway {} tidak merespons",
                gateways.iter().map(|g| g.to_string()).collect::<Vec<_>>().join(", ")
            ),
        },
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    RenewDhcp,
    RestartAdapters,
}

/// Penentu tindakan untuk masalah lokal, dengan jeda yang makin panjang (backoff).
#[derive(Debug)]
pub struct Planner {
    renew_after_fails: u32,
    first_restart_after: Duration,
    backoff: Vec<Duration>,
    restart_enabled: bool,
    local_fails: u32,
    renewed: bool,
    next_restart: Option<Instant>,
    pub restarts: u32,
}

impl Planner {
    pub fn new(cfg: &Config) -> Self {
        Self {
            renew_after_fails: cfg.renew_after_fails,
            first_restart_after: Duration::from_secs(cfg.first_restart_after_secs),
            backoff: cfg.restart_backoff_secs.iter().map(|&s| Duration::from_secs(s)).collect(),
            restart_enabled: cfg.restart_adapters,
            local_fails: 0,
            renewed: false,
            next_restart: None,
            restarts: 0,
        }
    }

    /// Menerapkan config baru tanpa membuang progres pemulihan yang sedang berjalan.
    pub fn update(&mut self, cfg: &Config) {
        let fresh = Planner::new(cfg);
        self.renew_after_fails = fresh.renew_after_fails;
        self.first_restart_after = fresh.first_restart_after;
        self.backoff = fresh.backoff;
        self.restart_enabled = fresh.restart_enabled;
    }

    pub fn reset(&mut self) {
        self.local_fails = 0;
        self.renewed = false;
        self.next_restart = None;
        self.restarts = 0;
    }

    pub fn on_local_failure(&mut self, now: Instant) -> Option<Action> {
        self.local_fails += 1;
        if !self.renewed {
            if self.local_fails < self.renew_after_fails {
                return None;
            }
            self.renewed = true;
            self.next_restart = Some(now + self.first_restart_after);
            return Some(Action::RenewDhcp);
        }
        if !self.restart_enabled || self.next_restart.is_some_and(|t| now < t) {
            return None;
        }
        let idx = (self.restarts as usize).min(self.backoff.len() - 1);
        self.next_restart = Some(now + self.backoff[idx]);
        self.restarts += 1;
        Some(Action::RestartAdapters)
    }

    /// Jeda sampai restart berikutnya (untuk log).
    pub fn next_restart_in(&self, now: Instant) -> Option<Duration> {
        self.next_restart.map(|t| t.saturating_duration_since(now))
    }
}

/// Alasan loop dibangunkan sebelum waktunya.
pub enum Wake {
    /// Diminta berhenti (service control handler).
    Stop,
    /// Windows melaporkan perubahan adapter/alamat IP.
    NetChange,
}

enum Woke {
    Timeout,
    Stop,
    Net,
}

/// Kanal sinyal untuk loop. Pengirimnya ikut disimpan agar kanal tidak pernah putus
/// (di mode konsol tidak ada yang mengirim `Stop`; hentikan dengan Ctrl+C).
pub struct Signals {
    tx: Sender<Wake>,
    rx: Receiver<Wake>,
}

impl Default for Signals {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tx, rx }
    }
}

impl Signals {
    pub fn sender(&self) -> Sender<Wake> {
        self.tx.clone()
    }

    fn wait_until(&self, t: Instant) -> Woke {
        match self.rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
            Ok(Wake::Stop) => Woke::Stop,
            Ok(Wake::NetChange) => Woke::Net,
            Err(RecvTimeoutError::Timeout) => Woke::Timeout,
            Err(RecvTimeoutError::Disconnected) => Woke::Stop,
        }
    }

    /// Tidur selama `d`, mengabaikan perubahan jaringan; `true` bila diminta berhenti.
    pub fn sleep(&self, d: Duration) -> bool {
        let until = Instant::now() + d;
        loop {
            match self.wait_until(until) {
                Woke::Stop => return true,
                Woke::Timeout => return false,
                Woke::Net => {}
            }
        }
    }
}

pub fn format_duration(d: Duration) -> String {
    let s = d.as_secs();
    match (s / 3600, (s % 3600) / 60, s % 60) {
        (0, 0, s) => format!("{s} dtk"),
        (0, m, s) => format!("{m} mnt {s} dtk"),
        (h, m, _) => format!("{h} jam {m} mnt"),
    }
}

/// Notifikasi "putus" baru dikirim setelah sekian cek gagal berturut-turut,
/// agar gangguan sesaat tidak memunculkan dua notifikasi.
const NOTIFY_AFTER_FAILS: u32 = 2;
/// Selama putus, cek ulang secepat ini (konfirmasi gangguan & deteksi pulih) tanpa menunggu interval.
const QUICK_RECHECK: Duration = Duration::from_secs(5);
/// Setelah Windows melaporkan perubahan jaringan, tunggu sebentar agar perubahan beruntun
/// (adapter turun → rute pindah → alamat baru) selesai dulu sebelum dicek.
const NET_SETTLE: Duration = Duration::from_secs(2);

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
}

struct Outage {
    since: Instant,
    fails: u32,
    last: Status,
    notified: bool,
    /// Reconnect Wi-Fi cepat sudah dicoba untuk gangguan ini.
    wifi_retried: bool,
}

/// Ada adapter Wi-Fi aktif yang tidak tersambung (bukan dinonaktifkan pengguna)?
fn wifi_disconnected(adapters: &[Adapter]) -> bool {
    adapters.iter().any(|a| a.kind == AdapterKind::Wifi && a.enabled && !a.connected)
}

pub fn run(mut file: ConfigFile, dry_run: bool, stop: Signals, origin: Origin) {
    let mut cfg = file.load();
    logln!(
        "Watchdog mulai (v{}{}) — interval {} dtk, target {:?}",
        env!("CARGO_PKG_VERSION"),
        if dry_run { ", dry-run" } else { "" },
        cfg.interval().as_secs(),
        cfg.ping_targets
    );
    if !dry_run {
        recover::restore_pending_adapters();
    }

    let mut recovery = Recovery::new(dry_run);
    let mut planner = Planner::new(&cfg);
    let mut outage: Option<Outage> = None;
    let mut last_status: Option<Status> = None;
    let mut last_check_wall = SystemTime::now();
    let _netwatch = crate::netwatch::watch(stop.sender());
    // Cek terjadwal (tiap interval) yang menjalankan langkah pemulihan. Cek tambahan karena
    // perubahan jaringan atau konfirmasi cepat hanya mendeteksi & memberi notifikasi, agar
    // hitungan `renew_after_fails` dan jeda restart tetap mengikuti interval.
    let mut next_regular = Instant::now();

    loop {
        if let Some(new) = file.reload_if_changed() {
            logln!(
                "Config dimuat ulang — interval {} dtk, target {:?}, restart adapter {}, notifikasi {}",
                new.interval().as_secs(),
                new.ping_targets,
                if new.restart_adapters { "aktif" } else { "nonaktif" },
                if new.notify { "aktif" } else { "nonaktif" }
            );
            planner.update(&new);
            cfg = new;
        }

        // Deteksi sleep/hibernate: jeda jauh lebih lama dari interval → mulai ulang hitungan.
        let wall_gap = last_check_wall.elapsed().unwrap_or_default();
        last_check_wall = SystemTime::now();
        if wall_gap > cfg.interval() * 4 + Duration::from_secs(60) {
            logln!("Jeda {} sejak cek terakhir (sleep/hibernate?), hitungan direset", format_duration(wall_gap));
            // Gangguan sebelum tidur tidak diteruskan, agar durasinya tidak ikut menghitung waktu tidur.
            planner.reset();
            outage = None;
        }

        let adapters = net::physical_adapters();
        let status = probe(&cfg, &adapters);
        let now = Instant::now();
        let regular = now >= next_regular;
        if regular {
            next_regular = now + cfg.interval();
        }

        if status.is_online() {
            if let Some(o) = outage.take() {
                let took = format_duration(now - o.since);
                logln!(
                    "Internet kembali setelah {took} ({} cek gagal, {} restart adapter)",
                    o.fails,
                    planner.restarts
                );
                if o.notified && cfg.notify {
                    notify::send(origin, Kind::Up, &format!("Koneksi pulih setelah {took}."));
                }
            }
            if status == Status::OnlineHttpOnly && last_status.as_ref() != Some(&status) {
                logln!("Catatan: ping diblokir di jaringan ini, cek memakai HTTP");
            }
            planner.reset();
            recovery.remember_wifi();
        } else if status == Status::Captive {
            if last_status.as_ref() != Some(&status) {
                logln!("Internet terbatas: {} — tidak ada tindakan", status.describe());
            }
            planner.reset();
        } else {
            match &mut outage {
                None => {
                    logln!("Internet putus: {}", status.describe());
                    outage = Some(Outage {
                        since: now,
                        fails: 0,
                        last: status.clone(),
                        notified: false,
                        wifi_retried: false,
                    });
                }
                Some(o) if !o.last.same_kind(&status) => {
                    logln!("Status berubah: {}", status.describe());
                    o.last = status.clone();
                }
                Some(_) => {}
            }
            if let Some(o) = &mut outage {
                o.fails += 1;
                if cfg.notify && !o.notified && o.fails >= NOTIFY_AFTER_FAILS {
                    o.notified = true;
                    notify::send(origin, Kind::Down, &capitalize(&status.describe()));
                }
                // Wi-Fi yang terlepas langsung disambung ulang tanpa menunggu jadwal pemulihan:
                // tidak mengganggu apa pun (adapter yang tersambung tidak disentuh) dan
                // biasanya pulih dalam beberapa detik. Langkah berikutnya tetap ikut planner.
                if cfg.wifi_quick_reconnect
                    && matches!(status, Status::LocalDown { .. })
                    && !o.wifi_retried
                    && wifi_disconnected(&adapters)
                {
                    o.wifi_retried = true;
                    logln!("Pemulihan cepat: reconnect Wi-Fi");
                    recovery.reconnect_wifi(&adapters);
                }
            }

            if let (true, Status::LocalDown { .. }) = (regular, &status) {
                match planner.on_local_failure(now) {
                    Some(Action::RenewDhcp) => {
                        logln!("Pemulihan: release/renew DHCP, flush DNS, reconnect Wi-Fi");
                        recovery.renew_dhcp(&adapters);
                        recovery.reconnect_wifi(&adapters);
                    }
                    Some(Action::RestartAdapters) => {
                        logln!("Pemulihan: restart adapter #{}", planner.restarts);
                        recovery.restart_adapters(&adapters);
                        if stop.sleep(Duration::from_secs(10)) {
                            break;
                        }
                        recovery.reconnect_wifi(&net::physical_adapters());
                        if let Some(d) = planner.next_restart_in(Instant::now()) {
                            logln!("  restart berikutnya paling cepat dalam {} jika masih putus", format_duration(d));
                        }
                    }
                    None => {}
                }
            }
        }

        last_status = Some(status);
        let wake_at = match &outage {
            Some(_) => next_regular.min(Instant::now() + QUICK_RECHECK),
            None => next_regular,
        };
        match stop.wait_until(wake_at) {
            Woke::Stop => break,
            Woke::Timeout => {}
            // Kumpulkan rentetan notifikasi yang menyusul sebelum mengecek.
            Woke::Net => {
                if stop.sleep(NET_SETTLE) {
                    break;
                }
            }
        }
    }
    logln!("Watchdog berhenti");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Config {
        Config {
            renew_after_fails: 2,
            first_restart_after_secs: 40,
            restart_backoff_secs: vec![150, 300],
            ..Config::default()
        }
    }

    #[test]
    fn planner_escalates_with_backoff() {
        let mut p = Planner::new(&cfg());
        let t0 = Instant::now();
        let at = |s| t0 + Duration::from_secs(s);
        assert_eq!(p.on_local_failure(at(0)), None);
        assert_eq!(p.on_local_failure(at(20)), Some(Action::RenewDhcp));
        assert_eq!(p.on_local_failure(at(40)), None);
        assert_eq!(p.on_local_failure(at(60)), Some(Action::RestartAdapters)); // 20+40
        assert_eq!(p.on_local_failure(at(200)), None); // < 60+150
        assert_eq!(p.on_local_failure(at(210)), Some(Action::RestartAdapters));
        assert_eq!(p.on_local_failure(at(500)), None); // < 210+300
        assert_eq!(p.on_local_failure(at(510)), Some(Action::RestartAdapters));
        assert_eq!(p.on_local_failure(at(800)), None); // backoff terakhir dipakai terus
        assert_eq!(p.on_local_failure(at(810)), Some(Action::RestartAdapters));
        assert_eq!(p.restarts, 4);
    }

    #[test]
    fn planner_without_restart_only_renews() {
        let mut c = cfg();
        c.restart_adapters = false;
        let mut p = Planner::new(&c);
        let t0 = Instant::now();
        let actions: Vec<_> = (0..50)
            .filter_map(|i| p.on_local_failure(t0 + Duration::from_secs(i * 20)))
            .collect();
        assert_eq!(actions, vec![Action::RenewDhcp]);
    }

    #[test]
    fn planner_reset_starts_over() {
        let mut p = Planner::new(&cfg());
        let t0 = Instant::now();
        p.on_local_failure(t0);
        p.on_local_failure(t0);
        p.reset();
        assert_eq!(p.on_local_failure(t0), None);
        assert_eq!(p.on_local_failure(t0), Some(Action::RenewDhcp));
    }

    #[test]
    fn planner_update_keeps_progress() {
        let mut p = Planner::new(&cfg());
        let t0 = Instant::now();
        p.on_local_failure(t0);
        assert_eq!(p.on_local_failure(t0), Some(Action::RenewDhcp));
        let mut c = cfg();
        c.restart_adapters = false;
        p.update(&c);
        assert_eq!(p.on_local_failure(t0 + Duration::from_secs(100)), None);
        assert_eq!(p.restarts, 0);
    }

    #[test]
    fn capitalize_first_letter() {
        assert_eq!(capitalize("gateway tidak merespons"), "Gateway tidak merespons");
        assert_eq!(capitalize(""), "");
    }

    #[test]
    fn durations() {
        assert_eq!(format_duration(Duration::from_secs(42)), "42 dtk");
        assert_eq!(format_duration(Duration::from_secs(432)), "7 mnt 12 dtk");
        assert_eq!(format_duration(Duration::from_secs(3 * 3600 + 120)), "3 jam 2 mnt");
    }
}

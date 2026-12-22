//! Loop utama: cek koneksi, klasifikasi masalah, dan jalankan pemulihan bertahap.

use std::collections::VecDeque;
use std::net::IpAddr;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant, SystemTime};

use crate::config::{Config, ConfigFile};
use crate::logln;
use crate::net::{self, Adapter, AdapterKind, Gateway, HttpResult, Reach};
use crate::notify::{self, Kind, Origin};
use crate::recover::{self, Recovery};

/// Hasil satu kali pengecekan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Online,
    /// Target IPv4 tidak menjawab, tapi target IPv6 menjawab.
    OnlineIpv6Only,
    /// Ping gagal tapi HTTP berhasil (ICMP kemungkinan diblokir).
    OnlineHttpOnly,
    /// HTTP menjawab dengan isi lain: captive portal / login hotspot.
    Captive,
    /// Gateway lokal menjawab tapi internet tidak: masalah di modem/ISP.
    UpstreamDown {
        gateway: Gateway,
    },
    /// Masalah di sisi PC/LAN/Wi-Fi: layak dipulihkan.
    LocalDown {
        reason: String,
    },
}

impl Status {
    fn is_online(&self) -> bool {
        matches!(self, Status::Online | Status::OnlineIpv6Only | Status::OnlineHttpOnly)
    }

    fn describe(&self) -> String {
        match self {
            Status::Online => "online".into(),
            Status::OnlineIpv6Only => "online lewat IPv6 (target IPv4 tidak menjawab)".into(),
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

/// Status dari hasil ping ke target internet; `None` = belum tentu online, lanjut diagnosis.
fn classify_reach(targets: &[IpAddr], reach: Reach) -> Option<Status> {
    let has_v4 = targets.iter().any(IpAddr::is_ipv4);
    if reach.v4 || (reach.v6 && !has_v4) {
        Some(Status::Online)
    } else if reach.v6 {
        Some(Status::OnlineIpv6Only)
    } else {
        None
    }
}

/// Status dari default gateway saat internet tidak terjangkau. `reachable` menguji satu gateway.
fn classify_gateways(
    targets: &[IpAddr],
    gateways: &[Gateway],
    mut reachable: impl FnMut(Gateway) -> bool,
) -> Status {
    // Tanpa gateway IPv4 (padahal target IPv4 dipakai) berarti DHCPv4 gagal, walau router IPv6
    // masih ada: renew DHCP tetap langkah yang tepat.
    let needs_v4 = targets.iter().any(IpAddr::is_ipv4);
    if gateways.is_empty() || (needs_v4 && !gateways.iter().any(|g| g.ip.is_ipv4())) {
        return Status::LocalDown {
            reason: "adapter terhubung tapi tidak punya default gateway (DHCP?)".into(),
        };
    }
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

pub fn probe(cfg: &Config, adapters: &[Adapter]) -> Status {
    let reach = net::ping_all(&cfg.ping_targets, cfg.ping_timeout_ms);
    if let Some(status) = classify_reach(&cfg.ping_targets, reach) {
        return status;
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
        return Status::LocalDown {
            reason: "tidak ada adapter Ethernet/Wi-Fi yang terhubung".into(),
        };
    }
    // Router yang memblokir ping tetap harus menjawab ARP/Neighbor Discovery; tanpa ini gangguan
    // ISP akan salah terbaca sebagai masalah lokal dan memicu restart adapter yang sia-sia.
    classify_gateways(&cfg.ping_targets, &net::default_gateways(&connected), |g| {
        net::ping_gateway(g, cfg.ping_timeout_ms) || net::neighbor_reachable(g)
    })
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
            backoff: cfg
                .restart_backoff_secs
                .iter()
                .map(|&s| Duration::from_secs(s))
                .collect(),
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
/// Jarak minimum antar cek karena perubahan jaringan, agar adapter yang terus naik-turun
/// tidak memicu ping beruntun.
const MIN_EVENT_GAP: Duration = Duration::from_secs(5);
/// Sekian gangguan dalam `FLAP_WINDOW` = koneksi dianggap tidak stabil (putus-sambung).
const FLAP_THRESHOLD: usize = 4;
const FLAP_WINDOW: Duration = Duration::from_secs(10 * 60);
/// Selama tidak stabil, notifikasi "putus" hanya untuk gangguan yang bertahan selama ini.
const FLAP_NOTIFY_AFTER: Duration = Duration::from_secs(60);
/// Kembali normal setelah tersambung tanpa gangguan selama ini.
const FLAP_CALM: Duration = Duration::from_secs(5 * 60);

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    c.next()
        .map(|f| f.to_uppercase().chain(c).collect())
        .unwrap_or_default()
}

#[derive(Debug)]
struct Outage {
    since: Instant,
    fails: u32,
    last: Status,
    notified: bool,
    /// Reconnect Wi-Fi cepat sudah dicoba untuk gangguan ini.
    wifi_retried: bool,
}

/// Pendeteksi koneksi putus-sambung (flapping).
#[derive(Debug, Default)]
struct Flap {
    /// Awal gangguan dalam `FLAP_WINDOW` terakhir.
    starts: VecDeque<Instant>,
    active: bool,
    last_end: Option<Instant>,
}

impl Flap {
    /// Mencatat awal gangguan; `Some(jumlah)` saat koneksi baru saja dinyatakan tidak stabil.
    fn on_outage_start(&mut self, now: Instant) -> Option<usize> {
        while self.starts.front().is_some_and(|&t| now - t > FLAP_WINDOW) {
            self.starts.pop_front();
        }
        self.starts.push_back(now);
        if !self.active && self.starts.len() >= FLAP_THRESHOLD {
            self.active = true;
            return Some(self.starts.len());
        }
        None
    }

    /// Dipanggil saat online tanpa gangguan; `true` saat baru saja kembali stabil.
    fn calmed(&mut self, now: Instant) -> bool {
        if self.active && self.last_end.is_some_and(|t| now - t >= FLAP_CALM) {
            self.active = false;
            self.starts.clear();
            return true;
        }
        false
    }
}

/// Ada adapter Wi-Fi aktif yang tidak tersambung (bukan dinonaktifkan pengguna)?
fn wifi_disconnected(adapters: &[Adapter]) -> bool {
    adapters
        .iter()
        .any(|a| a.kind == AdapterKind::Wifi && a.enabled && !a.connected)
}

/// Permintaan dari `Monitor` yang dijalankan oleh `run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    Log(String),
    Notify(Kind, String),
    RememberWifi,
    /// Reconnect Wi-Fi cepat, di luar jadwal pemulihan.
    QuickWifiReconnect,
    RenewDhcp,
    RestartAdapters,
}

/// Logika loop tanpa I/O: menerima hasil cek, mengembalikan tindakan yang perlu dijalankan.
/// Dipisah dari `run` agar bisa diuji tanpa jaringan sungguhan.
#[derive(Debug)]
pub struct Monitor {
    planner: Planner,
    outage: Option<Outage>,
    last_status: Option<Status>,
    last_check: Option<Instant>,
    /// Cek terjadwal (tiap interval) yang menjalankan langkah pemulihan. Cek tambahan karena
    /// perubahan jaringan atau konfirmasi cepat hanya mendeteksi & memberi notifikasi, agar
    /// hitungan `renew_after_fails` dan jeda restart tetap mengikuti interval.
    next_regular: Instant,
    flap: Flap,
}

impl Monitor {
    pub fn new(cfg: &Config, now: Instant) -> Self {
        Self {
            planner: Planner::new(cfg),
            outage: None,
            last_status: None,
            last_check: None,
            next_regular: now,
            flap: Flap::default(),
        }
    }

    pub fn update_config(&mut self, cfg: &Config) {
        self.planner.update(cfg);
    }

    /// Setelah sleep/hibernate: gangguan sebelum tidur tidak diteruskan, agar durasinya
    /// tidak ikut menghitung waktu tidur.
    pub fn reset(&mut self) {
        self.planner.reset();
        self.outage = None;
        self.flap = Flap::default();
    }

    /// Kapan cek berikutnya bila tidak ada perubahan jaringan.
    pub fn wake_at(&self, now: Instant) -> Instant {
        match self.outage {
            Some(_) => self.next_regular.min(now + QUICK_RECHECK),
            None => self.next_regular,
        }
    }

    /// Kapan cek karena perubahan jaringan; `None` = abaikan (koneksi sedang tidak stabil,
    /// cukup cek berkala).
    pub fn event_check_at(&self, now: Instant) -> Option<Instant> {
        if self.flap.active {
            return None;
        }
        let earliest = self.last_check.map_or(now, |t| t + MIN_EVENT_GAP);
        Some((now + NET_SETTLE).max(earliest))
    }

    pub fn check(&mut self, cfg: &Config, now: Instant, status: Status, wifi_down: bool) -> Vec<Effect> {
        let mut fx = Vec::new();
        let log = |fx: &mut Vec<Effect>, s: String| fx.push(Effect::Log(s));
        self.last_check = Some(now);
        let regular = now >= self.next_regular;
        if regular {
            self.next_regular = now + cfg.interval();
        }

        if status.is_online() {
            if let Some(o) = self.outage.take() {
                let took = format_duration(now - o.since);
                log(
                    &mut fx,
                    format!(
                        "Internet kembali setelah {took} ({} cek gagal, {} restart adapter)",
                        o.fails, self.planner.restarts
                    ),
                );
                if o.notified && cfg.notify {
                    fx.push(Effect::Notify(Kind::Up, format!("Koneksi pulih setelah {took}.")));
                }
                self.flap.last_end = Some(now);
            }
            if status == Status::OnlineHttpOnly && self.last_status.as_ref() != Some(&status) {
                log(
                    &mut fx,
                    "Catatan: ping diblokir di jaringan ini, cek memakai HTTP".into(),
                );
            }
            if status == Status::OnlineIpv6Only && self.last_status.as_ref() != Some(&status) {
                log(
                    &mut fx,
                    "Catatan: internet hanya jalan lewat IPv6; situs/aplikasi yang hanya mendukung IPv4 mungkin gagal"
                        .into(),
                );
            }
            if self.flap.calmed(now) {
                log(
                    &mut fx,
                    "Koneksi stabil kembali; notifikasi dan cek saat jaringan berubah aktif lagi".into(),
                );
            }
            self.planner.reset();
            fx.push(Effect::RememberWifi);
        } else if status == Status::Captive {
            if self.last_status.as_ref() != Some(&status) {
                log(
                    &mut fx,
                    format!("Internet terbatas: {} — tidak ada tindakan", status.describe()),
                );
            }
            self.planner.reset();
        } else {
            match &mut self.outage {
                None => {
                    log(&mut fx, format!("Internet putus: {}", status.describe()));
                    self.outage = Some(Outage {
                        since: now,
                        fails: 0,
                        last: status.clone(),
                        notified: false,
                        wifi_retried: false,
                    });
                    if let Some(n) = self.flap.on_outage_start(now) {
                        log(
                            &mut fx,
                            format!(
                                "Koneksi tidak stabil: putus {n} kali dalam {}; notifikasi ditahan dan cek \
                                 hanya berkala sampai stabil",
                                format_duration(FLAP_WINDOW)
                            ),
                        );
                        if cfg.notify {
                            fx.push(Effect::Notify(
                                Kind::Unstable,
                                format!(
                                    "Putus-sambung {n} kali dalam {} terakhir. Notifikasi ditahan sampai koneksi stabil.",
                                    format_duration(FLAP_WINDOW)
                                ),
                            ));
                        }
                    }
                }
                Some(o) if !o.last.same_kind(&status) => {
                    log(&mut fx, format!("Status berubah: {}", status.describe()));
                    o.last = status.clone();
                }
                Some(_) => {}
            }
            if let Some(o) = &mut self.outage {
                o.fails += 1;
                // Saat putus-sambung, hanya gangguan yang bertahan cukup lama yang diberitahukan.
                let held = self.flap.active && now - o.since < FLAP_NOTIFY_AFTER;
                if cfg.notify && !o.notified && !held && o.fails >= NOTIFY_AFTER_FAILS {
                    o.notified = true;
                    fx.push(Effect::Notify(Kind::Down, capitalize(&status.describe())));
                }
                // Wi-Fi yang terlepas langsung disambung ulang tanpa menunggu jadwal pemulihan:
                // tidak mengganggu apa pun (adapter yang tersambung tidak disentuh) dan
                // biasanya pulih dalam beberapa detik. Langkah berikutnya tetap ikut planner.
                if cfg.wifi_quick_reconnect
                    && matches!(status, Status::LocalDown { .. })
                    && !o.wifi_retried
                    && wifi_down
                {
                    o.wifi_retried = true;
                    log(&mut fx, "Pemulihan cepat: reconnect Wi-Fi".into());
                    fx.push(Effect::QuickWifiReconnect);
                }
            }

            if let (true, Status::LocalDown { .. }) = (regular, &status) {
                match self.planner.on_local_failure(now) {
                    Some(Action::RenewDhcp) => {
                        log(
                            &mut fx,
                            "Pemulihan: release/renew DHCP, flush DNS, reconnect Wi-Fi".into(),
                        );
                        fx.push(Effect::RenewDhcp);
                    }
                    Some(Action::RestartAdapters) => {
                        log(
                            &mut fx,
                            format!("Pemulihan: restart adapter #{}", self.planner.restarts),
                        );
                        fx.push(Effect::RestartAdapters);
                        if let Some(d) = self.planner.next_restart_in(now) {
                            log(
                                &mut fx,
                                format!(
                                    "  restart berikutnya paling cepat dalam {} jika masih putus",
                                    format_duration(d)
                                ),
                            );
                        }
                    }
                    None => {}
                }
            }
        }

        self.last_status = Some(status);
        fx
    }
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
    let mut monitor = Monitor::new(&cfg, Instant::now());
    let mut last_check_wall = SystemTime::now();
    let _netwatch = crate::netwatch::watch(stop.sender());

    'main: loop {
        if let Some(new) = file.reload_if_changed() {
            logln!(
                "Config dimuat ulang — interval {} dtk, target {:?}, restart adapter {}, notifikasi {}",
                new.interval().as_secs(),
                new.ping_targets,
                if new.restart_adapters { "aktif" } else { "nonaktif" },
                if new.notify { "aktif" } else { "nonaktif" }
            );
            monitor.update_config(&new);
            cfg = new;
        }

        // Deteksi sleep/hibernate: jeda jauh lebih lama dari interval → mulai ulang hitungan.
        let wall_gap = last_check_wall.elapsed().unwrap_or_default();
        last_check_wall = SystemTime::now();
        if wall_gap > cfg.interval() * 4 + Duration::from_secs(60) {
            logln!(
                "Jeda {} sejak cek terakhir (sleep/hibernate?), hitungan direset",
                format_duration(wall_gap)
            );
            monitor.reset();
        }

        let adapters = net::physical_adapters();
        let status = probe(&cfg, &adapters);
        let wifi_down = wifi_disconnected(&adapters);
        for effect in monitor.check(&cfg, Instant::now(), status, wifi_down) {
            match effect {
                Effect::Log(s) => logln!("{s}"),
                Effect::Notify(kind, body) => notify::send(origin, kind, &body),
                Effect::RememberWifi => recovery.remember_wifi(),
                Effect::QuickWifiReconnect => recovery.reconnect_wifi(&adapters),
                Effect::RenewDhcp => {
                    recovery.renew_dhcp(&adapters);
                    recovery.reconnect_wifi(&adapters);
                }
                Effect::RestartAdapters => {
                    recovery.restart_adapters(&adapters);
                    if stop.sleep(Duration::from_secs(10)) {
                        break 'main;
                    }
                    recovery.reconnect_wifi(&net::physical_adapters());
                }
            }
        }

        // Perubahan jaringan memajukan cek berikutnya; rentetan perubahan yang menyusul
        // tidak memundurkannya lagi.
        let mut wake_at = monitor.wake_at(Instant::now());
        loop {
            match stop.wait_until(wake_at) {
                Woke::Stop => break 'main,
                Woke::Timeout => break,
                Woke::Net => {
                    if let Some(t) = monitor.event_check_at(Instant::now()) {
                        wake_at = wake_at.min(t);
                    }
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

    fn local() -> Status {
        Status::LocalDown {
            reason: "gateway 192.168.1.1 tidak merespons".into(),
        }
    }

    fn upstream() -> Status {
        Status::UpstreamDown { gateway: gw4() }
    }

    fn gw4() -> Gateway {
        Gateway { ip: "192.168.1.1".parse().unwrap(), ifindex: 12 }
    }

    fn gw6() -> Gateway {
        Gateway { ip: "fe80::1".parse().unwrap(), ifindex: 12 }
    }

    fn targets(list: &[&str]) -> Vec<IpAddr> {
        list.iter().map(|s| s.parse().unwrap()).collect()
    }

    #[test]
    fn reach_classification() {
        let both = targets(&["1.1.1.1", "2606:4700:4700::1111"]);
        let r = |v4, v6| Reach { v4, v6 };
        assert_eq!(classify_reach(&both, r(true, false)), Some(Status::Online));
        assert_eq!(classify_reach(&both, r(false, true)), Some(Status::OnlineIpv6Only));
        assert_eq!(classify_reach(&both, r(false, false)), None);
        // Config khusus IPv6: tidak ada target IPv4 yang "gagal".
        let v6 = targets(&["2606:4700:4700::1111"]);
        assert_eq!(classify_reach(&v6, r(false, true)), Some(Status::Online));
    }

    #[test]
    fn gateway_classification() {
        let both = targets(&["1.1.1.1", "2606:4700:4700::1111"]);
        let no_gw = "adapter terhubung tapi tidak punya default gateway (DHCP?)";
        let local = |s: Status| match s {
            Status::LocalDown { reason } => reason,
            other => panic!("bukan LocalDown: {other:?}"),
        };
        assert_eq!(local(classify_gateways(&both, &[], |_| true)), no_gw);
        // Hanya router IPv6: DHCPv4 gagal → tetap masalah lokal.
        assert_eq!(local(classify_gateways(&both, &[gw6()], |_| true)), no_gw);
        assert_eq!(classify_gateways(&both, &[gw4(), gw6()], |g| g.ip.is_ipv6()), Status::UpstreamDown { gateway: gw6() });
        assert_eq!(
            local(classify_gateways(&both, &[gw4(), gw6()], |_| false)),
            "gateway 192.168.1.1, fe80::1%12 tidak merespons"
        );
        // Config khusus IPv6: gateway IPv6 saja sudah cukup.
        let v6 = targets(&["2606:4700:4700::1111"]);
        assert_eq!(classify_gateways(&v6, &[gw6()], |_| true), Status::UpstreamDown { gateway: gw6() });
    }

    #[test]
    fn ipv6_only_is_online_with_one_note() {
        let mut s = Sim::new(cfg());
        let note = |fx: &[Effect]| fx.iter().filter(|e| matches!(e, Effect::Log(l) if l.contains("hanya jalan lewat IPv6"))).count();
        s.check(0, local());
        let fx = s.check(5, Status::OnlineIpv6Only);
        assert!(fx.iter().any(|e| matches!(e, Effect::Log(l) if l.starts_with("Internet kembali"))));
        assert_eq!(note(&fx), 1);
        assert_eq!(note(&s.check(10, Status::OnlineIpv6Only)), 0);
        assert!(s.m.outage.is_none());
    }

    fn notices(fx: &[Effect]) -> Vec<Kind> {
        fx.iter()
            .filter_map(|e| match e {
                Effect::Notify(k, _) => Some(*k),
                _ => None,
            })
            .collect()
    }

    fn has(fx: &[Effect], e: &Effect) -> bool {
        fx.contains(e)
    }

    /// Monitor dengan jam buatan: `at(s)` = detik ke-s sejak mulai.
    struct Sim {
        m: Monitor,
        cfg: Config,
        t0: Instant,
    }

    impl Sim {
        fn new(cfg: Config) -> Self {
            let t0 = Instant::now();
            Self {
                m: Monitor::new(&cfg, t0),
                cfg,
                t0,
            }
        }

        fn at(&self, s: u64) -> Instant {
            self.t0 + Duration::from_secs(s)
        }

        fn check(&mut self, s: u64, status: Status) -> Vec<Effect> {
            self.check_wifi(s, status, false)
        }

        fn check_wifi(&mut self, s: u64, status: Status, wifi_down: bool) -> Vec<Effect> {
            let now = self.at(s);
            self.m.check(&self.cfg, now, status, wifi_down)
        }
    }

    #[test]
    fn notifies_down_after_two_fails_and_up_on_recovery() {
        let mut s = Sim::new(cfg());
        assert!(notices(&s.check(0, Status::Online)).is_empty());
        let fx = s.check(5, local());
        assert!(has(
            &fx,
            &Effect::Log("Internet putus: gateway 192.168.1.1 tidak merespons".into())
        ));
        assert!(notices(&fx).is_empty());
        let fx = s.check(10, local());
        assert!(has(
            &fx,
            &Effect::Notify(Kind::Down, "Gateway 192.168.1.1 tidak merespons".into())
        ));
        assert!(notices(&s.check(15, local())).is_empty());
        let fx = s.check(20, Status::Online);
        assert!(has(
            &fx,
            &Effect::Notify(Kind::Up, "Koneksi pulih setelah 15 dtk.".into())
        ));
        assert!(has(
            &fx,
            &Effect::Log("Internet kembali setelah 15 dtk (3 cek gagal, 0 restart adapter)".into())
        ));
    }

    #[test]
    fn single_failed_check_is_silent() {
        let mut s = Sim::new(cfg());
        s.check(0, Status::Online);
        assert!(notices(&s.check(5, upstream())).is_empty());
        let fx = s.check(10, Status::Online);
        assert!(notices(&fx).is_empty());
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Log(l) if l.starts_with("Internet kembali")))
        );
    }

    #[test]
    fn notify_disabled_sends_nothing() {
        let mut c = cfg();
        c.notify = false;
        let mut s = Sim::new(c);
        for t in 0..20 {
            assert!(notices(&s.check(t * 5, local())).is_empty());
        }
        assert!(notices(&s.check(100, Status::Online)).is_empty());
    }

    #[test]
    fn quick_wifi_reconnect_once_per_outage() {
        let mut s = Sim::new(cfg());
        let q = Effect::QuickWifiReconnect;
        assert!(has(&s.check_wifi(0, local(), true), &q));
        assert!(!has(&s.check_wifi(5, local(), true), &q));
        s.check(10, Status::Online);
        assert!(has(&s.check_wifi(15, local(), true), &q));
    }

    #[test]
    fn quick_wifi_reconnect_only_when_local_and_enabled() {
        let mut s = Sim::new(cfg());
        assert!(!has(&s.check_wifi(0, upstream(), true), &Effect::QuickWifiReconnect));
        assert!(!has(&s.check_wifi(5, local(), false), &Effect::QuickWifiReconnect));

        let mut c = cfg();
        c.wifi_quick_reconnect = false;
        let mut s = Sim::new(c);
        assert!(!has(&s.check_wifi(0, local(), true), &Effect::QuickWifiReconnect));
    }

    #[test]
    fn recovery_runs_only_on_regular_checks() {
        let mut s = Sim::new(cfg()); // interval 20 dtk, renew setelah 2 gagal
        assert!(!has(&s.check(0, local()), &Effect::RenewDhcp)); // terjadwal, gagal ke-1
        for t in [5, 10, 15] {
            assert!(!has(&s.check(t, local()), &Effect::RenewDhcp)); // cek cepat
        }
        assert!(has(&s.check(20, local()), &Effect::RenewDhcp)); // terjadwal, gagal ke-2
        assert!(!has(&s.check(40, local()), &Effect::RestartAdapters)); // < 20+40
        let fx = s.check(60, local());
        assert!(has(&fx, &Effect::RestartAdapters));
        assert!(has(
            &fx,
            &Effect::Log("  restart berikutnya paling cepat dalam 2 mnt 30 dtk jika masih putus".into())
        ));
    }

    #[test]
    fn upstream_and_captive_never_recover_adapters() {
        let mut s = Sim::new(cfg());
        for t in 0..30 {
            let status = if t % 2 == 0 { upstream() } else { Status::Captive };
            let fx = s.check(t * 20, status);
            assert!(
                !fx.iter()
                    .any(|e| matches!(e, Effect::RenewDhcp | Effect::RestartAdapters))
            );
        }
    }

    #[test]
    fn captive_does_not_start_outage() {
        let mut s = Sim::new(cfg());
        let fx = s.check(0, Status::Captive);
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Log(l) if l.starts_with("Internet terbatas")))
        );
        assert!(notices(&s.check(5, Status::Captive)).is_empty());
        assert_eq!(s.m.wake_at(s.at(5)), s.at(20)); // tidak ada cek cepat
    }

    #[test]
    fn quick_recheck_during_outage() {
        let mut s = Sim::new(cfg());
        s.check(0, Status::Online);
        assert_eq!(s.m.wake_at(s.at(1)), s.at(20));
        s.check(3, local());
        assert_eq!(s.m.wake_at(s.at(3)), s.at(8));
        assert_eq!(s.m.wake_at(s.at(18)), s.at(20)); // cek terjadwal lebih dulu
    }

    #[test]
    fn event_checks_are_rate_limited() {
        let mut s = Sim::new(cfg());
        assert_eq!(s.m.event_check_at(s.at(0)), Some(s.at(2))); // belum pernah cek
        s.check(0, Status::Online);
        assert_eq!(s.m.event_check_at(s.at(1)), Some(s.at(5))); // jarak minimum dari cek terakhir
        assert_eq!(s.m.event_check_at(s.at(10)), Some(s.at(12))); // cukup jeda settle
    }

    #[test]
    fn reset_drops_outage_without_up_notice() {
        let mut s = Sim::new(cfg());
        s.check(0, local());
        s.check(5, local());
        s.m.reset();
        let fx = s.check(3600, Status::Online);
        assert!(notices(&fx).is_empty());
        assert!(
            !fx.iter()
                .any(|e| matches!(e, Effect::Log(l) if l.starts_with("Internet kembali")))
        );
    }

    /// Satu siklus putus-sambung singkat: 2 cek gagal (cukup untuk notifikasi) lalu online.
    fn blip(s: &mut Sim, t: u64) -> Vec<Effect> {
        let mut fx = s.check(t, upstream());
        fx.extend(s.check(t + 5, upstream()));
        fx.extend(s.check(t + 10, Status::Online));
        fx
    }

    #[test]
    fn flapping_holds_notices_and_event_checks() {
        let mut s = Sim::new(cfg());
        for i in 0..3 {
            assert_eq!(notices(&blip(&mut s, i * 60)), vec![Kind::Down, Kind::Up]);
        }
        // Gangguan ke-4 dalam 10 menit: satu notifikasi "tidak stabil", lalu notifikasi ditahan.
        let fx = blip(&mut s, 180);
        assert_eq!(notices(&fx), vec![Kind::Unstable]);
        assert_eq!(s.m.event_check_at(s.at(200)), None);
        assert!(notices(&blip(&mut s, 240)).is_empty());

        // Gangguan yang bertahan ≥ 1 menit tetap diberitahukan, begitu juga pulihnya.
        let mut kinds = Vec::new();
        for t in (300..=360).step_by(5) {
            kinds.extend(notices(&s.check(t, upstream())));
        }
        assert_eq!(kinds, vec![Kind::Down]);
        assert_eq!(notices(&s.check(365, Status::Online)), vec![Kind::Up]);

        // Stabil 5 menit → kembali normal.
        let fx = s.check(700, Status::Online);
        assert!(
            fx.iter()
                .any(|e| matches!(e, Effect::Log(l) if l.starts_with("Koneksi stabil kembali")))
        );
        assert!(s.m.event_check_at(s.at(701)).is_some());
        assert_eq!(notices(&blip(&mut s, 800)), vec![Kind::Down, Kind::Up]);
    }

    #[test]
    fn spread_out_outages_are_not_flapping() {
        let mut s = Sim::new(cfg());
        for i in 0..8 {
            assert_eq!(notices(&blip(&mut s, i * 240)), vec![Kind::Down, Kind::Up]);
        }
        assert!(s.m.event_check_at(s.at(2000)).is_some());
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

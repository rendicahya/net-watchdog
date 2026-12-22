//! net-watchdog: memulihkan koneksi internet Windows secara otomatis.

mod config;
mod install;
mod log;
mod net;
mod netwatch;
mod notify;
mod recover;
mod service;
mod status;
mod summary;
mod watchdog;
mod wifi;

use std::process::ExitCode;

use config::Config;

const USAGE: &str = concat!(
    "\
net-watchdog v",
    env!("CARGO_PKG_VERSION"),
    " — memulihkan koneksi internet secara otomatis

Pemakaian:
  net-watchdog status           status service, ringkasan gangguan 7 hari, dan 20 baris log terakhir
  net-watchdog check            cek koneksi sekali dan tampilkan diagnosis
  net-watchdog install          pasang & jalankan sebagai Windows Service  (Administrator)
  net-watchdog uninstall        hentikan & hapus service                   (Administrator)
  net-watchdog run [--dry-run]  jalankan di konsol (debug); --dry-run = hanya log, tanpa tindakan
  net-watchdog version          tampilkan versi
"
);

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("");
    let result: Result<(), Box<dyn std::error::Error>> = match cmd {
        "service" => service::run_dispatcher().map_err(Into::into),
        "install" => install::install(),
        "uninstall" => install::uninstall(),
        "check" => {
            check();
            Ok(())
        }
        "version" | "--version" | "-V" => {
            println!("net-watchdog v{}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        "status" => {
            status::status();
            Ok(())
        }
        // Dipanggil oleh watchdog sendiri untuk menampilkan notifikasi di session pengguna.
        "notify" => match (args.get(1), args.get(2)) {
            (Some(kind), Some(body)) => notify::show(kind, body).map_err(Into::into),
            _ => Err("pemakaian: net-watchdog notify <down|up|unstable> <pesan>".into()),
        },
        "run" => {
            let dry_run = args.iter().any(|a| a == "--dry-run");
            run_console(dry_run)
        }
        _ => {
            print!("{USAGE}");
            return if cmd.is_empty() || cmd == "help" || cmd == "--help" || cmd == "-h" {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(2)
            };
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run_console(dry_run: bool) -> Result<(), Box<dyn std::error::Error>> {
    if !dry_run {
        install::require_admin()?;
    }
    // Mode konsol menulis log ke file yang sama hanya bila bukan dry-run.
    log::init((!dry_run).then(config::log_path), true);
    let file = config::ConfigFile::new(config::config_path());
    // Hentikan dengan Ctrl+C.
    watchdog::run(
        file,
        dry_run,
        watchdog::Signals::default(),
        notify::Origin::Console,
    );
    Ok(())
}

fn check() {
    let cfg = Config::load(&config::config_path());
    let adapters = net::physical_adapters();
    println!("Adapter fisik:");
    if adapters.is_empty() {
        println!("  (tidak ada)");
    }
    for a in &adapters {
        println!("  {a:?}{}", if a.enabled { "" } else { ", dinonaktifkan" });
    }
    let indices: Vec<u32> = adapters
        .iter()
        .filter(|a| a.connected)
        .map(|a| a.index)
        .collect();
    let gws = net::default_gateways(&indices);
    println!(
        "Default gateway: {}",
        if gws.is_empty() {
            "(tidak ada)".into()
        } else {
            gws.iter()
                .map(|g| g.to_string())
                .collect::<Vec<_>>()
                .join(", ")
        }
    );
    let ok = |b: bool| if b { "OK" } else { "gagal" };
    for &g in &gws {
        println!(
            "Gateway {g}: ping {}, ARP {}",
            ok(net::ping(g, cfg.ping_timeout_ms)),
            ok(net::arp_reachable(g))
        );
    }
    if let Some(wlan) = wifi::Wlan::open() {
        for i in wlan.interfaces() {
            println!(
                "Wi-Fi {}: {}",
                i.description,
                i.connected_profile.as_deref().unwrap_or("tidak tersambung")
            );
        }
    }
    for &t in &cfg.ping_targets {
        println!("Ping {t}: {}", ok(net::ping(t, cfg.ping_timeout_ms)));
    }
    let http = net::http_check(
        &cfg.http_host,
        &cfg.http_path,
        &cfg.http_expect,
        std::time::Duration::from_millis(cfg.http_timeout_ms),
    );
    println!("HTTP {}{}: {http:?}", cfg.http_host, cfg.http_path);
    println!("Diagnosis: {:?}", watchdog::probe(&cfg, &adapters));
}

//! `net-watchdog status`: status service dan baris log terakhir (tidak butuh Administrator).

use std::path::Path;

use windows_service::service::{ServiceAccess, ServiceStartType, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

use crate::config::{self, SERVICE_NAME};
use crate::summary;

const TAIL_LINES: usize = 20;
const SUMMARY_DAYS: u32 = 7;

pub fn status() {
    print_service();
    println!("Config  : {}", config::config_path().display());
    let log = config::log_path();
    println!("Log     : {}", log.display());
    println!();
    print_summary(&log);
    println!();
    match tail(&log, TAIL_LINES) {
        Some(lines) if !lines.is_empty() => {
            println!("{TAIL_LINES} baris log terakhir:");
            for l in lines {
                println!("  {l}");
            }
        }
        Some(_) => println!("Log masih kosong."),
        None => println!("Log belum ada atau tidak bisa dibaca."),
    }
}

fn print_service() {
    let svc =
        ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT).and_then(|m| {
            m.open_service(
                SERVICE_NAME,
                ServiceAccess::QUERY_STATUS | ServiceAccess::QUERY_CONFIG,
            )
        });
    let Ok(svc) = svc else {
        println!(
            "Service : tidak terpasang (jalankan `net-watchdog install` sebagai Administrator)"
        );
        return;
    };
    let state = match svc.query_status() {
        Ok(s) => {
            let name = state_name(s.current_state);
            match s.process_id {
                Some(pid) if s.current_state == ServiceState::Running => {
                    format!("{name} (PID {pid})")
                }
                _ => name.to_string(),
            }
        }
        Err(e) => format!("tidak diketahui ({e})"),
    };
    println!("Service : {state}");
    if let Ok(cfg) = svc.query_config() {
        let start = match cfg.start_type {
            ServiceStartType::AutoStart => "otomatis saat boot",
            ServiceStartType::OnDemand => "manual",
            ServiceStartType::Disabled => "dinonaktifkan",
            _ => "lainnya",
        };
        println!("Start   : {start}");
        println!("Perintah: {}", cfg.executable_path.display());
    }
}

fn state_name(s: ServiceState) -> &'static str {
    match s {
        ServiceState::Running => "berjalan",
        ServiceState::Stopped => "berhenti",
        ServiceState::StartPending => "sedang mulai",
        ServiceState::StopPending => "sedang berhenti",
        ServiceState::Paused => "dijeda",
        ServiceState::PausePending => "sedang dijeda",
        ServiceState::ContinuePending => "sedang dilanjutkan",
    }
}

/// Ringkasan dari log lama (hasil rotasi) dan log sekarang, urut dari terlama.
fn print_summary(log: &Path) {
    let read = |p: &Path| std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned());
    let old = read(&log.with_extension("log.old")).unwrap_or_default();
    let Ok(cur) = read(log) else { return };
    let Some(since) = summary::days_before(&crate::log::timestamp(), SUMMARY_DAYS) else {
        return;
    };
    let history = summary::parse(old.lines().chain(cur.lines()), &since);
    summary::print(&history, SUMMARY_DAYS);
}

/// `n` baris terakhir file (log dibatasi 1 MB, jadi cukup dibaca utuh).
fn tail(path: &Path, n: usize) -> Option<Vec<String>> {
    let bytes = std::fs::read(path).ok()?;
    Some(last_lines(&String::from_utf8_lossy(&bytes), n))
}

fn last_lines(text: &str, n: usize) -> Vec<String> {
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(n)..]
        .iter()
        .map(|l| l.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn last_lines_takes_tail() {
        assert_eq!(last_lines("a\nb\n\nc\n", 2), vec!["b", "c"]);
        assert_eq!(last_lines("a\n", 5), vec!["a"]);
        assert!(last_lines("", 3).is_empty());
    }
}

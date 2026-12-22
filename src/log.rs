//! Logger sederhana ke file (dengan rotasi 1 MB) dan, di mode konsol, ke stdout.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use windows_sys::Win32::System::SystemInformation::GetLocalTime;

const MAX_LOG_BYTES: u64 = 1024 * 1024;

struct Logger {
    path: Option<PathBuf>,
    console: bool,
}

static LOGGER: OnceLock<Mutex<Logger>> = OnceLock::new();

pub fn init(path: Option<PathBuf>, console: bool) {
    let _ = LOGGER.set(Mutex::new(Logger { path, console }));
}

/// Waktu lokal `yyyy-MM-dd HH:mm:ss`, selalu dengan titik dua (tidak ikut locale).
pub fn timestamp() -> String {
    // SAFETY: GetLocalTime hanya mengisi struct yang kita berikan.
    let t = unsafe {
        let mut t = std::mem::zeroed();
        GetLocalTime(&mut t);
        t
    };
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

pub fn write(msg: &str) {
    let line = format!("{}  {}", timestamp(), msg);
    let Some(logger) = LOGGER.get() else {
        eprintln!("{line}");
        return;
    };
    let logger = logger.lock().unwrap_or_else(|e| e.into_inner());
    if logger.console {
        println!("{line}");
    }
    let Some(path) = &logger.path else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
    if fs::metadata(path)
        .map(|m| m.len() > MAX_LOG_BYTES)
        .unwrap_or(false)
    {
        let old = path.with_extension("log.old");
        let _ = fs::remove_file(&old);
        let _ = fs::rename(path, &old);
    }
}

#[macro_export]
macro_rules! logln {
    ($($t:tt)*) => { $crate::log::write(&format!($($t)*)) };
}

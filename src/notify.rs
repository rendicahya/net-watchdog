//! Notifikasi Windows saat internet putus/pulih.
//!
//! Service berjalan sebagai SYSTEM di session 0 yang tidak punya desktop, jadi notifikasi
//! ditampilkan oleh proses anak (`net-watchdog notify ...`) yang dijalankan di session
//! pengguna yang sedang login. Proses anak memasang ikon tray sementara dan memunculkan
//! balloon; Windows 10/11 menampilkannya sebagai toast.

use std::os::windows::process::CommandExt;
use std::ptr::{null, null_mut};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::RemoteDesktop::{WTSGetActiveConsoleSessionId, WTSQueryUserToken};
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessAsUserW, PROCESS_INFORMATION,
    STARTUPINFOW,
};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_TIP, NIIF_INFO, NIIF_WARNING, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, IDI_INFORMATION, IDI_WARNING,
    LoadIconW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

use crate::logln;

/// Lama balloon/ikon tray ditampilkan sebelum proses notifikasi keluar.
const SHOW_FOR: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Down,
    Up,
    /// Koneksi putus-sambung berulang kali dalam waktu singkat.
    Unstable,
}

impl Kind {
    fn arg(self) -> &'static str {
        match self {
            Kind::Down => "down",
            Kind::Up => "up",
            Kind::Unstable => "unstable",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Kind::Down => "Internet putus",
            Kind::Up => "Internet kembali",
            Kind::Unstable => "Koneksi tidak stabil",
        }
    }
}

/// Dari mana watchdog berjalan: menentukan cara memunculkan proses notifikasi.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// Service SYSTEM di session 0: proses dijalankan di session pengguna yang aktif.
    Service,
    /// Mode konsol (`run`): sudah di session pengguna.
    Console,
}

/// Memunculkan notifikasi tanpa menunggu (proses anak hidup ±10 dtk sendiri).
pub fn send(origin: Origin, kind: Kind, body: &str) {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            logln!("Notifikasi gagal: {e}");
            return;
        }
    };
    // Tanda kutip dibuang agar argumen baris perintah tidak bisa pecah.
    let body = body.replace('"', "'");
    let result = match origin {
        Origin::Console => std::process::Command::new(&exe)
            .args(["notify", kind.arg(), &body])
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map(drop),
        Origin::Service => {
            let cmdline = format!("\"{}\" notify {} \"{body}\"", exe.display(), kind.arg());
            spawn_in_user_session(&exe.to_string_lossy(), &cmdline)
        }
    };
    if let Err(e) = result {
        logln!("Notifikasi gagal: {e}");
    }
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn spawn_in_user_session(exe: &str, cmdline: &str) -> std::io::Result<()> {
    unsafe {
        let session = WTSGetActiveConsoleSessionId();
        if session == u32::MAX {
            return Ok(()); // tidak ada session konsol (mis. sedang berpindah user)
        }
        let mut token: HANDLE = null_mut();
        if WTSQueryUserToken(session, &mut token) == 0 {
            // Biasanya karena belum ada yang login: tidak ada yang perlu diberi tahu.
            return Ok(());
        }
        let mut env = null_mut();
        let have_env = CreateEnvironmentBlock(&mut env, token, 0) != 0;

        let exe_w = wide(exe);
        let mut cmd_w = wide(cmdline);
        let mut desktop = wide("winsta0\\default");
        let si = STARTUPINFOW {
            cb: size_of::<STARTUPINFOW>() as u32,
            lpDesktop: desktop.as_mut_ptr(),
            ..Default::default()
        };
        let mut pi = PROCESS_INFORMATION::default();
        let ok = CreateProcessAsUserW(
            token,
            exe_w.as_ptr(),
            cmd_w.as_mut_ptr(),
            null(),
            null(),
            0,
            CREATE_NO_WINDOW
                | if have_env {
                    CREATE_UNICODE_ENVIRONMENT
                } else {
                    0
                },
            if have_env { env } else { null() },
            null(),
            &si,
            &mut pi,
        ) != 0;
        let err = std::io::Error::last_os_error();
        if have_env {
            DestroyEnvironmentBlock(env);
        }
        CloseHandle(token);
        if !ok {
            return Err(err);
        }
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        Ok(())
    }
}

fn copy_into<const N: usize>(dst: &mut [u16; N], s: &str) {
    for (d, c) in dst.iter_mut().zip(s.encode_utf16().take(N - 1)) {
        *d = c;
    }
}

/// Dijalankan oleh `net-watchdog notify <down|up|unstable> <pesan>` di session pengguna.
pub fn show(kind_arg: &str, body: &str) -> Result<(), String> {
    let kind = match kind_arg {
        "down" => Kind::Down,
        "up" => Kind::Up,
        "unstable" => Kind::Unstable,
        _ => return Err(format!("jenis notifikasi tidak dikenal: {kind_arg}")),
    };
    unsafe {
        let class = wide("STATIC");
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            null(),
            0,
            0,
            0,
            0,
            0,
            HWND_MESSAGE,
            null_mut(),
            null_mut(),
            null(),
        );
        if hwnd.is_null() {
            return Err(format!(
                "CreateWindowEx gagal: {}",
                std::io::Error::last_os_error()
            ));
        }
        let (icon, flags) = match kind {
            Kind::Down | Kind::Unstable => (IDI_WARNING, NIIF_WARNING),
            Kind::Up => (IDI_INFORMATION, NIIF_INFO),
        };
        let mut nid = NOTIFYICONDATAW {
            cbSize: size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_ICON | NIF_TIP | NIF_INFO,
            hIcon: LoadIconW(null_mut(), icon),
            dwInfoFlags: flags,
            ..Default::default()
        };
        copy_into(&mut nid.szTip, "NetWatchdog");
        copy_into(&mut nid.szInfoTitle, kind.title());
        copy_into(&mut nid.szInfo, body);
        if Shell_NotifyIconW(NIM_ADD, &nid) == 0 {
            DestroyWindow(hwnd);
            return Err("Shell_NotifyIcon gagal (Explorer belum berjalan?)".into());
        }
        let start = Instant::now();
        let mut msg = MSG::default();
        while start.elapsed() < SHOW_FOR {
            while PeekMessageW(&mut msg, null_mut(), 0, 0, PM_REMOVE) != 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        Shell_NotifyIconW(NIM_DELETE, &nid);
        DestroyWindow(hwnd);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_into_truncates_and_keeps_nul() {
        let mut buf = [0u16; 4];
        copy_into(&mut buf, "abcdef");
        assert_eq!(buf, [b'a' as u16, b'b' as u16, b'c' as u16, 0]);
    }
}

//! Instal / uninstal sebagai Windows Service.

use std::ffi::OsString;
use std::path::Path;
use std::time::{Duration, Instant};

use windows_service::service::{
    ServiceAccess, ServiceAction, ServiceActionType, ServiceErrorControl, ServiceFailureActions,
    ServiceFailureResetPeriod, ServiceInfo, ServiceStartType, ServiceState, ServiceType,
};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_sys::Win32::UI::Shell::IsUserAnAdmin;

use crate::config::{self, SERVICE_NAME};
use crate::recover::{netsh_quote, run_quiet};
use crate::wifi::Wlan;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

const LEGACY_TASK: &str = "NetWatchdog";

pub fn require_admin() -> Res<()> {
    // SAFETY: fungsi tanpa parameter.
    if unsafe { IsUserAnAdmin() } == 0 {
        return Err("perintah ini harus dijalankan sebagai Administrator".into());
    }
    Ok(())
}

fn service_access() -> ServiceAccess {
    ServiceAccess::QUERY_STATUS
        | ServiceAccess::START
        | ServiceAccess::STOP
        | ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::DELETE
}

fn wait_for_state(svc: &windows_service::service::Service, state: ServiceState) -> Res<()> {
    let deadline = Instant::now() + Duration::from_secs(60);
    while svc.query_status()?.current_state != state {
        if Instant::now() > deadline {
            return Err(format!("service tidak mencapai status {state:?} dalam 60 detik").into());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(())
}

fn stop_if_running(svc: &windows_service::service::Service) -> Res<()> {
    if svc.query_status()?.current_state != ServiceState::Stopped {
        println!("Menghentikan service yang berjalan...");
        let _ = svc.stop();
        wait_for_state(svc, ServiceState::Stopped)?;
    }
    Ok(())
}

const VERSION: &str = env!("CARGO_PKG_VERSION");

pub fn install() -> Res<()> {
    require_admin()?;
    println!("Memasang net-watchdog v{VERSION}");

    // 1. Hapus scheduled task versi PowerShell bila ada.
    if run_quiet("schtasks", &format!("/Query /TN {LEGACY_TASK}")) {
        run_quiet("schtasks", &format!("/End /TN {LEGACY_TASK}"));
        if run_quiet("schtasks", &format!("/Delete /TN {LEGACY_TASK} /F")) {
            println!("Scheduled task lama '{LEGACY_TASK}' (versi PowerShell) dihapus.");
        }
    }

    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )?;
    let existing = manager.open_service(SERVICE_NAME, service_access()).ok();
    if let Some(svc) = &existing {
        stop_if_running(svc)?;
    }

    // 2. Salin exe ke Program Files (hanya bisa ditulis Administrator).
    let src = std::env::current_exe()?;
    let dir = config::install_dir();
    let dst = dir.join("net-watchdog.exe");
    std::fs::create_dir_all(&dir)?;
    if !same_file(&src, &dst) {
        std::fs::copy(&src, &dst)?;
    }
    println!("Program : {}", dst.display());

    // 3. Folder data hanya bisa ditulis SYSTEM & Administrators (service membacanya sebagai SYSTEM),
    //    lalu config default.
    std::fs::create_dir_all(config::data_dir())?;
    secure_data_dir(&config::data_dir())?;
    let cfg_path = config::config_path();
    if !cfg_path.exists() {
        std::fs::write(&cfg_path, config::DEFAULT_CONFIG_TOML)?;
        println!("Config  : {} (baru)", cfg_path.display());
    } else {
        let note = match std::fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|t| config::upgrade(&t))
        {
            Some((text, added)) => {
                std::fs::write(&cfg_path, text)?;
                if added.is_empty() {
                    " (komentar diperbarui)".to_string()
                } else {
                    format!(
                        " (opsi baru ditambahkan sebagai komentar: {})",
                        added.join(", ")
                    )
                }
            }
            None => String::new(),
        };
        println!("Config  : {}{note}", cfg_path.display());
    }
    println!("Log     : {}", config::log_path().display());

    // 4. Daftarkan / perbarui service.
    let info = ServiceInfo {
        name: OsString::from(SERVICE_NAME),
        display_name: OsString::from("Net Watchdog"),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: dst,
        launch_arguments: vec![OsString::from("service")],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let svc = match existing {
        Some(svc) => {
            svc.change_config(&info)?;
            svc
        }
        None => manager.create_service(&info, service_access())?,
    };
    svc.set_description(format!(
        "Memantau koneksi internet dan memulihkannya otomatis (renew DHCP, restart adapter, reconnect Wi-Fi). Versi {VERSION}."
    ))?;
    svc.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 3600)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(10),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(30),
            },
            ServiceAction {
                action_type: ServiceActionType::Restart,
                delay: Duration::from_secs(60),
            },
        ]),
    })?;
    svc.set_failure_actions_on_non_crash_failures(true)?;

    // 5. Pengaturan sistem pendukung (sekali saja).
    tune_system();

    svc.start::<&str>(&[])?;
    wait_for_state(&svc, ServiceState::Running)?;
    println!("Service '{SERVICE_NAME}' v{VERSION} terpasang dan berjalan.");
    Ok(())
}

/// Secara default user biasa boleh membuat file di subfolder `%ProgramData%`. Karena service
/// (SYSTEM) membaca `config.toml` dan `pending-enable.txt` dari sini, akses tulis dibatasi ke
/// SYSTEM & Administrators; Users hanya baca (agar log tetap bisa dibaca).
/// SID dipakai, bukan nama grup, supaya tidak bergantung bahasa Windows.
fn secure_data_dir(dir: &Path) -> Res<()> {
    const SYSTEM: &str = "*S-1-5-18";
    const ADMINS: &str = "*S-1-5-32-544";
    const USERS: &str = "*S-1-5-32-545";
    let d = dir.display();
    let steps = [
        // Pemilik file yang mungkin sudah dibuat user lain diambil alih.
        format!("\"{d}\" /setowner {ADMINS} /T /C /Q"),
        // Isi folder kembali mewarisi izin folder (hapus ACE eksplisit).
        format!("\"{d}\\*\" /reset /T /C /Q"),
        format!(
            "\"{d}\" /inheritance:r /grant:r {SYSTEM}:(OI)(CI)F {ADMINS}:(OI)(CI)F {USERS}:(OI)(CI)RX /Q"
        ),
    ];
    for (i, args) in steps.iter().enumerate() {
        // Langkah /reset gagal bila folder masih kosong; itu wajar.
        if !run_quiet("icacls", args) && i != 1 {
            return Err(format!("gagal mengatur izin folder {d} (icacls {args})").into());
        }
    }
    println!("Izin    : {d} hanya bisa ditulis SYSTEM & Administrators");
    Ok(())
}

/// Matikan hemat daya adapter & set semua profil Wi-Fi ke auto-connect.
fn tune_system() {
    // Belum ada API publik yang sederhana untuk ini; cmdlet bawaan Windows PowerShell dipakai sekali saat instal.
    let ok = run_quiet(
        "powershell.exe",
        "-NoProfile -NonInteractive -Command \"Get-NetAdapter -Physical | Disable-NetAdapterPowerManagement -NoRestart -ErrorAction SilentlyContinue\"",
    );
    println!(
        "Hemat daya adapter dimatikan: {}",
        if ok {
            "OK (berlaku setelah adapter/PC restart)"
        } else {
            "gagal (diabaikan)"
        }
    );

    let Some(wlan) = Wlan::open() else { return };
    let mut count = 0;
    for i in wlan.interfaces() {
        for p in wlan.profiles(&i.guid) {
            if let Some(name) = netsh_quote(&p)
                && run_quiet(
                    "netsh",
                    &format!("wlan set profileparameter name={name} connectionmode=auto"),
                )
            {
                count += 1;
            }
        }
    }
    if count > 0 {
        println!("Profil Wi-Fi diset auto-connect: {count}");
    }
}

pub fn uninstall() -> Res<()> {
    require_admin()?;
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    match manager.open_service(SERVICE_NAME, service_access()) {
        Ok(svc) => {
            stop_if_running(&svc)?;
            svc.delete()?;
            println!("Service '{SERVICE_NAME}' dihapus.");
        }
        Err(_) => println!("Service '{SERVICE_NAME}' tidak terpasang."),
    }
    let exe = config::install_dir().join("net-watchdog.exe");
    let me = std::env::current_exe()?;
    if exe.exists() && !same_file(&me, &exe) {
        std::fs::remove_file(&exe)?;
        let _ = std::fs::remove_dir(config::install_dir());
        println!("Program dihapus dari {}", config::install_dir().display());
    } else if exe.exists() {
        println!(
            "Hapus manual folder {} setelah program ini selesai.",
            config::install_dir().display()
        );
    }
    println!("Config & log dibiarkan di {}", config::data_dir().display());
    Ok(())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

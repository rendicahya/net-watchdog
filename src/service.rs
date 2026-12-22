//! Integrasi Windows Service (dijalankan SCM dengan argumen `service`).

use std::ffi::OsString;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use windows_service::service::{
    ServiceControl, ServiceControlAccept, ServiceExitCode, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{
    self, ServiceControlHandlerResult, ServiceStatusHandle,
};
use windows_service::{define_windows_service, service_dispatcher};

use crate::config::{self, ConfigFile, SERVICE_NAME};
use crate::logln;
use crate::notify::Origin;
use crate::watchdog::{self, Signals, Wake};

define_windows_service!(ffi_service_main, service_main);

pub fn run_dispatcher() -> windows_service::Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
}

fn status(state: ServiceState, accept: ServiceControlAccept) -> ServiceStatus {
    ServiceStatus {
        service_type: ServiceType::OWN_PROCESS,
        current_state: state,
        controls_accepted: accept,
        exit_code: ServiceExitCode::Win32(0),
        checkpoint: 0,
        wait_hint: Duration::from_secs(if state == ServiceState::StopPending {
            60
        } else {
            0
        }),
        process_id: None,
    }
}

fn service_main(_args: Vec<OsString>) {
    crate::log::init(Some(config::log_path()), false);
    let signals = Signals::default();
    let tx = signals.sender();
    // Handler perlu handle status untuk segera melapor StopPending: restart adapter yang sedang
    // berjalan tidak diinterupsi (bisa ~20 dtk), dan tanpa laporan ini SCM menganggap service hang.
    let status_handle: Arc<OnceLock<ServiceStatusHandle>> = Arc::default();
    let handler_status = Arc::clone(&status_handle);
    let handler = move |control| match control {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            if let Some(h) = handler_status.get() {
                let _ = h.set_service_status(status(
                    ServiceState::StopPending,
                    ServiceControlAccept::empty(),
                ));
            }
            let _ = tx.send(Wake::Stop);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let handle = match service_control_handler::register(SERVICE_NAME, handler) {
        Ok(h) => h,
        Err(e) => {
            logln!("Gagal mendaftar ke Service Control Manager: {e}");
            return;
        }
    };
    let _ = status_handle.set(handle);
    let _ = handle.set_service_status(status(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
    ));

    let file = ConfigFile::new(config::config_path());
    watchdog::run(file, false, signals, Origin::Service);

    let _ = handle.set_service_status(status(ServiceState::Stopped, ServiceControlAccept::empty()));
}

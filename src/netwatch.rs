//! Langganan notifikasi perubahan jaringan dari Windows (adapter naik/turun, alamat IP
//! berubah), agar watchdog bisa langsung mengecek tanpa menunggu interval berikutnya.

use std::ffi::c_void;
use std::sync::mpsc::Sender;

use windows_sys::Win32::Foundation::{HANDLE, NO_ERROR};
use windows_sys::Win32::NetworkManagement::IpHelper::{
    CancelMibChangeNotify2, MIB_IPINTERFACE_ROW, MIB_NOTIFICATION_TYPE, MIB_UNICASTIPADDRESS_ROW,
    NotifyIpInterfaceChange, NotifyUnicastIpAddressChange,
};
use windows_sys::Win32::Networking::WinSock::AF_UNSPEC;

use crate::logln;
use crate::watchdog::Wake;

/// Selama nilai ini hidup, setiap perubahan jaringan mengirim `Wake::NetChange`.
pub struct NetWatch {
    handles: Vec<HANDLE>,
    // Ditunjuk oleh callback; harus hidup lebih lama dari semua langganan.
    _ctx: Box<Sender<Wake>>,
}

unsafe extern "system" fn on_interface(
    ctx: *const c_void,
    _: *const MIB_IPINTERFACE_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    // SAFETY: ctx adalah Box<Sender<Wake>> milik NetWatch yang masih hidup; Sender bersifat Sync.
    let _ = unsafe { &*(ctx as *const Sender<Wake>) }.send(Wake::NetChange);
}

unsafe extern "system" fn on_address(
    ctx: *const c_void,
    _: *const MIB_UNICASTIPADDRESS_ROW,
    _: MIB_NOTIFICATION_TYPE,
) {
    // SAFETY: sama seperti on_interface.
    let _ = unsafe { &*(ctx as *const Sender<Wake>) }.send(Wake::NetChange);
}

pub fn watch(tx: Sender<Wake>) -> NetWatch {
    let ctx = Box::new(tx);
    let p = &*ctx as *const Sender<Wake> as *const c_void;
    let mut handles = Vec::new();
    let mut h: HANDLE = std::ptr::null_mut();
    // SAFETY: callback dan ctx valid sampai CancelMibChangeNotify2 di Drop.
    let rc = unsafe { NotifyIpInterfaceChange(AF_UNSPEC, Some(on_interface), p, 0, &mut h) };
    if rc == NO_ERROR {
        handles.push(h);
    } else {
        logln!("Tidak bisa memantau perubahan adapter (kode {rc}); hanya cek berkala");
    }
    let mut h: HANDLE = std::ptr::null_mut();
    // SAFETY: sama seperti di atas.
    let rc = unsafe { NotifyUnicastIpAddressChange(AF_UNSPEC, Some(on_address), p, 0, &mut h) };
    if rc == NO_ERROR {
        handles.push(h);
    } else {
        logln!("Tidak bisa memantau perubahan alamat IP (kode {rc}); hanya cek berkala");
    }
    NetWatch { handles, _ctx: ctx }
}

impl Drop for NetWatch {
    fn drop(&mut self) {
        for &h in &self.handles {
            // Menunggu callback yang sedang berjalan selesai, jadi ctx aman dibebaskan sesudahnya.
            // SAFETY: handle berasal dari Notify*Change yang berhasil.
            unsafe { CancelMibChangeNotify2(h) };
        }
    }
}

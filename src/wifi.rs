//! Native Wi-Fi API (wlanapi): status koneksi, daftar profil, dan connect ke profil.

use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::NetworkManagement::WiFi::{
    WLAN_CONNECTION_ATTRIBUTES, WLAN_CONNECTION_PARAMETERS, WLAN_INTERFACE_INFO_LIST,
    WLAN_PROFILE_INFO_LIST, WlanCloseHandle, WlanConnect, WlanEnumInterfaces, WlanFreeMemory,
    WlanGetProfileList, WlanOpenHandle, WlanQueryInterface, dot11_BSS_type_any,
    wlan_connection_mode_profile, wlan_interface_state_connected,
    wlan_intf_opcode_current_connection,
};
use windows_sys::core::GUID;

use crate::net::wide_to_string;

pub struct WifiInterface {
    pub guid: GUID,
    pub description: String,
    /// Nama profil yang sedang tersambung, bila ada.
    pub connected_profile: Option<String>,
}

pub struct Wlan(HANDLE);

impl Wlan {
    /// `None` bila layanan WLAN AutoConfig tidak berjalan / tidak ada Wi-Fi.
    pub fn open() -> Option<Self> {
        let mut version = 0u32;
        let mut h: HANDLE = std::ptr::null_mut();
        // SAFETY: parameter keluaran valid; handle ditutup di Drop.
        let rc = unsafe { WlanOpenHandle(2, std::ptr::null(), &mut version, &mut h) };
        (rc == 0).then_some(Wlan(h))
    }

    pub fn interfaces(&self) -> Vec<WifiInterface> {
        let mut out = Vec::new();
        let mut list: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: memori dari wlanapi dibebaskan dengan WlanFreeMemory.
        unsafe {
            if WlanEnumInterfaces(self.0, std::ptr::null(), &mut list) != 0 || list.is_null() {
                return out;
            }
            let items = std::slice::from_raw_parts(
                (*list).InterfaceInfo.as_ptr(),
                (*list).dwNumberOfItems as usize,
            );
            for i in items {
                let connected_profile = if i.isState == wlan_interface_state_connected {
                    self.current_profile(&i.InterfaceGuid)
                } else {
                    None
                };
                out.push(WifiInterface {
                    guid: i.InterfaceGuid,
                    description: wide_to_string(&i.strInterfaceDescription),
                    connected_profile,
                });
            }
            WlanFreeMemory(list as *const _);
        }
        out
    }

    fn current_profile(&self, guid: &GUID) -> Option<String> {
        let mut size = 0u32;
        let mut data: *mut core::ffi::c_void = std::ptr::null_mut();
        // SAFETY: lihat di atas.
        unsafe {
            let rc = WlanQueryInterface(
                self.0,
                guid,
                wlan_intf_opcode_current_connection,
                std::ptr::null(),
                &mut size,
                &mut data,
                std::ptr::null_mut(),
            );
            if rc != 0 || data.is_null() {
                return None;
            }
            let attrs = &*(data as *const WLAN_CONNECTION_ATTRIBUTES);
            let name = wide_to_string(&attrs.strProfileName);
            WlanFreeMemory(data);
            (!name.is_empty()).then_some(name)
        }
    }

    /// Profil tersimpan untuk interface ini, urut sesuai prioritas Windows.
    pub fn profiles(&self, guid: &GUID) -> Vec<String> {
        let mut out = Vec::new();
        let mut list: *mut WLAN_PROFILE_INFO_LIST = std::ptr::null_mut();
        // SAFETY: lihat di atas.
        unsafe {
            if WlanGetProfileList(self.0, guid, std::ptr::null(), &mut list) != 0 || list.is_null()
            {
                return out;
            }
            let items = std::slice::from_raw_parts(
                (*list).ProfileInfo.as_ptr(),
                (*list).dwNumberOfItems as usize,
            );
            out.extend(items.iter().map(|p| wide_to_string(&p.strProfileName)));
            WlanFreeMemory(list as *const _);
        }
        out
    }

    /// Minta Windows menyambung ke profil (asinkron; hasilnya terlihat di cek berikutnya).
    pub fn connect(&self, guid: &GUID, profile: &str) -> Result<(), u32> {
        let wide: Vec<u16> = profile.encode_utf16().chain(Some(0)).collect();
        let params = WLAN_CONNECTION_PARAMETERS {
            wlanConnectionMode: wlan_connection_mode_profile,
            strProfile: wide.as_ptr(),
            pDot11Ssid: std::ptr::null_mut(),
            pDesiredBssidList: std::ptr::null_mut(),
            dot11BssType: dot11_BSS_type_any,
            dwFlags: 0,
        };
        // SAFETY: `wide` hidup sampai panggilan selesai.
        let rc = unsafe { WlanConnect(self.0, guid, &params, std::ptr::null()) };
        if rc == 0 { Ok(()) } else { Err(rc) }
    }
}

impl Drop for Wlan {
    fn drop(&mut self) {
        // SAFETY: handle berasal dari WlanOpenHandle.
        unsafe {
            WlanCloseHandle(self.0, std::ptr::null());
        }
    }
}

pub fn guid_key(g: &GUID) -> u128 {
    let mut b = [0u8; 16];
    b[..4].copy_from_slice(&g.data1.to_le_bytes());
    b[4..6].copy_from_slice(&g.data2.to_le_bytes());
    b[6..8].copy_from_slice(&g.data3.to_le_bytes());
    b[8..].copy_from_slice(&g.data4);
    u128::from_le_bytes(b)
}

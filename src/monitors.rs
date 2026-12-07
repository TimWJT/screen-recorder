//! Enumerate connected Windows monitors for `ddagrab` / display selection.
//!
//! `ddagrab` captures DXGI output `output_idx` of one GPU (adapter). On laptops with two GPUs
//! (e.g. Intel + NVIDIA) each screen belongs to one adapter, so we record both indices per
//! monitor straight from DXGI instead of guessing from a sorted GDI list.

use std::mem::size_of;

use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};

const MONITORINFOF_PRIMARY: u32 = 1;
pub const VENDOR_INTEL: u32 = 0x8086;

#[derive(Debug, Clone)]
pub struct MonitorInfo {
    /// Position in the UI list (Display 1, 2, ...).
    pub index: usize,
    /// DXGI adapter (GPU) that owns this screen.
    pub adapter_idx: u32,
    /// DXGI output index on that adapter (`ddagrab=output_idx=`).
    pub output_idx: u32,
    /// PCI vendor of that GPU (0x8086 Intel, 0x10DE NVIDIA, 0x1002 AMD; 0 = unknown).
    pub vendor_id: u32,
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub primary: bool,
}

impl MonitorInfo {
    pub fn label(&self) -> String {
        if self.primary {
            format!("Display {} ({}x{}, Primary)", self.index + 1, self.width, self.height)
        } else {
            format!("Display {} ({}x{})", self.index + 1, self.width, self.height)
        }
    }

    pub fn fallback() -> Self {
        MonitorInfo {
            index: 0,
            adapter_idx: 0,
            output_idx: 0,
            vendor_id: 0,
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            primary: true,
        }
    }
}

pub fn enumerate_monitors() -> Vec<MonitorInfo> {
    let mut list = enumerate_dxgi();
    if list.is_empty() {
        list = enumerate_gdi();
    }

    // Primary first so Display 1 is the main screen; capture indices stay as DXGI reported them.
    list.sort_by_key(|m| (!m.primary, m.x, m.y));
    for (i, m) in list.iter_mut().enumerate() {
        m.index = i;
    }
    if list.is_empty() {
        list.push(MonitorInfo::fallback());
    }
    list
}

fn enumerate_dxgi() -> Vec<MonitorInfo> {
    let mut list = Vec::new();
    unsafe {
        let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() else {
            return list;
        };
        let mut a = 0u32;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let vendor_id = adapter.GetDesc1().map(|d| d.VendorId).unwrap_or(0);
            let mut o = 0u32;
            while let Ok(output) = adapter.EnumOutputs(o) {
                if let Ok(desc) = output.GetDesc() {
                    if desc.AttachedToDesktop.as_bool() {
                        let r = desc.DesktopCoordinates;
                        list.push(MonitorInfo {
                            index: 0,
                            adapter_idx: a,
                            output_idx: o,
                            vendor_id,
                            x: r.left,
                            y: r.top,
                            width: (r.right - r.left).max(1),
                            height: (r.bottom - r.top).max(1),
                            primary: is_primary(desc.Monitor),
                        });
                    }
                }
                o += 1;
            }
            a += 1;
        }
    }
    list
}

unsafe fn is_primary(hmon: HMONITOR) -> bool {
    let mut mi = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    GetMonitorInfoW(hmon, &mut mi).as_bool() && (mi.dwFlags & MONITORINFOF_PRIMARY) != 0
}

/// Fallback when DXGI enumeration fails: GDI order, assumed to be adapter 0.
fn enumerate_gdi() -> Vec<MonitorInfo> {
    let mut list: Vec<MonitorInfo> = Vec::new();
    unsafe extern "system" fn callback(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let out = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
            let r = info.monitorInfo.rcMonitor;
            let idx = out.len() as u32;
            out.push(MonitorInfo {
                index: 0,
                adapter_idx: 0,
                output_idx: idx,
                vendor_id: 0,
                x: r.left,
                y: r.top,
                width: (r.right - r.left).max(1),
                height: (r.bottom - r.top).max(1),
                primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            });
        }
        BOOL(1)
    }

    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(callback),
            LPARAM(&mut list as *mut Vec<MonitorInfo> as isize),
        );
    }
    list
}

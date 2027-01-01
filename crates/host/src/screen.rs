//! The primary monitor, which the guest's single output mirrors.

use anyhow::{Context, Result};
use sameframe_protocol::Screen;
use windows::Win32::Foundation::POINT;
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplaySettingsW, GetMonitorInfoW,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MONITORINFOEXW, MonitorFromPoint,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::core::PCWSTR;

pub fn primary() -> Result<Screen> {
    // SAFETY: plain queries; the structures carry their own size.
    unsafe {
        let monitor = MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        GetMonitorInfoW(monitor, std::ptr::from_mut(&mut info).cast::<MONITORINFO>())
            .ok()
            .context("no primary monitor")?;
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        EnumDisplaySettingsW(
            PCWSTR(info.szDevice.as_ptr()),
            ENUM_CURRENT_SETTINGS,
            &mut mode,
        )
        .ok()
        .context("no display mode")?;
        let (mut dpi_x, mut dpi_y) = (0, 0);
        GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y)?;
        let area = info.monitorInfo.rcMonitor;
        Ok(Screen {
            width: area.right - area.left,
            height: area.bottom - area.top,
            scale: f64::from(dpi_x) / 96.0,
            // 0 and 1 mean "the hardware default".
            refresh_mhz: match mode.dmDisplayFrequency {
                0 | 1 => 60_000,
                hz => hz as i32 * 1000,
            },
        })
    }
}

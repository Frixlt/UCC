// SPDX-License-Identifier: GPL-3.0-or-later
//! Sole handwritten FFI boundary. No graphics device or swapchain.
#![allow(unsafe_code)]
use windows_sys::Win32::{
    Graphics::Dwm::{
        DwmExtendFrameIntoClientArea, DwmIsCompositionEnabled, DwmSetWindowAttribute, DWMSBT_NONE,
        DWMSBT_TRANSIENTWINDOW, DWMWA_SYSTEMBACKDROP_TYPE,
    },
    UI::{
        Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
        Controls::MARGINS,
        WindowsAndMessaging::{SystemParametersInfoW, SPI_GETHIGHCONTRAST},
    },
};
use winit::{
    raw_window_handle::{HasWindowHandle, RawWindowHandle},
    window::Window,
};

pub fn backdrop(window: &Window, requested: bool) -> bool {
    let Ok(handle) = window.window_handle() else {
        return false;
    };
    let RawWindowHandle::Win32(h) = handle.as_raw() else {
        return false;
    };
    let hwnd = h.hwnd.get() as *mut std::ffi::c_void;
    let mut enabled = 0;
    let mut hc = HIGHCONTRASTW {
        cbSize: size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: hwnd is borrowed from the live window on its event thread.
    // The out parameters are local, correctly sized, and valid for each synchronous call.
    let supported = unsafe {
        DwmIsCompositionEnabled(&mut enabled) >= 0
            && enabled != 0
            && SystemParametersInfoW(SPI_GETHIGHCONTRAST, hc.cbSize, (&raw mut hc).cast(), 0) != 0
            && hc.dwFlags & HCF_HIGHCONTRASTON == 0
    };
    let glass = requested && supported;
    let material = if glass {
        DWMSBT_TRANSIENTWINDOW
    } else {
        DWMSBT_NONE
    };
    let margins = MARGINS {
        cxLeftWidth: if glass { -1 } else { 0 },
        ..Default::default()
    };
    // SAFETY: DWM reads a 32-bit backdrop type and the stack-owned margins;
    // neither pointer is retained. The HWND remains borrowed throughout.
    let applied = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            (&raw const material).cast(),
            size_of_val(&material) as u32,
        ) >= 0
            && DwmExtendFrameIntoClientArea(hwnd, &margins) >= 0
    };
    applied && glass
}

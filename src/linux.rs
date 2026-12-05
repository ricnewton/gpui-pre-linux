mod dispatcher;
mod display_connection;
mod headless;
mod keyboard;
mod platform;
mod system_notifications;
#[cfg(any(feature = "wayland", feature = "x11"))]
mod text_system;
pub(crate) mod verified_clipboard;
#[cfg(feature = "wayland")]
mod wayland;
#[cfg(feature = "x11")]
mod x11;

#[cfg(any(feature = "wayland", feature = "x11"))]
mod xdg_desktop_portal;

pub use dispatcher::*;
pub(crate) use display_connection::{Backend, DisplayConnection, select_backend};
pub(crate) use headless::*;
pub(crate) use keyboard::*;
pub(crate) use platform::*;
#[cfg(any(feature = "wayland", feature = "x11"))]
pub(crate) use text_system::*;
#[cfg(feature = "wayland")]
pub(crate) use wayland::*;
#[cfg(feature = "x11")]
pub(crate) use x11::*;

use std::rc::Rc;

use gpui::WindowingModes;

/// Validated startup ceiling for Linux background workers. Does not resize other pools.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackgroundThreadLimit(usize);
impl BackgroundThreadLimit {
    pub fn new(threads: usize) -> Result<Self, &'static str> {
        if threads < 2 {
            return Err("Linux background worker ceiling must be at least two");
        }
        Ok(Self(threads))
    }
    pub(crate) fn get(self) -> usize {
        self.0
    }
}

/// Returns the default platform implementation for the current OS.
///
/// A windowed platform connects to the display server the process environment names, or starts
/// headless when it names none, and can switch between those modes later. A headless platform
/// stays headless.
pub fn current_platform(headless: bool) -> Rc<dyn gpui::Platform> {
    if headless || std::env::var_os("ZED_HEADLESS").is_some() {
        linux_platform(WindowingModes::HEADLESS)
    } else {
        linux_platform(WindowingModes::all())
    }
}

/// Returns a platform that may switch among `allowed_modes`.
///
/// It starts windowed in the process's own environment, or headless if that names no allowed
/// display server. Set another initial mode with [`gpui::Application::with_windowing`].
pub fn linux_platform(allowed_modes: WindowingModes) -> Rc<dyn gpui::Platform> {
    Rc::new(LinuxPlatform::new(allowed_modes))
}

/// Creates the normal Linux platform with opt-in verified artwork clipboard transport.
pub fn linux_platform_with_verified_clipboard(
    allowed_modes: WindowingModes,
) -> (
    Rc<dyn gpui::Platform>,
    verified_clipboard::VerifiedClipboardHandle,
) {
    let platform = Rc::new(LinuxPlatform::new(allowed_modes));
    let handle = verified_clipboard::VerifiedClipboardHandle {
        platform: Rc::downgrade(&platform),
    };
    (platform, handle)
}

/// Opt-in worker ceiling; the ordinary application factories preserve default sizing.
/// Blocking jobs still occupy workers, so callers must qualify their task workload.
pub fn linux_platform_with_verified_clipboard_and_background_limit(
    allowed_modes: WindowingModes,
    limit: BackgroundThreadLimit,
) -> (
    Rc<dyn gpui::Platform>,
    verified_clipboard::VerifiedClipboardHandle,
) {
    let platform = Rc::new(LinuxPlatform::new_with_background_limit(
        allowed_modes,
        Some(limit),
    ));
    let handle = verified_clipboard::VerifiedClipboardHandle {
        platform: Rc::downgrade(&platform),
    };
    (platform, handle)
}

#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

pub use linux::verified_clipboard::{
    ClipboardPublication, MAX_VERIFIED_CLIPBOARD_BYTES, MAX_VERIFIED_CLIPBOARD_TIME,
    VerifiedClipboardError, VerifiedClipboardHandle,
};
pub use linux::{
    BackgroundThreadLimit, current_platform, linux_platform,
    linux_platform_with_verified_clipboard,
    linux_platform_with_verified_clipboard_and_background_limit,
};

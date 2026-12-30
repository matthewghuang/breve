//! Screen Recording permission checks.
//!
//! macOS gates all screen capture APIs behind TCC. The permission is granted
//! per responsible application (for example Terminal or the Breve app bundle)
//! and the process must be restarted after granting it.

use anyhow::{bail, Result};
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};

pub fn has_screen_recording_access() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Ensure Screen Recording access, showing the system prompt once if needed.
///
/// Returns an actionable error when access is still missing. The caller should
/// run the app again after the user grants access and macOS restarts the app.
pub fn ensure_screen_recording_access() -> Result<()> {
    if has_screen_recording_access() {
        return Ok(());
    }

    // Shows the system prompt when possible. This returns false immediately if
    // the user has already denied access; they must enable it in Settings.
    let _ = CGRequestScreenCaptureAccess();
    if has_screen_recording_access() {
        return Ok(());
    }

    bail!(
        "Screen Recording permission is required.\n\
         Open System Settings → Privacy & Security → Screen Recording, enable the app you \
         launched breve from (Terminal/iTerm or Breve), then run breve again.\n\
         If you just granted permission, quit and reopen the app first."
    );
}

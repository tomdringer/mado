// Cross-platform text clipboard.
//
// macOS keeps the pbcopy/pbpaste path Mado has always used.
//
// Linux, Wayland session: copy with wl-copy and paste with wl-paste. arboard
// is built without Wayland support, so on its own it only writes the
// XWayland (X11) clipboard, which Wayland apps — and wl-paste — never see.
//
// Linux, X11 (or no wl-copy): arboard. The process that set the clipboard
// must stay alive to serve it, so the copy side holds one long-lived
// arboard::Clipboard per thread instead of dropping it.

#[cfg(target_os = "macos")]
pub fn set_text(text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    if let Ok(mut child) = Command::new("pbcopy").stdin(Stdio::piped()).spawn() {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
}

#[cfg(target_os = "macos")]
pub fn get_text() -> Option<Vec<u8>> {
    std::process::Command::new("pbpaste").output().ok().map(|o| o.stdout)
}

/// True in a Wayland session, where copies must go through wl-copy.
#[cfg(not(target_os = "macos"))]
fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").map_or(false, |v| !v.is_empty())
}

/// Copy with wl-copy. It forks a background process that serves the
/// clipboard, so the parent exits as soon as it has read stdin.
#[cfg(not(target_os = "macos"))]
fn wl_copy(text: &str) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let Ok(mut child) = Command::new("wl-copy")
        .stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null())
        .spawn() else { return false };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(text.as_bytes()).is_err() { return false; }
    }
    child.wait().map_or(false, |s| s.success())
}

#[cfg(not(target_os = "macos"))]
pub fn set_text(text: &str) {
    if is_wayland_session() && wl_copy(text) {
        return;
    }
    use std::cell::RefCell;
    thread_local! {
        static CLIPBOARD: RefCell<Option<arboard::Clipboard>> = RefCell::new(None);
    }
    CLIPBOARD.with(|cb| {
        let mut cb = cb.borrow_mut();
        if cb.is_none() {
            *cb = arboard::Clipboard::new().ok();
        }
        if let Some(cb) = cb.as_mut() {
            if let Err(e) = cb.set_text(text) {
                eprintln!("mado: clipboard copy failed: {e}");
            }
        }
    });
}

#[cfg(not(target_os = "macos"))]
pub fn get_text() -> Option<Vec<u8>> {
    // Try wl-paste (Wayland) first, then xclip (X11), then arboard as fallback.
    // arboard::Clipboard::new() fails on Wayland when called from a background thread
    // because there is no Wayland display connection on that thread.
    if let Ok(out) = std::process::Command::new("wl-paste").arg("--no-newline").output() {
        if out.status.success() && !out.stdout.is_empty() {
            return Some(out.stdout);
        }
    }
    if let Ok(out) = std::process::Command::new("xclip")
        .args(["-selection", "clipboard", "-o"])
        .output()
    {
        if out.status.success() && !out.stdout.is_empty() {
            return Some(out.stdout);
        }
    }
    arboard::Clipboard::new().ok()?.get_text().ok().map(String::into_bytes)
}

#[cfg(all(test, not(target_os = "macos")))]
mod tests {
    // Touches the real system clipboard, so it's opt-in:
    //   cargo test --bin mado clipboard -- --ignored
    #[test]
    #[ignore]
    fn copied_text_is_visible_to_wl_paste() {
        if !super::is_wayland_session() { return; }
        let marker = format!("mado-clipboard-test-{}", std::process::id());
        super::set_text(&marker);
        let got = super::get_text().map(|b| String::from_utf8_lossy(&b).into_owned());
        assert_eq!(got.as_deref(), Some(marker.as_str()));
    }
}

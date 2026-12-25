//! Opt-in "copy on select" watcher (`FLASHPASTE_PRIMARY_TO_CLIPBOARD=1`).
//!
//! In VTE terminals (gnome-terminal) Ctrl+C is SIGINT, so a mouse selection
//! only lands in PRIMARY and Ctrl+V pastes stale CLIPBOARD content. This
//! watcher listens (event-driven, via XFixes — no polling) for PRIMARY owner
//! changes on the XWayland display (mutter bridges Wayland PRIMARY to X11),
//! reads the selected text and stages it, so the daemon's existing X11 and
//! Wayland CLIPBOARD owners serve it. Text only; images are never staged.

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use tracing::{debug, info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::{self, ConnectionExt as _, SelectionEventMask};
use x11rb::protocol::xproto::{
    AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

use crate::state::{SharedState, StagedSelection, StagedText};

const DEBOUNCE: Duration = Duration::from_millis(120);
const CONVERT_TIMEOUT: Duration = Duration::from_millis(1000);
const BACKOFF: Duration = Duration::from_secs(2);
const MAX_BYTES: usize = 1024 * 1024;

/// How long (in seconds) a staged image is protected from being overwritten by
/// a PRIMARY-selection text event. The window covers the common workflow:
/// PrtSc → switch to terminal → Ctrl+V. After it expires, a deliberate
/// drag-select stages normally, so the user is not permanently locked out of
/// pasting text after taking a screenshot.
const IMAGE_PROTECTION_SECS: u64 = 15;

fn truthy(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

/// Read `FLASHPASTE_PRIMARY_TO_CLIPBOARD`. Truthy: `1`, `true`, `yes`, `on`.
pub fn enabled() -> bool {
    std::env::var("FLASHPASTE_PRIMARY_TO_CLIPBOARD")
        .map(|v| truthy(&v))
        .unwrap_or(false)
}

/// Spawn the watcher thread. Must be called inside the tokio runtime.
pub fn spawn(state: Arc<SharedState>) {
    let handle = tokio::runtime::Handle::current();
    let res = std::thread::Builder::new()
        .name("primary-watch".into())
        .spawn(move || {
            info!("PRIMARY->CLIPBOARD copy-on-select enabled (FLASHPASTE_PRIMARY_TO_CLIPBOARD)");
            loop {
                if let Err(e) = run(&state, &handle) {
                    warn!(error = %e, "primary watcher error; reconnecting in 2s");
                }
                std::thread::sleep(BACKOFF);
            }
        });
    if let Err(e) = res {
        warn!(error = %e, "failed to spawn primary watcher thread");
    }
}

fn run(state: &Arc<SharedState>, handle: &tokio::runtime::Handle) -> Result<()> {
    let (conn, screen_num) = x11rb::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    conn.xfixes_query_version(5, 0)?.reply()?;

    let window = conn.generate_id()?;
    conn.create_window(
        COPY_DEPTH_FROM_PARENT,
        window,
        root,
        -1,
        -1,
        1,
        1,
        0,
        WindowClass::INPUT_ONLY,
        x11rb::NONE,
        &CreateWindowAux::default().event_mask(EventMask::PROPERTY_CHANGE),
    )?;
    let utf8 = conn.intern_atom(false, b"UTF8_STRING")?.reply()?.atom;
    let incr = conn.intern_atom(false, b"INCR")?.reply()?.atom;
    let prop = conn
        .intern_atom(false, b"FLASHPASTE_PRIMARY")?
        .reply()?
        .atom;
    let primary: u32 = AtomEnum::PRIMARY.into();
    xfixes::select_selection_input(
        &conn,
        window,
        primary,
        SelectionEventMask::SET_SELECTION_OWNER
            | SelectionEventMask::SELECTION_WINDOW_DESTROY
            | SelectionEventMask::SELECTION_CLIENT_CLOSE,
    )?;
    conn.flush()?;
    debug!(window, "primary watcher connection up");

    let mut pending: Option<u32> = None;
    loop {
        let mut owner = match pending.take() {
            Some(o) => o,
            None => {
                let ev = conn.wait_for_event()?;
                let Event::XfixesSelectionNotify(first) = ev else {
                    continue;
                };
                if first.selection != primary {
                    continue;
                }
                first.owner
            }
        };
        // Debounce: let a drag-select settle, then take the latest owner.
        std::thread::sleep(DEBOUNCE);
        while let Some(ev) = conn.poll_for_event()? {
            if let Event::XfixesSelectionNotify(n) = ev {
                if n.selection == primary {
                    owner = n.owner;
                }
            }
        }
        if owner == window || owner == x11rb::NONE {
            continue;
        }
        let Some(bytes) = read_primary(&conn, window, utf8, incr, prop, primary, &mut pending)?
        else {
            continue;
        };
        stage_if_new(state, handle, bytes);
    }
}

/// ConvertSelection(PRIMARY, UTF8_STRING) and return the text, or None when
/// the owner refuses, the transfer is INCR, or the text exceeds the cap.
fn read_primary(
    conn: &RustConnection,
    window: u32,
    utf8: u32,
    incr: u32,
    prop: u32,
    primary: u32,
    pending: &mut Option<u32>,
) -> Result<Option<Vec<u8>>> {
    conn.delete_property(window, prop)?;
    conn.convert_selection(window, primary, utf8, prop, x11rb::CURRENT_TIME)?;
    conn.flush()?;
    let deadline = Instant::now() + CONVERT_TIMEOUT;
    let reply_prop = loop {
        match conn.poll_for_event()? {
            Some(Event::SelectionNotify(n)) if n.requestor == window && n.selection == primary => {
                break n.property;
            }
            // A newer selection arrived while we waited: keep it for the
            // outer loop instead of dropping it.
            Some(Event::XfixesSelectionNotify(n)) if n.selection == primary => {
                *pending = Some(n.owner);
            }
            Some(_) => {}
            None => {
                if Instant::now() >= deadline {
                    // A slow owner is a skipped read, not a reconnect.
                    debug!("timeout waiting for PRIMARY SelectionNotify; skipping");
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    };
    if reply_prop == x11rb::NONE {
        return Ok(None);
    }
    let r = conn
        .get_property(
            true,
            window,
            reply_prop,
            AtomEnum::ANY,
            0,
            (MAX_BYTES / 4 + 1) as u32,
        )?
        .reply()?;
    if r.type_ == incr {
        debug!("PRIMARY transfer is INCR; skipping");
        return Ok(None);
    }
    if r.bytes_after > 0 || r.value.len() > MAX_BYTES {
        debug!("PRIMARY text exceeds 1 MiB cap; skipping");
        return Ok(None);
    }
    Ok(Some(r.value))
}

/// Pure helper: return `true` when `new_bytes` should displace `current`.
///
/// Factored out of `stage_if_new` so unit tests can pass a synthetic
/// `StagedImage` with a manually set `captured_at` to exercise both sides of
/// the protection window without needing a real `SharedState` or tokio runtime.
fn should_stage_primary_text(current: &Option<StagedSelection>, new_bytes: &[u8]) -> bool {
    if !crate::ipc::has_visible_text(new_bytes) {
        return false;
    }
    match current {
        Some(StagedSelection::Text(t)) => t.bytes.as_slice() != new_bytes,
        Some(StagedSelection::Image(img)) => {
            // Protect the staged image for IMAGE_PROTECTION_SECS after it was
            // captured. This covers the PrtSc → switch-to-terminal → Ctrl+V
            // workflow: any stray PRIMARY owner change right after a screenshot
            // (single click, focus switch, notification interaction) must not
            // clobber it. After the window a deliberate drag-select stages
            // normally, restoring the expected clipboard-replace UX.
            //
            // On a large backward clock jump (skew >= IMAGE_PROTECTION_SECS) we
            // drop the protection — the image is effectively stranded in the
            // future and would block staging indefinitely. A small skew (< 15 s)
            // keeps protection to avoid spurious clobbering.
            match img.captured_at.elapsed() {
                Ok(age) => age.as_secs() >= IMAGE_PROTECTION_SECS,
                Err(e) => e.duration().as_secs() >= IMAGE_PROTECTION_SECS,
            }
        }
        None => true,
    }
}

fn stage_if_new(state: &Arc<SharedState>, handle: &tokio::runtime::Handle, bytes: Vec<u8>) {
    let snapshot = state.staged_snapshot_blocking();
    if !should_stage_primary_text(&snapshot, &bytes) {
        return;
    }
    debug!(
        len = bytes.len(),
        "staging PRIMARY selection as clipboard text"
    );
    handle.block_on(state.set_staged_text(StagedText {
        bytes: Arc::new(bytes),
        captured_at: SystemTime::now(),
    }));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use super::{should_stage_primary_text, truthy, IMAGE_PROTECTION_SECS};
    use crate::state::{StagedImage, StagedSelection, StagedText};

    fn fresh_image() -> Option<StagedSelection> {
        Some(StagedSelection::Image(StagedImage {
            bytes: Arc::new(vec![]),
            mime: "image/png",
            path: PathBuf::from("/tmp/test.png"),
            captured_at: SystemTime::now(),
        }))
    }

    fn stale_image() -> Option<StagedSelection> {
        // Set captured_at before the protection window so .elapsed() > IMAGE_PROTECTION_SECS
        let old = SystemTime::now()
            .checked_sub(Duration::from_secs(IMAGE_PROTECTION_SECS + 5))
            .unwrap_or(SystemTime::UNIX_EPOCH);
        Some(StagedSelection::Image(StagedImage {
            bytes: Arc::new(vec![]),
            mime: "image/png",
            path: PathBuf::from("/tmp/test.png"),
            captured_at: old,
        }))
    }

    #[test]
    fn env_parsing() {
        for v in ["1", "true", "YES", " On "] {
            assert!(truthy(v), "{v}");
        }
        for v in ["", "0", "false", "off", "2"] {
            assert!(!truthy(v), "{v}");
        }
    }

    #[test]
    fn whitespace_only_never_stages() {
        assert!(!should_stage_primary_text(&None, b"   \t\n"));
        assert!(!should_stage_primary_text(&fresh_image(), b"  "));
    }

    #[test]
    fn invisible_selection_never_replaces_an_image() {
        // An empty Messenger input selects as a zero-width character. It took
        // the place of a screenshot older than the protection window, so the
        // paste sent an empty message.
        for t in ["\u{200B}", "\u{FEFF}", "\u{A0}\n"] {
            assert!(!should_stage_primary_text(&stale_image(), t.as_bytes()));
        }
    }

    #[test]
    fn fresh_image_blocks_text_staging() {
        // Within the protection window a drag-select must NOT overwrite the image.
        assert!(!should_stage_primary_text(&fresh_image(), b"some text"));
    }

    #[test]
    fn stale_image_allows_text_staging() {
        // After the protection window a deliberate selection stages normally.
        assert!(should_stage_primary_text(&stale_image(), b"some text"));
    }

    #[test]
    fn no_prior_selection_always_stages() {
        assert!(should_stage_primary_text(&None, b"hello"));
    }

    #[test]
    fn same_text_does_not_re_stage() {
        let current = Some(StagedSelection::Text(StagedText {
            bytes: Arc::new(b"hello".to_vec()),
            captured_at: SystemTime::now(),
        }));
        assert!(!should_stage_primary_text(&current, b"hello"));
    }

    #[test]
    fn different_text_stages() {
        let current = Some(StagedSelection::Text(StagedText {
            bytes: Arc::new(b"hello".to_vec()),
            captured_at: SystemTime::now(),
        }));
        assert!(should_stage_primary_text(&current, b"world"));
    }
}

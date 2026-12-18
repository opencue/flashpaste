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

fn stage_if_new(state: &Arc<SharedState>, handle: &tokio::runtime::Handle, bytes: Vec<u8>) {
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return;
    }
    let differs = match state.staged_snapshot_blocking() {
        Some(StagedSelection::Text(t)) => t.bytes.as_slice() != bytes.as_slice(),
        // Never overwrite a staged image with an incidental drag-select.
        // The user took a screenshot (or did a real Ctrl+C copy of an image);
        // any stray PRIMARY owner change (cursor move, single click, focus
        // switch) must not silently clobber it and force a double-paste.
        Some(StagedSelection::Image(_)) => false,
        None => true,
    };
    if !differs {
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
    use super::truthy;

    #[test]
    fn env_parsing() {
        for v in ["1", "true", "YES", " On "] {
            assert!(truthy(v), "{v}");
        }
        for v in ["", "0", "false", "off", "2"] {
            assert!(!truthy(v), "{v}");
        }
    }
}

//! Inotify watcher on `~/Pictures/Screenshots/`.
//!
//! GNOME's PrtScr saves a file but doesn't copy to the clipboard (fact #4
//! from the spec). The bash dispatcher worked around this by polling the
//! dir on every paste. The daemon does it properly: one persistent inotify
//! handle, fires `IN_CLOSE_WRITE` the instant a file is finished writing,
//! reads the bytes into memory, and stages them into both clipboard owners.
//!
//! Why `spawn_blocking` + sync `inotify`:
//!   The sync API is dead simple (an iterator over events). The async API
//!   adds a tokio-stream dependency we don't need. Inotify events are sparse
//!   (one per screenshot), so a dedicated blocking thread is the right shape.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use flashpaste_common::compress;
use inotify::{EventMask, Inotify, WatchMask};
use tracing::{debug, error, info, warn};

use crate::state::{SharedState, StagedImage, StagedSelection};

pub fn spawn_watcher(state: Arc<SharedState>) {
    let Some(dir) = state.config.screenshots_dir.clone() else {
        warn!("no screenshots_dir configured; inotify watcher disabled");
        return;
    };

    // Ensure the directory exists. Don't create it ourselves — that'd hide
    // a config typo. Log and return so the daemon still serves staged data
    // for non-screenshot sources (the `stage` IPC op).
    if !dir.is_dir() {
        warn!(
            path = %dir.display(),
            "screenshots dir doesn't exist; inotify watcher not started"
        );
        return;
    }

    // Startup prestage: scan the dir for the freshest screenshot and stage
    // it into the daemon. Without this, every daemon restart (rebuild,
    // boot, manual `systemctl restart`) leaves the in-memory staged_image
    // empty until the *next* screenshot fires inotify — meaning the user's
    // first paste after restart silently punts to the bash dispatcher
    // (~1-21 s, includes its own claude-idle-check). With this, the daemon
    // owns the fast path immediately on startup.
    //
    // Bounded to files modified in the last 5 minutes so we don't stage a
    // stale screenshot from an earlier session.
    let state_for_prestage = state.clone();
    let dir_for_prestage = dir.clone();
    let handle_for_prestage = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        if let Some((path, bytes, mime)) = find_freshest_image(&dir_for_prestage, 300) {
            let len = bytes.len();
            let staged = StagedImage {
                bytes: Arc::new(bytes),
                mime,
                path: path.clone(),
                captured_at: SystemTime::now(),
            };
            handle_for_prestage.block_on(async move {
                state_for_prestage.set_staged_image(staged).await;
            });
            info!(
                path = %path.display(),
                bytes = len,
                mime = mime,
                "startup prestage: staged latest screenshot"
            );
        } else {
            debug!("startup prestage: no fresh screenshot in dir");
        }
    });

    // The actual blocking loop runs on a spawn_blocking thread because the
    // sync `inotify` iterator parks the OS thread on `read`. We bridge back
    // into tokio via `Handle::current().block_on(...)` for the staging
    // write, which is fine — staging is rare (≤1 per screenshot).
    let handle = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        if let Err(e) = run_watcher(state, dir, handle) {
            error!(error = ?e, "inotify watcher exited with error");
        }
    });
}

fn run_watcher(
    state: Arc<SharedState>,
    dir: PathBuf,
    handle: tokio::runtime::Handle,
) -> anyhow::Result<()> {
    let mut inotify = Inotify::init()?;
    // IN_CLOSE_WRITE fires when GNOME Screenshot closes the fd. Modern GNOME
    // keeps the fd open while displaying the "Screenshot captured" notification
    // (5–8 s), so staging was delayed until the notification was dismissed.
    // IN_MODIFY fires on each write; we check for the PNG IEND marker after
    // each event and stage as soon as the file is complete — this gives
    // near-instant staging (< 100 ms after PrtSc) even though the fd stays
    // open. IN_MOVED_TO covers tools that atomic-rename a tempfile into place.
    inotify.watches().add(
        &dir,
        WatchMask::CLOSE_WRITE | WatchMask::MOVED_TO | WatchMask::MODIFY,
    )?;
    info!(
        path = %dir.display(),
        "inotify watcher started on screenshots dir"
    );

    // Track a file staged early (via IN_MODIFY) so we can skip a redundant
    // CLOSE_WRITE read when the file hasn't changed, and avoid re-staging on
    // every subsequent IN_MODIFY event for the same content.
    struct EarlyStagedInfo {
        path: PathBuf,
        size: u64,
        mtime: SystemTime,
    }
    let mut early_staged: Option<EarlyStagedInfo> = None;

    // 64 KiB buffer is overkill for inotify but it's allocated once. Each
    // event is ~16 bytes + the filename.
    let mut buf = [0u8; 65_536];
    loop {
        let events = match inotify.read_events_blocking(&mut buf) {
            Ok(it) => it,
            Err(e) => {
                error!(error = %e, "inotify read failed; retrying in 1s");
                std::thread::sleep(std::time::Duration::from_secs(1));
                continue;
            }
        };

        for event in events {
            let Some(name) = event.name else { continue };
            let path = dir.join(name);
            if !is_image_path(&path) {
                debug!(path = %path.display(), "ignoring non-image inotify event");
                continue;
            }
            // Don't recurse on the compressed siblings we drop next to
            // the original. Their filenames embed `.fpc.` (see
            // `make_compressed_tmp_path`).
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(".fpc."))
            {
                debug!(path = %path.display(), "ignoring compressed-sibling event");
                continue;
            }

            // IN_MODIFY early-complete path: read the magic bytes to determine
            // the format, then peek at the terminal marker (PNG IEND / JPEG
            // EOI). We only apply the PNG check to files whose first 4 bytes
            // are the PNG signature, and the JPEG check to files whose first
            // 2 bytes are the JPEG SOI — this prevents a partially written PNG
            // that happens to end in FF D9 from being treated as complete.
            //
            // We also skip re-staging when the file hasn't changed since the
            // last early stage (same size + mtime) to avoid a full read on
            // every IN_MODIFY event.
            //
            // For IN_CLOSE_WRITE / IN_MOVED_TO we fall through, but skip when
            // an early stage already captured the same content (same size +
            // mtime). If the file changed since the early stage we re-read and
            // re-stage — this handles the case of a file being replaced in
            // place between early staging and CLOSE_WRITE.
            let is_modify = event.mask.contains(EventMask::MODIFY);
            if is_modify {
                // Check if we already staged this file with the same content.
                let cur_meta = match std::fs::metadata(&path) {
                    Ok(m) => m,
                    Err(e) => {
                        debug!(path = %path.display(), error = %e, "IN_MODIFY: metadata check failed, skipping");
                        continue;
                    }
                };
                let cur_size = cur_meta.len();
                let cur_mtime = cur_meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                if let Some(ref es) = early_staged {
                    if es.path == path && es.size == cur_size && es.mtime == cur_mtime {
                        debug!(path = %path.display(), "IN_MODIFY: same size/mtime as early stage, skipping");
                        continue;
                    }
                }
                // Check completeness using the file's own magic bytes.
                match is_image_file_complete(&path) {
                    Ok(true) => {
                        debug!(path = %path.display(), "IN_MODIFY: image complete, staging early");
                    }
                    Ok(false) => {
                        debug!(path = %path.display(), "IN_MODIFY: image not yet complete, skipping");
                        continue;
                    }
                    Err(e) => {
                        debug!(path = %path.display(), error = %e, "IN_MODIFY: completeness check failed, skipping");
                        continue;
                    }
                }
            } else if let Some(ref es) = early_staged {
                if es.path == path {
                    // CLOSE_WRITE / MOVED_TO after an early IN_MODIFY stage.
                    // Skip if the file is unchanged (same size + mtime);
                    // otherwise the file was replaced, so fall through to re-stage.
                    let same = std::fs::metadata(&path)
                        .ok()
                        .is_some_and(|m| m.len() == es.size && m.modified().ok() == Some(es.mtime));
                    if same {
                        debug!(path = %path.display(), "CLOSE_WRITE after early staging (unchanged), skipping");
                        early_staged = None;
                        continue;
                    }
                    debug!(path = %path.display(), "CLOSE_WRITE after early staging (file changed), re-staging");
                    early_staged = None;
                }
            }

            // Don't let a stale CLOSE_WRITE for an older file clobber a newer
            // staged image. This can happen when two screenshots are taken in
            // quick succession: A is early-staged (IN_MODIFY), B is staged via
            // its own CLOSE_WRITE, then A's CLOSE_WRITE arrives — without this
            // guard A would overwrite B.
            //
            // Rule: for CLOSE_WRITE / MOVED_TO events, skip if the currently
            // staged image has a captured_at timestamp that is strictly newer
            // than the incoming file's mtime. We only apply this to non-MODIFY
            // events; the IN_MODIFY early-stage path always refers to the file
            // currently being written and must not be gated this way.
            if !is_modify {
                let file_mtime = std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                if let Some(StagedSelection::Image(ref staged)) = state.staged_snapshot_blocking() {
                    if staged.captured_at > file_mtime {
                        debug!(
                            path = %path.display(),
                            "CLOSE_WRITE: staged image is newer than this file, skipping stale event"
                        );
                        continue;
                    }
                }
            }

            // ── Fast path: stage RAW bytes immediately, compress later.
            //
            // User feedback (2026-05-19): "screenshot has big delay, can
            // it be lightspeed fast?" — the synchronous compression call
            // below (`compress_for_attach_env`) re-encodes 4K multimon
            // PNGs (12 MB+) to WebP, which can take 500-2000ms on this
            // box. During that window the daemon's staged_image slot
            // still holds whatever was there before (often stale text),
            // so a paste right after PrtScr delivers the OLD content.
            //
            // Fix: read raw bytes from disk, stage them right now (single
            // file read, ~5-20ms), then kick off compression in a
            // background spawn_blocking thread that re-stages with the
            // smaller artifact once it's ready. The brief window where
            // we serve raw bytes is fine — X11 SelectionRequest serves
            // from our in-memory buffer regardless of size.
            let raw_bytes = match std::fs::read(&path) {
                Ok(b) => b,
                Err(e) => {
                    warn!(path = %path.display(), error = %e, "failed to read new screenshot — skipping stage");
                    continue;
                }
            };
            let raw_len = raw_bytes.len();
            let raw_mime = mime_for(&path);
            let staged_raw = StagedImage {
                bytes: Arc::new(raw_bytes),
                mime: raw_mime,
                path: path.clone(),
                captured_at: SystemTime::now(),
            };
            {
                let state_clone = state.clone();
                handle.block_on(async move {
                    state_clone.set_staged_image(staged_raw).await;
                });
            }
            if is_modify {
                // Record the path + content fingerprint so subsequent
                // MODIFY / CLOSE_WRITE events for the same content are no-ops.
                let mtime = std::fs::metadata(&path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                early_staged = Some(EarlyStagedInfo {
                    path: path.clone(),
                    size: raw_len as u64,
                    mtime,
                });
                info!(
                    path = %path.display(),
                    bytes = raw_len,
                    mime = raw_mime,
                    "staged screenshot from inotify (early via IN_MODIFY)"
                );
            } else {
                info!(
                    path = %path.display(),
                    bytes = raw_len,
                    mime = raw_mime,
                    "staged screenshot from inotify (raw, pre-compress)"
                );
            }

            // Now spawn the compression on a separate blocking thread so
            // the inotify loop can immediately serve the next event. If
            // compression produces smaller bytes, re-stage. If it errors
            // or produces the same bytes, leave the raw stage in place.
            let path_for_compress = path.clone();
            let state_for_compress = state.clone();
            let handle_for_compress = handle.clone();
            std::thread::spawn(move || {
                let result = compress::compress_for_attach_env(&path_for_compress);
                // Reuse the original compression decision tree but only
                // *replace* the stage if it actually wins on bytes — never
                // regress from a smaller raw to a larger compressed result.
                let compressed: Option<(Vec<u8>, &'static str, std::path::PathBuf)> = match result {
                    Ok((b, m)) if b.len() < raw_len => {
                        // Keep the path and MIME aligned even for the JPEG fallback.
                        let tmp = make_compressed_tmp_path(&path_for_compress, &m);
                        match std::fs::write(&tmp, &b) {
                            Ok(()) => {
                                info!(
                                    src = %path_for_compress.display(),
                                    dst = %tmp.display(),
                                    bytes = b.len(),
                                    mime = %m,
                                    "wrote compressed sibling for staging"
                                );
                                Some((b, mime_for_string(&m), tmp))
                            }
                            Err(e) => {
                                warn!(
                                    path = %tmp.display(),
                                    error = %e,
                                    "failed to write compressed sibling — keeping raw stage"
                                );
                                None
                            }
                        }
                    }
                    Ok(_) => None,
                    Err(e) => {
                        warn!(
                            path = %path_for_compress.display(),
                            error = ?e,
                            "compress_for_attach failed — keeping raw stage"
                        );
                        None
                    }
                };

                if let Some((bytes, mime, staged_path)) = compressed {
                    let len = bytes.len();
                    let staged = StagedImage {
                        bytes: Arc::new(bytes),
                        mime,
                        path: staged_path,
                        captured_at: SystemTime::now(),
                    };
                    handle_for_compress.block_on(async move {
                        state_for_compress.set_staged_image(staged).await;
                    });
                    info!(
                        path = %path_for_compress.display(),
                        bytes = len,
                        mime = mime,
                        raw_bytes = raw_len,
                        "re-staged screenshot after background compression"
                    );
                }
            });
        }
    }
}

/// Check whether an image file on disk appears complete by peeking at its
/// terminal marker — **PNG only**.
///
/// - **PNG** (`\x89PNG` magic): `Ok(true)` iff the last 12 bytes are the
///   IEND chunk (`00 00 00 00 49 45 4E 44 AE 42 60 82`).
/// - **JPEG** and every other format: `Ok(false)` unconditionally — JPEG's
///   `FF D9` EOI can appear inside EXIF thumbnail data well before the real
///   end of file, so early detection is unreliable. These wait for the
///   definitive `IN_CLOSE_WRITE` event.
/// - File too short: `Ok(false)`.
///
/// Returns `Err` only for real I/O errors; `Ok(false)` covers every "not
/// yet complete" or "wrong format" case.
pub(crate) fn is_image_file_complete(p: &Path) -> std::io::Result<bool> {
    let mut f = std::fs::File::open(p)?;
    let len = f.metadata()?.len();

    // Need at least 4 bytes to read the PNG magic signature.
    if len < 4 {
        return Ok(false);
    }
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic)?;

    if magic != [0x89, b'P', b'N', b'G'] {
        // Not a PNG — wait for CLOSE_WRITE.
        return Ok(false);
    }

    // PNG: the last 12 bytes must be the IEND chunk exactly.
    if len < 12 {
        return Ok(false);
    }
    f.seek(SeekFrom::End(-12))?;
    let mut tail = [0u8; 12];
    f.read_exact(&mut tail)?;
    const PNG_IEND: [u8; 12] = [
        0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    Ok(tail == PNG_IEND)
}

fn is_image_path(p: &Path) -> bool {
    matches!(
        p.extension()
            .and_then(|s| s.to_str())
            .map(str::to_lowercase)
            .as_deref(),
        Some("png") | Some("jpg") | Some("jpeg")
    )
}

fn mime_for(p: &Path) -> &'static str {
    match p
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        _ => "image/png",
    }
}

/// `StagedImage::mime` is a `&'static str`, so anything we get back from
/// `compress_for_attach` needs to be promoted to one of the three known
/// constants. Unknown MIMEs are coerced to `image/png` (the most
/// permissive consumer-side).
fn mime_for_string(s: &str) -> &'static str {
    match s {
        "image/jpeg" => "image/jpeg",
        "image/webp" => "image/webp",
        _ => "image/png",
    }
}

/// Compose a sibling path next to `original` with the compressed
/// MIME's extension. E.g. `screenshot.png` + `image/webp` → `screenshot.png.fpc.webp`.
/// The `.fpc.` infix marks it as a flashpaste-compressed sibling so a
/// future cleanup pass can identify (and reap) these files without
/// guessing.
/// Scan `dir` for the most recently-modified PNG/JPEG, return its bytes
/// if it was written within the last `max_age_secs` seconds. Used at
/// startup so the daemon doesn't begin life with an empty staged_image
/// after every restart.
fn find_freshest_image(dir: &Path, max_age_secs: u64) -> Option<(PathBuf, Vec<u8>, &'static str)> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<(SystemTime, PathBuf)> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_image_path(&path) {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        let Ok(mtime) = meta.modified() else { continue };
        match &best {
            Some((current, _)) if *current >= mtime => {}
            _ => best = Some((mtime, path)),
        }
    }
    let (mtime, path) = best?;
    let age = SystemTime::now().duration_since(mtime).ok()?;
    if age.as_secs() > max_age_secs {
        return None;
    }
    let bytes = std::fs::read(&path).ok()?;
    let mime = mime_for(&path);
    Some((path, bytes, mime))
}

fn make_compressed_tmp_path(original: &Path, mime: &str) -> PathBuf {
    let ext = match mime {
        "image/webp" => "webp",
        "image/jpeg" => "jpg",
        _ => "png",
    };
    let mut owned = original.to_path_buf();
    let file_name = original
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "image".to_string());
    owned.set_file_name(format!("{file_name}.fpc.{ext}"));
    owned
}

#[cfg(test)]
mod tests {
    use super::is_image_file_complete;
    use std::path::{Path, PathBuf};
    use std::time::SystemTime;

    /// Return a unique temporary directory for this test invocation.
    /// Uses pid + nanoseconds-since-epoch + a per-process counter so that
    /// rapid parallel test runs in the same process cannot collide.
    fn unique_tmp_dir() -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let ns = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .subsec_nanos();
        let dir =
            std::env::temp_dir().join(format!("fp_inotify_test_{}_{}_{n}", std::process::id(), ns));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_file(dir: &Path, name: &str, bytes: &[u8]) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, bytes).unwrap();
        p
    }

    // PNG IEND chunk: 00 00 00 00 49 45 4E 44 AE 42 60 82
    const PNG_MAGIC: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    const PNG_IEND: &[u8] = &[
        0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    // JPEG SOI + APP0 marker prefix
    const JPEG_MAGIC: &[u8] = &[0xFF, 0xD8, 0xFF, 0xE0];
    // JPEG EOI: FF D9
    const JPEG_EOI: &[u8] = &[0xFF, 0xD9];

    #[test]
    fn complete_png_detected() {
        let dir = unique_tmp_dir();
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(&[0xAB; 100]);
        bytes.extend_from_slice(PNG_IEND);
        let p = write_file(&dir, "complete.png", &bytes);
        assert!(is_image_file_complete(&p).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn incomplete_png_no_iend() {
        let dir = unique_tmp_dir();
        // PNG magic present but IEND not yet written
        let mut bytes = PNG_MAGIC.to_vec();
        bytes.extend_from_slice(&[0x00; 100]);
        let p = write_file(&dir, "incomplete.png", &bytes);
        assert!(!is_image_file_complete(&p).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A partially written PNG whose current tail ends in FF D9 (JPEG EOI)
    /// must NOT be treated as complete — the magic is PNG, so only IEND counts.
    #[test]
    fn png_with_jpeg_eoi_tail_is_not_complete() {
        let dir = unique_tmp_dir();
        let mut bytes = PNG_MAGIC.to_vec();
        // Pad so the last 2 bytes look like JPEG EOI — must still be incomplete.
        bytes.extend_from_slice(&[0xAB; 100]);
        bytes.extend_from_slice(JPEG_EOI); // last 2 bytes = FF D9, but NOT IEND
        let p = write_file(&dir, "png_eoi_tail.png", &bytes);
        assert!(!is_image_file_complete(&p).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn jpeg_always_waits_for_close_write() {
        // JPEG early detection is disabled: FF D9 can appear inside an EXIF
        // thumbnail before the actual end of file, making it unreliable.
        // is_image_file_complete must return false for JPEG even when the
        // terminal EOI is present — the daemon waits for IN_CLOSE_WRITE.
        let dir = unique_tmp_dir();
        let mut bytes = JPEG_MAGIC.to_vec();
        bytes.extend_from_slice(&[0xAB; 100]);
        bytes.extend_from_slice(JPEG_EOI);
        let p = write_file(&dir, "complete.jpg", &bytes);
        assert!(!is_image_file_complete(&p).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn too_small_returns_false() {
        let dir = unique_tmp_dir();
        let p = write_file(&dir, "tiny.png", &[0x01, 0x02, 0x03]);
        assert!(!is_image_file_complete(&p).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

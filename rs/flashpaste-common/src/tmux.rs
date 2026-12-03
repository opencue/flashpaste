//! Thin wrappers over the `tmux` CLI for the three IPC calls we still
//! need: `select-pane`, `unbind -n C-v`, and the detached rebind.
//!
//! We deliberately accept the ~5ms-per-tmux-fork cost — replacing tmux's
//! control protocol is out of scope for Phase 1. Each call is a one-shot
//! command via `std::process::Command`.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};

use nix::libc;

/// `tmux select-pane -t <pane>`. Errors are silently swallowed — the
/// bash script ends with `|| true` for the same reason: pane selection
/// is a UX nicety, not load-bearing for the paste itself.
pub fn select_pane(pane: &str) {
    let _ = Command::new("tmux")
        .arg("select-pane")
        .arg("-t")
        .arg(pane)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}

/// Save and unbind root C-v. MUST run BEFORE `kitty @ send-text \x16` or
/// tmux's `bind -n C-v` will catch our synthesized Ctrl-V byte and
/// recursively re-invoke the dispatcher (see hard-won fact #2 in the
/// bash edit log).
pub fn unbind_ctrl_v() -> io::Result<Vec<u8>> {
    let result = Command::new("tmux")
        .args(["list-keys", "-T", "root", "C-v", ";", "unbind", "-n", "C-v"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    if result.status.success() {
        Ok(result.stdout)
    } else {
        Err(io::Error::other(format!(
            "tmux unbind exited with {}",
            result.status
        )))
    }
}

/// Restore the exact previous binding 100ms from now, fully
/// detached from this process (setsid + new session) so it survives
/// the dispatcher exiting.
///
/// The 100ms delay is empirically what tmux needs to process the
/// in-flight Ctrl-V byte before the rebind re-arms (v1.4 of the bash
/// script down from v1.3's 1s).
pub fn schedule_rebind(binding: Vec<u8>) -> io::Result<()> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    if binding.is_empty() {
        return Ok(());
    }
    let mut command = Command::new("sh");
    command
        .arg("-c")
        .arg("sleep 0.1; printf '%s' \"$1\" | tmux source-file -")
        .arg("sh")
        .arg(OsString::from_vec(binding))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    // SAFETY: pre_exec runs in the forked child, before execve. setsid
    // is async-signal-safe. We use this rather than spawning `setsid -f`
    // so we don't need the `setsid` binary in PATH.
    unsafe {
        command.pre_exec(|| {
            let _ = libc::setsid();
            Ok(())
        });
    }
    let _child = command.spawn()?;
    Ok(())
}

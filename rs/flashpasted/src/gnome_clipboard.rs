//! Read the current GNOME selection, never the daemon's staged history.

use std::ffi::CStr;
use std::fs::File;
use std::io::{Read, Seek};
use std::os::fd::AsFd;
use std::time::Duration;

use anyhow::{bail, Result};
use nix::sys::memfd::{memfd_create, MemFdCreateFlag};
use tokio::sync::OnceCell;
use zbus::proxy::MethodFlags;
use zbus::zvariant::Fd;
use zbus::{Connection, Proxy};

const BUS_NAME: &str = "org.flashpaste.Clipboard";
static SESSION: OnceCell<Connection> = OnceCell::const_new();

pub async fn read() -> Result<(&'static str, File, u64)> {
    // The D-Bus service may reload independently; keep the connection,
    // not its owner, auth token, or clipboard contents.
    // Keep the legacy bridge's 850 ms budget; the trigger allows extra time
    // for the socket response.
    tokio::time::timeout(Duration::from_millis(850), read_selection()).await?
}

async fn read_selection() -> Result<(&'static str, File, u64)> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")
        .unwrap_or_else(|| format!("/run/user/{}", nix::unistd::Uid::current()).into());
    let token = tokio::fs::read_to_string(
        std::path::Path::new(&runtime).join("flashpaste-clipboard.token"),
    )
    .await?;
    let conn = SESSION.get_or_try_init(Connection::session).await?;
    let proxy = Proxy::new(conn, BUS_NAME, "/org/flashpaste/Clipboard", BUS_NAME).await?;
    let mut file = File::from(memfd_create(
        CStr::from_bytes_with_nul(b"flashpaste-clipboard\0")?,
        MemFdCreateFlag::MFD_CLOEXEC,
    )?);
    let (kind,): (String,) = proxy
        .call_with_flags(
            "ReadPaste",
            MethodFlags::NoAutoStart.into(),
            &(token, Fd::from(file.as_fd())),
        )
        .await?
        .ok_or_else(|| anyhow::anyhow!("GNOME clipboard reply missing"))?;
    let size = file.metadata()?.len();
    file.rewind()?;
    let kind = match kind.as_str() {
        "png" if (1..=16 * 1024 * 1024).contains(&size) => "png",
        "text" if (1..=1024 * 1024).contains(&size) => {
            let mut bytes = vec![0; size as usize];
            file.read_exact(&mut bytes)?;
            if std::str::from_utf8(&bytes)?.chars().any(|ch| {
                matches!(ch, '\x00'..='\x08' | '\x0b' | '\x0c' | '\x0e'..='\x1f' | '\x7f'..='\u{9f}')
            }) {
                bail!("unsafe clipboard text");
            }
            file.rewind()?;
            "text"
        }
        _ => bail!("no supported GNOME clipboard payload"),
    };
    Ok((kind, file, size))
}

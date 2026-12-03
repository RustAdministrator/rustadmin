use super::*;
use hbb_common::{allow_err, anyhow::anyhow, platform::linux::DISTRO};
use scrap::{
    is_cursor_embedded, set_map_err,
    wayland::pipewire::{fill_displays, try_fix_logical_size, PORTAL_NO_REPLY},
    Capturer, Display, WaylandDisplay,
};
use std::io;
use std::os::unix::fs::MetadataExt;

use crate::{
    client::{
        SCRAP_OTHER_VERSION_OR_X11_REQUIRED, SCRAP_UBUNTU_HIGHER_REQUIRED, SCRAP_X11_REQUIRED,
        SCRAP_XDP_PORTAL_UNAVAILABLE,
    },
    platform::linux::is_x11,
};

lazy_static::lazy_static! {
    static ref CAP_DISPLAY_INFO: RwLock<Option<CapDisplayInfo>> = RwLock::new(None);
    static ref LOG_SCRAP_COUNT: Mutex<u32> = Mutex::new(0);
    static ref ACTIVE_DISPLAY_COUNT: RwLock<usize> = RwLock::new(0);
}

pub fn init() {
    set_map_err(map_err_scrap);
}

pub(super) fn start_capture() {
    *ACTIVE_DISPLAY_COUNT.write().unwrap() += 1;
}

pub(super) fn finish_capture() {
    let mut count = ACTIVE_DISPLAY_COUNT.write().unwrap();
    *count -= 1;
    if *count == 0 {
        clear();
    }
}

fn map_err_scrap(err: String) -> io::Error {
    if err.starts_with("Did not receive a reply") {
        try_log(&err);
        return io::Error::new(io::ErrorKind::TimedOut, PORTAL_NO_REPLY);
    }

    if DISTRO.name.to_uppercase() == "Ubuntu".to_uppercase() {
        if DISTRO.version_id < "21".to_owned() {
            io::Error::new(io::ErrorKind::Other, SCRAP_UBUNTU_HIGHER_REQUIRED)
        } else {
            try_log(&err);
            io::Error::new(io::ErrorKind::Other, err)
        }
    } else {
        try_log(&err);
        let err_lower = err.to_ascii_lowercase();
        if err_lower.contains("org.freedesktop.portal")
            || err_lower.contains("dbus")
            || err_lower.contains("d-bus")
        {
            // The portal D-Bus interface is unreachable. This typically means
            // xdg-desktop-portal has crashed... for more info, see: Issue #12897
            io::Error::new(io::ErrorKind::Other, SCRAP_XDP_PORTAL_UNAVAILABLE)
        } else if err_lower.contains("pipewire") {
            io::Error::new(io::ErrorKind::Other, SCRAP_OTHER_VERSION_OR_X11_REQUIRED)
        } else {
            io::Error::new(io::ErrorKind::Other, SCRAP_X11_REQUIRED)
        }
    }
}

fn try_log(err: &String) {
    let mut lock_count = LOG_SCRAP_COUNT.lock().unwrap();
    if *lock_count >= 1000000 {
        return;
    }
    if *lock_count % 10000 == 0 {
        log::error!("Failed scrap {}", err);
    }
    *lock_count += 1;
}

struct CapDisplayInfo {
    sources: Vec<WaylandDisplay>,
    displays: Vec<DisplayInfo>,
    primary: usize,
}

impl CapDisplayInfo {
    fn is_open(&self) -> bool {
        self.sources
            .first()
            .is_some_and(|display| !display.session_closed())
    }
}

pub(super) fn physical_session_locked() -> bool {
    let Ok(process) = std::fs::metadata("/proc/self") else {
        return false;
    };
    let Ok(seat) = std::process::Command::new("loginctl")
        .args(["show-seat", "seat0", "-p", "ActiveSession", "--value"])
        .output()
    else {
        return false;
    };
    let session = String::from_utf8_lossy(&seat.stdout);
    let session = session.trim();
    if !seat.status.success() || session.is_empty() {
        return false;
    }
    let Ok(properties) = std::process::Command::new("loginctl")
        .args(["show-session", session, "-p", "User", "-p", "Type", "-p", "LockedHint"])
        .output()
    else {
        return false;
    };
    if !properties.status.success() {
        return false;
    }
    let properties = String::from_utf8_lossy(&properties.stdout);
    properties.lines().any(|line| {
        line.strip_prefix("User=").and_then(|uid| uid.parse().ok()) == Some(process.uid())
    }) && properties.lines().any(|line| line == "Type=wayland")
        && properties.lines().any(|line| line == "LockedHint=yes")
}

#[tokio::main(flavor = "current_thread")]
pub(super) async fn ensure_inited() -> ResultType<()> {
    check_init().await
}

pub(super) fn is_inited() -> Option<Message> {
    if is_x11() || capture_ready() || physical_session_locked() {
        return None;
    }
    let mut msg_out = Message::new();
    msg_out.set_message_box(MessageBox {
        msgtype: "nook-nocancel-hasclose".to_owned(),
        title: "Wayland".to_owned(),
        text: "Starting screen sharing. If a prompt appears on the remote desktop, select the screen to share.".to_owned(),
        ..Default::default()
    });
    Some(msg_out)
}

pub(super) fn capture_ready() -> bool {
    CAP_DISPLAY_INFO
        .try_read()
        .is_ok_and(|info| info.as_ref().is_some_and(CapDisplayInfo::is_open))
}

pub(super) async fn check_init() -> ResultType<()> {
    if is_x11() {
        return Ok(());
    }
    let ready = CAP_DISPLAY_INFO
        .try_read()
        .ok()
        .map(|info| info.as_ref().is_some_and(CapDisplayInfo::is_open));
    let ready = match ready {
        Some(ready) => ready,
        None => tokio::task::spawn_blocking(|| {
            CAP_DISPLAY_INFO.read().unwrap().as_ref().is_some_and(CapDisplayInfo::is_open)
        })
        .await?,
    };
    if ready {
        return Ok(());
    }
    if physical_session_locked() {
        bail!(crate::client::WAYLAND_DESKTOP_LOCKED);
    }
    if crate::input_service::wayland_use_uinput() {
        if let Some((minx, maxx, miny, maxy)) =
            scrap::wayland::display::get_desktop_rect_for_uinput()
        {
            log::info!("update mouse resolution: ({}, {}), ({}, {})", minx, maxx, miny, maxy);
            allow_err!(input_service::update_mouse_resolution(minx, maxx, miny, maxy).await);
        } else {
            log::warn!("Failed to get desktop rect for uinput");
        }
    }
    tokio::task::spawn_blocking(init_displays).await?
}

// The portal can wait for the picker while holding the cache's write lock.
fn init_displays() -> ResultType<()> {
    let mut lock = CAP_DISPLAY_INFO.write().unwrap();
    if lock.as_ref().is_some_and(CapDisplayInfo::is_open) {
        return Ok(());
    }
    *lock = None;
    let mut all = Display::all()?;
    log::debug!("Initializing displays with fill_displays()");
    {
        let temp_mouse_move_handle = input_service::TemporaryMouseMoveHandle::new();
        let move_mouse_to = |x, y| temp_mouse_move_handle.move_mouse_to(x, y);
        fill_displays(move_mouse_to, crate::get_cursor_pos, &mut all)?;
    }
    log::debug!("Attempting to fix logical size with try_fix_logical_size()");
    try_fix_logical_size(&mut all);
    let primary = super::display_service::get_primary_2(&all);
    let mut displays = super::display_service::describe_displays(&all);
    let mut sources = Vec::with_capacity(all.len());
    for display in all {
        let Display::WAYLAND(display) = display else {
            bail!("Expected a Wayland display");
        };
        sources.push(display);
    }
    if sources.is_empty() {
        bail!("No Wayland displays are available");
    }
    for display in &mut displays {
        display.cursor_embedded = is_cursor_embedded();
    }
    super::display_service::publish_displays(&displays);
    *lock = Some(CapDisplayInfo {
        sources,
        displays,
        primary,
    });
    Ok(())
}

pub(super) async fn get_displays_and_primary() -> ResultType<(Vec<DisplayInfo>, usize)> {
    if physical_session_locked() {
        bail!(crate::client::WAYLAND_DESKTOP_LOCKED);
    }
    check_init().await?;
    tokio::task::spawn_blocking(|| {
        // Keep the display list and primary index in the same snapshot.
        let cap_map = CAP_DISPLAY_INFO.read().unwrap();
        if let Some(info) = cap_map.as_ref() {
            Ok((info.displays.clone(), info.primary))
        } else {
            bail!("Failed to get capturer display info");
        }
    })
    .await?
}

pub fn clear() {
    if is_x11() {
        return;
    }
    *CAP_DISPLAY_INFO.write().unwrap() = None;
}

pub(super) fn try_close_portal_session() {
    use scrap::wayland::pipewire::{try_close_session_if_idle, RDP_SESSION_INFO};
    static CLOSER: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);

    if RDP_SESSION_INFO.try_lock().is_ok_and(|info| info.is_none()) {
        return;
    }
    let mut closer = CLOSER.lock().unwrap();
    if closer.as_ref().is_some_and(|thread| !thread.is_finished()) {
        return;
    }
    match std::thread::Builder::new()
        .name("portal-session-close".to_owned())
        .spawn(|| {
            try_close_session_if_idle(|| {
                !AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|conn| conn.conn_type == AuthConnType::Remote)
            });
        }) {
        Ok(thread) => *closer = Some(thread),
        Err(error) => log::warn!("Failed to start Wayland portal cleanup: {error}"),
    }
}

pub(super) fn get_capturer_for_display(
    display_idx: usize,
) -> ResultType<super::video_service::CapturerInfo> {
    if is_x11() {
        bail!("Do not call this function if not wayland");
    }
    // Serialize pipeline startup. Each video service owns its own recorder,
    // so invalidating the snapshot cannot drop a recorder used by another thread.
    let cache = CAP_DISPLAY_INFO.write().unwrap();
    let (info, source) = cache
        .as_ref()
        .and_then(|info| info.sources.get(display_idx).map(|source| (info, source)))
        .ok_or_else(|| anyhow!("Failed to get capturer display info for display {display_idx}"))?;
    let display = Display::WAYLAND(source.clone());
    let (origin, width, height) = (display.origin(), display.width(), display.height());
    let capturer = Capturer::new(display)
        .with_context(|| format!("Failed to create capturer for display {display_idx}"))?;
    Ok(super::video_service::CapturerInfo {
        origin,
        width,
        height,
        ndisplay: info.sources.len(),
        current: display_idx,
        privacy_mode_id: 0,
        _capturer_privacy_mode_id: 0,
        capturer: Box::new(capturer),
    })
}

pub fn common_get_error() -> String {
    if DISTRO.name.to_uppercase() == "Ubuntu".to_uppercase() {
        if DISTRO.version_id < "21".to_owned() {
            return "".to_owned();
        }
    } else {
        // to-do: check other distros
    }
    return "".to_owned();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dbus_reply_timeout_returns_to_the_connection() {
        let err = map_err_scrap("Did not receive a reply.".to_owned());
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert_eq!(err.to_string(), PORTAL_NO_REPLY);
    }
}

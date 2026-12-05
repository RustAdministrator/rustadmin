//! Local DMA-BUF transport between the installed service and desktop server.
use super::{authorize_service_scoped_ipc_connection, new_listener, peer_uid_from_fd, Connection};
use dbus::{
    blocking::{stdintf::org_freedesktop_dbus::Properties, Connection as Bus},
    Path,
};
use hbb_common::{
    anyhow::anyhow, bail, config::Config, futures::StreamExt, log, tokio, ResultType,
};
use nix::{
    cmsg_space,
    sys::socket::{recvmsg, sendmsg, ControlMessage, ControlMessageOwned, MsgFlags},
};
use scrap::drm::{Converter, Exporter, Output, OutputId, MAX_PACKET_BYTES, MAX_PACKET_FDS};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    io::{self, IoSlice, IoSliceMut, Read, Write},
    os::{
        fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd, RawFd},
        unix::net::UnixStream,
    },
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

const POSTFIX: &str = "_drm";
const LOGIN: &str = "org.freedesktop.login1";
const SESSION: &str = "org.freedesktop.login1.Session";
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_METADATA_BYTES: usize = 64 * 1024;
const NEXT_FRAME: u8 = 1;
const DISPLAY_WAKE_COOLDOWN: Duration = Duration::from_secs(20);
const DISPLAY_WAKE_TIMEOUT: Duration = Duration::from_secs(3);

/// Administrator opt-in, inherited from the system service by its desktop child.
pub(crate) const ALLOW_CAPTURE_ENV: &str = "RUSTADMIN_ALLOW_DRM_CAPTURE";

pub(crate) fn enabled() -> bool {
    std::env::var_os(ALLOW_CAPTURE_ENV).is_some_and(|value| value == "1")
}

#[derive(Deserialize, Serialize)]
enum Request {
    List,
    Open(OutputId),
}

struct Seat {
    bus: Bus,
    session: Path<'static>,
}

impl Seat {
    fn new(uid: u32) -> ResultType<Self> {
        let bus = Bus::new_system()?;
        let session = Self::active_session(&bus)?;
        let proxy = bus.with_proxy(LOGIN, session.clone(), TIMEOUT);
        let (session_uid, _): (u32, Path<'static>) = proxy.get(SESSION, "User")?;
        let kind: String = proxy.get(SESSION, "Type")?;
        let class: String = proxy.get(SESSION, "Class")?;
        let remote: bool = proxy.get(SESSION, "Remote")?;
        if session_uid != uid || uid == 0 || kind != "wayland" || class != "user" || remote {
            bail!("DRM capture requires the peer's active local Wayland desktop");
        }
        let seat = Self { bus, session };
        seat.check()?;
        Ok(seat)
    }

    fn active_session(bus: &Bus) -> ResultType<Path<'static>> {
        let (id, path): (String, Path<'static>) = bus
            .with_proxy(LOGIN, "/org/freedesktop/login1/seat/seat0", TIMEOUT)
            .get("org.freedesktop.login1.Seat", "ActiveSession")?;
        if id.is_empty() {
            bail!("DRM capture requires an active physical desktop");
        }
        Ok(path)
    }

    fn check(&self) -> ResultType<()> {
        // A scanout may change owners independently of the RustAdmin server.
        // Revalidate the original seat before and after every frame export.
        let session = self.bus.with_proxy(LOGIN, self.session.clone(), TIMEOUT);
        let locked: bool = session.get(SESSION, "LockedHint")?;
        if locked || Self::active_session(&self.bus)? != self.session {
            bail!("DRM capture stopped because the seat changed or locked");
        }
        Ok(())
    }
}

#[tokio::main(flavor = "current_thread")]
pub(crate) async fn serve() -> ResultType<()> {
    if !enabled() || !nix::unistd::geteuid().is_root() {
        bail!("DRM capture service requires administrator activation");
    }
    let mut incoming = new_listener(POSTFIX).await?;
    let slots = Arc::new(tokio::sync::Semaphore::new(8));
    let last_wake = Arc::new(Mutex::new(None));
    while let Some(stream) = incoming.next().await {
        let stream = Connection::new(stream?);
        if let Ok(slot) = slots.clone().try_acquire_owned() {
            let last_wake = last_wake.clone();
            tokio::task::spawn_blocking(move || {
                let _slot = slot;
                if let Err(error) = serve_peer(stream, &last_wake) {
                    log::debug!("DRM capture connection closed: {error}");
                }
            });
        }
    }
    Ok(())
}

fn serve_peer(stream: Connection, last_wake: &Mutex<Option<Instant>>) -> ResultType<()> {
    if !authorize_service_scoped_ipc_connection(&stream, POSTFIX) {
        bail!("Unauthorized DRM capture peer");
    }
    let uid = stream
        .peer_uid()
        .ok_or_else(|| anyhow!("No DRM peer UID"))?;
    let fd = stream.inner.get_ref().as_raw_fd();
    // SAFETY: the Framed connection owns the descriptor until after the clone.
    let fd = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
    drop(stream);
    let mut stream = UnixStream::from(fd);
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(TIMEOUT))?;

    let request: Request = read_message(&mut stream)?;
    let seat = Seat::new(uid)?;
    let reply = match &request {
        Request::List => outputs_for_capture(&seat, last_wake),
        Request::Open(_) => scrap::drm::outputs(),
    };
    let outputs = match reply {
        Ok(outputs) => outputs,
        Err(error) => {
            write_message::<Result<(), String>>(&mut stream, &Err(error.to_string()))?;
            return Err(error);
        }
    };
    seat.check()?;
    match request {
        Request::List => write_message(&mut stream, &Ok::<_, String>(outputs))?,
        Request::Open(id) => {
            let open = outputs
                .into_iter()
                .find(|output| output.id == id)
                .ok_or_else(|| anyhow!("The selected DRM output is no longer active"))
                .and_then(|output| Ok((Exporter::open(&output.id)?, output)));
            let (mut exporter, output) = match open {
                Ok(open) => open,
                Err(error) => {
                    write_message::<Result<(), String>>(&mut stream, &Err(error.to_string()))?;
                    return Err(error);
                }
            };
            seat.check()?;
            write_message(&mut stream, &Ok::<_, String>(output))?;

            let mut request = [0u8; 1];
            while stream.read_exact(&mut request).is_ok() {
                if request[0] != NEXT_FRAME {
                    bail!("Invalid DRM frame request");
                }
                seat.check()?;
                match exporter.grab() {
                    Ok(packet) => {
                        seat.check()?;
                        write_packet(&mut stream, packet.bytes(), packet.fds())?;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        stream.write_all(&0u32.to_le_bytes())?;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
struct DrmConnector {
    card: String,
    name: String,
}

impl DrmConnector {
    fn is_active(&self, outputs: &[Output]) -> bool {
        outputs.iter().any(|output| {
            output.id.card.rsplit('/').next() == Some(self.card.as_str())
                && output.name == self.name
        })
    }
}

fn sleeping_connectors(drm_dir: &std::path::Path) -> Vec<DrmConnector> {
    use std::fs;

    let Ok(entries) = fs::read_dir(drm_dir) else {
        return Vec::new();
    };
    let mut connectors = Vec::new();
    for entry in entries.flatten() {
        let Ok(filename) = entry.file_name().into_string() else {
            continue;
        };
        let Some((card, name)) = filename.split_once('-') else {
            continue;
        };
        let Some(index) = card.strip_prefix("card") else {
            continue;
        };
        if index.is_empty() || !index.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let path = entry.path();
        if fs::read_to_string(path.join("status")).is_ok_and(|status| status.trim() == "connected")
            && fs::read_to_string(path.join("dpms"))
                .is_ok_and(|mode| matches!(mode.trim(), "Off" | "Suspend" | "Standby"))
        {
            connectors.push(DrmConnector {
                card: card.to_owned(),
                name: name.to_owned(),
            });
        }
    }
    connectors
}

fn outputs_for_capture(seat: &Seat, last_wake: &Mutex<Option<Instant>>) -> ResultType<Vec<Output>> {
    let mut outputs = scrap::drm::outputs()?;
    // libdrmtap only lists scanouts. A connector can still be physically present
    // when the compositor has powered it down and released its CRTC.
    let mut sleeping = sleeping_connectors(std::path::Path::new("/sys/class/drm"));
    sleeping.retain(|connector| !connector.is_active(&outputs));
    if sleeping.is_empty() {
        return Ok(outputs);
    }

    // The list request is made during capture setup. Serialize wakes so another
    // viewer sees the settled topology without firing another pointer move.
    let mut last_wake = last_wake.lock().unwrap_or_else(|error| error.into_inner());
    if last_wake.is_some_and(|attempt| attempt.elapsed() < DISPLAY_WAKE_COOLDOWN) {
        return scrap::drm::outputs();
    }
    *last_wake = Some(Instant::now());
    seat.check()?;
    if let Err(error) = wake_displays(seat) {
        seat.check()?;
        log::warn!("Could not wake Wayland displays for capture: {error}");
        return Ok(outputs);
    }
    log::info!(
        "Waking {} sleeping DRM connector(s) for capture",
        sleeping.len()
    );

    let deadline = Instant::now() + DISPLAY_WAKE_TIMEOUT;
    loop {
        seat.check()?;
        outputs = scrap::drm::outputs()?;
        if sleeping
            .iter()
            .all(|connector| connector.is_active(&outputs))
        {
            log::info!("DRM scanout resumed after display wake");
            break;
        }
        if Instant::now() >= deadline {
            log::warn!("Timed out waiting for DRM scanout after display wake");
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(outputs)
}

fn wake_displays(seat: &Seat) -> ResultType<()> {
    use evdev::{
        uinput::VirtualDeviceBuilder, AttributeSet, EventType, InputEvent, Key, RelativeAxisType,
    };

    // Use the upstream RustDesk wake gesture. Libinput recognizes a mouse when
    // it advertises both axes and a button. Only motion events are emitted.
    let mut axes = AttributeSet::<RelativeAxisType>::new();
    axes.insert(RelativeAxisType::REL_X);
    axes.insert(RelativeAxisType::REL_Y);
    let mut buttons = AttributeSet::<Key>::new();
    buttons.insert(Key::BTN_LEFT);
    let mut pointer = VirtualDeviceBuilder::new()?
        .name("RustAdmin display wake")
        .with_relative_axes(&axes)?
        .with_keys(&buttons)?
        .build()?;
    // Give udev and the compositor time to attach to the temporary pointer.
    std::thread::sleep(Duration::from_millis(400));
    seat.check()?;
    let move_x = |delta| InputEvent::new(EventType::RELATIVE, RelativeAxisType::REL_X.0, delta);
    pointer.emit(&[move_x(-1)])?;
    std::thread::sleep(Duration::from_millis(120));
    seat.check()?;
    pointer.emit(&[move_x(1)])?;
    Ok(())
}

fn write_message<T: Serialize>(stream: &mut UnixStream, value: &T) -> ResultType<()> {
    let encoded = serde_json::to_vec(value)?;
    if encoded.len() > MAX_METADATA_BYTES {
        bail!("DRM metadata exceeds the IPC limit");
    }
    stream.write_all(&(encoded.len() as u32).to_le_bytes())?;
    stream.write_all(&encoded)?;
    Ok(())
}

fn read_message<T: DeserializeOwned>(stream: &mut UnixStream) -> ResultType<T> {
    let mut size = [0; 4];
    stream.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size == 0 || size > MAX_METADATA_BYTES {
        bail!("Invalid DRM metadata size");
    }
    let mut encoded = vec![0; size];
    stream.read_exact(&mut encoded)?;
    Ok(serde_json::from_slice(&encoded)?)
}

fn request<T: DeserializeOwned>(request: Request) -> ResultType<(UnixStream, T)> {
    let mut stream = UnixStream::connect(Config::ipc_path(POSTFIX))?;
    if peer_uid_from_fd(stream.as_raw_fd()) != Some(0) {
        bail!("DRM capture endpoint is not owned by the system service");
    }
    // Opening DRM devices may take longer than receiving a normal frame.
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    write_message(&mut stream, &request)?;
    let response: Result<T, String> = read_message(&mut stream)?;
    Ok((stream, response.map_err(|error| anyhow!("{error}"))?))
}

pub(crate) fn outputs() -> ResultType<Vec<Output>> {
    let (_, outputs) =
        request(Request::List).map_err(|error| anyhow!("DRM output discovery failed: {error}"))?;
    Ok(outputs)
}

fn write_packet(stream: &mut UnixStream, bytes: &[u8], fds: &[RawFd]) -> io::Result<()> {
    let size = (bytes.len() as u32).to_le_bytes();
    let sent = sendmsg::<()>(
        stream.as_raw_fd(),
        &[IoSlice::new(&size)],
        &[ControlMessage::ScmRights(fds)],
        MsgFlags::MSG_NOSIGNAL,
        None,
    )?;
    if sent == 0 {
        return Err(io::ErrorKind::WriteZero.into());
    }
    stream.write_all(&size[sent..])?;
    stream.write_all(bytes)
}

fn read_packet(
    stream: &mut UnixStream,
    bytes: &mut [u8; MAX_PACKET_BYTES],
    fds: &mut Vec<OwnedFd>,
) -> io::Result<Option<usize>> {
    let mut size = [0; 4];
    let mut ancillary = cmsg_space!([RawFd; MAX_PACKET_FDS]);
    let mut header = [IoSliceMut::new(&mut size)];
    let msg = recvmsg::<()>(
        stream.as_raw_fd(),
        &mut header,
        Some(&mut ancillary),
        MsgFlags::MSG_CMSG_CLOEXEC,
    )?;
    let received = msg.bytes;
    if received == 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    for control in msg.cmsgs()? {
        if let ControlMessageOwned::ScmRights(rights) = control {
            // SAFETY: SCM_RIGHTS installs owned descriptors in the receiving process.
            fds.extend(
                rights
                    .into_iter()
                    .map(|fd| unsafe { OwnedFd::from_raw_fd(fd) }),
            );
        }
    }
    stream.read_exact(&mut size[received..])?;
    let size = u32::from_le_bytes(size) as usize;
    if size == 0 && fds.is_empty() {
        return Ok(None);
    }
    if size == 0 || size > bytes.len() || fds.is_empty() || fds.len() > MAX_PACKET_FDS {
        return Err(io::ErrorKind::InvalidData.into());
    }
    stream.read_exact(&mut bytes[..size])?;
    Ok(Some(size))
}

pub(crate) struct Capturer {
    stream: UnixStream,
    converter: Converter,
    size: (u32, u32),
    bytes: [u8; MAX_PACKET_BYTES],
    fds: Vec<OwnedFd>,
}

impl Capturer {
    pub(crate) fn new(expected: &Output) -> ResultType<Self> {
        let (stream, output): (_, Output) = request(Request::Open(expected.id.clone()))?;
        let size = (output.width, output.height);
        if output.id != expected.id || size != (expected.width, expected.height) {
            bail!("The selected DRM output changed during capture startup");
        }
        stream.set_read_timeout(Some(TIMEOUT))?;
        Ok(Self {
            stream,
            converter: Converter::open(&output.render_node)?,
            size,
            bytes: [0; MAX_PACKET_BYTES],
            fds: Vec::with_capacity(MAX_PACKET_FDS),
        })
    }
}

impl scrap::TraitCapturer for Capturer {
    fn frame(&mut self, _timeout: Duration) -> io::Result<scrap::Frame<'_>> {
        let result = self
            .stream
            .write_all(&[NEXT_FRAME])
            .and_then(|()| read_packet(&mut self.stream, &mut self.bytes, &mut self.fds))
            .map_err(|error| io::Error::new(io::ErrorKind::ConnectionAborted, error));
        let mut raw_fds = [0; MAX_PACKET_FDS];
        for (raw, fd) in raw_fds.iter_mut().zip(&self.fds) {
            *raw = fd.as_raw_fd();
        }
        let result = result.and_then(|size| {
            let size = size.ok_or(io::ErrorKind::WouldBlock)?;
            self.converter
                .convert(&self.bytes[..size], &raw_fds[..self.fds.len()])
        });
        self.fds.clear();
        let (pixels, width, height, format) = result?;
        if (width, height) != self.size {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(scrap::Frame::PixelBuffer(scrap::PixelBuffer::new(
            pixels,
            format,
            width as usize,
            height as usize,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_wake_targets_connected_sleeping_connectors_on_the_same_card() {
        struct Fixture(std::path::PathBuf);

        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!("rustadmin-drm-wake-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let fixture = Fixture(root);
        for (name, status, mode) in [
            ("card1-DP-1", "connected\n", "Off\n"),
            ("card2-DP-1", "connected\n", "On\n"),
            ("card1-HDMI-A-1", "disconnected\n", "Off\n"),
        ] {
            let connector = fixture.0.join(name);
            std::fs::create_dir(&connector).unwrap();
            std::fs::write(connector.join("status"), status).unwrap();
            std::fs::write(connector.join("dpms"), mode).unwrap();
        }
        let sleeping = sleeping_connectors(&fixture.0);
        assert_eq!(
            sleeping,
            [DrmConnector {
                card: "card1".to_owned(),
                name: "DP-1".to_owned(),
            }]
        );
        let mut output = Output {
            id: OutputId {
                card: "/dev/dri/card2".to_owned(),
                connector: 25,
                crtc: 35,
            },
            name: "DP-1".to_owned(),
            render_node: "/dev/dri/renderD128".to_owned(),
            width: 1920,
            height: 1080,
        };
        assert!(!sleeping[0].is_active(std::slice::from_ref(&output)));
        output.id.card = "/dev/dri/card1".to_owned();
        assert!(sleeping[0].is_active(&[output]));
    }

    #[test]
    fn packet_transfers_owned_cloexec_descriptors_and_keeps_stream_alignment() {
        let (mut writer, mut reader) = UnixStream::pair().unwrap();
        let (source, mut frame_writer) = UnixStream::pair().unwrap();
        frame_writer.write_all(b"frame").unwrap();
        let payload = [42, 17, 5];
        write_packet(&mut writer, &payload, &[source.as_raw_fd()]).unwrap();
        writer.write_all(&0u32.to_le_bytes()).unwrap();
        drop(source);

        let mut bytes = [0; MAX_PACKET_BYTES];
        let mut fds = Vec::new();
        let size = read_packet(&mut reader, &mut bytes, &mut fds)
            .unwrap()
            .unwrap();
        assert_eq!(&bytes[..size], &payload);
        assert_eq!(fds.len(), 1);
        let fd = fds.pop().unwrap();
        // SAFETY: fd owns a live descriptor for this call.
        let flags = unsafe { hbb_common::libc::fcntl(fd.as_raw_fd(), hbb_common::libc::F_GETFD) };
        assert!(flags >= 0);
        assert_ne!(flags & hbb_common::libc::FD_CLOEXEC, 0);
        let mut frame_reader = UnixStream::from(fd);
        let mut contents = [0; 5];
        frame_reader.read_exact(&mut contents).unwrap();
        assert_eq!(&contents, b"frame");
        assert!(read_packet(&mut reader, &mut bytes, &mut fds)
            .unwrap()
            .is_none());
    }
}

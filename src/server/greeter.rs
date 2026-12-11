use crate::platform::linux::PhysicalGreeterSession;
use hbb_common::{
    bail,
    message_proto::{message, misc, DisplayInfo, Message},
    ResultType,
};
use scrap::{Frame, PixelBuffer, Pixfmt, TraitCapturer};
use std::{
    io::{self, Cursor, Read},
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixStream},
    },
    process::Command,
    sync::Mutex,
    time::Duration,
};

mod input;
pub(super) use input::GreeterInput;

const MAX_PNG_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8192;
static CAPTURE: Mutex<Option<GreeterCapture>> = Mutex::new(None);

#[cfg(feature = "drm")]
pub(super) struct GdmSignIn {
    pub(super) session_id: String,
    bus: dbus::blocking::Connection,
    manager: String,
}

#[cfg(feature = "drm")]
impl GdmSignIn {
    const TIMEOUT: Duration = Duration::from_secs(2);

    pub(super) fn prepare() -> ResultType<Option<Self>> {
        // The physical greeter needs the companion to relay keyboard and mouse.
        if !std::path::Path::new("/usr/lib/rustadmin-greeter-video/launch").is_file() {
            return Ok(None);
        }
        let Some(session_id) = super::wayland::locked_physical_session() else {
            return Ok(None);
        };
        let bus = dbus::blocking::Connection::new_system()?;
        let (manager,): (String,) = bus
            .with_proxy(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                Self::TIMEOUT,
            )
            .method_call(
                "org.freedesktop.DBus",
                "GetNameOwner",
                ("org.gnome.DisplayManager",),
            )?;
        Ok(Some(Self {
            session_id,
            bus,
            manager,
        }))
    }

    pub(super) fn show(self) -> ResultType<()> {
        // The seat can change while the viewer receives the reconnect notice.
        if super::wayland::locked_physical_session().as_deref() != Some(self.session_id.as_str()) {
            bail!("The active locked Wayland session changed");
        }
        // Use GDM's Switch User route. GDM authenticates the OS account and can
        // reactivate the existing session instead of starting a new desktop.
        const FACTORY: &str = "org.gnome.DisplayManager.LocalDisplayFactory";
        let (_display,): (dbus::Path<'static>,) = self.bus
            .with_proxy(
                self.manager.as_str(),
                "/org/gnome/DisplayManager/LocalDisplayFactory",
                Self::TIMEOUT,
            )
            .method_call(FACTORY, "CreateTransientDisplay", ())?;
        Ok(())
    }
}

#[derive(Clone)]
enum Source {
    Png,
    #[cfg(feature = "drm")]
    Drm(scrap::drm::Output),
}

#[derive(Clone)]
pub(super) struct GreeterCapture {
    session: PhysicalGreeterSession,
    source: Source,
    pub(super) display: DisplayInfo,
}

impl GreeterCapture {
    pub(super) fn connect_input(&self) -> io::Result<GreeterInput> {
        GreeterInput::connect(self.session.uid, &self.display)
    }

    pub(super) fn publish(self) {
        *CAPTURE.lock().unwrap() = Some(self);
    }
}

pub(super) fn accepts_viewer_message(msg: &Message) -> bool {
    matches!(msg.union, Some(message::Union::TestDelay(_)
        | message::Union::MouseEvent(_)
        | message::Union::KeyEvent(_)
        | message::Union::KeyboardInput(_)))
        || matches!(
            &msg.union,
            Some(message::Union::Misc(update))
                if matches!(
                    &update.union,
                    Some(misc::Union::CaptureDisplays(_)
                        | misc::Union::Option(_)
                        | misc::Union::SwitchDisplay(_)
                        | misc::Union::RefreshVideo(_)
                        | misc::Union::RefreshVideoDisplay(_)
                        | misc::Union::VideoReceived(_)
                        | misc::Union::VideoFeedback(_)
                        | misc::Union::VideoReferenceRefresh(_))
                )
        )
}

pub(super) fn is_capture_host() -> bool {
    CAPTURE.lock().unwrap().is_some()
}

pub(super) fn capture_cursor_embedded() -> Option<bool> {
    CAPTURE
        .lock()
        .unwrap()
        .as_ref()
        .map(|capture| capture.display.cursor_embedded)
}

pub(super) fn uses_png_capture() -> bool {
    CAPTURE
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|capture| matches!(capture.source, Source::Png))
}

fn physical_greeter_session() -> Option<PhysicalGreeterSession> {
    let seat = Command::new("loginctl")
        .args(["show-seat", "seat0", "-p", "ActiveSession", "--value"])
        .output()
        .ok()?;
    let sid = std::str::from_utf8(&seat.stdout).ok()?.trim();
    if !seat.status.success() || sid.is_empty() {
        return None;
    }
    let session = Command::new("loginctl")
        .args([
            "show-session", sid, "-p", "User", "-p", "Class", "-p", "Type", "-p", "Seat", "-p",
            "Remote", "-p", "Active",
        ])
        .output()
        .ok()?;
    if !session.status.success() {
        return None;
    }
    let properties = std::str::from_utf8(&session.stdout).ok()?;
    for property in [
        "Class=greeter",
        "Type=wayland",
        "Seat=seat0",
        "Remote=no",
        "Active=yes",
    ] {
        if !properties.lines().any(|line| line == property) {
            return None;
        }
    }
    let uid = properties
        .lines()
        .find_map(|line| line.strip_prefix("User="))?
        .parse::<u32>()
        .ok()
        .filter(|uid| *uid != 0)?;
    Some(PhysicalGreeterSession {
        id: sid.to_owned(),
        uid,
    })
}

pub(super) fn probe() -> ResultType<Option<GreeterCapture>> {
    if !nix::unistd::geteuid().is_root() {
        return Ok(None);
    }
    let Some(session) = physical_greeter_session() else {
        return Ok(None);
    };
    #[cfg(feature = "drm")]
    if crate::ipc::drm::enabled() {
        let output = crate::ipc::drm::greeter_output(&session)?;
        // Verify that the elected scanout can be opened and imported before reporting it.
        let mut capturer = crate::ipc::drm::Capturer::for_greeter(&output, &session)?;
        capturer.frame(Duration::ZERO)?;
        let display = DisplayInfo {
            name: output.name.clone(),
            width: output.width as i32,
            height: output.height as i32,
            online: true,
            scale: 1.0,
            // libdrmtap excludes the hardware cursor plane from the video buffer.
            cursor_embedded: false,
            ..Default::default()
        };
        hbb_common::log::info!(
            "Physical Wayland greeter capture uses DRM output {} ({}x{})",
            display.name, display.width, display.height
        );
        return Ok(Some(GreeterCapture {
            session,
            source: Source::Drm(output),
            display,
        }));
    }
    let address = video_address(session.uid)?;
    let frame = match read_frame(&address, session.uid, &mut Vec::new()) {
        Ok(frame) => frame,
        Err(error) => {
            hbb_common::log::debug!("Physical GDM capture unavailable: {error}");
            return Ok(None);
        }
    };
    let display = DisplayInfo {
        name: "GDM primary monitor".to_owned(),
        width: frame.width() as i32,
        height: frame.height() as i32,
        online: true,
        scale: 1.0,
        cursor_embedded: true,
        ..Default::default()
    };
    Ok(Some(GreeterCapture {
        session,
        source: Source::Png,
        display,
    }))
}

fn video_address(uid: u32) -> io::Result<SocketAddr> {
    SocketAddr::from_abstract_name(format!("rustadmin-greeter-video-{uid}"))
}

fn read_frame(address: &SocketAddr, uid: u32, png: &mut Vec<u8>) -> io::Result<image::RgbaImage> {
    let stream = UnixStream::connect_addr(address)?;
    if crate::ipc::peer_uid_from_fd(stream.as_raw_fd()) != Some(uid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unexpected GDM capture peer",
        ));
    }
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    png.clear();
    stream.take(MAX_PNG_BYTES + 1).read_to_end(png)?;
    decode_frame(png)
}

fn decode_frame(png: &[u8]) -> io::Result<image::RgbaImage> {
    if png.is_empty() || png.len() as u64 > MAX_PNG_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid GDM frame length",
        ));
    }
    let mut reader = image::io::Reader::with_format(Cursor::new(png), image::ImageFormat::Png);
    let mut limits = image::io::Limits::default();
    limits.max_image_width = Some(MAX_DIMENSION);
    limits.max_image_height = Some(MAX_DIMENSION);
    limits.max_alloc = Some(128 * 1024 * 1024);
    reader.limits(limits);
    reader
        .decode()
        .map(|image| image.into_rgba8())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

struct GreeterCapturer {
    address: SocketAddr,
    uid: u32,
    png: Vec<u8>,
    pixels: image::RgbaImage,
}

impl TraitCapturer for GreeterCapturer {
    fn capture_backend(&self) -> &'static str {
        "GDM PNG"
    }

    fn frame<'a>(&'a mut self, _timeout: Duration) -> io::Result<Frame<'a>> {
        // The shared video service already paces capture from the active QoS profile.
        self.pixels = read_frame(&self.address, self.uid, &mut self.png)?;
        Ok(Frame::PixelBuffer(PixelBuffer::new(
            self.pixels.as_raw(),
            Pixfmt::RGBA,
            self.pixels.width() as usize,
            self.pixels.height() as usize,
        )))
    }
}

pub(super) fn capturer(current: usize) -> ResultType<super::video_service::CapturerInfo> {
    let capture = CAPTURE.lock().unwrap().clone();
    let Some(capture) = capture else {
        bail!("GDM capture has not been authorized");
    };
    if current != 0 {
        bail!("The Wayland greeter shares one physical monitor");
    }
    let capturer: Box<dyn TraitCapturer> = match capture.source {
        Source::Png => Box::new(png_capturer(&capture.session)?),
        #[cfg(feature = "drm")]
        Source::Drm(output) => Box::new(crate::ipc::drm::Capturer::for_greeter(
            &output,
            &capture.session,
        )?),
    };
    Ok(super::video_service::CapturerInfo {
        origin: (0, 0),
        width: capture.display.width as usize,
        height: capture.display.height as usize,
        ndisplay: 1,
        current,
        privacy_mode_id: 0,
        _capturer_privacy_mode_id: 0,
        capturer,
    })
}

fn png_capturer(session: &PhysicalGreeterSession) -> ResultType<GreeterCapturer> {
    if !physical_greeter_session()
        .is_some_and(|active| active.id == session.id && active.uid == session.uid)
    {
        bail!("The physical Wayland greeter session changed");
    }
    let uid = session.uid;
    let address = video_address(uid)?;
    let mut png = Vec::new();
    let pixels = read_frame(&address, uid, &mut png)?;
    Ok(GreeterCapturer {
        address,
        uid,
        png,
        pixels,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageEncoder;

    #[test]
    fn greeter_capture_decodes_rgba_and_rejects_invalid_payloads() {
        let pixels = [11, 23, 49, 255, 10, 71, 8, 255];
        let mut encoded = Vec::new();
        image::codecs::png::PngEncoder::new(&mut encoded)
            .write_image(&pixels, 2, 1, image::ColorType::Rgba8)
            .unwrap();
        assert_eq!(decode_frame(&encoded).unwrap().as_raw().as_slice(), pixels);
        assert!(decode_frame(b"not a PNG").is_err());
    }

    #[test]
    fn greeter_capture_returns_frames_on_consecutive_video_service_ticks() {
        use std::{io::Write, os::unix::net::UnixListener};

        let address = SocketAddr::from_abstract_name(format!(
            "rustadmin-greeter-cadence-test-{}",
            std::process::id()
        ))
        .unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        let uid = nix::unistd::geteuid().as_raw();
        let sender = std::thread::spawn(move || {
            for pixels in [[1, 2, 3, 255], [4, 5, 6, 255]] {
                let (mut stream, _) = listener.accept().unwrap();
                image::codecs::png::PngEncoder::new(&mut stream)
                    .write_image(&pixels, 1, 1, image::ColorType::Rgba8)
                    .unwrap();
                stream.flush().unwrap();
            }
        });
        let mut capturer = GreeterCapturer {
            address,
            uid,
            png: Vec::new(),
            pixels: image::RgbaImage::new(1, 1),
        };
        // The Movie pacer uses a zero capture wait because it already owns the cadence.
        assert!(capturer.frame(Duration::ZERO).is_ok());
        assert_eq!(capturer.pixels.as_raw().as_slice(), [1, 2, 3, 255]);
        assert!(capturer.frame(Duration::ZERO).is_ok());
        assert_eq!(capturer.pixels.as_raw().as_slice(), [4, 5, 6, 255]);
        sender.join().unwrap();
    }

    #[test]
    fn greeter_accepts_input_and_video_feedback_but_ignores_host_actions() {
        let mut request = Message::new();
        let mut event = hbb_common::message_proto::Misc::new();
        event.set_refresh_video(true);
        request.set_misc(event);
        assert!(accepts_viewer_message(&request));
        request.set_key_event(hbb_common::message_proto::KeyEvent::new());
        assert!(accepts_viewer_message(&request));
        request.set_mouse_event(hbb_common::message_proto::MouseEvent::new());
        assert!(accepts_viewer_message(&request));
        request.set_clipboard(hbb_common::message_proto::Clipboard::new());
        assert!(!accepts_viewer_message(&request));
        let mut event = hbb_common::message_proto::Misc::new();
        event.set_restart_remote_device(true);
        request.set_misc(event);
        assert!(!accepts_viewer_message(&request));
    }
}

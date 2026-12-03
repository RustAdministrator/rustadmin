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
        unix::{
            fs::MetadataExt,
            net::{SocketAddr, UnixStream},
        },
    },
    process::Command,
    sync::Mutex,
    time::{Duration, Instant},
};

mod input;
pub(super) use input::GreeterInput;

const MAX_PNG_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DIMENSION: u32 = 8192;
const FRAME_INTERVAL: Duration = Duration::from_millis(750);
static GREETER_UID: Mutex<Option<u32>> = Mutex::new(None);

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
    GREETER_UID.lock().unwrap().is_some()
}

fn physical_greeter_uid() -> Option<u32> {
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
            "Remote",
        ])
        .output()
        .ok()?;
    if !session.status.success() {
        return None;
    }
    let properties = std::str::from_utf8(&session.stdout).ok()?;
    for property in ["Class=greeter", "Type=wayland", "Seat=seat0", "Remote=no"] {
        if !properties.lines().any(|line| line == property) {
            return None;
        }
    }
    properties
        .lines()
        .find_map(|line| line.strip_prefix("User="))?
        .parse::<u32>()
        .ok()
        .filter(|uid| *uid != 0)
}

pub(super) fn probe() -> Option<DisplayInfo> {
    if std::fs::metadata("/proc/self").ok()?.uid() != 0 {
        return None;
    }
    let uid = physical_greeter_uid()?;
    let frame = match read_frame(uid) {
        Ok(frame) => frame,
        Err(error) => {
            hbb_common::log::debug!("Physical GDM capture unavailable: {error}");
            return None;
        }
    };
    *GREETER_UID.lock().unwrap() = Some(uid);
    Some(DisplayInfo {
        name: "GDM primary monitor".to_owned(),
        width: frame.width() as i32,
        height: frame.height() as i32,
        online: true,
        scale: 1.0,
        cursor_embedded: true,
        ..Default::default()
    })
}

fn read_frame(uid: u32) -> io::Result<image::RgbaImage> {
    let address = SocketAddr::from_abstract_name(format!("rustadmin-greeter-video-{uid}"))?;
    let stream = UnixStream::connect_addr(&address)?;
    if crate::ipc::peer_uid_from_fd(stream.as_raw_fd()) != Some(uid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "Unexpected GDM capture peer",
        ));
    }
    stream.set_read_timeout(Some(Duration::from_secs(3)))?;
    let mut png = Vec::new();
    stream.take(MAX_PNG_BYTES + 1).read_to_end(&mut png)?;
    decode_frame(&png)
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
    uid: u32,
    pixels: image::RgbaImage,
    next_frame: Instant,
}

impl TraitCapturer for GreeterCapturer {
    fn frame<'a>(&'a mut self, timeout: Duration) -> io::Result<Frame<'a>> {
        let wait = self.next_frame.saturating_duration_since(Instant::now());
        if !wait.is_zero() {
            std::thread::sleep(wait.min(timeout));
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.next_frame = Instant::now() + FRAME_INTERVAL;
        self.pixels = read_frame(self.uid)?;
        Ok(Frame::PixelBuffer(PixelBuffer::new(
            self.pixels.as_raw(),
            Pixfmt::RGBA,
            self.pixels.width() as usize,
            self.pixels.height() as usize,
        )))
    }
}

pub(super) fn capturer(current: usize) -> ResultType<super::video_service::CapturerInfo> {
    let uid = *GREETER_UID.lock().unwrap();
    let Some(uid) = uid else {
        bail!("GDM capture has not been authorized");
    };
    if current != 0 {
        bail!("The GDM prototype shares the primary display");
    }
    let pixels = read_frame(uid)?;
    Ok(super::video_service::CapturerInfo {
        origin: (0, 0),
        width: pixels.width() as usize,
        height: pixels.height() as usize,
        ndisplay: 1,
        current,
        privacy_mode_id: 0,
        _capturer_privacy_mode_id: 0,
        capturer: Box::new(GreeterCapturer {
            uid,
            pixels,
            next_frame: Instant::now(),
        }),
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

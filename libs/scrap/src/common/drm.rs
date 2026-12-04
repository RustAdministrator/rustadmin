//! The packet subset of RustDesk's libdrmtap bridge. Export runs in the system
//! service and pixel conversion runs in the user session.
use super::Pixfmt;
use hbb_common::{libc, libloading::Library, log, ResultType};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{c_char, c_int, c_void, CString},
    io,
    os::fd::RawFd,
    ptr::{self, NonNull},
    sync::OnceLock,
};

pub const LIBRARY_PATH: &str = "/usr/lib/rustadmin/libdrmtap.so.0";
pub const MAX_PACKET_BYTES: usize = 1024;
pub const MAX_PACKET_FDS: usize = 16;
const MAX_DIMENSION: u32 = 8192;
const MAX_FRAME_BYTES: usize = MAX_DIMENSION as usize * MAX_DIMENSION as usize * 4;

#[repr(C)]
struct RawConfig {
    device_path: *const c_char,
    crtc_id: u32,
    helper_path: *const c_char,
    debug: c_int,
}

#[repr(C)]
struct RawDevice {
    path: [c_char; 64],
    render_node: [c_char; 64],
    driver: [c_char; 32],
    display_count: u32,
}

#[repr(C)]
struct RawDisplay {
    crtc_id: u32,
    connector_id: u32,
    name: [c_char; 32],
    x: u32,
    y: u32,
    width: u32,
    height: u32,
    refresh_hz: u32,
    active: c_int,
}

#[repr(C)]
struct RawPacket {
    bytes: [u8; MAX_PACKET_BYTES],
    len: u32,
    nfds: u32,
    fds: [c_int; MAX_PACKET_FDS],
}

#[repr(C)]
struct RawFrame {
    data: *mut c_void,
    dma_buf_fd: c_int,
    width: u32,
    height: u32,
    stride: u32,
    format: u32,
    modifier: u64,
    fb_id: u32,
    private: *mut c_void,
}

// The 0.6 packet ABI and field layouts are shared with upstream RustDesk.
struct Drmtap {
    _library: Library,
    open: unsafe extern "C" fn(*const RawConfig) -> *mut c_void,
    open_render: unsafe extern "C" fn(*const c_char) -> *mut c_void,
    close: unsafe extern "C" fn(*mut c_void),
    list_devices: unsafe extern "C" fn(*mut RawDevice, c_int) -> c_int,
    list_displays: unsafe extern "C" fn(*mut c_void, *mut RawDisplay, c_int) -> c_int,
    grab_packet: unsafe extern "C" fn(*mut c_void, *mut RawPacket) -> c_int,
    release_packet: unsafe extern "C" fn(*mut RawPacket),
    convert_packet: unsafe extern "C" fn(
        *mut c_void,
        *const u8,
        usize,
        *const RawFd,
        usize,
        *mut RawFrame,
    ) -> c_int,
}

fn library() -> ResultType<&'static Drmtap> {
    static LIBRARY: OnceLock<Option<Drmtap>> = OnceLock::new();
    LIBRARY
        .get_or_init(|| match load_library() {
            Ok(lib) => Some(lib),
            Err(error) => {
                log::warn!("DRM capture unavailable: {error}");
                None
            }
        })
        .as_ref()
        .ok_or_else(|| hbb_common::anyhow::anyhow!("libdrmtap packet API is unavailable"))
}

fn load_library() -> ResultType<Drmtap> {
    // SAFETY: both processes use only the packaged library at an absolute path.
    // Verify the ABI before resolving the typed functions and keep the library alive.
    unsafe {
        let library = Library::new(LIBRARY_PATH)?;
        let version = library.get::<unsafe extern "C" fn() -> c_int>(b"drmtap_version")?();
        let (mut current, mut oldest) = (0, 0);
        library.get::<unsafe extern "C" fn(*mut u32, *mut u32)>(b"drmtap_abi")?(
            &mut current,
            &mut oldest,
        );
        if version >> 8 != 6 || !(oldest..=current).contains(&2) {
            hbb_common::bail!("Unsupported libdrmtap packet ABI");
        }
        Ok(Drmtap {
            open: *library.get(b"drmtap_open")?,
            open_render: *library.get(b"drmtap_open_render")?,
            close: *library.get(b"drmtap_close")?,
            list_devices: *library.get(b"drmtap_list_devices")?,
            list_displays: *library.get(b"drmtap_list_displays")?,
            grab_packet: *library.get(b"drmtap_grab_packet")?,
            release_packet: *library.get(b"drmtap_packet_release")?,
            convert_packet: *library.get(b"drmtap_convert_packet")?,
            _library: library,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct OutputId {
    pub card: String,
    pub connector: u32,
    pub crtc: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Output {
    pub id: OutputId,
    pub name: String,
    pub render_node: String,
    pub width: u32,
    pub height: u32,
}

fn c_string(field: &[c_char]) -> String {
    let bytes: Vec<_> = field
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c as u8)
        .collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

fn node_path(path: &str, prefix: &str) -> ResultType<CString> {
    let canonical = std::fs::canonicalize(path)?;
    let valid = canonical.parent() == Some(std::path::Path::new("/dev/dri"))
        && canonical
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(prefix))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|c| c.is_ascii_digit()));
    if !valid {
        hbb_common::bail!("Invalid DRM device path");
    }
    Ok(CString::new(
        canonical.into_os_string().into_encoded_bytes(),
    )?)
}

struct Context {
    ptr: NonNull<c_void>,
    lib: &'static Drmtap,
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: this Context uniquely owns the pointer supplied by libdrmtap.
        unsafe { (self.lib.close)(self.ptr.as_ptr()) };
    }
}

pub fn outputs() -> ResultType<Vec<Output>> {
    let lib = library()?;
    // SAFETY: the C structs contain only integers and fixed arrays; the zeroed
    // buffers have the capacity passed to the library.
    let devices: [RawDevice; 16] = unsafe { std::mem::zeroed() };
    let mut devices = devices;
    let count = unsafe { (lib.list_devices)(devices.as_mut_ptr(), devices.len() as c_int) };
    let mut outputs = Vec::new();
    for device in devices.iter().take(count.max(0) as usize) {
        let card = c_string(&device.path);
        let render_node = c_string(&device.render_node);
        if render_node.is_empty() || device.display_count == 0 {
            continue;
        }
        let Ok(exporter) = Exporter::open(&OutputId {
            card: card.clone(),
            connector: 0,
            crtc: 0,
        }) else {
            continue;
        };
        let mut displays: [RawDisplay; 16] = unsafe { std::mem::zeroed() };
        let count = unsafe {
            (lib.list_displays)(
                exporter.0.ptr.as_ptr(),
                displays.as_mut_ptr(),
                displays.len() as c_int,
            )
        };
        for display in displays.iter().take(count.max(0) as usize) {
            if display.active == 0 || !valid_size(display.width, display.height) {
                continue;
            }
            outputs.push(Output {
                id: OutputId {
                    card: card.clone(),
                    connector: display.connector_id,
                    crtc: display.crtc_id,
                },
                name: c_string(&display.name),
                render_node: render_node.clone(),
                width: display.width,
                height: display.height,
            });
        }
    }
    Ok(outputs)
}

pub struct Exporter(Context);

impl Exporter {
    pub fn open(id: &OutputId) -> ResultType<Self> {
        let lib = library()?;
        let card = node_path(&id.card, "card")?;
        let config = RawConfig {
            device_path: card.as_ptr(),
            crtc_id: id.crtc,
            helper_path: ptr::null(),
            debug: 0,
        };
        // SAFETY: the config and the device path live through the call.
        let ptr = NonNull::new(unsafe { (lib.open)(&config) })
            .ok_or_else(|| hbb_common::anyhow::anyhow!("Could not open DRM output"))?;
        Ok(Self(Context { ptr, lib }))
    }

    pub fn grab(&mut self) -> io::Result<Packet> {
        // SAFETY: owner and output storage are valid; the packet owns its fds
        // only after a successful call and its Drop releases them exactly once.
        let mut raw: RawPacket = unsafe { std::mem::zeroed() };
        let result = unsafe { (self.0.lib.grab_packet)(self.0.ptr.as_ptr(), &mut raw) };
        if result < 0 {
            if result == -libc::E2BIG {
                // More planes are lit than the packet can carry and none covers
                // the output. Keep the previous image until scanout changes.
                return Err(io::ErrorKind::WouldBlock.into());
            }
            return Err(frame_error(-result));
        }
        let packet = Packet {
            raw,
            lib: self.0.lib,
        };
        if !(1..=MAX_PACKET_BYTES).contains(&(packet.raw.len as usize))
            || !(1..=MAX_PACKET_FDS).contains(&(packet.raw.nfds as usize))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(packet)
    }
}

pub struct Packet {
    raw: RawPacket,
    lib: &'static Drmtap,
}

impl Packet {
    pub fn bytes(&self) -> &[u8] {
        &self.raw.bytes[..self.raw.len as usize]
    }

    pub fn fds(&self) -> &[RawFd] {
        &self.raw.fds[..self.raw.nfds as usize]
    }
}

impl Drop for Packet {
    fn drop(&mut self) {
        // SAFETY: libdrmtap initialized and owns the fds in this packet.
        unsafe { (self.lib.release_packet)(&mut self.raw) };
    }
}

pub struct Converter(Context);

impl Converter {
    pub fn open(render_node: &str) -> ResultType<Self> {
        let lib = library()?;
        let node = node_path(render_node, "renderD")?;
        // SAFETY: node is a valid render-node C string for this call.
        let ptr = NonNull::new(unsafe { (lib.open_render)(node.as_ptr()) })
            .ok_or_else(|| hbb_common::anyhow::anyhow!("Could not open DRM render node"))?;
        Ok(Self(Context { ptr, lib }))
    }

    /// Pixels remain valid until the next conversion or closing this context.
    pub fn convert(
        &mut self,
        bytes: &[u8],
        fds: &[RawFd],
    ) -> io::Result<(&[u8], u32, u32, Pixfmt)> {
        // SAFETY: all slices live through the call, output storage is valid,
        // and libdrmtap owns the returned pixels for the borrow of self.
        let mut frame: RawFrame = unsafe { std::mem::zeroed() };
        let result = unsafe {
            (self.0.lib.convert_packet)(
                self.0.ptr.as_ptr(),
                bytes.as_ptr(),
                bytes.len(),
                fds.as_ptr(),
                fds.len(),
                &mut frame,
            )
        };
        if result < 0 {
            return Err(frame_error(-result));
        }
        let stride = frame.stride as usize;
        let len = stride
            .checked_mul(frame.height as usize)
            .filter(|&n| n <= MAX_FRAME_BYTES);
        let Some(len) = len.filter(|_| {
            !frame.data.is_null()
                && valid_size(frame.width, frame.height)
                && stride >= frame.width as usize * 4
        }) else {
            return Err(io::ErrorKind::InvalidData.into());
        };
        let format = match frame.format.to_le_bytes() {
            [0, 0, 0, 0] | [b'X' | b'A', b'R', b'2', b'4'] => Pixfmt::BGRA,
            [b'X' | b'A', b'B', b'2', b'4'] => Pixfmt::RGBA,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        };
        // SAFETY: the successful converter provides stride * height bytes,
        // and the checks above bound the returned slice.
        let pixels = unsafe { std::slice::from_raw_parts(frame.data.cast::<u8>(), len) };
        Ok((pixels, frame.width, frame.height, format))
    }
}

fn frame_error(errno: c_int) -> io::Error {
    match errno {
        libc::EAGAIN | libc::EBUSY | libc::EINTR => io::ErrorKind::WouldBlock.into(),
        _ => io::Error::from_raw_os_error(errno),
    }
}

fn valid_size(width: u32, height: u32) -> bool {
    (1..=MAX_DIMENSION).contains(&width) && (1..=MAX_DIMENSION).contains(&height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transient_frame_errors_keep_capture_open() {
        for errno in [libc::EAGAIN, libc::EBUSY, libc::EINTR] {
            assert_eq!(frame_error(errno).kind(), io::ErrorKind::WouldBlock);
        }
        for errno in [libc::EINVAL, libc::ENODEV, libc::EACCES] {
            assert_eq!(frame_error(errno).raw_os_error(), Some(errno));
        }
    }
}

use crate::{
    common::input::*, server::input_service::control_key_value_to_key, uinput::service::map_key,
};
use hbb_common::{
    keyboard::MAX_COMMITTED_TEXT_BYTES,
    message_proto::{key_event, DisplayInfo, KeyEvent, KeyboardMode, MouseEvent},
};
use std::{
    io::{self, Read, Write},
    os::{
        fd::AsRawFd,
        linux::net::SocketAddrExt,
        unix::net::{SocketAddr, UnixStream},
    },
    time::Duration,
};

const COORDINATE_SCALE: i64 = 1_000_000;

// Fixed-size little-endian commands shared with the GNOME Shell companion.
#[repr(i32)]
enum Command {
    Move = 1,
    Button = 2,
    Scroll = 3,
    Key = 4,
    Text = 5,
    Reset = 6,
}

pub(crate) struct GreeterInput {
    stream: UnixStream,
    width: i32,
    height: i32,
}

impl GreeterInput {
    pub(crate) fn connect(display: &DisplayInfo) -> io::Result<Self> {
        let uid = (*super::GREETER_UID.lock().unwrap())
            .ok_or_else(|| io::Error::from(io::ErrorKind::NotConnected))?;
        let address = SocketAddr::from_abstract_name(format!("rustadmin-greeter-input-{uid}"))?;
        let mut stream = UnixStream::connect_addr(&address)?;
        if crate::ipc::peer_uid_from_fd(stream.as_raw_fd()) != Some(uid) {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        stream.set_read_timeout(Some(Duration::from_secs(1)))?;
        stream.set_write_timeout(Some(Duration::from_millis(100)))?;
        let mut ready = [0];
        stream.read_exact(&mut ready)?;
        if ready != [1] {
            return Err(io::Error::from(io::ErrorKind::InvalidData));
        }
        Ok(Self {
            stream,
            width: display.width,
            height: display.height,
        })
    }

    fn send(&mut self, command: Command, a: i32, b: i32) -> io::Result<()> {
        let mut packet = [0; 12];
        packet[..4].copy_from_slice(&(command as i32).to_le_bytes());
        packet[4..8].copy_from_slice(&a.to_le_bytes());
        packet[8..].copy_from_slice(&b.to_le_bytes());
        self.stream.write_all(&packet)
    }

    pub(crate) fn reset(&mut self) -> io::Result<()> {
        self.send(Command::Reset, 0, 0)
    }

    pub(crate) fn mouse(&mut self, event: &MouseEvent) -> io::Result<()> {
        let event_type = event.mask & MOUSE_TYPE_MASK;
        match event_type {
            MOUSE_TYPE_MOVE => {
                let x = normalize(event.x, self.width);
                let y = normalize(event.y, self.height);
                self.send(Command::Move, x, y)?;
            }
            MOUSE_TYPE_DOWN | MOUSE_TYPE_UP => {
                let button = match event.mask >> 3 {
                    MOUSE_BUTTON_LEFT => 1,
                    MOUSE_BUTTON_WHEEL => 2,
                    MOUSE_BUTTON_RIGHT => 3,
                    _ => return Ok(()),
                };
                self.send(
                    Command::Button,
                    button,
                    i32::from(event_type == MOUSE_TYPE_DOWN),
                )?;
            }
            MOUSE_TYPE_WHEEL | MOUSE_TYPE_TRACKPAD => {
                if event.y != 0 {
                    self.send(Command::Scroll, i32::from(event.y < 0), 0)?;
                }
                if event.x != 0 {
                    self.send(Command::Scroll, 2 + i32::from(event.x < 0), 0)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn key(&mut self, event: &KeyEvent) -> io::Result<()> {
        let state = if event.press {
            2
        } else {
            i32::from(event.down)
        };
        match event.union.as_ref() {
            Some(key_event::Union::Chr(code))
                if matches!(
                    event.mode.enum_value(),
                    Ok(KeyboardMode::Map | KeyboardMode::Translate)
                ) =>
            {
                // Linux wire key codes use the XKB offset of 8.
                if (9..=0x307).contains(code) {
                    self.send(Command::Key, (*code as i32) - 8, state)?;
                }
            }
            Some(key_event::Union::ControlKey(key)) => {
                if let Some(key) = control_key_value_to_key(key.value()) {
                    if let Ok((code, _)) = map_key(&key) {
                        self.send(Command::Key, i32::from(code.code()), state)?;
                    }
                }
            }
            Some(key_event::Union::Chr(value) | key_event::Union::Unicode(value)) if state != 0 => {
                if let Some(character) = char::from_u32(*value) {
                    self.text_character(character)?;
                }
            }
            Some(key_event::Union::Seq(text)) if text.len() <= MAX_COMMITTED_TEXT_BYTES => {
                for character in text.chars() {
                    self.text_character(character)?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn text_character(&mut self, character: char) -> io::Result<()> {
        if !character.is_control() {
            self.send(Command::Text, character as i32, 0)?;
        }
        Ok(())
    }
}

fn normalize(value: i32, size: i32) -> i32 {
    let size = size.max(1);
    ((i64::from(value.clamp(0, size - 1)) * COORDINATE_SCALE) / i64::from(size)) as i32
}

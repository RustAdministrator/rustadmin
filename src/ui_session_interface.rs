use crate::{
    common::{get_supported_keyboard_modes, is_keyboard_mode_supported},
    input::{
        MOUSE_BUTTON_LEFT, MOUSE_BUTTON_RIGHT, MOUSE_TYPE_DOWN, MOUSE_TYPE_MASK,
        MOUSE_TYPE_TRACKPAD, MOUSE_TYPE_UP, MOUSE_TYPE_WHEEL,
    },
    ui_interface::use_texture_render,
};
use async_trait::async_trait;
use bytes::Bytes;
use hbb_common::bail;
#[cfg(all(target_os = "windows", not(feature = "flutter")))]
use hbb_common::config::keys;
#[cfg(not(feature = "flutter"))]
use hbb_common::fs;
use hbb_common::{
    allow_err,
    config::{Config, LocalConfig, PeerConfig},
    get_version_number, log,
    message_proto::*,
    resource_policy::ResourceMode,
    rendezvous_proto::ConnType,
    tokio::{
        self,
        sync::{mpsc, oneshot},
        time::{Duration as TokioDuration, Instant},
    },
    whoami, ResultType, Stream,
};
use rdev::{Event, EventType::*, KeyCode};
#[cfg(feature = "flutter")]
use serde_json::json;
#[cfg(any(
    all(feature = "vram", feature = "flutter"),
    all(target_os = "android", feature = "mediacodec")
))]
use std::ffi::c_void;
use std::{
    collections::HashMap,
    ops::{Deref, DerefMut},
    str::FromStr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex, RwLock,
    },
    time::SystemTime,
};
use uuid::Uuid;

use crate::client::io_loop::Remote;
use crate::client::{
    check_if_retry, handle_hash, handle_login_error, handle_login_from_ui, handle_test_delay,
    input_os_password, send_mouse, send_pointer_device_event, show_sign_in, DisplayMediaIntent,
    FileManager, Key, LoginConfigHandler, QualityStatus, RenderFrameContext, RenderFrameOutcome,
    KEY_MAP,
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::common::GrabState;
use crate::keyboard;
use crate::keyboard_input_policy::{
    KeyboardInputPreference, OPTION_KEYBOARD_INPUT_MODE_V2, OPTION_MOBILE_PHYSICAL_KEY_INPUT,
};
use crate::{client::Data, client::Interface};

const CHANGE_RESOLUTION_VALID_TIMEOUT_SECS: u64 = 15;

#[derive(Default)]
pub(crate) struct KeyboardInputSendState {
    round: u32,
    epoch: u64,
    sequence: u64,
    pressed_hid_usages: HashMap<u32, KeyboardFamily>,
    detected_family: Option<KeyboardFamily>,
}

impl KeyboardInputSendState {
    // Extend the existing pressed-key owner: repeats and releases retain the
    // family chosen on key-down, even if a preference/detected device changes.
    fn physical_context(
        &mut self,
        usage: u32,
        down: bool,
        family: KeyboardFamily,
    ) -> (bool, u32, KeyboardFamily) {
        let (repeat, family) = if down {
            let repeat = self.pressed_hid_usages.contains_key(&usage);
            let family = *self.pressed_hid_usages.entry(usage).or_insert(family);
            (repeat, family)
        } else {
            (
                false,
                self.pressed_hid_usages.remove(&usage).unwrap_or(family),
            )
        };
        let mask = self
            .pressed_hid_usages
            .keys()
            .filter_map(|usage| keyboard_v2_modifier_bit(*usage))
            .fold(0, |mask, bit| mask | bit);
        (repeat, mask, family)
    }
}

fn legacy_soft_keyboard_physical_input(
    preference: KeyboardInputPreference,
    is_mobile: bool,
    literal: bool,
) -> bool {
    !literal && preference.physical_keys_enabled(is_mobile)
}

fn mobile_soft_keyboard_mode(
    physical_key_input: bool,
    peer_platform: &str,
    translate_supported: bool,
) -> KeyboardMode {
    if physical_key_input && peer_platform == "Windows" && translate_supported {
        KeyboardMode::Translate
    } else {
        KeyboardMode::Legacy
    }
}

fn mobile_scan_code_text(
    physical_key_input: bool,
    peer_platform: &str,
    translate_supported: bool,
) -> bool {
    physical_key_input && peer_platform == "Windows" && translate_supported
}

fn mobile_physical_keyboard_mode(
    physical_key_input: bool,
    peer_platform: &str,
    map_supported: bool,
    configured_mode: &str,
) -> String {
    if physical_key_input && peer_platform == "Windows" && map_supported {
        KeyboardMode::Map.to_string()
    } else {
        configured_mode.to_owned()
    }
}

fn split_committed_text(value: &str, max_bytes: usize) -> Vec<&str> {
    if value.is_empty() || max_bytes == 0 {
        return Vec::new();
    }
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < value.len() {
        let mut end = value.len().min(start.saturating_add(max_bytes));
        while end > start && !value.is_char_boundary(end) {
            end -= 1;
        }
        if end == start {
            return Vec::new();
        }
        chunks.push(&value[start..end]);
        start = end;
    }
    chunks
}

fn keyboard_v2_modifier_bit(usage: u32) -> Option<u32> {
    match usage {
        0xe0 | 0xe4 => Some(hbb_common::keyboard::KEYBOARD_MODIFIER_CONTROL),
        0xe1 | 0xe5 => Some(hbb_common::keyboard::KEYBOARD_MODIFIER_SHIFT),
        0xe2 | 0xe6 => Some(hbb_common::keyboard::KEYBOARD_MODIFIER_ALT),
        0xe3 | 0xe7 => Some(hbb_common::keyboard::KEYBOARD_MODIFIER_META),
        _ => None,
    }
}

#[cfg(test)]
fn keyboard_v2_modifier_mask(pressed: &std::collections::HashSet<u32>) -> u32 {
    pressed
        .iter()
        .filter_map(|usage| keyboard_v2_modifier_bit(*usage))
        .fold(0, |mask, bit| mask | bit)
}

fn keyboard_v2_lock_mask(lock_modes: i32) -> u32 {
    let mut mask = 0;
    if lock_modes & (1 << 1) != 0 {
        mask |= hbb_common::keyboard::KEYBOARD_LOCK_CAPS;
    }
    if lock_modes & (1 << 2) != 0 {
        mask |= hbb_common::keyboard::KEYBOARD_LOCK_NUM;
    }
    if lock_modes & (1 << 3) != 0 {
        mask |= hbb_common::keyboard::KEYBOARD_LOCK_SCROLL;
    }
    mask
}

#[derive(Clone, Default)]
pub struct Session<T: InvokeUiSession> {
    pub password: String,
    pub args: Vec<String>,
    pub lc: Arc<RwLock<LoginConfigHandler>>,
    pub sender: Arc<RwLock<Option<mpsc::UnboundedSender<Data>>>>,
    pub ui_handler: T,
    pub server_keyboard_enabled: Arc<RwLock<bool>>,
    pub server_file_transfer_enabled: Arc<RwLock<bool>>,
    pub server_clipboard_enabled: Arc<RwLock<bool>>,
    pub last_change_display: Arc<Mutex<ChangeDisplayRecord>>,
    pub connection_round_state: Arc<Mutex<ConnectionRoundState>>,
    pub last_remote_activity: Arc<Mutex<Option<Instant>>>,
    pub printer_names: Arc<RwLock<HashMap<i32, String>>>,
    // Indicate whether the session is reconnected.
    // Used to auto start file transfer after reconnection.
    pub reconnect_count: Arc<AtomicUsize>,
    pub last_audit_note: Arc<Mutex<String>>,
    pub audit_guid: Arc<Mutex<String>>,
    pub direct_trust_response: Arc<Mutex<Option<oneshot::Sender<bool>>>>,
    pub direct_pairing_passphrase_response: Arc<Mutex<Option<oneshot::Sender<Option<String>>>>>,
    pub(crate) keyboard_input_send_state: Arc<Mutex<KeyboardInputSendState>>,
    pub(crate) viewer_resources: Arc<Mutex<crate::resource_policy::ViewerResources>>,
}

#[derive(Clone)]
pub struct SessionPermissionConfig {
    pub lc: Arc<RwLock<LoginConfigHandler>>,
    pub server_keyboard_enabled: Arc<RwLock<bool>>,
    pub server_file_transfer_enabled: Arc<RwLock<bool>>,
    pub server_clipboard_enabled: Arc<RwLock<bool>>,
}

pub struct ChangeDisplayRecord {
    time: Instant,
    display: i32,
    width: i32,
    height: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ConnectionState {
    Connecting,
    AwaitingUserApproval,
    Connected,
    Disconnected,
}

/// Sole authority for native connection attempts; UI views and worker handles
/// are resources, not evidence that a transport is running.
pub struct ConnectionRoundState {
    round: u32,
    state: ConnectionState,
    changed_at: Instant,
}

impl ConnectionRoundState {
    fn try_start(&mut self, reconnect: bool) -> Option<u32> {
        match self.state {
            ConnectionState::Connecting | ConnectionState::AwaitingUserApproval => return None,
            ConnectionState::Connected if !reconnect => return None,
            _ => {}
        }
        self.round = self.round.wrapping_add(1);
        self.state = ConnectionState::Connecting;
        self.changed_at = Instant::now();
        Some(self.round)
    }

    pub fn set_connected(&mut self, round: u32) -> bool {
        if self.round != round || self.state != ConnectionState::Connecting {
            return false;
        }
        self.state = ConnectionState::Connected;
        self.changed_at = Instant::now();
        true
    }

    pub fn set_disconnected(&mut self, round: u32) -> bool {
        if self.round != round {
            false
        } else {
            self.state = ConnectionState::Disconnected;
            self.changed_at = Instant::now();
            true
        }
    }
}

impl Default for ConnectionRoundState {
    fn default() -> Self {
        Self {
            round: 0,
            state: ConnectionState::Disconnected,
            changed_at: Instant::now(),
        }
    }
}

const USER_APPROVAL_TIMEOUT: TokioDuration = TokioDuration::from_secs(120);

// The connection owner, not a second liveness flag, owns interactive waits.
struct UserApprovalGuard {
    state: Arc<Mutex<ConnectionRoundState>>,
    round: u32,
}

impl UserApprovalGuard {
    fn begin(state: Arc<Mutex<ConnectionRoundState>>) -> ResultType<Self> {
        let round = {
            let mut current = state.lock().unwrap();
            if current.state != ConnectionState::Connecting {
                bail!("Handshake failed: connection is no longer awaiting authentication");
            }
            current.state = ConnectionState::AwaitingUserApproval;
            current.changed_at = Instant::now();
            current.round
        };
        Ok(Self { state, round })
    }

    fn with_current(&self, action: impl FnOnce()) -> bool {
        let current = self.state.lock().unwrap();
        if current.round != self.round || current.state != ConnectionState::AwaitingUserApproval {
            return false;
        }
        action();
        true
    }
}

impl Drop for UserApprovalGuard {
    fn drop(&mut self) {
        let mut current = self.state.lock().unwrap();
        if current.round == self.round && current.state == ConnectionState::AwaitingUserApproval {
            current.state = ConnectionState::Connecting;
            current.changed_at = Instant::now();
        }
    }
}

pub(crate) struct ConnectionAttempt {
    round: u32,
    sender: mpsc::UnboundedSender<Data>,
    receiver: mpsc::UnboundedReceiver<Data>,
}

struct ConnectionAttemptLifetime<T: InvokeUiSession> {
    session: Session<T>,
    round: u32,
}

impl<T: InvokeUiSession> Drop for ConnectionAttemptLifetime<T> {
    fn drop(&mut self) {
        self.session.finish_connection_attempt(self.round);
    }
}

impl Default for ChangeDisplayRecord {
    fn default() -> Self {
        Self {
            time: Instant::now()
                - TokioDuration::from_secs(CHANGE_RESOLUTION_VALID_TIMEOUT_SECS + 1),
            display: 0,
            width: 0,
            height: 0,
        }
    }
}

impl ChangeDisplayRecord {
    fn new(display: i32, width: i32, height: i32) -> Self {
        Self {
            time: Instant::now(),
            display,
            width,
            height,
        }
    }

    pub fn is_the_same_record(&self, display: i32, width: i32, height: i32) -> bool {
        self.time.elapsed().as_secs() < CHANGE_RESOLUTION_VALID_TIMEOUT_SECS
            && self.display == display
            && self.width == width
            && self.height == height
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl SessionPermissionConfig {
    pub fn is_text_clipboard_required(&self) -> bool {
        *self.server_clipboard_enabled.read().unwrap()
            && *self.server_keyboard_enabled.read().unwrap()
            && !self.lc.read().unwrap().disable_clipboard.v
            && !self.lc.read().unwrap().view_only.v
            && self
                .lc
                .read()
                .unwrap()
                .is_local_to_remote_clipboard_allowed()
    }

    #[cfg(feature = "unix-file-copy-paste")]
    pub fn is_file_clipboard_required(&self) -> bool {
        *self.server_keyboard_enabled.read().unwrap()
            && *self.server_file_transfer_enabled.read().unwrap()
            && self.lc.read().unwrap().enable_file_copy_paste.v
            && !self.lc.read().unwrap().view_only.v
    }
}

impl<T: InvokeUiSession> Session<T> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn get_permission_config(&self) -> SessionPermissionConfig {
        SessionPermissionConfig {
            lc: self.lc.clone(),
            server_keyboard_enabled: self.server_keyboard_enabled.clone(),
            server_file_transfer_enabled: self.server_file_transfer_enabled.clone(),
            server_clipboard_enabled: self.server_clipboard_enabled.clone(),
        }
    }

    pub fn is_file_transfer(&self) -> bool {
        self.lc
            .read()
            .unwrap()
            .conn_type
            .eq(&ConnType::FILE_TRANSFER)
    }

    pub fn is_default(&self) -> bool {
        self.lc
            .read()
            .unwrap()
            .conn_type
            .eq(&ConnType::DEFAULT_CONN)
    }

    pub fn is_view_camera(&self) -> bool {
        self.lc.read().unwrap().conn_type.eq(&ConnType::VIEW_CAMERA)
    }

    pub fn is_terminal(&self) -> bool {
        self.lc.read().unwrap().conn_type.eq(&ConnType::TERMINAL)
    }

    pub fn is_port_forward(&self) -> bool {
        let conn_type = self.lc.read().unwrap().conn_type;
        conn_type == ConnType::PORT_FORWARD || conn_type == ConnType::RDP
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn is_rdp(&self) -> bool {
        self.lc.read().unwrap().conn_type.eq(&ConnType::RDP)
    }

    #[cfg(feature = "flutter")]
    pub fn is_multi_ui_session(&self) -> bool {
        self.ui_handler.is_multi_ui_session()
    }

    pub fn get_view_style(&self) -> String {
        self.lc.read().unwrap().view_style.clone()
    }

    pub fn get_scroll_style(&self) -> String {
        self.lc.read().unwrap().scroll_style.clone()
    }

    pub fn get_edge_scroll_edge_thickness(&self) -> i32 {
        self.lc.read().unwrap().edge_scroll_edge_thickness
    }

    pub fn get_image_quality(&self) -> String {
        self.lc.read().unwrap().image_quality.clone()
    }

    pub fn get_custom_image_quality(&self) -> Vec<i32> {
        self.lc.read().unwrap().custom_image_quality.clone()
    }

    pub fn get_peer_version(&self) -> i64 {
        self.lc.read().unwrap().version.clone()
    }

    pub fn get_trackpad_speed(&self) -> i32 {
        self.lc.read().unwrap().trackpad_speed
    }

    pub fn fallback_keyboard_mode(&self) -> String {
        let peer_version = self.get_peer_version();
        let platform = self.peer_platform();

        let supported_modes = get_supported_keyboard_modes(peer_version, &platform);
        if let Some(mode) = supported_modes.first() {
            return mode.to_string();
        } else {
            if self.get_peer_version() >= get_version_number("1.2.0") {
                return KeyboardMode::Map.to_string();
            } else {
                return KeyboardMode::Legacy.to_string();
            }
        }
    }

    // Caution: This function must be called after peer info is received.
    pub fn get_keyboard_mode(&self) -> String {
        let mode = self.lc.read().unwrap().keyboard_mode.clone();
        let keyboard_mode = KeyboardMode::from_str(&mode);

        // Note: peer_version is 0 before peer info is received.
        let peer_version = self.get_peer_version();
        let platform = self.peer_platform();

        // Saved keyboard mode still exists in this version.
        if let Ok(mode) = keyboard_mode {
            if is_keyboard_mode_supported(&mode, peer_version, &platform) {
                return mode.to_string();
            }
        }
        self.fallback_keyboard_mode()
    }

    pub fn is_keyboard_mode_supported(&self, mode: String) -> bool {
        if let Ok(mode) = KeyboardMode::from_str(&mode[..]) {
            crate::common::is_keyboard_mode_supported(
                &mode,
                self.get_peer_version(),
                &self.peer_platform(),
            )
        } else {
            false
        }
    }

    pub fn save_keyboard_mode(&self, value: String) {
        self.lc.write().unwrap().save_keyboard_mode(value);
        #[cfg(windows)]
        crate::keyboard::client::reset_local_language_shortcuts();
    }

    pub fn get_reverse_mouse_wheel(&self) -> String {
        self.lc.read().unwrap().reverse_mouse_wheel.clone()
    }

    pub fn get_displays_as_individual_windows(&self) -> String {
        self.lc
            .read()
            .unwrap()
            .displays_as_individual_windows
            .clone()
    }

    pub fn get_use_all_my_displays_for_the_remote_session(&self) -> String {
        self.lc
            .read()
            .unwrap()
            .use_all_my_displays_for_the_remote_session
            .clone()
    }

    pub fn save_reverse_mouse_wheel(&self, value: String) {
        self.lc.write().unwrap().save_reverse_mouse_wheel(value);
    }

    pub fn save_displays_as_individual_windows(&self, value: String) {
        self.lc
            .write()
            .unwrap()
            .save_displays_as_individual_windows(value);
    }

    pub fn save_use_all_my_displays_for_the_remote_session(&self, value: String) {
        self.lc
            .write()
            .unwrap()
            .save_use_all_my_displays_for_the_remote_session(value);
    }

    pub fn save_view_style(&self, value: String) {
        self.lc.write().unwrap().save_view_style(value);
    }

    pub fn save_scroll_style(&self, value: String) {
        self.lc.write().unwrap().save_scroll_style(value);
    }

    pub fn save_edge_scroll_edge_thickness(&self, value: i32) {
        self.lc
            .write()
            .unwrap()
            .save_edge_scroll_edge_thickness(value);
    }

    pub fn save_flutter_option(&self, k: String, v: String) {
        self.lc.write().unwrap().save_ui_flutter(k, v);
    }

    pub fn get_flutter_option(&self, k: String) -> String {
        self.lc.read().unwrap().get_ui_flutter(&k)
    }

    pub fn toggle_option(&self, name: String) {
        let msg = self.lc.write().unwrap().toggle_option(name.clone());
        #[cfg(all(target_os = "windows", not(feature = "flutter")))]
        if name == keys::OPTION_ENABLE_FILE_COPY_PASTE {
            self.send(Data::ToggleClipboardFile);
        }
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
    }

    pub fn toggle_privacy_mode(&self, impl_key: String, on: bool) {
        let mut misc = Misc::new();
        misc.set_toggle_privacy_mode(TogglePrivacyMode {
            impl_key,
            on,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    pub fn disconnect_shared_viewer(&self, target: i32) {
        let mut misc = Misc::new();
        misc.set_disconnect_shared_viewer(target);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(Data::Message(msg));
    }

    pub fn disconnect_other_viewers(&self) {
        let mut misc = Misc::new();
        misc.set_disconnect_other_viewers(true);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(Data::Message(msg));
    }

    pub fn request_permission(&self, name: String) {
        let mut request_id = hbb_common::rand::random::<u64>();
        if request_id == 0 {
            request_id = 1;
        }
        let mut misc = Misc::new();
        misc.set_session_permission_request(SessionPermissionRequest {
            request_id,
            name,
            enabled: true,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    pub fn get_toggle_option(&self, name: String) -> bool {
        self.lc.read().unwrap().get_toggle_option(&name)
    }

    #[cfg(not(feature = "flutter"))]
    pub fn is_privacy_mode_supported(&self) -> bool {
        self.lc.read().unwrap().is_privacy_mode_supported()
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn is_text_clipboard_required(&self) -> bool {
        *self.server_clipboard_enabled.read().unwrap()
            && *self.server_keyboard_enabled.read().unwrap()
            && !self.lc.read().unwrap().disable_clipboard.v
            && !self.lc.read().unwrap().view_only.v
            && self
                .lc
                .read()
                .unwrap()
                .is_local_to_remote_clipboard_allowed()
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    pub fn is_text_clipboard_required(&self) -> bool {
        *self.server_clipboard_enabled.read().unwrap()
            && *self.server_keyboard_enabled.read().unwrap()
            && !self.lc.read().unwrap().disable_clipboard.v
            && !self.lc.read().unwrap().view_only.v
            // The session's own direction, falling back to the global one.
            && self
                .lc
                .read()
                .unwrap()
                .is_local_to_remote_clipboard_allowed()
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    pub fn is_file_clipboard_required(&self) -> bool {
        *self.server_keyboard_enabled.read().unwrap()
            && *self.server_file_transfer_enabled.read().unwrap()
            && self.lc.read().unwrap().enable_file_copy_paste.v
            && !self.lc.read().unwrap().view_only.v
    }

    pub fn refresh_video(&self, display: i32) {
        if crate::common::is_support_multi_ui_session_num(self.lc.read().unwrap().version) {
            self.send(Data::Message(LoginConfigHandler::refresh_display(
                display as _,
            )));
        } else {
            self.send(Data::Message(LoginConfigHandler::refresh()));
        }
    }

    pub fn toggle_virtual_display(&self, index: i32, on: bool) {
        let mut misc = Misc::new();
        misc.set_toggle_virtual_display(ToggleVirtualDisplay {
            display: index,
            on,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    pub fn record_screen(&self, start: bool) {
        self.send(Data::RecordScreen(start));
    }

    pub fn is_screenshot_supported(&self) -> bool {
        crate::common::is_support_screenshot_num(self.lc.read().unwrap().version)
    }

    pub fn take_screenshot(&self, display: i32, sid: String) {
        self.send(Data::TakeScreenshot((display, sid)));
    }

    pub fn is_recording(&self) -> bool {
        self.lc.read().unwrap().record_state
    }

    pub fn save_custom_image_quality(&self, custom_image_quality: i32) {
        let msg = self
            .lc
            .write()
            .unwrap()
            .save_custom_image_quality(custom_image_quality);
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
    }

    pub fn save_image_quality(&self, value: String) {
        let msg = self.lc.write().unwrap().save_image_quality(value);
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
    }

    pub fn save_trackpad_speed(&self, trackpad_speed: i32) {
        self.lc.write().unwrap().save_trackpad_speed(trackpad_speed);
    }

    pub fn set_custom_fps(&self, custom_fps: i32) {
        let msg = self.lc.write().unwrap().set_custom_fps(custom_fps);
        if let Some(msg) = msg {
            self.send(Data::Message(msg));
        }
    }

    pub fn set_video_profile(&self, value: String) {
        let msg = self.lc.write().unwrap().set_video_profile(value, true);
        self.send(Data::Message(msg));
    }

    pub fn set_text_options(&self, grayscale: bool, bitrate_kbps: u32, disable_audio: bool) {
        let msg =
            self.lc
                .write()
                .unwrap()
                .set_text_options(grayscale, bitrate_kbps, disable_audio, true);
        self.send(Data::Message(msg));
    }

    pub fn set_capture_backend(&self, value: String) {
        let msg = self.lc.write().unwrap().set_capture_backend(value, true);
        self.send(Data::Message(msg));
    }

    pub fn get_resource_mode(&self, remote: bool) -> String {
        self.lc.read().unwrap().resource_mode(remote).config_value().to_owned()
    }

    pub fn set_resource_mode(&self, value: String, remote: bool) {
        use hbb_common::resource_policy::{
            ResourceMode, OPTION_REMOTE_RESOURCE_MODE, OPTION_VIEWER_RESOURCE_MODE,
        };
        let key = if remote { OPTION_REMOTE_RESOURCE_MODE } else { OPTION_VIEWER_RESOURCE_MODE };
        self.lc.write().unwrap().set_option(
            key.to_owned(), ResourceMode::from_config(&value).config_value().to_owned(),
        );
        self.send(Data::ResourcePolicyChanged);
    }

    pub fn update_video_visibility(&self, owner: String, visible: Option<bool>) {
        self.viewer_resources.lock().unwrap().update_view(owner, visible);
        self.send(Data::ResourcePolicyChanged);
    }

    /// The application went off screen or came back (a phone app in the background). While
    /// it is off, video and sound are suspended: the host stops sending them, nothing is
    /// decoded and nothing is played.
    pub fn update_app_hidden(&self, hidden: bool) {
        let changed = self.viewer_resources.lock().unwrap().set_app_hidden(hidden);
        if hidden {
            // A phone app off screen may be stopped without notice: write what was counted.
            crate::traffic_stats::flush();
        }
        if changed {
            log::info!("viewer application hidden={hidden}: id={}", self.get_id());
            self.send(Data::ResourcePolicyChanged);
        }
    }

    pub(crate) fn local_resource_mode(&self) -> ResourceMode {
        self.viewer_resources.lock().unwrap().local_mode
    }

    pub(crate) fn movie_resource_mode(&self) -> ResourceMode {
        self.viewer_resources.lock().unwrap().movie_resource_mode()
    }

    pub(crate) fn update_actual_host_resource_mode(&self, value: &str) -> bool {
        self.viewer_resources
            .lock()
            .unwrap()
            .set_actual_host_mode(ResourceMode::from_config(value))
    }

    pub(crate) fn reset_resource_runtime(&self) {
        self.viewer_resources.lock().unwrap().reset_runtime();
    }

    pub(crate) fn video_suspended(&self) -> bool {
        self.viewer_resources.lock().unwrap().suspended
    }

    pub(crate) fn audio_suspended(&self) -> bool {
        self.viewer_resources.lock().unwrap().audio_suspended
    }

    pub(crate) fn movie_resource_runtime(&self) -> (ResourceMode, bool) {
        let resources = self.viewer_resources.lock().unwrap();
        (resources.movie_resource_mode(), resources.suspended)
    }

    pub fn get_remember(&self) -> bool {
        self.lc.read().unwrap().remember
    }

    #[cfg(not(feature = "flutter"))]
    pub fn set_write_override(
        &mut self,
        job_id: i32,
        file_num: i32,
        is_override: bool,
        remember: bool,
        is_upload: bool,
    ) -> bool {
        self.send(Data::SetConfirmOverrideFile((
            job_id,
            file_num,
            is_override,
            remember,
            is_upload,
        )));
        true
    }

    pub fn alternative_decoders(&self) -> std::collections::HashMap<&'static str, bool> {
        let lc = self.lc.read().unwrap();
        let local = if lc.resource_mode(false).hardware_allowed() {
            scrap::codec::decoder_capabilities_for_rendering(
                use_texture_render(),
                Some(lc.adapter_luid.unwrap_or_default()),
            )
        } else {
            // Report software capabilities without probing GPU backends or
            // restricting the host to an unnecessary codec format.
            scrap::codec::software_decoder_capabilities()
        };
        scrap::codec::decoders_for_remote_encoding(local, &lc.supported_encoding)
    }

    pub fn alternative_codecs(&self) -> (bool, bool, bool, bool, bool, bool, bool) {
        let caps = self.alternative_decoders();
        (
            caps["vp8"],
            caps["av1"],
            caps["av1Hw"],
            caps["h264Hw"],
            caps["h265Hw"],
            caps["h264Hw"] && caps["requestH264Hq"],
            caps["h265Hw"] && caps["requestH265Hq"],
        )
    }

    pub fn update_supported_decodings(&self) {
        self.send_decoder_preferences(true);
    }

    pub(crate) fn send_decoder_preferences(&self, claim_video_settings: bool) {
        let lc = self.lc.read().unwrap();
        let resource_mode = lc.resource_mode(false);
        let msg =
            lc.update_supported_decodings_for_resource_mode(resource_mode, claim_video_settings);
        log::info!("diag viewer sending supported_decoding update");
        self.send(Data::Message(msg));
    }

    pub fn use_texture_render_changed(&self) {
        self.decoder_settings_changed(false);
    }

    pub fn decoder_settings_changed(&self, claim_video_settings: bool) {
        // Backend-only changes keep the wire format, but the new decoder still
        // needs a reference frame. Do not depend on an encoder format change.
        self.send(Data::ResetDecoder(None));
        self.send_decoder_preferences(claim_video_settings);
        self.send(Data::Message(LoginConfigHandler::refresh()));
        self.ui_handler.update_codec_capabilities();
    }

    pub fn restart_remote_device(&self) {
        let mut lc = self.lc.write().unwrap();
        lc.restarting_remote_device = true;
        let msg = lc.restart_remote_device();
        self.send(Data::Message(msg));
    }

    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn send_plugin_request(&self, request: PluginRequest) {
        let mut misc = Misc::new();
        misc.set_plugin_request(request);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    pub fn get_audit_server(&self, typ: String) -> String {
        if LocalConfig::get_option("access_token").is_empty() {
            return "".to_owned();
        }
        crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            typ,
        )
    }

    pub fn send_note(&self, note: String) {
        let url = self.get_audit_server("conn".to_string());
        let id = self.get_id();
        let session_id = self.lc.read().unwrap().session_id;
        *self.last_audit_note.lock().unwrap() = note.clone();
        std::thread::spawn(move || {
            send_note(url, id, session_id, note);
        });
    }

    #[cfg(not(feature = "flutter"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn is_xfce(&self) -> bool {
        crate::platform::is_xfce()
    }

    pub fn remove_port_forward(&self, port: i32) {
        let mut config = self.load_config();
        config.port_forwards = config
            .port_forwards
            .drain(..)
            .filter(|x| x.0 != port)
            .collect();
        self.save_config(config);
        self.send(Data::RemovePortForward(port));
    }

    pub fn add_port_forward(&self, port: i32, remote_host: String, remote_port: i32) {
        let mut config = self.load_config();
        if config
            .port_forwards
            .iter()
            .filter(|x| x.0 == port)
            .next()
            .is_some()
        {
            return;
        }
        let pf = (port, remote_host, remote_port);
        config.port_forwards.push(pf.clone());
        self.save_config(config);
        self.send(Data::AddPortForward(pf));
    }

    pub fn get_option(&self, k: String) -> String {
        if k.eq("remote_dir") {
            return self.lc.read().unwrap().get_remote_dir();
        }
        self.lc.read().unwrap().get_option(&k)
    }

    pub fn set_option(&self, k: String, mut v: String) {
        #[cfg(windows)]
        let refresh_local_language =
            k == crate::local_language_shortcuts::OPTION_LOCAL_LANGUAGE_SHORTCUTS;
        let mut lc = self.lc.write().unwrap();
        if k.eq("remote_dir") {
            v = lc.get_all_remote_dir(v);
        } else if k == crate::keyboard_hid::OPTION_KEYBOARD_FAMILY {
            v = hbb_common::keyboard::keyboard_family_preference(
                hbb_common::keyboard::keyboard_family_from_preference(&v),
            )
            .to_owned();
        }
        lc.set_option(k, v);
        drop(lc);
        #[cfg(windows)]
        if refresh_local_language {
            crate::keyboard::client::reset_local_language_shortcuts();
        }
    }

    #[inline]
    pub fn load_config(&self) -> PeerConfig {
        self.lc.read().unwrap().load_config()
    }

    #[inline]
    pub(super) fn save_config(&self, config: PeerConfig) {
        self.lc.write().unwrap().save_config(config);
    }

    pub fn is_restarting_remote_device(&self) -> bool {
        self.lc.read().unwrap().restarting_remote_device
    }

    #[inline]
    pub fn peer_platform(&self) -> String {
        self.lc.read().unwrap().info.platform.clone()
    }

    pub fn get_platform(&self, is_remote: bool) -> String {
        if is_remote {
            self.peer_platform()
        } else {
            whoami::platform().to_string()
        }
    }

    pub fn get_path_sep(&self, is_remote: bool) -> &'static str {
        let p = self.get_platform(is_remote);
        if &p == crate::PLATFORM_WINDOWS {
            return "\\";
        } else {
            return "/";
        }
    }

    pub fn input_os_password(&self, pass: String, activate: bool) {
        input_os_password(pass, activate, self.clone());
    }

    pub fn show_sign_in(&self) {
        show_sign_in(self.clone());
    }

    #[cfg(not(feature = "flutter"))]
    pub fn get_chatbox(&self) -> String {
        #[cfg(feature = "inline")]
        return crate::ui::inline::get_chatbox();
        #[cfg(not(feature = "inline"))]
        return "".to_owned();
    }

    pub fn send_key_event(&self, evt: &KeyEvent) {
        // mode: legacy(0), map(1), translate(2), auto(3)

        let mut msg = evt.clone();
        if msg.mode.enum_value_or_default() == KeyboardMode::Map {
            self.reset_keyboard_input_state_for_round();
            let selected = self.physical_keyboard_family();
            let family = if crate::keyboard_hid::valid_usage(msg.usb_hid_usage) {
                self.keyboard_input_send_state
                    .lock()
                    .unwrap()
                    .physical_context(msg.usb_hid_usage, msg.down, selected)
                    .2
            } else {
                selected
            };
            msg.keyboard_family = family.into();
            if crate::keyboard_hid::valid_usage(msg.usb_hid_usage) {
                let Some(code) = crate::keyboard_hid::keycode_for_peer(
                    &self.peer_platform(),
                    msg.usb_hid_usage,
                    family,
                ) else {
                    return;
                };
                msg.set_chr(code);
            }
        }
        let mut msg_out = Message::new();
        msg_out.set_key_event(msg);
        self.send(Data::Message(msg_out));
    }

    pub fn send_chat(&self, text: String) {
        let mut misc = Misc::new();
        misc.set_chat_message(ChatMessage {
            text,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    // Terminal methods
    pub fn open_terminal(&self, terminal_id: i32, rows: u32, cols: u32) {
        let mut action = TerminalAction::new();
        action.set_open(OpenTerminal {
            terminal_id,
            rows,
            cols,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn send_terminal_input(&self, terminal_id: i32, data: String) {
        let mut action = TerminalAction::new();
        action.set_data(TerminalData {
            terminal_id,
            data: bytes::Bytes::from(data.into_bytes()),
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn resize_terminal(&self, terminal_id: i32, rows: u32, cols: u32) {
        let mut action = TerminalAction::new();
        action.set_resize(ResizeTerminal {
            terminal_id,
            rows,
            cols,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn close_terminal(&self, terminal_id: i32) {
        let mut action = TerminalAction::new();
        action.set_close(CloseTerminal {
            terminal_id,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_terminal_action(action);
        self.send(Data::Message(msg_out));
    }

    pub fn capture_displays(&self, add: Vec<i32>, sub: Vec<i32>, set: Vec<i32>) {
        let mut misc = Misc::new();
        misc.set_capture_displays(CaptureDisplays {
            add,
            sub,
            set,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));
    }

    pub fn switch_display(&self, display: i32) {
        let (w, h) = match self.lc.read().unwrap().get_custom_resolution(display) {
            Some((w, h)) => (w, h),
            None => (0, 0),
        };

        let mut misc = Misc::new();
        misc.set_switch_display(SwitchDisplay {
            display,
            width: w,
            height: h,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(Data::Message(msg_out));

        if !use_texture_render() {
            self.capture_displays(vec![], vec![], vec![display]);
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn enter(&self, keyboard_mode: String) {
        let session_id = self.lc.read().unwrap().session_id as u128;
        keyboard::client::change_grab_status(GrabState::Run, &keyboard_mode, session_id);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn leave(&self, keyboard_mode: String) {
        let session_id = self.lc.read().unwrap().session_id as u128;
        keyboard::client::change_grab_status(GrabState::Wait, &keyboard_mode, session_id);
    }

    // flutter only TODO new input
    pub fn input_key(
        &self,
        name: &str,
        down: bool,
        press: bool,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        let chars: Vec<char> = name.chars().collect();
        if chars.len() == 1 {
            let key = Key::_Raw(chars[0] as _);
            self._input_key(key, down, press, alt, ctrl, shift, command);
        } else {
            if let Some(key) = KEY_MAP.get(name) {
                self._input_key(key.clone(), down, press, alt, ctrl, shift, command);
            }
        }
    }

    fn keyboard_input_preference(&self) -> KeyboardInputPreference {
        let lc = self.lc.read().unwrap();
        KeyboardInputPreference::from_options(
            &lc.get_option(OPTION_KEYBOARD_INPUT_MODE_V2),
            &lc.get_option(OPTION_MOBILE_PHYSICAL_KEY_INPUT),
        )
    }

    pub fn migrate_keyboard_input_preference(&self) -> String {
        // Serialize the absence check with explicit option writes. Never
        // replace a newer, including unknown future, input-mode value.
        let mut lc = self.lc.write().unwrap();
        let mode = lc.get_option(OPTION_KEYBOARD_INPUT_MODE_V2);
        let legacy = lc.get_option(OPTION_MOBILE_PHYSICAL_KEY_INPUT);
        if let Some(migrated) = KeyboardInputPreference::migration_value(&mode, &legacy) {
            lc.set_option(OPTION_KEYBOARD_INPUT_MODE_V2.to_owned(), migrated.to_owned());
            migrated.to_owned()
        } else {
            mode
        }
    }

    fn keyboard_v2_capabilities(&self) -> Option<KeyboardCapabilities> {
        let lc = self.lc.read().unwrap();
        lc.peer_info
            .as_ref()?
            .features
            .as_ref()?
            .keyboard
            .as_ref()
            .filter(|capabilities| {
                capabilities.protocol_version
                    >= hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION
            })
            .cloned()
    }

    fn next_keyboard_input(&self) -> KeyboardInput {
        self.reset_keyboard_input_state_for_round();
        let mut state = self.keyboard_input_send_state.lock().unwrap();
        if state.epoch == 0 || state.sequence == u64::MAX {
            let uuid = Uuid::new_v4().as_u128();
            state.epoch = ((uuid >> 64) as u64) ^ uuid as u64;
            if state.epoch == 0 {
                state.epoch = 1;
            }
            state.sequence = 0;
        }
        state.sequence += 1;
        KeyboardInput {
            protocol_version: hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION,
            input_epoch: state.epoch,
            sequence: state.sequence,
            ..Default::default()
        }
    }

    fn reset_keyboard_input_state_for_round(&self) {
        let round = self.connection_round_state.lock().unwrap().round;
        let mut state = self.keyboard_input_send_state.lock().unwrap();
        if state.round != round {
            *state = KeyboardInputSendState {
                round,
                ..Default::default()
            };
        }
    }

    fn send_keyboard_input(&self, input: KeyboardInput) {
        let mut message = Message::new();
        message.set_keyboard_input(input);
        self.send(Data::Message(message));
    }

    fn physical_keyboard_family(&self) -> KeyboardFamily {
        let preference = self.get_option(crate::keyboard_hid::OPTION_KEYBOARD_FAMILY.to_owned());
        let explicit = hbb_common::keyboard::keyboard_family_from_preference(&preference);
        if explicit != KeyboardFamily::KeyboardFamilyUnknown {
            return explicit;
        }
        hbb_common::keyboard::resolve_keyboard_family(
            &preference,
            self.native_keyboard_family(),
            LocalConfig::get_kb_layout_type() == "ISO",
        )
    }

    pub(crate) fn native_keyboard_family(&self) -> KeyboardFamily {
        let cached = self
            .keyboard_input_send_state
            .lock()
            .unwrap()
            .detected_family;
        match cached {
            Some(family) => family,
            None => {
                // Native detection may marshal to the platform thread. Never
                // hold the send-state lock while waiting for that thread.
                let detected = crate::keyboard_hid::detected_keyboard_family();
                *self
                    .keyboard_input_send_state
                    .lock()
                    .unwrap()
                    .detected_family
                    .get_or_insert(detected)
            }
        }
    }

    fn try_send_physical_keyboard_v2(&self, usb_hid: i32, lock_modes: i32, down: bool) -> bool {
        self.reset_keyboard_input_state_for_round();
        let Some(capabilities) = self
            .keyboard_v2_capabilities()
            .filter(|capabilities| capabilities.physical_key)
        else {
            return false;
        };
        let Ok(usage) = u32::try_from(usb_hid) else {
            return false;
        };
        if !(hbb_common::keyboard::MIN_USB_HID_KEYBOARD_USAGE
            ..=hbb_common::keyboard::MAX_USB_HID_KEYBOARD_USAGE)
            .contains(&usage)
        {
            return false;
        }

        let selected = self.physical_keyboard_family();
        if selected != KeyboardFamily::KeyboardFamilyUnknown
            && crate::keyboard_hid::is_macos_platform(&self.peer_platform())
            && !capabilities.physical_keyboard_family
        {
            // Older Mac V2 hosts map HID using their own ISO preference.
            // Legacy Map preserves the sender's already mapped native code.
            return false;
        }
        let (repeat, modifier_mask, family) = self
            .keyboard_input_send_state
            .lock()
            .unwrap()
            .physical_context(usage, down, selected);

        let mut input = self.next_keyboard_input();
        input.set_physical_key(PhysicalKey {
            usb_hid_usage: usage,
            keyboard_family: family.into(),
            down,
            repeat,
            modifier_mask,
            lock_mask: keyboard_v2_lock_mask(lock_modes),
            ..Default::default()
        });
        self.send_keyboard_input(input);
        true
    }

    fn send_committed_text_v2(
        &self,
        value: &str,
        delete_before_graphemes: u32,
        delete_after_graphemes: u32,
        capabilities: &KeyboardCapabilities,
    ) {
        self.send_committed_text_v2_with_source_layout(
            value,
            delete_before_graphemes,
            delete_after_graphemes,
            capabilities,
            "",
            "",
            false,
        );
    }

    fn send_committed_text_v2_with_source_layout(
        &self,
        value: &str,
        mut delete_before_graphemes: u32,
        mut delete_after_graphemes: u32,
        capabilities: &KeyboardCapabilities,
        source_language_tag: &str,
        source_layout_type: &str,
        prefer_physical: bool,
    ) {
        let advertised_max = usize::try_from(capabilities.max_committed_text_bytes)
            .ok()
            .filter(|value| *value > 0)
            .unwrap_or(hbb_common::keyboard::MAX_COMMITTED_TEXT_BYTES);
        let max_bytes = advertised_max
            .max(1)
            .min(hbb_common::keyboard::MAX_COMMITTED_TEXT_BYTES);
        let chunks = split_committed_text(value, max_bytes);
        if !value.is_empty() && chunks.is_empty() {
            log::warn!("Keyboard V2 text exceeds the negotiated scalar limit");
            self.ui_handler
                .msgbox("custom-nocancel-info", "Error", "Invalid format", "", false);
            return;
        }

        let delete_limit = hbb_common::keyboard::MAX_TEXT_DELETE_GRAPHEMES;
        while delete_before_graphemes > delete_limit {
            self.send_committed_text_chunk(
                "",
                delete_limit,
                0,
                source_language_tag,
                source_layout_type,
                prefer_physical,
            );
            delete_before_graphemes -= delete_limit;
        }
        while delete_after_graphemes > delete_limit {
            self.send_committed_text_chunk(
                "",
                0,
                delete_limit,
                source_language_tag,
                source_layout_type,
                prefer_physical,
            );
            delete_after_graphemes -= delete_limit;
        }

        if chunks.is_empty() {
            if value.is_empty() && (delete_before_graphemes != 0 || delete_after_graphemes != 0) {
                self.send_committed_text_chunk(
                    "",
                    delete_before_graphemes,
                    delete_after_graphemes,
                    source_language_tag,
                    source_layout_type,
                    prefer_physical,
                );
            }
            return;
        }

        for (index, chunk) in chunks.into_iter().enumerate() {
            self.send_committed_text_chunk(
                chunk,
                if index == 0 {
                    delete_before_graphemes
                } else {
                    0
                },
                if index == 0 {
                    delete_after_graphemes
                } else {
                    0
                },
                source_language_tag,
                source_layout_type,
                prefer_physical,
            );
        }
    }

    fn send_committed_text_chunk(
        &self,
        value: &str,
        delete_before_graphemes: u32,
        delete_after_graphemes: u32,
        source_language_tag: &str,
        source_layout_type: &str,
        prefer_physical: bool,
    ) {
        let mut input = self.next_keyboard_input();
        input.set_committed_text(CommittedText {
            text: value.to_owned(),
            delete_before_graphemes,
            delete_after_graphemes,
            source_language_tag: source_language_tag.to_owned(),
            source_layout_type: source_layout_type.to_owned(),
            prefer_physical,
            ..Default::default()
        });
        self.send_keyboard_input(input);
    }

    fn send_legacy_text(&self, value: &str, literal: bool) {
        let mut key_event = KeyEvent::new();
        key_event.set_seq(value.to_owned());
        let physical_key_input = legacy_soft_keyboard_physical_input(
            self.keyboard_input_preference(),
            cfg!(any(target_os = "android", target_os = "ios")),
            literal,
        );
        let peer_platform = self.peer_platform();
        let translate_supported =
            self.is_keyboard_mode_supported(KeyboardMode::Translate.to_string());
        key_event.mode =
            mobile_soft_keyboard_mode(physical_key_input, &peer_platform, translate_supported)
                .into();
        key_event.scan_code_text =
            mobile_scan_code_text(physical_key_input, &peer_platform, translate_supported);
        log::debug!(
            "mobile keyboard text policy: peer={}, mode={:?}, scan_code_text={}, chars={}",
            peer_platform,
            key_event.mode,
            key_event.scan_code_text,
            value.chars().count()
        );
        let mut msg_out = Message::new();
        msg_out.set_key_event(key_event);
        self.send(Data::Message(msg_out));
    }

    fn send_legacy_control_click(&self, control_key: ControlKey) {
        let mut key_event = KeyEvent::new();
        key_event.set_control_key(control_key);
        key_event.press = true;
        key_event.mode = KeyboardMode::Legacy.into();
        self.send_key_event(&key_event);
    }

    pub fn input_text_edit(
        &self,
        value: &str,
        delete_before_graphemes: u32,
        delete_after_graphemes: u32,
        literal: bool,
    ) {
        let capabilities = self.keyboard_v2_capabilities();
        if let Some(capabilities) = capabilities
            .as_ref()
            .filter(|capabilities| capabilities.committed_text)
        {
            self.send_committed_text_v2(
                value,
                delete_before_graphemes,
                delete_after_graphemes,
                capabilities,
            );
            return;
        }

        for _ in 0..delete_before_graphemes {
            self.send_legacy_control_click(ControlKey::Backspace);
        }
        for _ in 0..delete_after_graphemes {
            self.send_legacy_control_click(ControlKey::Delete);
        }
        if !value.is_empty() {
            self.send_legacy_text(value, literal);
        }
    }

    pub fn input_text_edit_with_source_layout(
        &self,
        value: &str,
        source_language_tag: &str,
        source_layout_type: &str,
        literal: bool,
    ) {
        let capabilities = self.keyboard_v2_capabilities();
        if let Some(capabilities) = capabilities.as_ref().filter(|capabilities| {
            capabilities.committed_text
                && capabilities.layout_aware_text
                && hbb_common::keyboard::validate_source_layout_metadata(
                    source_language_tag,
                    source_layout_type,
                )
        }) {
            self.send_committed_text_v2_with_source_layout(
                value,
                0,
                0,
                capabilities,
                source_language_tag,
                source_layout_type,
                !literal,
            );
            return;
        }
        self.input_text_edit(value, 0, 0, literal);
    }

    pub fn input_string(&self, value: &str) {
        self.input_text_edit(
            value,
            0,
            0,
            self.keyboard_input_preference() != KeyboardInputPreference::Physical,
        );
    }

    pub fn mobile_physical_keyboard_mode(&self, configured_mode: &str) -> String {
        if !cfg!(target_os = "android") {
            return configured_mode.to_owned();
        }
        mobile_physical_keyboard_mode(
            self.keyboard_input_preference().physical_keys_enabled(true),
            &self.peer_platform(),
            self.is_keyboard_mode_supported(KeyboardMode::Map.to_string()),
            configured_mode,
        )
    }

    #[cfg(any(target_os = "ios"))]
    pub fn handle_flutter_raw_key_event(
        &self,
        _keyboard_mode: &str,
        _name: &str,
        _platform_code: i32,
        _position_code: i32,
        _lock_modes: i32,
        _down_or_up: bool,
    ) {
    }

    #[cfg(not(any(target_os = "ios")))]
    pub fn handle_flutter_raw_key_event(
        &self,
        keyboard_mode: &str,
        name: &str,
        platform_code: i32,
        position_code: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        if name == "flutter_key" {
            self._handle_key_flutter_simulation(keyboard_mode, platform_code, down_or_up);
        } else {
            self._handle_raw_key_non_flutter_simulation(
                keyboard_mode,
                platform_code,
                position_code,
                lock_modes,
                down_or_up,
            );
        }
    }

    #[cfg(not(any(target_os = "ios")))]
    fn _handle_raw_key_non_flutter_simulation(
        &self,
        keyboard_mode: &str,
        platform_code: i32,
        position_code: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        if position_code < 0 || platform_code < 0 {
            return;
        }
        let platform_code: u32 = platform_code as _;
        let position_code: KeyCode = position_code as _;

        #[cfg(not(target_os = "windows"))]
        let key = rdev::key_from_code(position_code) as rdev::Key;
        // Windows requires special handling
        #[cfg(target_os = "windows")]
        let key = rdev::get_win_key(platform_code, position_code);

        let event_type = if down_or_up {
            KeyPress(key)
        } else {
            KeyRelease(key)
        };
        let event = Event {
            time: SystemTime::now(),
            unicode: None,
            platform_code,
            position_code: position_code as _,
            event_type,
            usb_hid: 0,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            extra_data: 0,
        };
        keyboard::client::process_event_with_session(keyboard_mode, &event, Some(lock_modes), self);
    }

    pub fn handle_flutter_key_event(
        &self,
        keyboard_mode: &str,
        character: &str,
        usb_hid: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        if character == "flutter_key" {
            self._handle_key_flutter_simulation(keyboard_mode, usb_hid, down_or_up);
        } else if self.try_send_physical_keyboard_v2(usb_hid, lock_modes, down_or_up) {
            return;
        } else {
            self._handle_key_non_flutter_simulation(
                keyboard_mode,
                character,
                usb_hid,
                lock_modes,
                down_or_up,
            );
        }
    }

    fn _handle_key_flutter_simulation(
        &self,
        _keyboard_mode: &str,
        platform_code: i32,
        down_or_up: bool,
    ) {
        // https://github.com/flutter/flutter/blob/master/packages/flutter/lib/src/services/keyboard_key.g.dart#L4356
        let ctrl_key = match platform_code {
            0x007f => Some(ControlKey::VolumeMute),
            0x0080 => Some(ControlKey::VolumeUp),
            0x0081 => Some(ControlKey::VolumeDown),
            0x0066 => Some(ControlKey::Power),
            _ => None,
        };
        let Some(ctrl_key) = ctrl_key else { return };
        let mut key_event = KeyEvent {
            mode: KeyboardMode::Translate.into(),
            down: down_or_up,
            ..Default::default()
        };
        key_event.set_control_key(ctrl_key);
        self.send_key_event(&key_event);
    }

    fn _handle_key_non_flutter_simulation(
        &self,
        keyboard_mode: &str,
        character: &str,
        usb_hid: i32,
        lock_modes: i32,
        down_or_up: bool,
    ) {
        let key = rdev::usb_hid_key_from_code(usb_hid as _);

        #[cfg(any(target_os = "android", target_os = "ios"))]
        let position_code: KeyCode = 0;
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let platform_code: KeyCode = 0;

        #[cfg(target_os = "windows")]
        let platform_code: u32 = rdev::win_code_from_key(key).unwrap_or(0);
        #[cfg(target_os = "windows")]
        let position_code: KeyCode = rdev::win_scancode_from_key(key).unwrap_or(0) as _;

        #[cfg(not(any(target_os = "windows", target_os = "android", target_os = "ios")))]
        let position_code: KeyCode = rdev::code_from_key(key).unwrap_or(0) as _;
        #[cfg(not(any(
            target_os = "windows",
            target_os = "android",
            target_os = "ios",
            target_os = "linux"
        )))]
        let platform_code: u32 = position_code as _;
        // For translate mode.
        // We need to set the platform code (keysym) if is AltGr.
        // https://github.com/rustdesk/rustdesk/blob/07cf1b4db5ef2f925efd3b16b87c33ce03c94809/src/keyboard.rs#L1029
        // https://github.com/flutter/flutter/issues/153811
        #[cfg(target_os = "linux")]
        let platform_code: u32 = position_code as _;

        let event_type = if down_or_up {
            KeyPress(key)
        } else {
            KeyRelease(key)
        };
        let event = Event {
            time: SystemTime::now(),
            unicode: if character.is_empty() {
                None
            } else {
                Some(rdev::UnicodeInfo {
                    name: Some(character.to_string()),
                    unicode: character.encode_utf16().collect(),
                    // is_dead: is not correct here, because flutter cannot detect deadcode for now.
                    is_dead: false,
                })
            },
            platform_code,
            position_code: position_code as _,
            event_type,
            usb_hid: usb_hid as _,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            extra_data: 0,
        };
        keyboard::client::process_event_with_session(keyboard_mode, &event, Some(lock_modes), self);
    }

    // flutter only TODO new input
    fn _input_key(
        &self,
        key: Key,
        down: bool,
        press: bool,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        let v = if press {
            3
        } else if down {
            1
        } else {
            0
        };
        let mut key_event = KeyEvent::new();
        match key {
            Key::Chr(chr) => {
                key_event.set_chr(chr);
            }
            Key::ControlKey(key) => {
                key_event.set_control_key(key.clone());
            }
            Key::_Raw(raw) => {
                key_event.set_chr(raw);
            }
        }

        if v == 1 {
            key_event.down = true;
        } else if v == 3 {
            key_event.press = true;
        }
        keyboard::client::legacy_modifiers(&mut key_event, alt, ctrl, shift, command);
        key_event.mode = KeyboardMode::Legacy.into();

        self.send_key_event(&key_event);
    }

    pub fn send_touch_scale(&self, scale: i32, alt: bool, ctrl: bool, shift: bool, command: bool) {
        let scale_evt = TouchScaleUpdate {
            scale,
            ..Default::default()
        };
        let mut touch_evt = TouchEvent::new();
        touch_evt.set_scale_update(scale_evt);
        let mut evt = PointerDeviceEvent::new();
        evt.set_touch_event(touch_evt);
        send_pointer_device_event(evt, alt, ctrl, shift, command, self);
    }

    pub fn send_touch_pan_event(
        &self,
        event: &str,
        x: i32,
        y: i32,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        let mut touch_evt = TouchEvent::new();
        match event {
            "pan_start" => {
                touch_evt.set_pan_start(TouchPanStart {
                    x,
                    y,
                    ..Default::default()
                });
            }
            "pan_update" => {
                let (x, y) = self.get_scroll_xy((x, y));
                touch_evt.set_pan_update(TouchPanUpdate {
                    x,
                    y,
                    ..Default::default()
                });
            }
            "pan_end" => {
                touch_evt.set_pan_end(TouchPanEnd {
                    x,
                    y,
                    ..Default::default()
                });
            }
            _ => {
                log::warn!("unknown touch pan event: {}", event);
                return;
            }
        };
        let mut evt = PointerDeviceEvent::new();
        evt.set_touch_event(touch_evt);
        send_pointer_device_event(evt, alt, ctrl, shift, command, self);
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn is_scroll_reverse_mode(&self) -> bool {
        self.lc.read().unwrap().reverse_mouse_wheel.eq("Y")
    }

    #[inline]
    fn get_scroll_xy(&self, xy: (i32, i32)) -> (i32, i32) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.is_scroll_reverse_mode() {
            return (-xy.0, -xy.1);
        }
        xy
    }

    pub fn send_mouse(
        &self,
        mut mask: i32,
        x: i32,
        y: i32,
        alt: bool,
        ctrl: bool,
        shift: bool,
        command: bool,
    ) {
        #[allow(unused_mut)]
        let mut command = command;
        #[cfg(windows)]
        {
            if !command && crate::platform::windows::get_win_key_state() {
                command = true;
            }
        }

        // Compute event type once using MOUSE_TYPE_MASK for reuse
        let event_type = mask & MOUSE_TYPE_MASK;
        let (x, y) = if event_type == MOUSE_TYPE_WHEEL || event_type == MOUSE_TYPE_TRACKPAD {
            self.get_scroll_xy((x, y))
        } else {
            (x, y)
        };

        // #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (alt, ctrl, shift, command) =
            keyboard::client::get_modifiers_state(alt, ctrl, shift, command);
        let is_left = (mask & (MOUSE_BUTTON_LEFT << 3)) > 0;
        let is_right = (mask & (MOUSE_BUTTON_RIGHT << 3)) > 0;
        if is_left ^ is_right {
            let swap_lr = self.get_toggle_option("swap-left-right-mouse".to_string());
            if swap_lr {
                if is_left {
                    mask = (mask & (!(MOUSE_BUTTON_LEFT << 3))) | (MOUSE_BUTTON_RIGHT << 3);
                } else {
                    mask = (mask & (!(MOUSE_BUTTON_RIGHT << 3))) | (MOUSE_BUTTON_LEFT << 3);
                }
            }
        }

        send_mouse(mask, x, y, alt, ctrl, shift, command, self);
        // on macos, ctrl + left button down = right button down, up won't emit, so we need to
        // emit up myself if peer is not macos
        // to-do: how about ctrl + left from win to macos
        if cfg!(target_os = "macos") {
            let buttons = mask >> 3;
            if buttons == MOUSE_BUTTON_LEFT
                && event_type == MOUSE_TYPE_DOWN
                && ctrl
                && self.peer_platform() != "Mac OS"
            {
                self.send_mouse(
                    (MOUSE_BUTTON_LEFT << 3 | MOUSE_TYPE_UP) as _,
                    x,
                    y,
                    alt,
                    ctrl,
                    shift,
                    command,
                );
            }
        }
    }

    pub fn start_connection_if_needed(&self) {
        self.start_connection(false, false);
    }

    pub fn run_connection_if_needed(&self) {
        if let Some(attempt) = self.prepare_connection_attempt(false, false) {
            io_loop(self.clone(), attempt);
        }
    }

    pub fn reconnect(&self, force_relay: bool) {
        self.start_connection(true, force_relay);
    }

    pub(crate) fn prepare_connection_attempt(
        &self,
        reconnect: bool,
        force_relay: bool,
    ) -> Option<ConnectionAttempt> {
        let mut state = self.connection_round_state.lock().unwrap();
        let previous_round = state.round;
        let previous_state = state.state;
        let Some(round) = state.try_start(reconnect) else {
            log::info!(
                "diag session start reused active attempt: id={}, round={}, state={:?}, reconnect={reconnect}",
                self.get_id(), state.round, state.state
            );
            return None;
        };
        self.ui_handler.end_connection_runtime(previous_round);
        if previous_state == ConnectionState::Connected {
            self.send(Data::Close);
        }
        if reconnect || previous_round != 0 {
            // Runtime host telemetry and decoder suspension do not survive a
            // transport round. The registered view ownership does survive so
            // the new login can replay the same visibility policy.
            self.reset_resource_runtime();
            let mut lc = self.lc.write().unwrap();
            if force_relay {
                lc.force_relay = true;
            }
            lc.peer_info = None;
            self.reconnect_count.fetch_add(1, Ordering::SeqCst);
        }
        self.ui_handler.begin_connection_runtime(round);
        // Reserve the attempt and publish its command channel before launching
        // the worker, so concurrent attaches coalesce and an immediate close is
        // never sent to the previous attempt's channel.
        let (sender, receiver) = mpsc::unbounded_channel();
        *self.sender.write().unwrap() = Some(sender.clone());
        log::info!(
            "Session {} start: round={round}, previous_state={previous_state:?}, reconnect={reconnect}",
            self.get_id()
        );
        Some(ConnectionAttempt {
            round,
            sender,
            receiver,
        })
    }

    fn start_connection(&self, reconnect: bool, force_relay: bool) {
        let Some(attempt) = self.prepare_connection_attempt(reconnect, force_relay) else {
            return;
        };
        let round = attempt.round;
        let session = self.clone();
        // Retired workers finish independently; their generation cannot publish
        // connection state or remove the current attempt's command channel.
        if let Err(err) = std::thread::Builder::new().spawn(move || io_loop(session, attempt)) {
            if self.finish_connection_attempt(round) {
                self.on_error(&format!("Failed to start connection worker: {err}"));
            }
        }
    }

    fn finish_connection_attempt(&self, round: u32) -> bool {
        let mut state = self.connection_round_state.lock().unwrap();
        if state.set_disconnected(round) {
            self.sender.write().unwrap().take();
            self.ui_handler.end_connection_runtime(round);
            true
        } else {
            false
        }
    }

    pub(crate) fn is_current_connection_attempt(&self, round: u32) -> bool {
        let state = self.connection_round_state.lock().unwrap();
        state.round == round && state.state != ConnectionState::Disconnected
    }

    #[cfg(not(feature = "flutter"))]
    pub fn get_icon_path(&self, file_type: i32, ext: String) -> String {
        let mut path = Config::icon_path();
        if file_type == FileType::DirLink as i32 {
            let new_path = path.join("dir_link");
            if !std::fs::metadata(&new_path).is_ok() {
                #[cfg(windows)]
                allow_err!(std::os::windows::fs::symlink_file(&path, &new_path));
                #[cfg(not(windows))]
                allow_err!(std::os::unix::fs::symlink(&path, &new_path));
            }
            path = new_path;
        } else if file_type == FileType::File as i32 {
            if !ext.is_empty() {
                path = path.join(format!("file.{}", ext));
            } else {
                path = path.join("file");
            }
            if !std::fs::metadata(&path).is_ok() {
                allow_err!(std::fs::File::create(&path));
            }
        } else if file_type == FileType::FileLink as i32 {
            let new_path = path.join("file_link");
            if !std::fs::metadata(&new_path).is_ok() {
                path = path.join("file");
                if !std::fs::metadata(&path).is_ok() {
                    allow_err!(std::fs::File::create(&path));
                }
                #[cfg(windows)]
                allow_err!(std::os::windows::fs::symlink_file(&path, &new_path));
                #[cfg(not(windows))]
                allow_err!(std::os::unix::fs::symlink(&path, &new_path));
            }
            path = new_path;
        } else if file_type == FileType::DirDrive as i32 {
            if cfg!(windows) {
                path = fs::get_path("C:");
            } else if cfg!(target_os = "macos") {
                if let Ok(entries) = fs::get_path("/Volumes/").read_dir() {
                    for entry in entries {
                        if let Ok(entry) = entry {
                            path = entry.path();
                            break;
                        }
                    }
                }
            }
        }
        fs::get_string(&path)
    }

    pub fn login(
        &self,
        os_username: String,
        os_password: String,
        password: String,
        remember: bool,
    ) {
        self.send(Data::Login((os_username, os_password, password, remember)));
    }

    pub fn send2fa(&self, code: String, trust_this_device: bool) {
        let mut msg_out = Message::new();
        let hwid = if trust_this_device {
            crate::get_hwid()
        } else {
            Bytes::new()
        };
        self.lc.write().unwrap().set_option(
            "trust-this-device".to_string(),
            if trust_this_device { "Y" } else { "" }.to_string(),
        );
        msg_out.set_auth_2fa(Auth2FA {
            code,
            hwid,
            ..Default::default()
        });
        self.send(Data::Message(msg_out));
    }

    pub fn get_enable_trusted_devices(&self) -> bool {
        self.lc.read().unwrap().enable_trusted_devices
    }

    pub fn new_rdp(&self) {
        self.send(Data::NewRDP);
    }

    pub fn close(&self) {
        {
            let mut state = self.connection_round_state.lock().unwrap();
            log::info!(
                "diag session close requested: id={}, round={}, state={:?}",
                self.get_id(),
                state.round,
                state.state
            );
            self.ui_handler.end_connection_runtime(state.round);
            state.state = ConnectionState::Disconnected;
            state.changed_at = Instant::now();
            if let Some(sender) = self.sender.write().unwrap().take() {
                sender.send(Data::Close).ok();
            }
            self.confirm_direct_trust_response(false);
            self.submit_direct_pairing_passphrase_response(None);
        }
    }

    pub fn is_connection_alive(&self) -> bool {
        !matches!(
            self.connection_round_state.lock().unwrap().state,
            ConnectionState::Disconnected
        )
    }

    pub(crate) fn connection_round(&self) -> u32 {
        self.connection_round_state.lock().unwrap().round
    }

    pub fn mark_remote_activity(&self) {
        *self.last_remote_activity.lock().unwrap() = Some(Instant::now());
    }

    pub fn is_connection_healthy(
        &self,
        max_idle: TokioDuration,
        max_connecting: TokioDuration,
    ) -> bool {
        let state = self.connection_round_state.lock().unwrap();
        match state.state {
            ConnectionState::Connecting => state.changed_at.elapsed() <= max_connecting,
            ConnectionState::AwaitingUserApproval => {
                state.changed_at.elapsed() <= USER_APPROVAL_TIMEOUT
            }
            ConnectionState::Connected => self
                .last_remote_activity
                .lock()
                .unwrap()
                .is_some_and(|last| last.elapsed() <= max_idle),
            ConnectionState::Disconnected => false,
        }
    }

    pub fn confirm_direct_trust_response(&self, approved: bool) {
        if let Some(tx) = self.direct_trust_response.lock().unwrap().take() {
            let _ = tx.send(approved);
        }
    }

    pub fn submit_direct_pairing_passphrase_response(&self, passphrase: Option<String>) {
        if let Some(tx) = self
            .direct_pairing_passphrase_response
            .lock()
            .unwrap()
            .take()
        {
            let _ = tx.send(passphrase);
        }
    }

    pub fn reset_peer_trust(&self) -> bool {
        let peer_id = self.lc.read().unwrap().get_id().to_owned();
        match crate::common::reset_peer_pairing_trust(&peer_id) {
            Ok(()) => true,
            Err(error) => {
                log::error!("Failed to reset paired trust for {peer_id}: {error}");
                false
            }
        }
    }

    fn try_auto_start_job_str(is_reconnected: bool, job_str: &str) -> Option<String> {
        if is_reconnected {
            let job_str = job_str.trim();
            if let Some(stripped) = job_str.strip_suffix('}') {
                format!(r#"{},"auto_start": true}}"#, stripped).into()
            } else {
                // unreachable in normal cases
                log::warn!(
                    "The last character is not '}}': {}, auto start is ignored on flutter",
                    job_str
                );
                Some(job_str.to_owned())
            }
        } else {
            None
        }
    }

    pub fn load_last_jobs(&self) {
        self.clear_all_jobs();
        let pc = self.load_config();
        if pc.transfer.write_jobs.is_empty() && pc.transfer.read_jobs.is_empty() {
            // no last jobs
            return;
        }
        let reconnect_count_thr = if cfg!(feature = "flutter") { 0 } else { 1 };
        let is_reconnected = self.reconnect_count.load(Ordering::SeqCst) > reconnect_count_thr;
        // TODO: can add a confirm dialog
        let mut cnt = 1;
        for job_str in pc.transfer.read_jobs.iter() {
            if !job_str.is_empty() {
                self.load_last_job(
                    cnt,
                    Self::try_auto_start_job_str(is_reconnected, job_str)
                        .as_deref()
                        .unwrap_or(job_str),
                    is_reconnected,
                );
                cnt += 1;
                log::info!("restore read_job: {:?}", job_str);
            }
        }
        for job_str in pc.transfer.write_jobs.iter() {
            if !job_str.is_empty() {
                self.load_last_job(
                    cnt,
                    Self::try_auto_start_job_str(is_reconnected, job_str)
                        .as_deref()
                        .unwrap_or(job_str),
                    is_reconnected,
                );
                cnt += 1;
                log::info!("restore write_job: {:?}", job_str);
            }
        }
        self.update_transfer_list();
    }

    pub fn elevate_direct(&self) {
        self.send(Data::ElevateDirect);
    }

    pub fn elevate_with_logon(&self, username: String, password: String) {
        self.send(Data::ElevateWithLogon(username, password));
    }

    #[cfg(any(target_os = "android", target_os = "ios", not(feature = "flutter")))]
    pub fn switch_sides(&self) {}

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::main(flavor = "current_thread")]
    pub async fn switch_sides(&self) {
        match crate::ipc::connect(1000, "").await {
            Ok(mut conn) => {
                if conn
                    .send(&crate::ipc::Data::SwitchSidesRequest(self.get_id()))
                    .await
                    .is_ok()
                {
                    if let Ok(Some(data)) = conn.next_timeout(1000).await {
                        match data {
                            crate::ipc::Data::SwitchSidesRequest(str_uuid) => {
                                if let Ok(uuid) = Uuid::from_str(&str_uuid) {
                                    let mut misc = Misc::new();
                                    misc.set_switch_sides_request(SwitchSidesRequest {
                                        uuid: Bytes::from(uuid.as_bytes().to_vec()),
                                        direct_endpoints:
                                            crate::common::get_direct_access_endpoints(),
                                        ..Default::default()
                                    });
                                    let mut msg_out = Message::new();
                                    msg_out.set_misc(misc);
                                    self.send(Data::Message(msg_out));
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            Err(err) => {
                log::info!("server not started (will try to start): {}", err);
            }
        }
    }

    fn set_custom_resolution(&self, display: &SwitchDisplay) {
        if display.width == display.original_resolution.width
            && display.height == display.original_resolution.height
        {
            self.lc
                .write()
                .unwrap()
                .set_custom_resolution(display.display, None);
        } else {
            let last_change_display = self.last_change_display.lock().unwrap();
            if last_change_display.display == display.display {
                let wh = if last_change_display.is_the_same_record(
                    display.display,
                    display.width,
                    display.height,
                ) {
                    Some((display.width, display.height))
                } else {
                    // display origin is changed, or some other events.
                    None
                };
                self.lc
                    .write()
                    .unwrap()
                    .set_custom_resolution(display.display, wh);
            }
        }
    }

    #[inline]
    pub fn handle_peer_switch_display(&self, display: &SwitchDisplay) {
        self.ui_handler.switch_display(display);
        self.set_custom_resolution(display);
    }

    #[inline]
    pub fn change_resolution(&self, display: i32, width: i32, height: i32) {
        *self.last_change_display.lock().unwrap() =
            ChangeDisplayRecord::new(display, width, height);
        self.do_change_resolution(display, width, height);
    }

    #[inline]
    fn try_change_init_resolution(&self, display: i32) {
        let Some((w, h)) = self.lc.read().unwrap().get_custom_resolution(display) else {
            return;
        };
        self.change_resolution(display, w, h);
    }

    fn do_change_resolution(&self, display: i32, width: i32, height: i32) {
        let mut misc = Misc::new();
        let resolution = Resolution {
            width,
            height,
            ..Default::default()
        };
        if crate::common::is_support_multi_ui_session_num(self.lc.read().unwrap().version) {
            misc.set_change_display_resolution(DisplayResolution {
                display,
                resolution: Some(resolution).into(),
                ..Default::default()
            });
        } else {
            misc.set_change_resolution(resolution);
        }
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(Data::Message(msg));
    }

    #[inline]
    pub fn request_voice_call(&self) {
        #[cfg(target_os = "linux")]
        std::thread::spawn(crate::ipc::start_pa);
        self.send(Data::NewVoiceCall);
    }

    #[inline]
    pub fn close_voice_call(&self) {
        self.send(Data::CloseVoiceCall);
    }

    pub fn send_selected_session_id(&self, sid: String) {
        if let Ok(sid) = sid.parse::<u32>() {
            self.lc.write().unwrap().selected_windows_session_id = Some(sid);
            let mut misc = Misc::new();
            misc.set_selected_sid(sid);
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.send(Data::Message(msg));
            let pi = self.lc.read().unwrap().peer_info.clone();
            if let Some(pi) = pi {
                if pi.windows_sessions.current_sid == sid {
                    if self.is_file_transfer() {
                        if pi.username.is_empty() {
                            self.on_error(
                                "No active console user logged on, please connect and logon first.",
                            );
                        } else {
                            #[cfg(not(feature = "flutter"))]
                            {
                                let remote_dir = self.get_option("remote_dir".to_string());
                                let show_hidden =
                                    !self.get_option("remote_show_hidden".to_string()).is_empty();
                                self.read_remote_dir(remote_dir, show_hidden);
                            }
                        }
                    } else if !self.is_terminal() {
                        self.msgbox(
                            "success",
                            "Successful",
                            "Connected, waiting for image...",
                            "",
                        );
                    }
                }
            }
        } else {
            log::error!("selected invalid sid: {}", sid);
        }
    }

    #[inline]
    pub fn request_init_msgs(&self, display: usize) {
        self.send_message_query(display);
    }

    fn send_message_query(&self, display: usize) {
        let mut misc = Misc::new();
        misc.set_message_query(MessageQuery {
            switch_display: display as _,
            ..Default::default()
        });
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(Data::Message(msg));
    }

    pub fn get_conn_token(&self) -> Option<String> {
        self.lc.read().unwrap().get_conn_token()
    }

    pub fn printer_response(&self, id: i32, path: String, printer_name: String) {
        self.printer_names.write().unwrap().insert(id, printer_name);
        let to = std::env::temp_dir().join(format!("rustdesk_printer_{id}"));
        self.send(Data::SendFiles((
            id,
            hbb_common::fs::JobType::Printer,
            path,
            to.to_string_lossy().to_string(),
            0,
            false,
            true,
        )));
    }
}

pub trait InvokeUiSession: Send + Sync + Clone + 'static + Sized + Default {
    fn set_cursor_data(&self, cd: CursorData);
    fn set_cursor_id(&self, id: String);
    fn set_cursor_position(&self, cp: CursorPosition);
    fn set_display(&self, x: i32, y: i32, w: i32, h: i32, cursor_embedded: bool, scale: f64);
    fn switch_display(&self, display: &SwitchDisplay);
    fn set_peer_info(&self, peer_info: &PeerInfo); // flutter
    fn set_displays(&self, displays: &Vec<DisplayInfo>);
    fn set_platform_additions(&self, data: &str);
    fn on_connected(&self, conn_type: ConnType);
    fn update_privacy_mode(&self);
    fn set_permission(&self, name: &str, value: bool);
    /// Notify Flutter that local or remote decoder capabilities changed.
    fn update_codec_capabilities(&self) {}
    fn update_shared_viewers(&self, _round: u32, _roster: SharedViewers) {}
    /// The host reports whether its keyboard focus is in a text field (a session that asked
    /// for it: a phone viewer that opens its keyboard then).
    fn text_input_focus(&self, _editable: bool) {}
    fn close_success(&self);
    fn update_quality_status(&self, qs: QualityStatus);
    fn set_connection_type(&self, is_secured: bool, direct: bool, stream_type: &str);
    fn set_fingerprint(&self, fingerprint: String);
    fn job_error(&self, id: i32, err: String, file_num: i32);
    fn job_done(&self, id: i32, file_num: i32);
    fn clear_all_jobs(&self);
    fn new_message(&self, msg: String);
    fn update_transfer_list(&self);
    fn load_last_job(&self, cnt: i32, job_json: &str, auto_start: bool);
    fn update_folder_files(
        &self,
        id: i32,
        entries: &Vec<FileEntry>,
        path: String,
        is_local: bool,
        only_count: bool,
    );
    fn confirm_delete_files(&self, id: i32, i: i32, name: String);
    fn override_file_confirm(
        &self,
        id: i32,
        file_num: i32,
        to: String,
        is_upload: bool,
        is_identical: bool,
    );
    fn update_block_input_state(&self, on: bool);
    fn job_progress(&self, id: i32, file_num: i32, speed: f64, finished_size: f64);
    fn adapt_size(&self);
    fn on_rgba(
        &self,
        context: RenderFrameContext,
        display: usize,
        rgba: &mut scrap::ImageRgb,
    ) -> RenderFrameOutcome;
    fn display_media_intent(&self) -> Option<DisplayMediaIntent> {
        None
    }
    fn begin_connection_runtime(&self, _connection_generation: u32) {}
    fn authorize_connection_runtime(&self, _connection_generation: u32) {}
    fn end_connection_runtime(&self, _connection_generation: u32) {}
    fn screen_authority_generation(&self) -> u64 {
        0
    }
    fn tick_render_liveness(&self) {}
    fn display_startup_state(&self, _context: RenderFrameContext, _display: usize, _failed: bool) {}
    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str, retry: bool);
    /// A message box whose text the remote peer chose. UIs that can tell it
    /// apart from the application's own prompts override this.
    fn msgbox_from_peer(&self, msgtype: &str, title: &str, text: &str, link: &str, retry: bool) {
        let msgtype = if crate::client::is_core_only_msgbox_type(msgtype) {
            "info"
        } else {
            msgtype
        };
        self.msgbox(msgtype, title, text, link, retry);
    }
    #[cfg(any(target_os = "android", target_os = "ios"))]
    fn clipboard(&self, content: String);
    fn cancel_msgbox(&self, tag: &str);
    fn switch_back(&self, id: &str);
    fn portable_service_running(&self, running: bool);
    fn on_voice_call_started(&self);
    fn on_voice_call_closed(&self, reason: &str);
    fn on_voice_call_waiting(&self);
    fn on_voice_call_incoming(&self);
    fn get_rgba(&self, display: usize) -> *const u8;
    fn next_rgba(&self, display: usize);
    #[cfg(any(
        all(feature = "vram", feature = "flutter"),
        all(target_os = "android", feature = "mediacodec")
    ))]
    fn on_texture(
        &self,
        context: RenderFrameContext,
        display: usize,
        texture: *mut c_void,
    ) -> RenderFrameOutcome;
    fn set_multiple_windows_session(&self, sessions: Vec<WindowsSession>);
    fn set_current_display(&self, disp_idx: i32);
    #[cfg(feature = "flutter")]
    fn is_multi_ui_session(&self) -> bool;
    fn update_record_status(&self, start: bool);
    fn update_empty_dirs(&self, _res: ReadEmptyDirsResponse) {}
    fn printer_request(&self, id: i32, path: String);
    fn handle_screenshot_resp(&self, sid: String, msg: String);
    fn handle_terminal_response(&self, response: TerminalResponse);
}

impl<T: InvokeUiSession> Deref for Session<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.ui_handler
    }
}

impl<T: InvokeUiSession> DerefMut for Session<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.ui_handler
    }
}

impl<T: InvokeUiSession> FileManager for Session<T> {}

#[async_trait]
impl<T: InvokeUiSession> Interface for Session<T> {
    fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
        return self.lc.clone();
    }

    fn send(&self, data: Data) {
        if let Some(sender) = self.sender.read().unwrap().as_ref() {
            sender.send(data).ok();
        }
    }

    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str) {
        let direct = self.lc.read().unwrap().direct;
        let received = self.lc.read().unwrap().received;
        let retry_for_relay = direct == Some(true) && !received;
        let retry = check_if_retry(msgtype, title, text, retry_for_relay);
        self.ui_handler.msgbox(msgtype, title, text, link, retry);
    }

    fn msgbox_from_peer(&self, msgtype: &str, title: &str, text: &str, link: &str) {
        let direct = self.lc.read().unwrap().direct;
        let received = self.lc.read().unwrap().received;
        let retry_for_relay = direct == Some(true) && !received;
        let retry = check_if_retry(msgtype, title, text, retry_for_relay);
        self.ui_handler
            .msgbox_from_peer(msgtype, title, text, link, retry);
    }

    async fn confirm_peer_trust(
        &self,
        peer: &str,
        peer_id: &str,
        fingerprint: &str,
        trust_phrase: &str,
        direct: bool,
        context: &crate::client::PeerTrustContext,
    ) -> ResultType<()> {
        #[cfg(feature = "flutter")]
        {
            let approval = UserApprovalGuard::begin(self.connection_round_state.clone())?;
            let (tx, rx) = oneshot::channel();
            if !approval.with_current(|| {
                let mut pending = self.direct_trust_response.lock().unwrap();
                if let Some(prev) = pending.replace(tx) {
                    let _ = prev.send(false);
                }
            }) {
                bail!("Handshake failed: authentication was cancelled");
            }
            let payload = json!({
                "peer": peer,
                "peer_id": peer_id,
                "fingerprint": fingerprint,
                "trust_phrase": trust_phrase,
                "direct": direct,
                "trust_kind": if context.key_change { "key_change" } else { "first_contact" },
                "previous_fingerprint": context.previous_fingerprint,
            })
            .to_string();
            self.ui_handler.msgbox(
                "confirm-peer-trust",
                "Trust this device",
                &payload,
                "",
                false,
            );
            let response = tokio::time::timeout(USER_APPROVAL_TIMEOUT, rx).await;
            if !approval.with_current(|| {
                self.direct_trust_response.lock().unwrap().take();
            }) {
                bail!("Handshake failed: authentication was cancelled");
            }
            let approved = response
                .map_err(|_| {
                    hbb_common::anyhow::anyhow!("Handshake failed: device trust approval timed out")
                })?
                .unwrap_or(false);
            if !approved {
                bail!("Handshake failed: peer trust was not approved");
            }
            return Ok(());
        }
        #[cfg(not(feature = "flutter"))]
        {
            let _ = (peer, peer_id, fingerprint, trust_phrase, direct, context);
            bail!("Handshake failed: peer trust approval is not supported by this client UI")
        }
    }

    async fn request_pairing_passphrase(
        &self,
        peer: &str,
        peer_id: &str,
        direct: bool,
    ) -> ResultType<String> {
        #[cfg(feature = "flutter")]
        {
            let approval = UserApprovalGuard::begin(self.connection_round_state.clone())?;
            let (tx, rx) = oneshot::channel();
            if !approval.with_current(|| {
                let mut pending = self.direct_pairing_passphrase_response.lock().unwrap();
                if let Some(prev) = pending.replace(tx) {
                    let _ = prev.send(None);
                }
            }) {
                bail!("Handshake failed: authentication was cancelled");
            }
            let payload = json!({
                "peer": peer,
                "peer_id": peer_id,
                "direct": direct,
            })
            .to_string();
            self.ui_handler.msgbox(
                "input-pairing-passphrase",
                if direct {
                    "Local pairing passphrase required"
                } else {
                    "Rendezvous pairing passphrase required"
                },
                &payload,
                "",
                false,
            );
            let response = tokio::time::timeout(USER_APPROVAL_TIMEOUT, rx).await;
            if !approval.with_current(|| {
                self.direct_pairing_passphrase_response
                    .lock()
                    .unwrap()
                    .take();
            }) {
                bail!("Handshake failed: authentication was cancelled");
            }
            let passphrase = response
                .map_err(|_| {
                    hbb_common::anyhow::anyhow!(
                        "Handshake failed: pairing passphrase input timed out"
                    )
                })?
                .unwrap_or(None)
                .unwrap_or_default();
            if passphrase.is_empty() {
                bail!("Handshake failed: pairing passphrase was not provided");
            }
            return Ok(passphrase);
        }
        #[cfg(not(feature = "flutter"))]
        {
            let _ = (peer, peer_id, direct);
            bail!("Handshake failed: pairing passphrase input is not supported by this client UI")
        }
    }

    fn handle_login_error(&self, err: &str) -> bool {
        handle_login_error(self.lc.clone(), err, self)
    }

    fn set_multiple_windows_session(&self, sessions: Vec<WindowsSession>) {
        self.ui_handler.set_multiple_windows_session(sessions);
    }

    fn handle_peer_info(&self, mut pi: PeerInfo) {
        log::debug!("handle_peer_info :{:?}", pi);
        self.lc.write().unwrap().peer_info = Some(pi.clone());
        if pi.current_display as usize >= pi.displays.len() {
            pi.current_display = 0;
        }
        if get_version_number(&pi.version) < get_version_number("1.1.10") {
            self.set_permission("restart", false);
        }
        if self.is_file_transfer() {
            if pi.username.is_empty() && pi.windows_sessions.sessions.is_empty() {
                self.on_error("No active console user logged on, please connect and logon first.");
                return;
            }
        } else if !self.is_port_forward() && !self.is_terminal() {
            if pi.displays.is_empty() {
                self.lc.write().unwrap().handle_peer_info(&pi);
                self.update_privacy_mode();
                let msg = if self.is_view_camera() {
                    "No cameras"
                } else {
                    "No displays"
                };
                self.msgbox("error", "Error", msg, "");
                return;
            }
            self.try_change_init_resolution(pi.current_display);
            let p = self.lc.read().unwrap().should_auto_login();
            if !p.is_empty() {
                input_os_password(p, true, self.clone());
            }
            let current = &pi.displays[pi.current_display as usize];
            self.set_display(
                current.x,
                current.y,
                current.width,
                current.height,
                current.cursor_embedded,
                current.scale,
            );
        }
        self.update_privacy_mode();
        // Clear audit_guid when connection is established successfully
        *self.audit_guid.lock().unwrap() = String::new();
        *self.last_audit_note.lock().unwrap() = String::new();
        // Save recent peers, then push event to flutter. So flutter can refresh peer page.
        self.lc.write().unwrap().handle_peer_info(&pi);
        let standard = self
            .lc
            .write()
            .unwrap()
            .standard_for_host_without_text_profile();
        if let Some(msg) = standard {
            self.send(Data::Message(msg));
        }
        self.set_peer_info(&pi);
        if self.is_file_transfer() {
            self.close_success();
        } else if !self.is_port_forward() && !self.is_terminal() {
            self.msgbox(
                "success",
                "Successful",
                "Connected, waiting for image...",
                "",
            );
        }
        self.on_connected(self.lc.read().unwrap().conn_type);
        #[cfg(windows)]
        {
            let mut path = std::env::temp_dir();
            path.push(self.get_id());
            let path = path.with_extension(crate::get_app_name().to_lowercase());
            std::fs::File::create(&path).ok();
            if let Some(path) = path.to_str() {
                crate::platform::windows::add_recent_document(&path);
            }
        }
        if !pi.windows_sessions.sessions.is_empty() {
            let selected = self
                .lc
                .read()
                .unwrap()
                .selected_windows_session_id
                .to_owned();
            if selected == Some(pi.windows_sessions.current_sid) {
                self.send_selected_session_id(pi.windows_sessions.current_sid.to_string());
            } else {
                self.set_multiple_windows_session(pi.windows_sessions.sessions.clone());
            }
        }
    }

    async fn handle_hash(&self, pass: &str, hash: Hash, peer: &mut Stream) {
        handle_hash(self.lc.clone(), pass, hash, self, peer).await;
    }

    async fn handle_login_from_ui(
        &self,
        os_username: String,
        os_password: String,
        password: String,
        remember: bool,
        peer: &mut Stream,
    ) {
        handle_login_from_ui(
            self.lc.clone(),
            os_username,
            os_password,
            password,
            remember,
            peer,
        )
        .await;
    }

    async fn handle_test_delay(&self, t: TestDelay, peer: &mut Stream) {
        if !t.from_client {
            // The answer goes back first: the host measures the round trip with it, and
            // the status update below (dozens of strings for the interface) is not part of
            // the network delay.
            handle_test_delay(t.clone(), peer).await;
            if self.update_actual_host_resource_mode(&t.resource_mode) {
                self.send(Data::ResourcePolicyChanged);
            }
            let has_video_delivery_status = !t.video_delivery_phase.is_empty();
            self.update_quality_status(QualityStatus {
                delay: Some(t.last_delay as _),
                target_bitrate: Some(t.target_bitrate as _),
                capture_backend: if t.capture_backend.is_empty() {
                    None
                } else {
                    Some(t.capture_backend.clone())
                },
                capture_frame: if t.capture_frame.is_empty() {
                    None
                } else {
                    Some(t.capture_frame.clone())
                },
                encoder_backend: if t.encoder_backend.is_empty() {
                    None
                } else {
                    Some(t.encoder_backend.clone())
                },
                encoder_input: if t.encoder_input.is_empty() {
                    None
                } else {
                    Some(t.encoder_input.clone())
                },
                video_delivery_phase: has_video_delivery_status
                    .then(|| t.video_delivery_phase.clone()),
                video_recovery_count: has_video_delivery_status.then_some(t.video_recovery_count),
                video_stall_ms: has_video_delivery_status.then_some(t.video_stall_ms),
                requested_video_profile: (!t.requested_video_profile.is_empty())
                    .then(|| t.requested_video_profile.clone()),
                effective_video_profile: (!t.effective_video_profile.is_empty())
                    .then(|| t.effective_video_profile.clone()),
                movie_target_fps: (t.target_fps > 0).then_some(t.target_fps),
                movie_pacing_fps: (t.pacing_fps > 0).then_some(t.pacing_fps),
                movie_host_pipeline_p95_us: (t.host_pipeline_p95_us > 0)
                    .then_some(t.host_pipeline_p95_us),
                movie_fallback_reason: (!t.movie_fallback_reason.is_empty())
                    .then(|| t.movie_fallback_reason.clone()),
                // `movie_playout_delay_ms` is not taken from the host: it says what the
                // profile asks for, and only this side knows whether a presentation clock
                // applies it (see `Remote::update_quality_status` in `io_loop.rs`).
                ..Default::default()
            });
        }
    }
}

impl<T: InvokeUiSession> Session<T> {
    pub fn lock_screen(&self) {
        self.send_key_event(&crate::keyboard::client::event_lock_screen());
    }
    pub fn ctrl_alt_del(&self) {
        self.send_key_event(&crate::keyboard::client::event_ctrl_alt_del());
    }
}

#[tokio::main(flavor = "current_thread")]
async fn io_loop<T: InvokeUiSession>(handler: Session<T>, attempt: ConnectionAttempt) {
    let ConnectionAttempt {
        round,
        sender,
        receiver,
    } = attempt;
    let _lifetime = ConnectionAttemptLifetime {
        session: handler.clone(),
        round,
    };
    if !handler.is_current_connection_attempt(round) {
        return;
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    let mut receiver = receiver;
    let token = LocalConfig::get_option("access_token");
    let key = crate::get_key(false).await;
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if handler.is_port_forward() {
        if handler.is_rdp() {
            let port = handler
                .get_option("rdp_port".to_owned())
                .parse::<i32>()
                .unwrap_or(3389);
            std::env::set_var(
                "rdp_username",
                handler.get_option("rdp_username".to_owned()),
            );
            std::env::set_var(
                "rdp_password",
                handler.get_option("rdp_password".to_owned()),
            );
            log::info!("Remote rdp port: {}", port);
            start_one_port_forward(handler, 0, "".to_owned(), port, receiver, &key, &token).await;
        } else if handler.args.len() == 0 {
            let pfs = handler.lc.read().unwrap().port_forwards.clone();
            let mut queues = HashMap::<i32, mpsc::UnboundedSender<Data>>::new();
            for d in pfs {
                sender.send(Data::AddPortForward(d)).ok();
            }
            loop {
                match receiver.recv().await {
                    Some(Data::AddPortForward((port, remote_host, remote_port))) => {
                        if port <= 0 || remote_port <= 0 {
                            continue;
                        }
                        let (sender, receiver) = mpsc::unbounded_channel::<Data>();
                        queues.insert(port, sender);
                        let handler = handler.clone();
                        let key = key.clone();
                        let token = token.clone();
                        tokio::spawn(async move {
                            start_one_port_forward(
                                handler,
                                port,
                                remote_host,
                                remote_port,
                                receiver,
                                &key,
                                &token,
                            )
                            .await;
                        });
                    }
                    Some(Data::RemovePortForward(port)) => {
                        if let Some(s) = queues.remove(&port) {
                            s.send(Data::Close).ok();
                        }
                    }
                    Some(Data::Close) => {
                        break;
                    }
                    Some(d) => {
                        for (_, s) in queues.iter() {
                            s.send(d.clone()).ok();
                        }
                    }
                    _ => {}
                }
            }
        } else {
            let port = handler.args[0].parse::<i32>().unwrap_or(0);
            if handler.args.len() != 3
                || handler.args[2].parse::<i32>().unwrap_or(0) <= 0
                || port <= 0
            {
                handler.on_error("Invalid arguments, usage:<br><br> rustadmin --port-forward remote-id listen-port remote-host remote-port");
            }
            let remote_host = handler.args[1].clone();
            let remote_port = handler.args[2].parse::<i32>().unwrap_or(0);
            start_one_port_forward(
                handler,
                port,
                remote_host,
                remote_port,
                receiver,
                &key,
                &token,
            )
            .await;
        }
        return;
    }
    let mut remote = Remote::new(handler, receiver, sender);
    remote.io_loop(&key, &token, round).await;
    let _ = remote.sync_jobs_status_to_local().await;
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn start_one_port_forward<T: InvokeUiSession>(
    handler: Session<T>,
    port: i32,
    remote_host: String,
    remote_port: i32,
    receiver: mpsc::UnboundedReceiver<Data>,
    key: &str,
    token: &str,
) {
    if let Err(err) = crate::port_forward::listen(
        handler.get_id(),
        handler.password.clone(),
        port,
        handler.clone(),
        receiver,
        key,
        token,
        handler.lc.clone(),
        remote_host,
        remote_port,
    )
    .await
    {
        handler.on_error(&format!("Failed to listen on {}: {}", port, err));
    }
    log::info!("port forward (:{}) exit", port);
}

#[tokio::main(flavor = "current_thread")]
async fn send_note(url: String, id: String, sid: u64, note: String) {
    let body = serde_json::json!({ "id": id, "session_id": sid, "note": note });
    allow_err!(crate::post_request(url, body.to_string(), "").await);
}

#[cfg(test)]
mod connection_round_tests {
    use super::*;

    #[test]
    fn idle_is_not_connecting_and_each_start_is_reserved_once() {
        let mut state = ConnectionRoundState::default();
        assert_eq!(state.state, ConnectionState::Disconnected);
        assert_eq!(state.try_start(false), Some(1));
        assert_eq!(state.try_start(false), None);
        assert_eq!(state.try_start(true), None);
        assert!(state.set_connected(1));
        assert_eq!(state.try_start(false), None);
        assert_eq!(state.try_start(true), Some(2));
    }

    #[test]
    fn failed_retry_can_be_started_again_without_removing_ui_views() {
        let mut state = ConnectionRoundState::default();
        assert_eq!(state.try_start(false), Some(1));
        assert!(state.set_connected(1));
        assert!(state.set_disconnected(1));
        assert_eq!(state.try_start(true), Some(2));
        assert!(state.set_disconnected(2));
        assert_eq!(state.try_start(false), Some(3));
        assert!(state.set_connected(3));
    }

    #[test]
    fn retired_or_future_completions_cannot_change_current_state() {
        let mut state = ConnectionRoundState::default();
        assert_eq!(state.try_start(false), Some(1));
        assert!(state.set_disconnected(1));
        assert!(!state.set_connected(1));
        assert_eq!(state.try_start(false), Some(2));
        assert!(!state.set_connected(1));
        assert!(!state.set_disconnected(1));
        assert!(!state.set_disconnected(3));
        assert_eq!(state.state, ConnectionState::Connecting);
        assert!(state.set_connected(2));
        assert!(!state.set_disconnected(1));
        assert_eq!(state.state, ConnectionState::Connected);
    }

    #[test]
    fn generation_wrap_still_rejects_previous_completion() {
        let mut state = ConnectionRoundState {
            round: u32::MAX,
            ..Default::default()
        };
        assert_eq!(state.try_start(false), Some(0));
        assert!(!state.set_connected(u32::MAX));
        assert!(!state.set_disconnected(u32::MAX));
        assert!(state.set_connected(0));
    }
}

#[cfg(all(test, feature = "flutter"))]
mod connection_attempt_tests {
    use super::*;

    type TestSession = Session<crate::flutter::FlutterHandler>;

    #[test]
    fn user_approval_has_its_own_bounded_deadline_and_resumes_connecting() {
        let session = TestSession::default();
        let attempt = session.prepare_connection_attempt(false, false).unwrap();
        let approval = UserApprovalGuard::begin(session.connection_round_state.clone()).unwrap();
        session.connection_round_state.lock().unwrap().changed_at =
            Instant::now() - TokioDuration::from_secs(20);
        assert!(session
            .is_connection_healthy(TokioDuration::from_secs(35), TokioDuration::from_secs(15)));
        assert!(session.prepare_connection_attempt(true, false).is_none());
        session.connection_round_state.lock().unwrap().changed_at =
            Instant::now() - USER_APPROVAL_TIMEOUT - TokioDuration::from_secs(1);
        assert!(!session
            .is_connection_healthy(TokioDuration::from_secs(35), TokioDuration::from_secs(15)));
        drop(approval);
        assert!(session
            .is_connection_healthy(TokioDuration::from_secs(35), TokioDuration::from_secs(15)));
        assert_eq!(
            session.connection_round_state.lock().unwrap().state,
            ConnectionState::Connecting
        );
        session.finish_connection_attempt(attempt.round);
    }

    #[test]
    fn cancelled_approval_cannot_install_or_clear_a_new_round_response() {
        let session = TestSession::default();
        let old = session.prepare_connection_attempt(false, false).unwrap();
        let approval = UserApprovalGuard::begin(session.connection_round_state.clone()).unwrap();
        session.close();
        let new = session.prepare_connection_attempt(false, false).unwrap();
        let current = UserApprovalGuard::begin(session.connection_round_state.clone()).unwrap();
        assert!(!approval.with_current(|| panic!("stale response accessed current prompt")));
        drop(approval);
        assert_eq!(
            session.connection_round_state.lock().unwrap().state,
            ConnectionState::AwaitingUserApproval
        );
        assert!(!session.is_current_connection_attempt(old.round));
        drop(current);
        session.finish_connection_attempt(new.round);
    }

    #[tokio::test]
    async fn close_cancels_pending_passphrase_without_reviving_connection() {
        let session = TestSession::default();
        let attempt = session.prepare_connection_attempt(false, false).unwrap();
        let prompt = session.request_pairing_passphrase("peer", "peer", true);
        tokio::pin!(prompt);
        tokio::select! {
            result = &mut prompt => panic!("prompt completed before response: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(
            session.connection_round_state.lock().unwrap().state,
            ConnectionState::AwaitingUserApproval
        );
        session.close();
        assert!(prompt.await.is_err());
        assert!(!session.is_connection_alive());
        session.finish_connection_attempt(attempt.round);
    }

    #[test]
    fn concurrent_attach_and_retry_claim_only_one_worker() {
        let session = TestSession::default();
        assert!(!session.is_connection_alive());
        let attempts = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|index| {
                    let session = &session;
                    scope.spawn(move || session.prepare_connection_attempt(index % 2 == 0, false))
                })
                .collect();
            workers
                .into_iter()
                .filter_map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].round, 1);
        assert!(session.is_connection_alive());
        session.finish_connection_attempt(1);
    }

    #[test]
    fn close_before_worker_start_retires_published_channel() {
        let session = TestSession::default();
        let mut old = session.prepare_connection_attempt(false, false).unwrap();
        session.close();
        assert!(matches!(old.receiver.try_recv(), Ok(Data::Close)));
        assert!(!session.is_current_connection_attempt(old.round));
        assert!(!session
            .connection_round_state
            .lock()
            .unwrap()
            .set_connected(old.round));
        assert!(session.sender.read().unwrap().is_none());

        let current = session.prepare_connection_attempt(false, false).unwrap();
        drop(ConnectionAttemptLifetime {
            session: session.clone(),
            round: old.round,
        });
        assert!(session.is_current_connection_attempt(current.round));
        assert!(session
            .sender
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .same_channel(&current.sender));
        session.finish_connection_attempt(current.round);
    }

    #[test]
    fn live_attach_preserves_connection_and_explicit_retry_closes_old_channel() {
        let session = TestSession::default();
        let mut old = session.prepare_connection_attempt(false, false).unwrap();
        assert!(session
            .connection_round_state
            .lock()
            .unwrap()
            .set_connected(old.round));
        assert!(session.prepare_connection_attempt(false, false).is_none());
        assert!(session
            .sender
            .read()
            .unwrap()
            .as_ref()
            .unwrap()
            .same_channel(&old.sender));
        assert!(old.receiver.try_recv().is_err());

        let current = session.prepare_connection_attempt(true, true).unwrap();
        assert!(matches!(old.receiver.try_recv(), Ok(Data::Close)));
        assert!(session.lc.read().unwrap().force_relay);
        assert_eq!(session.reconnect_count.load(Ordering::SeqCst), 1);
        session.finish_connection_attempt(old.round);
        assert!(session.is_current_connection_attempt(current.round));
        session.finish_connection_attempt(current.round);
    }

    #[test]
    fn failed_attempt_cleanup_allows_reopen_and_clears_dead_sender() {
        let session = TestSession::default();
        let old = session.prepare_connection_attempt(false, false).unwrap();
        drop(old.receiver);
        drop(ConnectionAttemptLifetime {
            session: session.clone(),
            round: old.round,
        });
        assert!(!session.is_connection_alive());
        assert!(session.sender.read().unwrap().is_none());
        let current = session.prepare_connection_attempt(false, false).unwrap();
        assert_eq!(current.round, old.round + 1);
        assert_eq!(session.reconnect_count.load(Ordering::SeqCst), 1);
        session.finish_connection_attempt(current.round);
    }
}

#[cfg(test)]
mod mobile_soft_keyboard_tests {
    use super::*;

    #[test]
    fn physical_input_uses_translate_only_for_supported_windows_peers() {
        assert_eq!(
            mobile_soft_keyboard_mode(true, "Windows", true),
            KeyboardMode::Translate
        );
        assert_eq!(
            mobile_soft_keyboard_mode(true, "Windows", false),
            KeyboardMode::Legacy
        );
        assert_eq!(
            mobile_soft_keyboard_mode(true, "Linux", true),
            KeyboardMode::Legacy
        );
        assert_eq!(
            mobile_soft_keyboard_mode(false, "Windows", true),
            KeyboardMode::Legacy
        );
    }

    #[test]
    fn scan_code_text_matches_the_opt_in_translate_policy() {
        assert!(mobile_scan_code_text(true, "Windows", true));
        assert!(!mobile_scan_code_text(false, "Windows", true));
        assert!(!mobile_scan_code_text(true, "Linux", true));
        assert!(!mobile_scan_code_text(true, "Windows", false));
    }

    #[test]
    fn mobile_vm_physical_input_defaults_on_and_preserves_explicit_opt_out() {
        for (stored, enabled) in [("", true), ("Y", true), ("N", false), ("n", false)] {
            let preference = KeyboardInputPreference::from_options("", stored);
            assert_eq!(preference.physical_keys_enabled(true), enabled);
            assert!(!preference.physical_keys_enabled(false));
        }
    }

    #[test]
    fn all_physical_paths_use_the_resolved_preference() {
        for mode in ["auto", "text", "physical", "PHYSICAL", "future-mode"] {
            for legacy in ["", "Y", "N", "n"] {
                let preference = KeyboardInputPreference::from_options(mode, legacy);
                let enabled = mode != "text";
                assert_eq!(preference.physical_keys_enabled(true), enabled);
                assert_eq!(
                    legacy_soft_keyboard_physical_input(preference, true, false),
                    enabled
                );
                assert_eq!(
                    mobile_physical_keyboard_mode(
                        preference.physical_keys_enabled(true), "Windows", true, "legacy"
                    ),
                    if enabled { "map" } else { "legacy" }
                );
            }
        }
    }

    #[test]
    fn physical_android_keys_use_map_without_changing_other_modes() {
        assert_eq!(
            mobile_physical_keyboard_mode(true, "Windows", true, "legacy"),
            "map"
        );
        assert_eq!(
            mobile_physical_keyboard_mode(false, "Windows", true, "legacy"),
            "legacy"
        );
        assert_eq!(
            mobile_physical_keyboard_mode(true, "Linux", true, "translate"),
            "translate"
        );
    }

    #[test]
    fn literal_text_overrides_legacy_physical_toggles_and_platform_modes() {
        for mode in ["", "auto", "text", "physical"] {
            for stored in ["", "Y", "N"] {
                let preference = KeyboardInputPreference::from_options(mode, stored);
                for is_mobile in [false, true] {
                    let physical =
                        legacy_soft_keyboard_physical_input(preference, is_mobile, true);
                    assert!(!physical);
                    for platform in ["Windows", "Linux", "Mac OS", "Android"] {
                        for translate_supported in [false, true] {
                            assert_eq!(
                                mobile_soft_keyboard_mode(physical, platform, translate_supported),
                                KeyboardMode::Legacy
                            );
                            assert!(!mobile_scan_code_text(
                                physical,
                                platform,
                                translate_supported
                            ));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn keyboard_v2_mode_migrates_the_legacy_physical_toggle() {
        assert_eq!(
            KeyboardInputPreference::from_options("", ""),
            KeyboardInputPreference::Auto
        );
        assert_eq!(
            KeyboardInputPreference::from_options("", "N"),
            KeyboardInputPreference::Text
        );
        assert_eq!(
            KeyboardInputPreference::from_options("physical", "N"),
            KeyboardInputPreference::Physical
        );
        for mode in ["auto", "text", "physical", "PHYSICAL", "future-mode"] {
            for legacy in ["", "Y", "N", "n"] {
                assert_eq!(KeyboardInputPreference::migration_value(mode, legacy), None);
            }
        }
        for legacy in ["N", "n"] {
            assert_eq!(
                KeyboardInputPreference::migration_value("", legacy),
                Some("text")
            );
        }
        assert_eq!(KeyboardInputPreference::migration_value("", "Y"), Some("auto"));
        assert_eq!(KeyboardInputPreference::migration_value("", ""), None);
        assert_eq!(KeyboardInputPreference::migration_value("", "invalid"), None);
        assert_eq!(
            KeyboardInputPreference::from_options("future-mode", "N"),
            KeyboardInputPreference::Auto
        );
    }

    #[test]
    fn committed_text_chunks_preserve_utf8_boundaries() {
        let text = "a\u{1f642}b";
        assert_eq!(split_committed_text(text, 5), vec!["a\u{1f642}", "b"]);
        assert!(split_committed_text("\u{1f642}", 3).is_empty());
    }

    #[cfg(feature = "flutter")]
    fn text_session(
        mode: &str,
        capabilities: Option<KeyboardCapabilities>,
    ) -> (
        Session<crate::flutter::FlutterHandler>,
        mpsc::UnboundedReceiver<Data>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let session = Session {
            sender: Arc::new(RwLock::new(Some(sender))),
            ..Default::default()
        };
        {
            let mut lc = session.lc.write().unwrap();
            lc.version = get_version_number("1.2.0");
            lc.peer_info = capabilities.map(|keyboard| PeerInfo {
                features: Some(Features {
                    keyboard: Some(keyboard).into(),
                    ..Default::default()
                })
                .into(),
                ..Default::default()
            });
            let config = lc.get_config();
            config.info.platform = "Windows".to_owned();
            config.options.insert(
                crate::keyboard_hid::OPTION_KEYBOARD_FAMILY.to_owned(),
                "ansi".to_owned(),
            );
            config
                .options
                .insert(OPTION_KEYBOARD_INPUT_MODE_V2.to_owned(), mode.to_owned());
            config
                .options
                .insert(OPTION_MOBILE_PHYSICAL_KEY_INPUT.to_owned(), "Y".to_owned());
        }
        (session, receiver)
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn decoder_backend_change_resets_then_requests_reference_frame() {
        let (session, mut receiver) = text_session("auto", None);
        session.decoder_settings_changed(true);
        assert!(matches!(
            receiver.try_recv().unwrap(),
            Data::ResetDecoder(None)
        ));
        let Data::Message(update) = receiver.try_recv().unwrap() else {
            panic!("expected supported-decoding update");
        };
        let Some(message::Union::Misc(misc)) = update.union else {
            panic!("expected misc update");
        };
        assert!(matches!(misc.union, Some(misc::Union::Option(_))));
        let Data::Message(refresh) = receiver.try_recv().unwrap() else {
            panic!("expected refresh after reset");
        };
        let Some(message::Union::Misc(misc)) = refresh.union else {
            panic!("expected misc refresh");
        };
        assert!(matches!(misc.union, Some(misc::Union::RefreshVideo(true))));
        assert!(receiver.try_recv().is_err());
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn physical_bridge_never_reinterprets_the_controller_route_as_text() {
        for mode in ["auto", "text", "physical"] {
            let (session, mut receiver) = text_session(
                mode,
                Some(KeyboardCapabilities {
                    protocol_version: hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION,
                    physical_key: true,
                    committed_text: true,
                    ..Default::default()
                }),
            );
            for (down, repeat) in [(true, false), (true, true), (false, false)] {
                session.handle_flutter_key_event("map", "a", 0x04, 0, down);
                let Data::Message(message) = receiver.try_recv().unwrap() else {
                    panic!("expected message")
                };
                let Some(message::Union::KeyboardInput(input)) = message.union else {
                    panic!("expected V2 input")
                };
                let Some(keyboard_input::Union::PhysicalKey(key)) = input.union else {
                    panic!("physical bridge must not select text")
                };
                assert_eq!(key.usb_hid_usage, 0x04);
                assert_eq!(key.down, down);
                assert_eq!(key.repeat, repeat);
            }
            assert!(receiver.try_recv().is_err());
        }
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn keyboard_family_uses_legacy_native_codes_for_older_mac_v2_hosts() {
        for platform in ["Mac OS", "macOS"] {
            let (session, mut receiver) = text_session(
                "physical",
                Some(KeyboardCapabilities {
                    protocol_version: hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION,
                    physical_key: true,
                    ..Default::default()
                }),
            );
            {
                let mut lc = session.lc.write().unwrap();
                let config = lc.get_config();
                config.info.platform = platform.to_owned();
                config.options.insert(
                    crate::keyboard_hid::OPTION_KEYBOARD_FAMILY.to_owned(),
                    "iso".to_owned(),
                );
            }
            for down in [true, false] {
                session.handle_flutter_key_event("map", "", 0x64, 0, down);
                let Data::Message(message) = receiver.try_recv().unwrap() else {
                    panic!("expected legacy keyboard message");
                };
                let Some(message::Union::KeyEvent(event)) = message.union else {
                    panic!("old Mac family support requires legacy native codes");
                };
                assert_eq!(event.mode.enum_value(), Ok(KeyboardMode::Map));
                assert_eq!(event.chr(), 50);
                assert_eq!(event.usb_hid_usage, 0x64);
                assert_eq!(event.keyboard_family.enum_value(), Ok(KeyboardFamily::Iso));
                assert_eq!(event.down, down);
            }
            assert!(receiver.try_recv().is_err());
        }
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn keyboard_family_v2_and_legacy_map_share_jis_identity_and_release_context() {
        for v2 in [true, false] {
            let capabilities = v2.then(|| KeyboardCapabilities {
                protocol_version: hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION,
                physical_key: true,
                physical_keyboard_family: true,
                ..Default::default()
            });
            let (session, mut receiver) = text_session("physical", capabilities);
            {
                let mut lc = session.lc.write().unwrap();
                let config = lc.get_config();
                config.info.platform = "Mac OS".to_owned();
                config.options.insert(
                    crate::keyboard_hid::OPTION_KEYBOARD_FAMILY.to_owned(),
                    "jis".to_owned(),
                );
            }
            // Ordinary A, Shift, JIS caret (0x2e), IntlRo/underscore (0x87),
            // and IntlYen (0x89) retain the physical JIS owner through down,
            // repeat, and release.
            for (usage, expected_code) in [
                (0x04_u32, 0),
                (0xe1, 56),
                (0x2e, 24),
                (0x87, 94),
                (0x89, 93),
            ] {
                session.lc.write().unwrap().get_config().options.insert(
                    crate::keyboard_hid::OPTION_KEYBOARD_FAMILY.to_owned(),
                    "jis".to_owned(),
                );
                for (index, down) in [true, true, false].into_iter().enumerate() {
                    if index == 2 {
                        session.lc.write().unwrap().get_config().options.insert(
                            crate::keyboard_hid::OPTION_KEYBOARD_FAMILY.to_owned(),
                            "ansi".to_owned(),
                        );
                    }
                    if v2 {
                        assert!(session.try_send_physical_keyboard_v2(usage as i32, 0, down));
                    } else {
                        let mut event = KeyEvent::new();
                        event.mode = KeyboardMode::Map.into();
                        event.usb_hid_usage = usage as u32;
                        event.down = down;
                        event.set_chr(0xffff); // Target code must come from the shared mapper.
                        session.send_key_event(&event);
                    }
                    let Data::Message(message) = receiver.try_recv().unwrap() else {
                        panic!("expected keyboard message");
                    };
                    match message.union {
                        Some(message::Union::KeyboardInput(input)) if v2 => {
                            let Some(keyboard_input::Union::PhysicalKey(key)) = input.union else {
                                panic!("expected physical input");
                            };
                            assert_eq!(key.usb_hid_usage, usage as u32);
                            assert_eq!(key.keyboard_family.enum_value(), Ok(KeyboardFamily::Jis));
                            assert_eq!(key.down, down);
                            assert_eq!(key.repeat, index == 1);
                        }
                        Some(message::Union::KeyEvent(event)) if !v2 => {
                            assert_eq!(event.usb_hid_usage, usage as u32);
                            assert_eq!(event.chr(), expected_code);
                            assert_eq!(event.keyboard_family.enum_value(), Ok(KeyboardFamily::Jis));
                            assert_eq!(event.down, down);
                        }
                        _ => panic!("unexpected keyboard transport"),
                    }
                }
            }
            assert!(receiver.try_recv().is_err());
        }
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn captured_text_semantics_override_current_mode_with_layout_metadata() {
        for mode in ["auto", "text", "physical"] {
            for literal in [false, true] {
                let (session, mut receiver) = text_session(
                    mode,
                    Some(KeyboardCapabilities {
                        protocol_version: hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION,
                        committed_text: true,
                        layout_aware_text: true,
                        max_committed_text_bytes: 5,
                        ..Default::default()
                    }),
                );
                session.input_text_edit_with_source_layout(
                    "a\u{1f642}b",
                    "de-DE",
                    "qwertz",
                    literal,
                );
                let mut text = String::new();
                let mut count = 0;
                while let Ok(Data::Message(message)) = receiver.try_recv() {
                    let Some(message::Union::KeyboardInput(input)) = message.union else {
                        panic!("expected V2 input")
                    };
                    let Some(keyboard_input::Union::CommittedText(chunk)) = input.union else {
                        panic!("expected text payload")
                    };
                    assert_eq!(chunk.prefer_physical, !literal);
                    assert_eq!(chunk.source_language_tag, "de-DE");
                    assert_eq!(chunk.source_layout_type, "qwertz");
                    text.push_str(&chunk.text);
                    count += 1;
                }
                assert_eq!(count, 2);
                assert_eq!(text, "a\u{1f642}b");
            }
        }
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn literal_layout_text_does_not_require_a_layout_aware_peer() {
        let (session, mut receiver) = text_session(
            "physical",
            Some(KeyboardCapabilities {
                protocol_version: hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION,
                committed_text: true,
                layout_aware_text: false,
                ..Default::default()
            }),
        );
        session.input_text_edit_with_source_layout("literal", "de-DE", "qwertz", true);
        let Data::Message(message) = receiver.try_recv().unwrap() else {
            panic!("expected message")
        };
        let Some(message::Union::KeyboardInput(input)) = message.union else {
            panic!("expected V2 input")
        };
        let Some(keyboard_input::Union::CommittedText(text)) = input.union else {
            panic!("expected text payload")
        };
        assert_eq!(text.text, "literal");
        assert!(!text.prefer_physical);
        assert!(receiver.try_recv().is_err());
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn literal_legacy_text_never_enables_scan_or_source_layout_flags() {
        for mode in ["auto", "text", "physical"] {
            for with_layout in [false, true] {
                let (session, mut receiver) = text_session(mode, None);
                if with_layout {
                    session.input_text_edit_with_source_layout("literal", "de-DE", "qwertz", true);
                } else {
                    session.input_text_edit("literal", 0, 0, true);
                }
                let Data::Message(message) = receiver.try_recv().unwrap() else {
                    panic!("expected message")
                };
                let Some(message::Union::KeyEvent(event)) = message.union else {
                    panic!("expected legacy key event")
                };
                assert_eq!(event.mode, KeyboardMode::Legacy.into());
                assert!(!event.scan_code_text);
                assert!(!event.source_layout_text);
                let Some(key_event::Union::Seq(text)) = event.union else {
                    panic!("expected text sequence")
                };
                assert_eq!(text, "literal");
                assert!(receiver.try_recv().is_err());
            }
        }
    }

    #[cfg(feature = "flutter")]
    fn capture_committed_text(
        text: &str,
        before: u32,
        after: u32,
        max_bytes: u32,
    ) -> Vec<KeyboardInput> {
        let (sender, mut receiver) = mpsc::unbounded_channel::<Data>();
        let session: Session<crate::flutter::FlutterHandler> = Session {
            sender: Arc::new(RwLock::new(Some(sender))),
            ..Default::default()
        };
        session.send_committed_text_v2_with_source_layout(
            text,
            before,
            after,
            &KeyboardCapabilities {
                max_committed_text_bytes: max_bytes,
                ..Default::default()
            },
            "en-US",
            "qwerty",
            false,
        );
        let mut inputs = Vec::new();
        while let Ok(data) = receiver.try_recv() {
            let Data::Message(message) = data else {
                panic!("unexpected non-message keyboard output");
            };
            let Some(message::Union::KeyboardInput(input)) = message.union else {
                panic!("unexpected non-keyboard message");
            };
            inputs.push(input);
        }
        inputs
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn committed_text_rejects_scalar_before_sending_any_deletions() {
        assert!(capture_committed_text("a\u{1f642}", 65, 65, 3).is_empty());
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn committed_text_sends_ordered_complete_edit_with_bounded_chunks() {
        let inputs = capture_committed_text("a\u{1f642}b", 65, 65, 5);
        assert_eq!(inputs.len(), 4);
        let epoch = inputs[0].input_epoch;
        assert_ne!(epoch, 0);
        let mut actual = Vec::new();
        for (index, input) in inputs.into_iter().enumerate() {
            assert_eq!(input.input_epoch, epoch);
            assert_eq!(input.sequence, index as u64 + 1);
            let Some(keyboard_input::Union::CommittedText(text)) = input.union else {
                panic!("unexpected keyboard payload");
            };
            assert_eq!(text.source_language_tag, "en-US");
            assert_eq!(text.source_layout_type, "qwerty");
            assert!(!text.prefer_physical);
            actual.push((
                text.text,
                text.delete_before_graphemes,
                text.delete_after_graphemes,
            ));
        }
        assert_eq!(
            actual,
            vec![
                (String::new(), 64, 0),
                (String::new(), 0, 64),
                ("a\u{1f642}".to_owned(), 1, 1),
                ("b".to_owned(), 0, 0),
            ]
        );
    }

    #[cfg(feature = "flutter")]
    #[test]
    fn committed_text_long_operation_reassembles_with_default_or_oversized_peer_limit() {
        let original = "a\u{1f642}e\u{301}".repeat(8192);
        assert_eq!(original.len(), 65536);
        for advertised in [0, 2048, 4096] {
            let inputs = capture_committed_text(&original, 0, 0, advertised);
            let mut reconstructed = String::new();
            assert_eq!(inputs.len(), 32);
            for input in inputs {
                let Some(keyboard_input::Union::CommittedText(text)) = input.union else {
                    panic!("unexpected keyboard payload");
                };
                assert!(text.text.len() <= 2048);
                reconstructed.push_str(&text.text);
            }
            assert_eq!(reconstructed, original);
        }
        assert!(capture_committed_text("", 0, 0, 0).is_empty());
    }

    #[test]
    fn physical_family_stays_with_down_repeat_up_and_recovery() {
        let mut state = KeyboardInputSendState::default();
        assert_eq!(
            state.physical_context(0xe1, true, KeyboardFamily::Jis),
            (
                false,
                hbb_common::keyboard::KEYBOARD_MODIFIER_SHIFT,
                KeyboardFamily::Jis
            )
        );
        assert_eq!(
            state.physical_context(0xe1, true, KeyboardFamily::Ansi),
            (
                true,
                hbb_common::keyboard::KEYBOARD_MODIFIER_SHIFT,
                KeyboardFamily::Jis
            )
        );
        assert_eq!(
            state.physical_context(0xe1, false, KeyboardFamily::Iso),
            (false, 0, KeyboardFamily::Jis)
        );
        assert_eq!(
            state.physical_context(0xe1, true, KeyboardFamily::Iso).2,
            KeyboardFamily::Iso
        );
    }

    #[test]
    fn keyboard_v2_normalizes_hid_modifier_and_lock_state() {
        let pressed = std::collections::HashSet::from([0xe0, 0xe5, 0x04]);
        assert_eq!(
            keyboard_v2_modifier_mask(&pressed),
            hbb_common::keyboard::KEYBOARD_MODIFIER_CONTROL
                | hbb_common::keyboard::KEYBOARD_MODIFIER_SHIFT
        );
        assert_eq!(
            keyboard_v2_lock_mask((1 << 1) | (1 << 3)),
            hbb_common::keyboard::KEYBOARD_LOCK_CAPS | hbb_common::keyboard::KEYBOARD_LOCK_SCROLL
        );
        for wire_mask in 0..=7 {
            assert_eq!(keyboard_v2_lock_mask(wire_mask << 1), wire_mask as u32);
        }
        assert_eq!(keyboard_v2_lock_mask(1), 0);
    }
}

#[cfg(all(test, feature = "flutter"))]
mod keyboard_sender_regression_tests {
    use super::*;

    type TestSession = Session<crate::flutter::FlutterHandler>;

    static KEYBOARD_STATE_TEST_LOCK: Mutex<()> = Mutex::new(());

    struct KeyboardStateGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl KeyboardStateGuard {
        fn new() -> Self {
            let lock = KEYBOARD_STATE_TEST_LOCK
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            crate::keyboard::reset_keyboard_test_state();
            Self { _lock: lock }
        }
    }

    impl Drop for KeyboardStateGuard {
        fn drop(&mut self) {
            crate::keyboard::reset_keyboard_test_state();
        }
    }

    fn sender_session(platform: &str) -> (TestSession, mpsc::UnboundedReceiver<Data>) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let session = TestSession {
            sender: Arc::new(RwLock::new(Some(sender))),
            ..Default::default()
        };
        {
            let mut lc = session.lc.write().unwrap();
            lc.version = get_version_number("1.2.0");
            let config = lc.get_config();
            config.info.platform = platform.to_owned();
            // Simulate a peer with the retired serialized swap setting enabled.
            config.allow_swap_key.v = true;
            config
                .options
                .insert("allow_swap_key".to_owned(), "Y".to_owned());
            config.options.insert(
                crate::keyboard_hid::OPTION_KEYBOARD_FAMILY.to_owned(),
                "ansi".to_owned(),
            );
        }
        session
            .keyboard_input_send_state
            .lock()
            .unwrap()
            .detected_family = Some(KeyboardFamily::Ansi);
        (session, receiver)
    }

    fn receive_key_event(receiver: &mut mpsc::UnboundedReceiver<Data>) -> KeyEvent {
        let Data::Message(message) = receiver.try_recv().unwrap() else {
            panic!("expected keyboard message");
        };
        let Some(message::Union::KeyEvent(event)) = message.union else {
            panic!("expected legacy keyboard event");
        };
        event
    }

    fn receive_mouse_event(receiver: &mut mpsc::UnboundedReceiver<Data>) -> MouseEvent {
        let Data::Message(message) = receiver.try_recv().unwrap() else {
            panic!("expected mouse message");
        };
        let Some(message::Union::MouseEvent(event)) = message.union else {
            panic!("expected mouse event");
        };
        event
    }

    fn send_key(
        session: &TestSession,
        receiver: &mut mpsc::UnboundedReceiver<Data>,
        mode: &str,
        character: &str,
        usage: u32,
        down: bool,
    ) -> KeyEvent {
        session.handle_flutter_key_event(mode, character, usage as i32, 0, down);
        receive_key_event(receiver)
    }

    fn send_native_key(
        session: &TestSession,
        receiver: &mut mpsc::UnboundedReceiver<Data>,
        mode: &str,
        key: rdev::Key,
        character: &str,
        down: bool,
    ) -> KeyEvent {
        #[cfg(target_os = "windows")]
        let platform_code = rdev::win_code_from_key(key).unwrap_or_default() as _;
        #[cfg(target_os = "macos")]
        let platform_code = rdev::macos_keycode_from_key(key).unwrap_or_default() as _;
        #[cfg(target_os = "linux")]
        let platform_code = rdev::linux_keycode_from_key(key).unwrap_or_default() as _;
        // On Windows a real event carries the virtual-key code in `platform_code` and the
        // scan code in `position_code`, and the sender reads the latter as a scan code. On
        // Linux and macOS the two are the same key code.
        #[cfg(target_os = "windows")]
        let position_code = rdev::win_scancode_from_key(key).unwrap_or_default() as _;
        #[cfg(not(target_os = "windows"))]
        let position_code = platform_code as _;
        // Source 1 supplies native platform/position codes while usb_hid is zero.
        let event = Event {
            time: SystemTime::now(),
            unicode: if character.is_empty() {
                None
            } else {
                Some(rdev::UnicodeInfo {
                    name: Some(character.to_owned()),
                    unicode: character.encode_utf16().collect(),
                    is_dead: false,
                })
            },
            event_type: if down {
                KeyPress(key)
            } else {
                KeyRelease(key)
            },
            platform_code,
            position_code,
            usb_hid: 0,
            #[cfg(any(target_os = "windows", target_os = "macos"))]
            extra_data: 0,
        };
        crate::keyboard::client::process_event_with_session(mode, &event, Some(0), session);
        receive_key_event(receiver)
    }

    fn chr(event: &KeyEvent) -> u32 {
        let Some(key_event::Union::Chr(code)) = event.union.as_ref() else {
            panic!("expected Chr payload");
        };
        *code
    }

    fn has_modifier(event: &KeyEvent, expected: ControlKey) -> bool {
        event
            .modifiers
            .iter()
            .any(|modifier| modifier.enum_value_or_default() == expected)
    }

    #[test]
    fn handoff_releases_native_modifiers_only_to_the_previous_session() {
        let _state_guard = KeyboardStateGuard::new();
        let (old, mut first) = sender_session("Mac OS");
        let (new, mut second) = sender_session("Windows");
        old.lc.write().unwrap().get_config().keyboard_mode = "legacy".to_owned();
        let down = send_native_key(&old, &mut first, "legacy", rdev::Key::ControlLeft, "", true);
        assert!(down.down);
        assert!(crate::keyboard::client::get_modifiers_state(false, false, false, false).1);

        crate::keyboard::release_held_keys_for_test(&old);
        let up = receive_key_event(&mut first);
        assert!(!up.down);
        assert_eq!(up.mode.enum_value(), Ok(KeyboardMode::Legacy));
        assert_eq!(up.union, down.union);
        assert!(!crate::keyboard::client::get_modifiers_state(false, false, false, false).1);

        crate::keyboard::release_held_keys_for_test(&new);
        assert!(first.try_recv().is_err());
        assert!(second.try_recv().is_err());
    }

    #[test]
    fn legacy_control_letters_keep_identity_through_release_after_control_up() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        for (letter, usage, control_character) in [
            ('a', 0x04, "\u{1}"),
            ('e', 0x08, "\u{5}"),
            ('u', 0x18, "\u{15}"),
            ('w', 0x1a, "\u{17}"),
            ('c', 0x06, "\u{3}"),
            ('v', 0x19, "\u{16}"),
            ('j', 0x0d, "\n"),
        ] {
            let _ = send_key(&session, &mut receiver, "legacy", "", 0xe0, true);
            let down = send_key(
                &session,
                &mut receiver,
                "legacy",
                control_character,
                usage,
                true,
            );
            assert_eq!(down.mode.enum_value(), Ok(KeyboardMode::Legacy));
            assert_eq!(chr(&down), letter as u32);
            assert!(down.down);
            assert!(has_modifier(&down, ControlKey::Control));

            let repeat = send_key(
                &session,
                &mut receiver,
                "legacy",
                control_character,
                usage,
                true,
            );
            assert_eq!(chr(&repeat), letter as u32);
            assert!(repeat.down);

            let _ = send_key(&session, &mut receiver, "legacy", "", 0xe0, false);
            let up = send_key(&session, &mut receiver, "legacy", "", usage, false);
            assert_eq!(chr(&up), letter as u32);
            assert!(!up.down);
            assert!(up.modifiers.is_empty());
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn legacy_control_shift_preserves_both_modifiers() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        let _ = send_key(&session, &mut receiver, "legacy", "", 0xe0, true);
        let _ = send_key(&session, &mut receiver, "legacy", "", 0xe1, true);
        let event = send_key(&session, &mut receiver, "legacy", "\n", 0x0d, true);
        assert_eq!(chr(&event), 'j' as u32);
        assert!(has_modifier(&event, ControlKey::Control));
        assert!(has_modifier(&event, ControlKey::Shift));
        assert!(event.down);
        let _ = send_key(&session, &mut receiver, "legacy", "", 0xe1, false);
        let _ = send_key(&session, &mut receiver, "legacy", "", 0xe0, false);
        let up = send_key(&session, &mut receiver, "legacy", "", 0x0d, false);
        assert_eq!(chr(&up), 'j' as u32);
        assert!(!up.down);
        assert!(up.modifiers.is_empty());
    }

    #[test]
    fn translate_control_and_meta_chords_use_native_down_repeat_up_events() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        let _ = send_key(&session, &mut receiver, "translate", "", 0xe0, true);
        let down = send_key(&session, &mut receiver, "translate", "\n", 0x0d, true);
        assert_eq!(down.mode.enum_value(), Ok(KeyboardMode::Translate));
        assert!(matches!(down.union.as_ref(), Some(key_event::Union::Chr(_))));
        assert!(down.down);
        let native_code = chr(&down);
        let repeat = send_key(&session, &mut receiver, "translate", "\n", 0x0d, true);
        assert_eq!(chr(&repeat), native_code);
        assert!(repeat.down);
        let _ = send_key(&session, &mut receiver, "translate", "", 0xe0, false);
        let up = send_key(&session, &mut receiver, "translate", "", 0x0d, false);
        assert_eq!(chr(&up), native_code);
        assert!(!up.down);
        assert!(up.modifiers.is_empty());

        for (usage, character) in [(0x06, "c"), (0x19, "v")] {
            let _ = send_key(&session, &mut receiver, "translate", "", 0xe3, true);
            let down = send_key(
                &session,
                &mut receiver,
                "translate",
                character,
                usage,
                true,
            );
            assert!(matches!(down.union.as_ref(), Some(key_event::Union::Chr(_))));
            assert!(down.down);
            let native_code = chr(&down);
            let repeat = send_key(
                &session,
                &mut receiver,
                "translate",
                character,
                usage,
                true,
            );
            assert_eq!(chr(&repeat), native_code);
            let _ = send_key(&session, &mut receiver, "translate", "", 0xe3, false);
            let up = send_key(
                &session,
                &mut receiver,
                "translate",
                character,
                usage,
                false,
            );
            assert_eq!(chr(&up), native_code);
            assert!(!up.down);
        }
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn retired_swap_flag_does_not_change_keyboard_or_mouse_identity() {
        let _state_guard = KeyboardStateGuard::new();
        for platform in ["Windows", "Mac OS"] {
            let (session, mut receiver) = sender_session(platform);

            for (usage, expected_modifier) in [
                (0xe0, ControlKey::Control),
                (0xe3, ControlKey::Meta),
                (0xe4, ControlKey::RControl),
                (0xe7, ControlKey::RWin),
            ] {
                for down in [true, false] {
                    let event = send_key(&session, &mut receiver, "legacy", "", usage, down);
                    assert_eq!(event.mode.enum_value(), Ok(KeyboardMode::Legacy));
                    assert!(matches!(
                        event.union.as_ref(),
                        Some(key_event::Union::ControlKey(ck))
                            if ck.enum_value_or_default() == expected_modifier
                    ));
                    assert_eq!(event.down, down);
                }
            }

            for down in [true, false] {
                let event = send_key(&session, &mut receiver, "legacy", "a", 0x04, down);
                assert_eq!(chr(&event), 'a' as u32);
                assert_eq!(event.down, down);
                assert!(event.modifiers.is_empty());
            }

            for mode in ["map", "translate"] {
                let expected_mode = if mode == "map" {
                    KeyboardMode::Map
                } else {
                    KeyboardMode::Translate
                };
                for usage in [0x04, 0xe0, 0xe3, 0xe4, 0xe7] {
                    let expected_code = crate::keyboard_hid::keycode_for_peer(
                        platform,
                        usage,
                        KeyboardFamily::Ansi,
                    )
                    .expect("direct key must have a native mapping");
                    for down in [true, false] {
                        let event = send_key(&session, &mut receiver, mode, "", usage, down);
                        assert_eq!(event.mode.enum_value(), Ok(expected_mode));
                        assert_eq!(chr(&event), expected_code);
                        assert_eq!(event.usb_hid_usage, usage);
                        assert_eq!(event.down, down);
                    }
                }
            }

            for (ctrl, command, expected_modifier) in [
                (true, false, ControlKey::Control),
                (false, true, ControlKey::Meta),
            ] {
                for mask_type in [MOUSE_TYPE_DOWN, MOUSE_TYPE_UP] {
                    crate::client::send_mouse(
                        MOUSE_BUTTON_LEFT << 3 | mask_type,
                        10,
                        20,
                        false,
                        ctrl,
                        false,
                        command,
                        &session,
                    );
                    let event = receive_mouse_event(&mut receiver);
                    assert_eq!(event.mask, MOUSE_BUTTON_LEFT << 3 | mask_type);
                    assert_eq!(event.modifiers.len(), 1);
                    assert_eq!(
                        event.modifiers[0].enum_value_or_default(),
                        expected_modifier
                    );
                }
            }

            assert!(receiver.try_recv().is_err());
        }
    }

    #[test]
    fn translate_plain_ime_and_altgr_text_remain_text_payloads() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        let plain = send_key(&session, &mut receiver, "translate", "j", 0x0d, true);
        assert_eq!(plain.union, Some(key_event::Union::Seq("j".to_owned())));
        let _ = send_key(&session, &mut receiver, "translate", "", 0x0d, false);

        let ime = send_key(&session, &mut receiver, "translate", "あ", 0x04, true);
        assert_eq!(ime.union, Some(key_event::Union::Seq("あ".to_owned())));
        let _ = send_key(&session, &mut receiver, "translate", "", 0x04, false);

        let _ = send_key(&session, &mut receiver, "legacy", "", 0xe6, true);
        let altgr = send_key(&session, &mut receiver, "legacy", "@", 0x14, true);
        assert_eq!(chr(&altgr), '@' as u32);
        let _ = send_key(&session, &mut receiver, "legacy", "", 0xe6, false);
        let _ = send_key(&session, &mut receiver, "legacy", "", 0x14, false);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn legacy_character_payload_remains_text_with_retired_swap_flag() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        let mut event = KeyEvent::new();
        event.mode = KeyboardMode::Legacy.into();
        event.set_chr('7' as _);
        event.down = true;
        session.send_key_event(&event);
        let output = receive_key_event(&mut receiver);
        assert_eq!(output.mode.enum_value(), Ok(KeyboardMode::Legacy));
        assert_eq!(chr(&output), '7' as u32);
        assert!(output.usb_hid_usage == 0);
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn native_rdev_usb_hid_zero_legacy_unicode_none_j_keeps_identity() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        let _ = send_native_key(
            &session,
            &mut receiver,
            "legacy",
            rdev::Key::ControlLeft,
            "",
            true,
        );
        let down = send_native_key(
            &session,
            &mut receiver,
            "legacy",
            rdev::Key::KeyJ,
            "",
            true,
        );
        assert_eq!(chr(&down), 'j' as u32);
        assert!(down.down);
        let _ = send_native_key(
            &session,
            &mut receiver,
            "legacy",
            rdev::Key::ControlLeft,
            "",
            false,
        );
        let up = send_native_key(
            &session,
            &mut receiver,
            "legacy",
            rdev::Key::KeyJ,
            "",
            false,
        );
        assert_eq!(chr(&up), 'j' as u32);
        assert!(!up.down);
    }

    #[test]
    fn native_rdev_usb_hid_zero_translate_unicode_none_j_uses_native_route() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        let _ = send_native_key(
            &session,
            &mut receiver,
            "translate",
            rdev::Key::ControlLeft,
            "",
            true,
        );
        let down = send_native_key(
            &session,
            &mut receiver,
            "translate",
            rdev::Key::KeyJ,
            "",
            true,
        );
        assert_eq!(down.mode.enum_value(), Ok(KeyboardMode::Translate));
        assert!(matches!(down.union.as_ref(), Some(key_event::Union::Chr(_))));
        let native_code = chr(&down);
        let repeat = send_native_key(
            &session,
            &mut receiver,
            "translate",
            rdev::Key::KeyJ,
            "",
            true,
        );
        assert_eq!(chr(&repeat), native_code);
        let _ = send_native_key(
            &session,
            &mut receiver,
            "translate",
            rdev::Key::ControlLeft,
            "",
            false,
        );
        let up = send_native_key(
            &session,
            &mut receiver,
            "translate",
            rdev::Key::KeyJ,
            "",
            false,
        );
        assert_eq!(chr(&up), native_code);
        assert!(!up.down);
    }

    #[test]
    fn native_rdev_usb_hid_zero_map_uses_native_key_identity() {
        let _state_guard = KeyboardStateGuard::new();
        let (session, mut receiver) = sender_session("Mac OS");
        for down in [true, false] {
            let event = send_native_key(
                &session,
                &mut receiver,
                "map",
                rdev::Key::KeyJ,
                "",
                down,
            );
            assert_eq!(event.mode.enum_value(), Ok(KeyboardMode::Map));
            assert_eq!(chr(&event), 38);
            assert_eq!(event.usb_hid_usage, 0x0d);
            assert_eq!(event.down, down);
        }
    }
}

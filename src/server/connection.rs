use super::input_authorization::{
    RemoteInputAuthorizationGate, RemoteInputDecision, RemoteInputKind,
};
#[cfg(target_os = "windows")]
use super::login_failure_check::try_acquire_os_credential_login_gate;
use super::login_failure_check::{
    evaluate_os_credential_policy, record_os_credential_failure, FailureScope,
};
use super::video_qos::{VideoDatagramAdmissionSample, VideoTransportLossSample};
use super::{input_service::*, *};
#[cfg(feature = "unix-file-copy-paste")]
use crate::clipboard::try_empty_clipboard_files;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::update_clipboard;
use crate::clipboard::ClipboardSide;
#[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
use crate::clipboard_file::*;
#[cfg(target_os = "android")]
use crate::keyboard::client::map_key_to_control_key;
#[cfg(target_os = "linux")]
use crate::platform::linux_desktop_manager;
#[cfg(any(target_os = "windows", target_os = "linux"))]
use crate::platform::WallPaperRemover;
#[cfg(windows)]
use crate::portable_service::client as portable_client;
use crate::{
    client::{
        new_voice_call_request, new_voice_call_response, start_audio_thread, MediaData, MediaSender,
    },
    display_service, ipc, privacy_mode,
    video_profile::{EffectiveMovieMode, VideoProfile, MOVIE_PLAYOUT_DELAY_MS},
    video_service, VERSION,
};
#[cfg(any(target_os = "android", target_os = "ios"))]
use crate::{common::DEVICE_NAME, flutter::connection_manager::start_channel};
#[cfg(target_os = "android")]
use hbb_common::protobuf::EnumOrUnknown;
use hbb_common::{
    config::decode_permanent_password_h1_from_storage,
    config::{self, keys, Config, TrustedDevice},
    fs::{self, can_enable_overwrite_detection, JobType},
    futures::{SinkExt, StreamExt},
    get_time, get_version_number,
    message_proto::{
        option_message::BoolOption,
        permission_info::Permission,
        supported_decoding::PreferCodec,
        SessionPermissionRequest, SessionPermissionResponse, VideoFeedback, VideoFrame,
        VideoReferenceRefresh,
    },
    password_security::{self as password, ApproveMode},
    sha2::{Digest, Sha256},
    sleep, timeout,
    tokio::{
        net::TcpStream,
        sync::mpsc,
        time::{self, Duration, Instant},
    },
    tokio_util::codec::{BytesCodec, Framed},
};
#[cfg(target_os = "android")]
use scrap::android::call_main_service_release_input;
#[cfg(any(target_os = "android", target_os = "ios"))]
use scrap::android::{call_main_service_key_event, call_main_service_pointer_input};
use scrap::camera;
use serde_derive::Serialize;
use serde_json::{json, value::Value};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use std::sync::atomic::Ordering;
use std::{
    collections::{HashMap, HashSet},
    net::Ipv6Addr,
    num::NonZeroI64,
    path::PathBuf,
    str::FromStr,
    sync::{
        atomic::{AtomicBool, AtomicI64},
        mpsc as std_mpsc,
    },
};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use system_shutdown;
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::{CloseHandle, HANDLE};

#[cfg(windows)]
use crate::virtual_display_manager;
pub type Sender = mpsc::UnboundedSender<(Instant, Arc<Message>)>;
use super::video_queue::{video_queue, Drops as VideoQueueDrops, VideoQueueSender};
const SERVER_ASYNC_OUTBOX_CAPACITY: usize = 256;
const SERVER_VIDEO_LATEST_KEY_FALLBACK: u64 = 1 << 63;
#[cfg(feature = "quic-transport")]
const QUIC_COVERING_KEYFRAME_MAX_AGE_US: u64 = 250_000;
const SERVER_CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(1);
#[cfg(target_os = "linux")]
const GREETER_HANDOVER_REASON: &str = "Switching to the signed-in desktop";
#[cfg(target_os = "linux")]
const WAYLAND_DESKTOP_CLOSING_REASON: &str = "Wayland session is closing";
const SHARED_VIEWER_CLOSE_REASON: &str = "Closed manually by another viewer";
const MOVIE_MODE_HOST_CAPABLE: bool = true;
const TEXT_MODE_HOST_CAPABLE: bool = true;

fn supported_encoding_with_movie_mode(mut encoding: SupportedEncoding) -> SupportedEncoding {
    encoding.movie_mode = MOVIE_MODE_HOST_CAPABLE;
    encoding.text_mode = TEXT_MODE_HOST_CAPABLE;
    encoding
}

fn full_movie_quic_features_capable(
    application_protocol: u16,
    reliable_keyframes: bool,
    reliable_keyframe_barrier: bool,
) -> bool {
    application_protocol >= 4 && reliable_keyframes && reliable_keyframe_barrier
}

fn server_video_latest_key(frame: &VideoFrame) -> u64 {
    if frame.stream_id != 0 {
        frame.stream_id
    } else {
        SERVER_VIDEO_LATEST_KEY_FALLBACK | u64::from(frame.display as u32)
    }
}

#[cfg(test)]
mod video_queue_tests {
    use super::*;

    #[test]
    fn full_movie_gate_requires_v4_reliable_keyframes_and_barrier() {
        assert!(!full_movie_quic_features_capable(3, true, true));
        assert!(!full_movie_quic_features_capable(4, false, true));
        assert!(!full_movie_quic_features_capable(4, true, false));
        assert!(full_movie_quic_features_capable(4, true, true));
    }

    #[test]
    fn advisory_refresh_is_suppressed_when_keyframe_exceeds_half_cwnd() {
        assert!(should_suppress_quic_advisory_refresh(
            1, false, 0, 50_000, 30_000, false,
        ));
        assert!(should_suppress_quic_advisory_refresh(
            1, false, 0, 12_000, 117_000, false,
        ));
        assert!(!should_suppress_quic_advisory_refresh(
            1, false, 0, 60_000, 30_000, false,
        ));
    }

    #[test]
    fn suppressed_advisory_refresh_does_not_consume_recovery_state() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                display: 0,
                stream_id: 7,
                frame_id: 10,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 8,
                decoded_frame_id: 8,
                render_submitted_frame_id: 8,
                ..Default::default()
            },
            start,
        );
        let before = controller.snapshot_display(0);
        let request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 9,
            dropped_frames: 1,
            strict_recovery: false,
            ..Default::default()
        };
        let action = controller
            .on_reference_refresh_request(&request, start + Duration::from_millis(1), 10)
            .unwrap()
            .unwrap();
        assert!(should_suppress_quic_advisory_refresh(
            request.dropped_frames,
            request.strict_recovery,
            action.recovery_reissue,
            12_000,
            117_000,
            false,
        ));
        controller.restore_display(0, before.clone());
        assert_eq!(controller.snapshot_display(0), before);

        let strict = VideoReferenceRefresh {
            strict_recovery: true,
            ..request
        };
        let strict_action = controller
            .on_reference_refresh_request(&strict, start + Duration::from_millis(2), 10)
            .unwrap()
            .unwrap();
        assert!(!should_suppress_quic_advisory_refresh(
            strict.dropped_frames,
            strict.strict_recovery,
            strict_action.recovery_reissue,
            12_000,
            117_000,
            false,
        ));
    }

    #[test]
    fn strict_and_reissued_refreshes_bypass_quic_cwnd_suppression() {
        assert!(!should_suppress_quic_advisory_refresh(
            1, true, 0, 10_000, 30_000, false,
        ));
        assert!(!should_suppress_quic_advisory_refresh(
            1, false, 1, 10_000, 30_000, false,
        ));
        assert!(!should_suppress_quic_advisory_refresh(
            0, false, 0, 10_000, 30_000, false,
        ));
    }

    #[test]
    fn vpx_advisory_refresh_bypasses_quic_cwnd_suppression() {
        // A 2560x1440 VP9 keyframe of 236 KB needs a 472 KB window; the viewer
        // never escalates, so suppressing here would leave the gap unrepaired.
        assert!(!should_suppress_quic_advisory_refresh(
            1, false, 0, 120_138, 236_200, true,
        ));
        assert!(should_suppress_quic_advisory_refresh(
            1, false, 0, 120_138, 236_200, false,
        ));
    }

    #[test]
    fn delivery_state_tracks_whether_viewer_continues_deltas_after_loss() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        let mut send = |stream_id, frame_id, union| {
            controller.on_frame_sent(
                &VideoFrame {
                    display: 0,
                    stream_id,
                    frame_id,
                    union: Some(union),
                    ..Default::default()
                },
                start,
            );
            controller
                .snapshot_display(0)
                .is_some_and(|state| state.viewer_continues_deltas_after_loss)
        };

        assert!(send(7, 1, video_frame::Union::Vp9s(Default::default())));
        assert!(!send(8, 1, video_frame::Union::Av1s(Default::default())));
        assert!(send(8, 2, video_frame::Union::Vp8s(Default::default())));
        assert!(!send(8, 3, video_frame::Union::H264s(Default::default())));
    }

    #[cfg(feature = "quic-transport")]
    #[test]
    fn strict_refresh_coalesces_only_with_a_fresh_covering_reliable_keyframe() {
        let request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 100,
            strict_recovery: true,
            ..Default::default()
        };
        let covering = hbb_common::transport::quic::ReliableKeyframeMark {
            display: 0,
            stream_id: 7,
            barrier_epoch: 100,
            age_us: 17_000,
        };
        assert!(should_coalesce_quic_strict_refresh(
            &request,
            Some(covering)
        ));
        assert!(!should_coalesce_quic_strict_refresh(
            &VideoReferenceRefresh {
                strict_recovery: false,
                ..request.clone()
            },
            Some(covering),
        ));
        assert!(!should_coalesce_quic_strict_refresh(
            &request,
            Some(hbb_common::transport::quic::ReliableKeyframeMark {
                barrier_epoch: 99,
                ..covering
            }),
        ));
        assert!(!should_coalesce_quic_strict_refresh(
            &request,
            Some(hbb_common::transport::quic::ReliableKeyframeMark {
                stream_id: 8,
                ..covering
            }),
        ));
        assert!(!should_coalesce_quic_strict_refresh(
            &request,
            Some(hbb_common::transport::quic::ReliableKeyframeMark {
                display: 1,
                ..covering
            }),
        ));
        assert!(!should_coalesce_quic_strict_refresh(
            &request,
            Some(hbb_common::transport::quic::ReliableKeyframeMark {
                age_us: QUIC_COVERING_KEYFRAME_MAX_AGE_US + 1,
                ..covering
            }),
        ));
    }

    #[test]
    fn transport_counter_delta_handles_counter_reset() {
        assert_eq!(transport_counter_delta(15, 10), 5);
        assert_eq!(transport_counter_delta(3, 10), 3);
    }
}

lazy_static::lazy_static! {
    static ref LOGIN_FAILURES: [Arc::<Mutex<HashMap<String, (i32, i32, i32)>>>; 2] = Default::default();
    static ref SESSIONS: Arc::<Mutex<HashMap<SessionKey, Session>>> = Default::default();
    static ref ALIVE_CONNS: Arc::<Mutex<Vec<i32>>> = Default::default();
    pub static ref AUTHED_CONNS: Arc::<Mutex<Vec<AuthedConn>>> = Default::default();
    pub static ref CONTROL_PERMISSIONS_ARRAY: Arc::<Mutex<Vec<(i32, ControlPermissions)>>> = Default::default();
    static ref WAKELOCK_SENDER: Arc::<Mutex<std::sync::mpsc::Sender<(usize, usize)>>> = Arc::new(Mutex::new(start_wakelock_thread()));
    static ref WAKELOCK_KEEP_AWAKE_OPTION: Arc::<Mutex<Option<bool>>> = Default::default();
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref SWITCH_SIDES_UUID: Arc::<Mutex<HashMap<String, (Instant, uuid::Uuid)>>> = Default::default();
    static ref PENDING_SWITCH_SIDES_UUID: Arc::<Mutex<HashMap<String, (Instant, uuid::Uuid)>>> = Default::default();
}

#[cfg(target_os = "windows")]
const TERMINAL_OS_LOGIN_FAILED_MSG: &str = "Incorrect username or password.";

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    // Avoid data-dependent early exits.
    let mut x: u8 = 0;
    for i in 0..a.len() {
        x |= a[i] ^ b[i];
    }
    x == 0
}

#[cfg(target_os = "linux")]
fn should_check_linux_headless_os_auth_before_desktop_start(
    is_headless_allowed: bool,
    username: &str,
) -> bool {
    is_headless_allowed
        && !username.trim().is_empty()
        && linux_desktop_manager::get_username().is_empty()
}

#[cfg(target_os = "linux")]
fn should_record_linux_headless_os_auth_failure(
    is_headless_allowed: bool,
    username: &str,
    err_msg: &str,
) -> bool {
    is_headless_allowed
        && !username.trim().is_empty()
        && err_msg == crate::client::LOGIN_MSG_PASSWORD_WRONG
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn should_use_terminal_os_login_scope(is_terminal: bool, os_login_username: &str) -> bool {
    cfg!(target_os = "windows") && is_terminal && !os_login_username.trim().is_empty()
}

/// Logs the Windows account on and checks that it is an administrator. Blocks;
/// call from a blocking thread.
#[cfg(target_os = "windows")]
fn verify_os_admin(username: &str, password: &str) -> Result<(), &'static str> {
    let check_admin_res = crate::platform::get_logon_user_token(username, password).map(|token| {
        let is_token_admin = crate::platform::is_user_token_admin(token);
        unsafe {
            hbb_common::allow_err!(CloseHandle(HANDLE(token as _)));
        };
        is_token_admin
    });
    match check_admin_res {
        Ok(Ok(true)) => Ok(()),
        Ok(Ok(false)) => Err(TERMINAL_OS_LOGIN_FAILED_MSG),
        Ok(Err(e)) => {
            log::error!("Failed to check if the user is an administrator: {}", e);
            Err(TERMINAL_OS_LOGIN_FAILED_MSG)
        }
        Err(e) => {
            log::error!("Failed to get logon user token: {}", e);
            Err(TERMINAL_OS_LOGIN_FAILED_MSG)
        }
    }
}

/// Whether the Windows account of a terminal login may be checked now.
///
/// Checking it answers "is this password right for that account" to whoever
/// asked, so it waits until the access password (or the local click) has been
/// accepted. `legacy_order` is the `allow-terminal-os-login-before-authorization`
/// setting that restores the old order.
fn terminal_os_login_check_allowed(
    os_scope: bool,
    access_verified: bool,
    legacy_order: bool,
) -> bool {
    !os_scope || access_verified || legacy_order
}

#[cfg(any(target_os = "windows", target_os = "linux"))]
lazy_static::lazy_static! {
    static ref WALLPAPER_REMOVER: Arc<Mutex<Option<WallPaperRemover>>> = Default::default();
}
pub static CLICK_TIME: AtomicI64 = AtomicI64::new(0);
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub static MOUSE_MOVE_TIME: AtomicI64 = AtomicI64::new(0);

#[cfg(all(feature = "flutter", feature = "plugin_framework"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref PLUGIN_BLOCK_INPUT_TXS: Arc<Mutex<HashMap<String, std_mpsc::Sender<MessageInput>>>> = Default::default();
    static ref PLUGIN_BLOCK_INPUT_TX_RX: (Arc<Mutex<std_mpsc::Sender<bool>>>, Arc<Mutex<std_mpsc::Receiver<bool>>>) = {
        let (tx, rx) = std_mpsc::channel();
        (Arc::new(Mutex::new(tx)), Arc::new(Mutex::new(rx)))
    };
}

// Block input is required for some special cases, such as privacy mode.
#[cfg(all(feature = "flutter", feature = "plugin_framework"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn plugin_block_input(peer: &str, block: bool) -> bool {
    if let Some(tx) = PLUGIN_BLOCK_INPUT_TXS.lock().unwrap().get(peer) {
        let _ = tx.send(if block {
            MessageInput::BlockOnPlugin(peer.to_string())
        } else {
            MessageInput::BlockOffPlugin(peer.to_string())
        });
        match PLUGIN_BLOCK_INPUT_TX_RX
            .1
            .lock()
            .unwrap()
            .recv_timeout(std::time::Duration::from_millis(3_000))
        {
            Ok(b) => b == block,
            Err(..) => {
                log::error!("plugin_block_input timeout");
                false
            }
        }
    } else {
        false
    }
}

#[derive(Clone, Default)]
pub struct ConnInner {
    id: i32,
    tx: Option<Sender>,
    tx_video: Option<VideoQueueSender>,
    video_source: VideoSource,
}

struct InputMouse {
    msg: MouseEvent,
    conn_id: i32,
    username: String,
    argb: u32,
    simulate: bool,
    show_cursor: bool,
}

#[derive(Default)]
struct KeyboardInputReceiveState {
    epoch: u64,
    last_sequence: u64,
}

#[derive(Default)]
struct SharedVideoIntent {
    decoder_preferences: Option<(i32, i32)>,
    resource_mode: Option<hbb_common::resource_policy::ResourceMode>,
}

impl SharedVideoIntent {
    fn claims_settings(&mut self, o: &OptionMessage, at_login: bool) -> bool {
        // Older viewers resend the current host resource mode with visibility
        // updates and send unmarked capability refreshes after login.
        let mut changed = at_login;
        if let Some(mode) =
            hbb_common::resource_policy::ResourceMode::from_wire_update(o.resource_mode)
        {
            changed |= self.resource_mode.replace(mode) != Some(mode);
        }
        if let Some(decoding) = o.supported_decoding.as_ref() {
            let preferences = (decoding.prefer.value(), decoding.prefer_chroma.value());
            let previous = self.decoder_preferences.replace(preferences);
            changed |= match o.claim_video_settings.enum_value_or(BoolOption::NotSet) {
                BoolOption::Yes => true,
                BoolOption::No => false,
                BoolOption::NotSet => previous.is_some_and(|old| old != preferences),
            };
        }
        changed
            || VideoProfile::from_wire_update(o.video_profile).is_some()
            || o.image_quality.enum_value().is_ok_and(|q| q != ImageQuality::NotSet)
            || o.custom_image_quality > 0
            || (super::video_qos::MIN_FPS..=super::video_qos::MAX_FPS)
                .contains(&o.custom_fps.unsigned_abs())
            || o.text_bitrate_kbps != 0
            || o.text_grayscale.enum_value().is_ok_and(|v| v != BoolOption::NotSet)
            || o.capture_backend
                .enum_value()
                .is_ok_and(|v| v != option_message::CaptureBackend::CaptureBackendNotSet)
    }
}

enum MessageInput {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Mouse(InputMouse),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Key((KeyEvent, bool)),
    #[cfg(target_os = "macos")]
    ReleaseModifiers,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Pointer((PointerDeviceEvent, i32)),
    BlockOn,
    BlockOff,
    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    BlockOnPlugin(String),
    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    BlockOffPlugin(String),
}

#[derive(Clone, Debug, Hash, Eq, PartialEq)]
pub struct SessionKey {
    peer_id: String,
    name: String,
    session_id: u64,
}

#[derive(Clone, Debug)]
struct Session {
    last_recv_time: Arc<Mutex<Instant>>,
    random_password: String,
    tfa: bool,
    auth_kind: SessionAuthKind,
    grants: SessionPermissionGrants,
}

#[derive(Clone, Debug, Default)]
struct SessionPermissionGrants {
    permissions: HashSet<String>,
    connection_types: HashSet<String>,
    /// Permissions the local user switched off. A grant (or the keyboard
    /// default) does not silently bring them back: the peer has to ask again.
    suspended: HashSet<String>,
}

impl SessionPermissionGrants {
    fn grant(&mut self, name: &str) {
        self.permissions.insert(name.to_owned());
        self.suspended.remove(name);
    }

    fn suspend(&mut self, name: &str) {
        self.suspended.insert(name.to_owned());
    }

    fn resume(&mut self, name: &str) {
        self.suspended.remove(name);
    }

    fn grant_active(&self, name: &str) -> bool {
        self.permissions.contains(name) && !self.suspended.contains(name)
    }

    fn is_suspended(&self, name: &str) -> bool {
        self.suspended.contains(name)
    }

    fn revoke_connection(&mut self, grant_name: &str) {
        self.connection_types.remove(grant_name);
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum SessionAuthKind {
    Unknown,
    OneTimePassword,
    UnattendedPassword,
    ClickApproval,
}

impl Default for SessionAuthKind {
    fn default() -> Self {
        Self::Unknown
    }
}

impl SessionAuthKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::OneTimePassword => "one-time-password",
            Self::UnattendedPassword => "unattended-password",
            Self::ClickApproval => "click-approval",
        }
    }

    fn allows_privacy_mode(self) -> bool {
        self == Self::UnattendedPassword
    }

    fn is_unattended_access(self) -> bool {
        self == Self::UnattendedPassword
    }

    fn is_low_permission_support(self) -> bool {
        !self.is_unattended_access()
    }
}

fn privacy_mode_policy_denial_reason(
    auth_kind: SessionAuthKind,
    enable_privacy_mode_value: &str,
) -> Option<&'static str> {
    if !auth_kind.allows_privacy_mode() {
        return Some("Privacy mode is available only for unattended access sessions.");
    }
    if enable_privacy_mode_value != "Y" {
        return Some("Privacy mode is disabled on this device.");
    }
    None
}

#[cfg(windows)]
fn elevation_policy_denial_reason(auth_kind: SessionAuthKind) -> Option<&'static str> {
    if auth_kind.is_unattended_access() {
        None
    } else {
        Some("Elevation requests are available only for unattended access sessions.")
    }
}

fn switch_permission_from_name(name: &str) -> Option<Permission> {
    match name {
        "keyboard" => Some(Permission::Keyboard),
        "clipboard" => Some(Permission::Clipboard),
        "audio" => Some(Permission::Audio),
        "file" => Some(Permission::File),
        "restart" => Some(Permission::Restart),
        "recording" => Some(Permission::Recording),
        "block_input" => Some(Permission::BlockInput),
        _ => None,
    }
}

fn low_permission_default(name: &str, current: bool) -> bool {
    match name {
        // Low-permission support sessions still allow basic interactive help.
        "keyboard" => current,
        _ => false,
    }
}

fn file_clipboard_allowed(
    clipboard_enabled: bool,
    file_transfer_enabled: bool,
    one_way_file_transfer: &str,
) -> bool {
    clipboard_enabled && file_transfer_enabled && one_way_file_transfer != "Y"
}

fn text_clipboard_allowed(clipboard_enabled: bool, keyboard_enabled: bool) -> bool {
    clipboard_enabled && keyboard_enabled
}

#[inline]
fn cursor_tracking_allowed(keyboard_enabled: bool, show_remote_cursor: bool) -> bool {
    keyboard_enabled || show_remote_cursor
}

fn session_default_permission(auth_kind: SessionAuthKind, name: &str, current: bool) -> bool {
    if auth_kind.is_unattended_access() {
        current
    } else {
        low_permission_default(name, current)
    }
}

fn should_block_remote_control_for_permission_prompt(
    auth_kind: SessionAuthKind,
    has_active_pending_prompt: bool,
) -> bool {
    auth_kind.is_low_permission_support() && has_active_pending_prompt
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KeyboardInputSequenceDecision {
    Accept,
    ResetEpoch,
    RejectDuplicateOrStale,
}

fn update_keyboard_input_sequence(
    state: &mut KeyboardInputReceiveState,
    epoch: u64,
    sequence: u64,
) -> KeyboardInputSequenceDecision {
    if state.epoch != epoch {
        state.epoch = epoch;
        state.last_sequence = sequence;
        return KeyboardInputSequenceDecision::ResetEpoch;
    }
    if sequence <= state.last_sequence {
        return KeyboardInputSequenceDecision::RejectDuplicateOrStale;
    }
    state.last_sequence = sequence;
    KeyboardInputSequenceDecision::Accept
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn platform_keycode_from_usb_hid(usage: u32, family: KeyboardFamily) -> Option<u32> {
    let family = hbb_common::keyboard::resolve_keyboard_family(
        hbb_common::keyboard::keyboard_family_preference(family),
        family,
        hbb_common::config::LocalConfig::get_kb_layout_type() == "ISO",
    );
    crate::keyboard_hid::keycode_for_peer(std::env::consts::OS, usage, family)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn platform_keycode_from_rdev_key(key: rdev::Key) -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        return rdev::win_scancode_from_key(key).map(|code| code as u32);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        return rdev::code_from_key(key).map(|code| code as u32);
    }
    #[allow(unreachable_code)]
    None
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn add_keyboard_v2_lock_modifiers(event: &mut KeyEvent, key: &PhysicalKey) {
    let rdev_key = rdev::usb_hid_key_from_code(key.usb_hid_usage as _);
    if key.lock_mask & hbb_common::keyboard::KEYBOARD_LOCK_CAPS != 0
        && (crate::keyboard::is_letter_rdev_key(&rdev_key)
            || crate::keyboard::is_letter_rdev_key_ex(&rdev_key))
    {
        event.modifiers.push(ControlKey::CapsLock.into());
    }
    if key.lock_mask & hbb_common::keyboard::KEYBOARD_LOCK_NUM != 0
        && crate::keyboard::is_numpad_rdev_key(&rdev_key)
    {
        event.modifiers.push(ControlKey::NumLock.into());
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn physical_key_to_key_event(key: &PhysicalKey) -> Option<KeyEvent> {
    let code =
        platform_keycode_from_usb_hid(key.usb_hid_usage, key.keyboard_family.enum_value().ok()?)?;
    let mut event = KeyEvent::new();
    event.set_chr(code);
    event.keyboard_family = key.keyboard_family;
    event.usb_hid_usage = key.usb_hid_usage;
    event.mode = KeyboardMode::Map.into();
    event.down = key.down;
    // Repeated physical key-downs must not become legacy `press`, which
    // synthesizes an up event and breaks held keys before their real key-up.
    event.press = false;
    add_keyboard_v2_lock_modifiers(&mut event, key);
    Some(event)
}

fn should_reject_additional_permission_request(
    auth_kind: SessionAuthKind,
    has_active_pending_prompt: bool,
) -> bool {
    auth_kind.is_low_permission_support() && has_active_pending_prompt
}

#[cfg(test)]
fn switch_permission_policy_denial_reason(
    auth_kind: SessionAuthKind,
    name: &str,
    enabled: bool,
) -> Option<&'static str> {
    switch_permission_policy_denial_reason_with_grant(auth_kind, name, enabled, false, false)
}

fn switch_permission_policy_denial_reason_with_grant(
    auth_kind: SessionAuthKind,
    name: &str,
    enabled: bool,
    has_grant: bool,
    suspended: bool,
) -> Option<&'static str> {
    if !enabled || auth_kind.is_unattended_access() {
        return None;
    }
    if suspended {
        // The local user switched this off; only a fresh local decision brings
        // it back.
        return Some("Permission was switched off locally and needs approval again.");
    }
    if low_permission_default(name, true) || has_grant {
        return None;
    }
    Some("Permission upgrades require local approval for this session.")
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct StartCmIpcPara {
    rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
    rx_desktop_ready: mpsc::Receiver<()>,
    tx_cm_stream_ready: mpsc::Sender<()>,
}

#[derive(Debug)]
struct PendingPermissionRequest {
    name: String,
    enabled: bool,
    requested_at: Instant,
    /// Monotonic time (`permission_prompt::mono_ms`) at which the prompt was
    /// registered; low-permission input after it taints an approval.
    shown_at_ms: u64,
    /// Held only when this build shows the prompt in an overlay, so that other
    /// sessions' input is paused while it is on screen.
    #[allow(dead_code)] // held for its `Drop`, which releases the registry slot
    guard: Option<permission_prompt::PromptGuard>,
}

/// The overlay that can mask input exists in the Flutter desktop manager only.
fn permission_prompt_overlay_available() -> bool {
    cfg!(all(
        feature = "flutter",
        not(any(target_os = "android", target_os = "ios"))
    ))
}

/// The path a viewer's file action works on, with the job id to answer an error with (zero
/// for listings).
#[cfg(any(test, target_os = "android"))]
fn file_action_path(action: &file_action::Union) -> Option<(&str, i32)> {
    match action {
        file_action::Union::ReadDir(read) => Some((read.path.as_str(), 0)),
        file_action::Union::ReadEmptyDirs(read) => Some((read.path.as_str(), 0)),
        file_action::Union::AllFiles(files) => Some((files.path.as_str(), files.id)),
        file_action::Union::Send(send) => Some((send.path.as_str(), send.id)),
        file_action::Union::Receive(receive) => Some((receive.path.as_str(), receive.id)),
        file_action::Union::RemoveDir(remove) => Some((remove.path.as_str(), remove.id)),
        file_action::Union::RemoveFile(remove) => Some((remove.path.as_str(), remove.id)),
        file_action::Union::Create(create) => Some((create.path.as_str(), create.id)),
        file_action::Union::Rename(rename) => Some((rename.path.as_str(), rename.id)),
        _ => None,
    }
}

/// Whether `path`, with symbolic links resolved, is `root` or inside it. A path that does
/// not exist yet (a folder to create, a file to receive) is judged by its nearest existing
/// parent. A path with `..` that cannot be resolved counts as inside: it is refused rather
/// than guessed.
#[cfg(any(test, target_os = "android"))]
fn path_is_inside(path: &std::path::Path, root: &std::path::Path) -> bool {
    let Ok(root) = root.canonicalize() else {
        return false;
    };
    let mut existing = path.to_path_buf();
    let mut rest = Vec::new();
    loop {
        if let Ok(mut resolved) = existing.canonicalize() {
            for name in rest.iter().rev() {
                resolved.push(name);
            }
            return resolved.starts_with(&root);
        }
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_owned());
                existing = parent.to_path_buf();
            }
            _ => return true,
        }
    }
}

/// On an Android host a viewer's file actions reach whatever the app can open, also the
/// app's own data directory (`/data/user/0/<package>`, `/data/data/<package>`) with the
/// host's identity keys, password and saved peers. A viewer with the file permission is
/// meant to see the shared storage; the app's own files are refused.
#[cfg(target_os = "android")]
fn android_app_private_path(path: &str) -> bool {
    let app_dir = hbb_common::config::APP_DIR.read().unwrap().clone();
    let Some(data_dir) = std::path::Path::new(&app_dir).parent() else {
        return false;
    };
    let path = std::path::Path::new(path);
    path.components()
        .any(|component| component == std::path::Component::ParentDir)
        || path_is_inside(path, data_dir)
}

/// Whether an authorized port forwarding session leaves the message loop for the tunnel.
/// Over TCP it waits for the answer to a pending `TestDelay`, which would otherwise be read
/// as the tunnel's first bytes. Over QUIC the answer has its own channel, which a raw stream
/// does not deliver, and it may never come: the viewer goes raw on the login answer, which
/// can overtake the `TestDelay`. Waiting there dropped the tunnel's first bytes.
fn port_forward_starts(test_delay_pending: bool, quic: bool) -> bool {
    !test_delay_pending || quic
}

/// Whether this host can ask its user to approve a viewer's permission request. The Android
/// host has no such prompt: its connection manager dropped the request, and the viewer's
/// input stayed paused for `PENDING_PERMISSION_REQUEST_TIMEOUT_SECS`.
fn permission_prompt_ui_available() -> bool {
    !cfg!(any(target_os = "android", target_os = "ios"))
}

/// The answer to a permission request that needs the user's approval on a host that cannot
/// ask: an immediate denial, with input left alone.
fn permission_request_without_prompt(prompt_ui_available: bool) -> Option<&'static str> {
    (!prompt_ui_available)
        .then_some("This device cannot ask its user; the permission can be changed on the device.")
}

const PENDING_PERMISSION_REQUEST_TIMEOUT_SECS: u64 = 120;
const VIDEO_FEEDBACK_LOG_INTERVAL: Duration = Duration::from_secs(5);
const MAX_VIDEO_FEEDBACK_DISPLAYS: usize = 32;
const VIDEO_DELIVERY_TICK_INTERVAL: Duration = Duration::from_millis(100);
const QUIC_ADMISSION_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
const VIDEO_DELIVERY_DEFAULT_NETWORK_DELAY_MS: u32 = 250;
const VIDEO_DELIVERY_MIN_PROGRESS_TIMEOUT: Duration = Duration::from_millis(500);
const VIDEO_DELIVERY_MAX_PROGRESS_TIMEOUT: Duration = Duration::from_secs(4);
const VIDEO_DELIVERY_MIN_REFRESH_COOLDOWN: Duration = Duration::from_secs(1);
const VIDEO_DELIVERY_MAX_RECOVERY_REISSUES: u8 = 2;
const VIDEO_DELIVERY_REISSUE_COOLDOWN_MULTIPLIER: u32 = 3;
const VIDEO_DELIVERY_RECOVERY_CYCLE_COOLDOWN: Duration = Duration::from_secs(10);
/// A viewer repeats a strict request that was not answered after a second at the earliest, and
/// sends none in between. One that follows its previous strict request sooner than this is
/// not a repeat: the viewer got a keyframe in between and lost frames again.
const VIDEO_DELIVERY_VIEWER_REPEAT_FLOOR: Duration = Duration::from_millis(750);
const QUIC_ADVISORY_REFRESH_CWND_MULTIPLIER: u64 = 2;
// Feedback can be emitted after receive but before asynchronous decode/render.
// Older viewers may never send the final same-frame update on an idle desktop.
const VIDEO_DELIVERY_PIPELINE_SLACK_FRAMES: u64 = 2;

#[derive(Clone)]
struct VideoFeedbackDiagnostics {
    feedback: VideoFeedback,
    last_log: Instant,
}

#[derive(Clone, Copy, Debug)]
struct QuicVideoSenderSnapshot {
    replacements: u64,
    reference_resets: u64,
    reliable_keyframes: u64,
    lost_packets: u64,
    sent_packets: u64,
}

fn transport_counter_delta(current: u64, previous: u64) -> u64 {
    if current >= previous {
        current - previous
    } else {
        current
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VideoDeliveryPhase {
    Starting,
    Healthy,
    Recovering,
}

impl VideoDeliveryPhase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Healthy => "healthy",
            Self::Recovering => "recovering",
        }
    }

    fn severity(self) -> u8 {
        match self {
            Self::Healthy => 0,
            Self::Starting => 1,
            Self::Recovering => 2,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct VideoDeliveryState {
    stream_id: u64,
    host_highest_sent_frame_id: u64,
    highest_sent_frame_id: u64,
    highest_decoded_frame_id: u64,
    highest_render_submitted_frame_id: u64,
    first_sent_at: Instant,
    decode_pending_since: Option<Instant>,
    last_refresh_at: Option<Instant>,
    feedback_observed: bool,
    recovery_target_frame_id: Option<u64>,
    /// The first keyframe sent after the recovery was asked for, for a viewer that keeps
    /// decoding deltas after a loss. Decoding that frame is what ends its recovery.
    recovery_keyframe_id: Option<u64>,
    /// The newest keyframe sent since the recovery was asked for, whatever the codec.
    recovery_last_keyframe_id: Option<u64>,
    /// The viewer has that keyframe, asked strictly and named a frame beyond it: the keyframe
    /// is not what it waits for, it has lost frames again.
    viewer_lost_frames_after_keyframe: bool,
    /// The newest frame the viewer's feedback named as received. A viewer with the keyframe
    /// barrier holds the deltas of a keyframe back until the keyframe is there, so this id
    /// passes a keyframe only when the keyframe has arrived.
    viewer_received_frame_id: u64,
    /// When the viewer last asked strictly.
    last_strict_request_at: Option<Instant>,
    recovery_generation: u64,
    recovery_reissues: u8,
    recovery_progress_at: Option<Instant>,
    last_sent_advance_at: Instant,
    recovery_cycle_cooldown_until: Option<Instant>,
    phase: VideoDeliveryPhase,
    recovery_count: u64,
    latest_stall_ms: u64,
    /// The stream's codec is one the viewer keeps decoding after a lost frame.
    viewer_continues_deltas_after_loss: bool,
}

impl VideoDeliveryState {
    fn new(stream_id: u64, host_highest_sent_frame_id: u64, now: Instant) -> Self {
        Self {
            stream_id,
            host_highest_sent_frame_id,
            highest_sent_frame_id: host_highest_sent_frame_id,
            highest_decoded_frame_id: 0,
            highest_render_submitted_frame_id: 0,
            first_sent_at: now,
            decode_pending_since: Some(now),
            last_refresh_at: None,
            feedback_observed: false,
            recovery_target_frame_id: None,
            recovery_keyframe_id: None,
            recovery_last_keyframe_id: None,
            viewer_lost_frames_after_keyframe: false,
            viewer_received_frame_id: 0,
            last_strict_request_at: None,
            recovery_generation: 0,
            recovery_reissues: 0,
            recovery_progress_at: None,
            last_sent_advance_at: now,
            recovery_cycle_cooldown_until: None,
            phase: VideoDeliveryPhase::Starting,
            recovery_count: 0,
            latest_stall_ms: 0,
            viewer_continues_deltas_after_loss: false,
        }
    }
}

/// After a lost VP8 or VP9 frame the viewer keeps decoding deltas and asks for
/// a keyframe only with an advisory refresh, which it never escalates to
/// strict: hbb_common treats only H.264, H.265 and AV1 as reference-sensitive
/// (`VideoCodec::is_reference_sensitive`).
fn viewer_continues_deltas_after_loss(frame: &VideoFrame) -> bool {
    matches!(
        frame.union,
        Some(video_frame::Union::Vp8s(_) | video_frame::Union::Vp9s(_))
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VideoDeliveryStatus {
    phase: VideoDeliveryPhase,
    recovery_count: u64,
    latest_stall_ms: u64,
}

#[derive(Debug, PartialEq, Eq)]
struct VideoRecoveryAction {
    display: i32,
    stream_id: u64,
    highest_sent_frame_id: u64,
    highest_decoded_frame_id: u64,
    highest_render_submitted_frame_id: u64,
    stalled_ms: u128,
    previous_phase: VideoDeliveryPhase,
    recovery_generation: u64,
    recovery_reissue: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VideoReferenceRefreshError {
    InvalidRequest,
    UnknownDisplay,
    StaleStream,
    StaleRequest,
}

impl VideoReferenceRefreshError {
    fn as_str(self) -> &'static str {
        match self {
            Self::InvalidRequest => "invalid request",
            Self::UnknownDisplay => "unknown display",
            Self::StaleStream => "stale stream",
            Self::StaleRequest => "stale request",
        }
    }
}

fn should_record_transport_loss(
    result: &Result<Option<VideoRecoveryAction>, VideoReferenceRefreshError>,
) -> bool {
    matches!(
        result,
        Ok(_) | Err(VideoReferenceRefreshError::StaleRequest)
    )
}

/// An advisory refresh may wait for the viewer's strict one, except for
/// streams whose viewer never sends a strict one: suppressing it there leaves
/// the corrupted picture on screen until something else forces a keyframe.
fn should_suppress_quic_advisory_refresh(
    dropped_frames: u64,
    strict_recovery: bool,
    recovery_reissue: u8,
    congestion_window_bytes: u64,
    reliable_keyframe_last_bytes: u64,
    viewer_continues_deltas_after_loss: bool,
) -> bool {
    dropped_frames > 0
        && !strict_recovery
        && !viewer_continues_deltas_after_loss
        && recovery_reissue == 0
        && reliable_keyframe_last_bytes > 0
        && congestion_window_bytes
            < reliable_keyframe_last_bytes.saturating_mul(QUIC_ADVISORY_REFRESH_CWND_MULTIPLIER)
}

#[cfg(feature = "quic-transport")]
fn should_coalesce_quic_strict_refresh(
    request: &VideoReferenceRefresh,
    mark: Option<hbb_common::transport::quic::ReliableKeyframeMark>,
) -> bool {
    request.strict_recovery
        && mark.is_some_and(|mark| {
            mark.display == request.display
                && mark.stream_id == request.stream_id
                && mark.barrier_epoch >= request.received_frame_id
                && mark.age_us <= QUIC_COVERING_KEYFRAME_MAX_AGE_US
        })
}

struct VideoDeliveryController {
    by_display: HashMap<i32, VideoDeliveryState>,
    /// The kill switch `video-recovery-after-keyframe`: unset, a viewer that lost frames
    /// right behind a recovery keyframe is answered after one refresh cooldown.
    answer_loss_after_keyframe: bool,
}

impl Default for VideoDeliveryController {
    fn default() -> Self {
        Self {
            by_display: HashMap::new(),
            answer_loss_after_keyframe: true,
        }
    }
}

/// Whether one of the encoded frames of a video message is a keyframe, for every codec.
fn video_frame_has_keyframe(frame: &VideoFrame) -> bool {
    match frame.union.as_ref() {
        Some(
            video_frame::Union::Vp8s(frames)
            | video_frame::Union::Vp9s(frames)
            | video_frame::Union::Av1s(frames)
            | video_frame::Union::H264s(frames)
            | video_frame::Union::H265s(frames),
        ) => frames.frames.iter().any(|frame| frame.key),
        _ => false,
    }
}

impl VideoDeliveryController {
    fn progress_timeout(network_delay_ms: u32) -> Duration {
        let network_delay_ms = if network_delay_ms == 0 {
            VIDEO_DELIVERY_DEFAULT_NETWORK_DELAY_MS
        } else {
            network_delay_ms
        };
        Duration::from_millis(u64::from(network_delay_ms.max(50)).saturating_mul(3)).clamp(
            VIDEO_DELIVERY_MIN_PROGRESS_TIMEOUT,
            VIDEO_DELIVERY_MAX_PROGRESS_TIMEOUT,
        )
    }

    fn refresh_cooldown(network_delay_ms: u32) -> Duration {
        Self::progress_timeout(network_delay_ms).max(VIDEO_DELIVERY_MIN_REFRESH_COOLDOWN)
    }

    fn recovery_reissue_timeout(network_delay_ms: u32) -> Duration {
        Self::refresh_cooldown(network_delay_ms)
            .saturating_mul(VIDEO_DELIVERY_REISSUE_COOLDOWN_MULTIPLIER)
    }

    fn set_answer_loss_after_keyframe(&mut self, enabled: bool) {
        self.answer_loss_after_keyframe = enabled;
    }

    fn clear_recovery_cycle(state: &mut VideoDeliveryState) {
        state.recovery_target_frame_id = None;
        state.recovery_keyframe_id = None;
        state.recovery_last_keyframe_id = None;
        state.viewer_lost_frames_after_keyframe = false;
        state.recovery_reissues = 0;
        state.recovery_progress_at = None;
    }

    /// Whether a recovery that was asked for is still open.
    ///
    /// A viewer that stops at a lost frame (H.264, H.265, AV1) has recovered when it decodes
    /// anything beyond what was sent when the recovery was asked for. A VP8 or VP9 viewer goes
    /// on decoding the deltas that were already on their way, on a damaged reference; for it
    /// only the keyframe sent for the request, once decoded, closes the recovery.
    fn recovery_unresolved(state: &VideoDeliveryState) -> bool {
        let Some(target) = state.recovery_target_frame_id else {
            return false;
        };
        if state.viewer_continues_deltas_after_loss {
            !state
                .recovery_keyframe_id
                .is_some_and(|keyframe| state.highest_decoded_frame_id >= keyframe)
        } else {
            state.highest_decoded_frame_id <= target
        }
    }

    fn issue_recovery(
        display: i32,
        state: &mut VideoDeliveryState,
        now: Instant,
        network_delay_ms: u32,
        stalled: Duration,
    ) -> Option<VideoRecoveryAction> {
        let refresh_cooldown = Self::refresh_cooldown(network_delay_ms);
        let previous_phase = state.phase;
        let recovery_reissue;

        if !state.feedback_observed {
            if state
                .last_refresh_at
                .is_some_and(|last| now.saturating_duration_since(last) < refresh_cooldown)
            {
                return None;
            }
            state.recovery_generation = state.recovery_generation.saturating_add(1);
            state.recovery_target_frame_id = None;
            state.recovery_keyframe_id = None;
            state.recovery_last_keyframe_id = None;
            state.viewer_lost_frames_after_keyframe = false;
            state.recovery_reissues = 0;
            state.recovery_progress_at = None;
            recovery_reissue = 0;
        } else if Self::recovery_unresolved(state) && state.viewer_lost_frames_after_keyframe {
            // The viewer has frames from beyond the keyframe of this recovery and asks again:
            // the keyframe is not still on its way, frames were lost after it. That is a new
            // loss. It gets a new recovery as soon as the cooldown every refresh observes is
            // over, not after the wait for a reissue, which is three times as long; until
            // then the viewer shows nothing.
            if state
                .last_refresh_at
                .is_some_and(|last| now.saturating_duration_since(last) < refresh_cooldown)
            {
                return None;
            }
            state.recovery_generation = state.recovery_generation.saturating_add(1);
            state.recovery_target_frame_id = Some(state.host_highest_sent_frame_id);
            state.recovery_keyframe_id = None;
            state.recovery_last_keyframe_id = None;
            state.viewer_lost_frames_after_keyframe = false;
            state.recovery_reissues = 0;
            state.recovery_progress_at = Some(now);
            recovery_reissue = 0;
        } else if Self::recovery_unresolved(state) {
            let retry_from = state
                .recovery_progress_at
                .into_iter()
                .chain(state.last_refresh_at)
                .max()
                .unwrap_or(state.first_sent_at);
            let retry_elapsed = now.saturating_duration_since(retry_from);
            if retry_elapsed < Self::recovery_reissue_timeout(network_delay_ms) {
                return None;
            }
            if state.recovery_reissues >= VIDEO_DELIVERY_MAX_RECOVERY_REISSUES {
                Self::clear_recovery_cycle(state);
                state.recovery_cycle_cooldown_until =
                    now.checked_add(VIDEO_DELIVERY_RECOVERY_CYCLE_COOLDOWN);
                state.phase = VideoDeliveryPhase::Healthy;
                return None;
            }
            state.recovery_reissues = state.recovery_reissues.saturating_add(1);
            recovery_reissue = state.recovery_reissues;
        } else {
            Self::clear_recovery_cycle(state);
            state.phase = VideoDeliveryPhase::Healthy;
            if state
                .recovery_cycle_cooldown_until
                .is_some_and(|until| now < until)
                || state.host_highest_sent_frame_id == 0
                || state
                    .last_refresh_at
                    .is_some_and(|last| now.saturating_duration_since(last) < refresh_cooldown)
            {
                return None;
            }
            state.recovery_cycle_cooldown_until = None;
            state.recovery_generation = state.recovery_generation.saturating_add(1);
            state.recovery_target_frame_id = Some(state.host_highest_sent_frame_id);
            state.recovery_reissues = 0;
            state.recovery_progress_at = Some(now);
            recovery_reissue = 0;
        }

        state.phase = VideoDeliveryPhase::Recovering;
        state.last_refresh_at = Some(now);
        state.recovery_count = state.recovery_count.saturating_add(1);
        state.latest_stall_ms = stalled.as_millis().min(u64::MAX as u128) as u64;
        Some(VideoRecoveryAction {
            display,
            stream_id: state.stream_id,
            highest_sent_frame_id: state.host_highest_sent_frame_id,
            highest_decoded_frame_id: state.highest_decoded_frame_id,
            highest_render_submitted_frame_id: state.highest_render_submitted_frame_id,
            stalled_ms: stalled.as_millis(),
            previous_phase,
            recovery_generation: state.recovery_generation,
            recovery_reissue,
        })
    }

    fn on_frame_sent(&mut self, frame: &VideoFrame, now: Instant) {
        if frame.stream_id == 0 || frame.frame_id == 0 || frame.display < 0 {
            return;
        }
        if !self.by_display.contains_key(&frame.display)
            && self.by_display.len() >= MAX_VIDEO_FEEDBACK_DISPLAYS
        {
            return;
        }
        let state = self
            .by_display
            .entry(frame.display)
            .or_insert_with(|| VideoDeliveryState::new(frame.stream_id, frame.frame_id, now));
        if state.stream_id != frame.stream_id {
            *state = VideoDeliveryState::new(frame.stream_id, frame.frame_id, now);
            state.viewer_continues_deltas_after_loss = viewer_continues_deltas_after_loss(frame);
            return;
        }
        state.viewer_continues_deltas_after_loss = viewer_continues_deltas_after_loss(frame);
        if state
            .recovery_target_frame_id
            .is_some_and(|target| frame.frame_id > target)
            && state
                .recovery_last_keyframe_id
                .map_or(true, |last| frame.frame_id > last)
            && video_frame_has_keyframe(frame)
        {
            state.recovery_last_keyframe_id = Some(frame.frame_id);
            if state.viewer_continues_deltas_after_loss && state.recovery_keyframe_id.is_none() {
                state.recovery_keyframe_id = Some(frame.frame_id);
            }
        }
        let previous_host_frontier = state.host_highest_sent_frame_id;
        if frame.frame_id > previous_host_frontier {
            state.host_highest_sent_frame_id = frame.frame_id;
            state.last_sent_advance_at = now;
        }
        if frame.frame_id > previous_host_frontier
            && previous_host_frontier <= state.highest_decoded_frame_id
        {
            state.decode_pending_since = Some(now);
        }
        state.highest_sent_frame_id = state.highest_sent_frame_id.max(frame.frame_id);
    }

    fn on_feedback(&mut self, feedback: &VideoFeedback, now: Instant) -> bool {
        if !self.by_display.contains_key(&feedback.display)
            && self.by_display.len() >= MAX_VIDEO_FEEDBACK_DISPLAYS
        {
            return false;
        }
        let state = self
            .by_display
            .entry(feedback.display)
            .or_insert_with(|| VideoDeliveryState::new(feedback.stream_id, 0, now));
        if state.stream_id != feedback.stream_id {
            *state = VideoDeliveryState::new(feedback.stream_id, 0, now);
        }
        state.feedback_observed = true;
        if feedback.received_frame_id > state.highest_sent_frame_id
            && state.highest_sent_frame_id <= state.highest_decoded_frame_id
        {
            // `on_frame_sent` normally starts this clock. Feedback can win the
            // race during stream setup, so use its arrival as a conservative
            // fallback rather than inheriting an old idle timestamp.
            state.decode_pending_since = Some(now);
        }
        state.highest_sent_frame_id = state.highest_sent_frame_id.max(feedback.received_frame_id);
        state.viewer_received_frame_id = state
            .viewer_received_frame_id
            .max(feedback.received_frame_id);
        if feedback.decoded_frame_id > state.highest_decoded_frame_id {
            state.highest_decoded_frame_id = feedback.decoded_frame_id;
            state.recovery_cycle_cooldown_until = None;
            // Deltas decoded on a damaged reference are not progress of a recovery: while
            // the keyframe for it has not even been sent, the request is issued again.
            if state.recovery_target_frame_id.is_some()
                && (!state.viewer_continues_deltas_after_loss
                    || state.recovery_keyframe_id.is_some())
            {
                state.recovery_progress_at = Some(now);
            }
            state.decode_pending_since =
                if state.highest_decoded_frame_id >= state.host_highest_sent_frame_id {
                    None
                } else {
                    Some(now)
                };
            if state.recovery_target_frame_id.is_some() && !Self::recovery_unresolved(state) {
                Self::clear_recovery_cycle(state);
                state.phase = VideoDeliveryPhase::Healthy;
            } else if state.recovery_target_frame_id.is_none() {
                state.phase = VideoDeliveryPhase::Healthy;
            }
        }
        let first_render =
            state.highest_render_submitted_frame_id == 0 && feedback.render_submitted_frame_id > 0;
        state.highest_render_submitted_frame_id = state
            .highest_render_submitted_frame_id
            .max(feedback.render_submitted_frame_id);
        first_render
    }

    fn poll_recovery(&mut self, now: Instant, network_delay_ms: u32) -> Vec<VideoRecoveryAction> {
        let progress_timeout = Self::progress_timeout(network_delay_ms);
        let mut actions = Vec::new();
        for (&display, state) in self.by_display.iter_mut() {
            if state.recovery_target_frame_id.is_some() {
                let progress_at = state
                    .recovery_progress_at
                    .into_iter()
                    .chain(state.last_refresh_at)
                    .max()
                    .unwrap_or(state.first_sent_at);
                let stalled = now.saturating_duration_since(progress_at);
                if let Some(action) =
                    Self::issue_recovery(display, state, now, network_delay_ms, stalled)
                {
                    actions.push(action);
                }
                continue;
            }
            if state.host_highest_sent_frame_id <= state.highest_decoded_frame_id {
                continue;
            }
            let undecoded_frames = state
                .host_highest_sent_frame_id
                .saturating_sub(state.highest_decoded_frame_id);
            if state.phase != VideoDeliveryPhase::Starting
                && undecoded_frames <= VIDEO_DELIVERY_PIPELINE_SLACK_FRAMES
            {
                continue;
            }
            let progress_at = state.decode_pending_since.unwrap_or(state.first_sent_at);
            let stalled = now.saturating_duration_since(progress_at);
            if stalled < progress_timeout {
                continue;
            }
            if state.feedback_observed
                && now.saturating_duration_since(state.last_sent_advance_at) >= progress_timeout
            {
                continue;
            }
            if let Some(action) =
                Self::issue_recovery(display, state, now, network_delay_ms, stalled)
            {
                actions.push(action);
            }
        }
        actions
    }

    fn on_reference_refresh_request(
        &mut self,
        request: &VideoReferenceRefresh,
        now: Instant,
        network_delay_ms: u32,
    ) -> Result<Option<VideoRecoveryAction>, VideoReferenceRefreshError> {
        if !valid_video_reference_refresh(request) {
            return Err(VideoReferenceRefreshError::InvalidRequest);
        }
        let answer_loss_after_keyframe = self.answer_loss_after_keyframe;
        let Some(state) = self.by_display.get_mut(&request.display) else {
            return Err(VideoReferenceRefreshError::UnknownDisplay);
        };
        if state.stream_id != request.stream_id {
            return Err(VideoReferenceRefreshError::StaleStream);
        }
        if state.feedback_observed {
            if request.received_frame_id <= state.highest_decoded_frame_id {
                return Err(VideoReferenceRefreshError::StaleRequest);
            }
        }
        // A strict request during an open recovery is about a new loss only if the viewer
        // has the keyframe of that recovery. The frame the request names does not show it:
        // deltas sent after a keyframe can overtake it. What shows it is feedback that names
        // the keyframe as received, or a strict request that comes sooner after the last one
        // than a viewer repeats an unanswered request. Without either, the keyframe may
        // still be on its way, on a slow link for longer than a cooldown, and the request
        // waits for the reissue as before.
        let follows_soon = state.last_strict_request_at.is_some_and(|last| {
            now.saturating_duration_since(last) < VIDEO_DELIVERY_VIEWER_REPEAT_FLOOR
        });
        if answer_loss_after_keyframe
            && request.strict_recovery
            && state.recovery_target_frame_id.is_some()
            && state.recovery_last_keyframe_id.is_some_and(|keyframe| {
                request.received_frame_id > keyframe
                    && (state.viewer_received_frame_id >= keyframe || follows_soon)
            })
        {
            state.viewer_lost_frames_after_keyframe = true;
        }
        state.last_strict_request_at = request.strict_recovery.then_some(now);
        let progress_at = if state.recovery_target_frame_id.is_some() {
            state
                .recovery_progress_at
                .into_iter()
                .chain(state.last_refresh_at)
                .max()
                .unwrap_or(state.first_sent_at)
        } else {
            state.decode_pending_since.unwrap_or(state.first_sent_at)
        };
        let stalled = now.saturating_duration_since(progress_at);
        let action = Self::issue_recovery(request.display, state, now, network_delay_ms, stalled);
        Ok(action)
    }

    fn status(&self, display: i32) -> Option<VideoDeliveryStatus> {
        let state = self.by_display.get(&display).or_else(|| {
            self.by_display.values().max_by_key(|state| {
                (
                    state.phase.severity(),
                    state.latest_stall_ms,
                    state.recovery_count,
                )
            })
        })?;
        Some(VideoDeliveryStatus {
            phase: state.phase,
            recovery_count: state.recovery_count,
            latest_stall_ms: state.latest_stall_ms,
        })
    }

    fn snapshot_display(&self, display: i32) -> Option<VideoDeliveryState> {
        self.by_display.get(&display).cloned()
    }

    fn restore_display(&mut self, display: i32, state: Option<VideoDeliveryState>) {
        if let Some(state) = state {
            self.by_display.insert(display, state);
        } else {
            self.by_display.remove(&display);
        }
    }
}

fn valid_video_feedback(feedback: &VideoFeedback) -> bool {
    feedback.stream_id != 0
        && feedback.display >= 0
        && feedback.received_frame_id != 0
        && feedback.decoded_frame_id <= feedback.received_frame_id
        && feedback.render_submitted_frame_id <= feedback.decoded_frame_id
}

fn valid_video_reference_refresh(request: &VideoReferenceRefresh) -> bool {
    request.stream_id != 0 && request.display >= 0 && request.received_frame_id != 0
}

fn video_feedback_regressed(previous: &VideoFeedback, next: &VideoFeedback) -> bool {
    next.stream_id < previous.stream_id
        || (previous.stream_id == next.stream_id
            && (next.received_frame_id < previous.received_frame_id
                || next.decoded_frame_id < previous.decoded_frame_id
                || next.render_submitted_frame_id < previous.render_submitted_frame_id
                || next.dropped_frames < previous.dropped_frames))
}

fn pending_permission_response_values<'a>(
    pending: &'a PendingPermissionRequest,
    response_name: &str,
    response_enabled: bool,
) -> (&'a str, bool, bool) {
    (
        pending.name.as_str(),
        pending.enabled,
        pending.name != response_name || pending.enabled != response_enabled,
    )
}

#[derive(Debug, Copy, Clone, Eq, PartialEq)]
pub enum AuthConnType {
    Remote,
    FileTransfer,
    PortForward,
    ViewCamera,
    Terminal,
}

#[cfg(test)]
fn connection_policy_denial_reason(
    auth_kind: SessionAuthKind,
    conn_type: AuthConnType,
) -> Option<&'static str> {
    connection_policy_denial_reason_with_grant(auth_kind, conn_type, false)
}

fn connection_policy_denial_reason_with_grant(
    auth_kind: SessionAuthKind,
    conn_type: AuthConnType,
    has_grant: bool,
) -> Option<&'static str> {
    if !auth_kind.is_low_permission_support() || has_grant {
        return None;
    }
    match conn_type {
        AuthConnType::Remote => None,
        AuthConnType::FileTransfer => {
            Some("File transfer requires local approval for this session.")
        }
        AuthConnType::PortForward => Some("IP tunneling requires local approval for this session."),
        AuthConnType::ViewCamera => {
            Some("Camera viewing requires local approval for this session.")
        }
        AuthConnType::Terminal => Some("Terminal access requires local approval for this session."),
    }
}

fn connection_type_grant_name(conn_type: AuthConnType) -> &'static str {
    match conn_type {
        AuthConnType::Remote => "remote",
        AuthConnType::FileTransfer => "file_transfer",
        AuthConnType::PortForward => "port_forward",
        AuthConnType::ViewCamera => "view_camera",
        AuthConnType::Terminal => "terminal",
    }
}

fn permission_request_connection_type(name: &str) -> Option<AuthConnType> {
    match name {
        "file_transfer" => Some(AuthConnType::FileTransfer),
        "port_forward" => Some(AuthConnType::PortForward),
        "view_camera" => Some(AuthConnType::ViewCamera),
        "terminal" => Some(AuthConnType::Terminal),
        _ => None,
    }
}

/// Tracks whether a second factor has been asked of this connection. An `Auth2fa`
/// message only means something after the first factor succeeded and `REQUIRE_2FA`
/// was sent, so it must never authorize a connection on its own.
#[derive(Debug, Default)]
struct TwoFactorGate {
    awaiting: bool,
}

impl TwoFactorGate {
    /// `REQUIRE_2FA` was sent after the first factor succeeded.
    fn challenge_sent(&mut self) {
        self.awaiting = true;
    }

    /// A new `LoginRequest` starts the exchange over.
    fn login_request_received(&mut self) {
        self.awaiting = false;
    }

    /// The connection no longer needs a second factor.
    fn finished(&mut self) {
        self.awaiting = false;
    }

    fn accepts_response(&self) -> bool {
        self.awaiting
    }
}

/// Connection type selected by the `union` of a `LoginRequest`; no union means a
/// remote-desktop session.
fn login_request_conn_type(union: Option<&login_request::Union>) -> AuthConnType {
    match union {
        Some(login_request::Union::FileTransfer(_)) => AuthConnType::FileTransfer,
        Some(login_request::Union::PortForward(_)) => AuthConnType::PortForward,
        Some(login_request::Union::ViewCamera(_)) => AuthConnType::ViewCamera,
        Some(login_request::Union::Terminal(_)) => AuthConnType::Terminal,
        _ => AuthConnType::Remote,
    }
}

/// Connection type implied by the selectors that `LoginRequest` sets before
/// authorization. The consent policy, the denial log, the audit record and the
/// connection setup all use this one mapping, so they cannot disagree about
/// what the session is.
fn conn_type_from_selectors(
    file_transfer: bool,
    port_forward: bool,
    view_camera: bool,
    terminal: bool,
) -> AuthConnType {
    if file_transfer {
        AuthConnType::FileTransfer
    } else if port_forward {
        AuthConnType::PortForward
    } else if view_camera {
        AuthConnType::ViewCamera
    } else if terminal {
        AuthConnType::Terminal
    } else {
        AuthConnType::Remote
    }
}

fn conn_type_label(conn_type: AuthConnType) -> &'static str {
    match conn_type {
        AuthConnType::Remote => "remote",
        AuthConnType::FileTransfer => "file-transfer",
        AuthConnType::PortForward => "port-forward",
        AuthConnType::ViewCamera => "view-camera",
        AuthConnType::Terminal => "terminal",
    }
}

/// Numeric connection type written to the connection audit record.
fn conn_type_audit_code(conn_type: AuthConnType) -> i32 {
    match conn_type {
        AuthConnType::Remote => 0,
        AuthConnType::FileTransfer => 1,
        AuthConnType::PortForward => 2,
        AuthConnType::ViewCamera => 3,
        AuthConnType::Terminal => 4,
    }
}

/// A connection keeps the type of its first pre-authorization `LoginRequest`.
/// The local user approves a connection type per session, so a later request
/// for another type must not re-select it.
fn login_conn_type_change_denied(admitted: Option<AuthConnType>, requested: AuthConnType) -> bool {
    matches!(admitted, Some(admitted) if admitted != requested)
}

/// Address a port-forward connection may dial: only the target stored by a
/// `PortForward` login, and only while the connection is classified as port
/// forwarding. It never comes from the latest `LoginRequest`.
fn port_forward_connect_target(conn_type: AuthConnType, stored_address: &str) -> Option<&str> {
    (conn_type == AuthConnType::PortForward && !stored_address.is_empty()).then_some(stored_address)
}

fn permission_request_label(name: &str) -> &'static str {
    match name {
        "keyboard" => "keyboard and mouse control",
        "clipboard" => "clipboard access",
        "audio" => "audio",
        "file" => "file copy and paste",
        "file_transfer" => "file transfer",
        "restart" => "remote restart",
        "recording" => "session recording",
        "block_input" => "blocking local input",
        "port_forward" => "TCP tunneling",
        "view_camera" => "camera viewing",
        "terminal" => "terminal access",
        "switch_sides" => "switching sides",
        _ => "permission",
    }
}

/// Name the host gives to the local prompt that asks whether this device may
/// connect back to the requesting peer ("switch sides").
const SWITCH_SIDES_PERMISSION: &str = "switch_sides";
/// Ids of prompts the host raises itself start here, away from the ids a peer
/// picks for its own requests.
const LOCAL_PERMISSION_REQUEST_ID_BASE: u64 = 1 << 63;
/// The TestDelay a host sends to a peer. Without an authorized session only
/// the measured round trip is included and the telemetry is not even gathered.
fn test_delay_message(
    authorized: bool,
    last_delay: u32,
    telemetry: impl FnOnce() -> TestDelay,
) -> TestDelay {
    if !authorized {
        return TestDelay {
            last_delay,
            ..Default::default()
        };
    }
    let mut message = telemetry();
    message.last_delay = last_delay;
    message
}

const SWITCH_SIDES_TOKEN_TTL: Duration = Duration::from_secs(10);
const SWITCH_SIDES_MAX_TOKENS: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SwitchSidesDecision {
    Allow,
    NeedsApproval,
    Deny(&'static str),
}

/// Whether a peer's request that this device connect back to it may proceed.
/// Only a remote-desktop session can ask; unattended sessions, sessions that
/// were granted it and the `allow-unapproved-switch-sides` rollback skip the
/// local prompt.
#[allow(dead_code)]
fn switch_sides_policy(
    auth_kind: SessionAuthKind,
    conn_type: AuthConnType,
    granted: bool,
    allow_unapproved: bool,
) -> SwitchSidesDecision {
    if conn_type != AuthConnType::Remote {
        return SwitchSidesDecision::Deny(
            "Switching sides is available for remote desktop sessions only.",
        );
    }
    if allow_unapproved || granted || auth_kind.is_unattended_access() {
        return SwitchSidesDecision::Allow;
    }
    SwitchSidesDecision::NeedsApproval
}

/// A peer id that is safe to hand to `--connect`: 6..=16 letters, digits,
/// `_` or `-` (not starting with `-`), optionally followed by `@server`, which
/// must be the rendezvous server this device is configured for.
#[allow(dead_code)]
fn switch_sides_peer_id(peer_id: &str, configured_server: &str) -> Option<String> {
    let (base, server) = match peer_id.split_once('@') {
        Some((base, server)) => (base, Some(server)),
        None => (peer_id, None),
    };
    let valid_base = (6..=16).contains(&base.len())
        && !base.starts_with('-')
        && base
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    if !valid_base {
        return None;
    }
    if let Some(server) = server {
        let configured = configured_server.trim();
        if configured.is_empty() || server != configured {
            return None;
        }
    }
    Some(peer_id.to_owned())
}

/// Where the connect-back goes. A direct endpoint the peer announced for its
/// own address wins; with the ID/relay route disabled only an endpoint inferred
/// from the observed address is acceptable, never the rendezvous id.
#[allow(dead_code)]
fn switch_sides_target(
    direct_endpoint: Option<String>,
    inferred_endpoint: Option<String>,
    allow_id_relay: bool,
    peer_id: &str,
    configured_server: &str,
) -> Option<String> {
    if let Some(endpoint) = direct_endpoint {
        return Some(endpoint);
    }
    if !allow_id_relay {
        return inferred_endpoint;
    }
    switch_sides_peer_id(peer_id, configured_server)
}

/// Removes the token for `uuid` if it is there and has not expired. Expired
/// tokens are dropped on the way; a token with another uuid is never touched.
#[allow(dead_code)]
fn take_switch_sides_token(
    tokens: &mut HashMap<String, (Instant, uuid::Uuid)>,
    uuid: &uuid::Uuid,
    now: Instant,
) -> bool {
    tokens
        .retain(|_, (created, _)| now.saturating_duration_since(*created) < SWITCH_SIDES_TOKEN_TTL);
    match tokens.iter().find(|(_, (_, stored))| stored == uuid) {
        Some((key, _)) => {
            let key = key.clone();
            tokens.remove(&key);
            true
        }
        None => false,
    }
}

#[allow(dead_code)]
fn insert_switch_sides_token(
    tokens: &mut HashMap<String, (Instant, uuid::Uuid)>,
    key: String,
    uuid: uuid::Uuid,
    now: Instant,
) {
    tokens
        .retain(|_, (created, _)| now.saturating_duration_since(*created) < SWITCH_SIDES_TOKEN_TTL);
    while tokens.len() >= SWITCH_SIDES_MAX_TOKENS && !tokens.contains_key(&key) {
        let Some(oldest) = tokens
            .iter()
            .min_by_key(|(_, (created, _))| *created)
            .map(|(key, _)| key.clone())
        else {
            break;
        };
        tokens.remove(&oldest);
    }
    tokens.insert(key, (now, uuid));
}

/// The peer id without a `@server` part or padding, the key the spawned client
/// and the host agree on.
#[allow(dead_code)]
fn switch_sides_key(id: &str) -> String {
    id.trim().split('@').next().unwrap_or("").to_owned()
}

#[allow(dead_code)]
fn port_forward_port_valid(port: i32) -> bool {
    (1..=65535).contains(&port)
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Clone, Debug)]
enum TerminalUserToken {
    SelfUser,
    #[cfg(target_os = "windows")]
    CurrentLogonUser(crate::terminal_service::UserToken),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl TerminalUserToken {
    fn to_terminal_service_token(&self) -> Option<crate::terminal_service::UserToken> {
        match self {
            TerminalUserToken::SelfUser => None,
            #[cfg(target_os = "windows")]
            TerminalUserToken::CurrentLogonUser(token) => Some(*token),
        }
    }
}
pub struct Connection {
    inner: ConnInner,
    display_idx: usize,
    stream: super::Stream,
    server: super::ServerPtrWeak,
    hash: Hash,
    read_jobs: Vec<fs::TransferJob>,
    timer: crate::RustDeskInterval,
    file_timer: crate::RustDeskInterval,
    file_transfer: Option<(String, bool)>,
    view_camera: bool,
    terminal: bool,
    port_forward_socket: Option<Framed<TcpStream, BytesCodec>>,
    port_forward_address: String,
    port_forward_rdp: bool,
    // Connection type of the first pre-authorization `LoginRequest`.
    admitted_conn_type: Option<AuthConnType>,
    tx_to_cm: mpsc::UnboundedSender<ipc::Data>,
    authorized: bool,
    require_2fa: Option<totp_rs::TOTP>,
    two_factor_gate: TwoFactorGate,
    keyboard: bool,
    #[cfg(target_os = "linux")]
    wayland_session: bool,
    #[cfg(target_os = "linux")]
    greeter_view: bool,
    #[cfg(target_os = "linux")]
    greeter_input: Option<super::greeter::GreeterInput>,
    clipboard: bool,
    audio: bool,
    file: bool,
    restart: bool,
    recording: bool,
    block_input: bool,
    control_permissions: Option<ControlPermissions>,
    last_test_delay: Option<Instant>,
    network_delay: u32,
    lock_after_session_end: bool,
    show_remote_cursor: bool,
    // by peer
    ip: String,
    // by peer
    disable_keyboard: bool,
    // by peer
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    show_my_cursor: bool,
    // by peer
    disable_clipboard: bool,
    // by peer
    disable_audio: bool,
    // by peer
    #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
    enable_file_transfer: bool,
    // by peer
    audio_sender: Option<MediaSender>,
    // audio by the remote peer/client
    tx_input: std_mpsc::Sender<MessageInput>,
    input_pause: permission_prompt::InputPauseFlags,
    // handle input messages
    video_ack_required: bool,
    requested_video_profile: VideoProfile,
    shared_video_intent: SharedVideoIntent,
    video_suspended: bool,
    // A phone viewer opens its keyboard for a text field: it asked to hear where the focus is.
    follow_text_input_focus: bool,
    text_input_focus: super::text_input_focus::TextInputFocusFollower,
    effective_movie_mode: EffectiveMovieMode,
    server_audit_conn: String,
    server_audit_file: String,
    lr: LoginRequest,
    peer_argb: u32,
    session_last_recv_time: Option<Arc<Mutex<Instant>>>,
    chat_unanswered: bool,
    file_transferred: bool,
    #[cfg(windows)]
    portable: PortableState,
    from_switch: bool,
    voice_call_request_timestamp: Option<NonZeroI64>,
    voice_calling: bool,
    options_in_login: Option<OptionMessage>,
    #[cfg(not(any(target_os = "ios", target_os = "macos")))]
    pressed_modifiers: HashSet<rdev::Key>,
    remote_input_authorization: RemoteInputAuthorizationGate,
    keyboard_input_receive_state: KeyboardInputReceiveState,
    #[cfg(target_os = "linux")]
    linux_headless_handle: LinuxHeadlessHandle,
    closed: bool,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    start_cm_ipc_para: Option<StartCmIpcPara>,
    auto_disconnect_timer: Option<(Instant, u64)>,
    /// Deadline for the session to log in (all transports, see `prelogin_timeout_for`).
    prelogin_deadline: Option<Instant>,
    /// Frees the pre-login admission slot when the session logs in or ends.
    #[allow(dead_code)] // held for its `Drop`
    prelogin_ticket: Option<super::prelogin_admission::PreloginTicket>,
    /// Message families already reported as outside the session's scope.
    scope_violations_reported: std::collections::HashSet<&'static str>,
    authed_conn_id: Option<self::raii::AuthedConnID>,
    session_auth_kind: SessionAuthKind,
    file_remove_log_control: FileRemoveLogControl,
    last_supported_encoding: Option<SupportedEncoding>,
    #[cfg(all(
        feature = "hwcodec",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    last_hwcodec_capability_generation: Option<u64>,
    services_subed: bool,
    delayed_read_dir: Option<(String, bool)>,
    #[cfg(target_os = "macos")]
    retina: Retina,
    follow_remote_cursor: bool,
    follow_remote_window: bool,
    multi_ui_session: bool,
    tx_from_authed: mpsc::UnboundedSender<AuthedConnectionCommand>,
    printer_data: Vec<(Instant, String, Vec<u8>)>,
    // For post requests that need to be sent sequentially.
    // eg. post_conn_audit
    tx_post_seq: mpsc::UnboundedSender<(String, Value)>,
    // Tracks read job IDs delegated to CM process.
    // When a read job is delegated to CM (via FS::ReadFile), the job id is added here.
    // Used to filter stale responses (FileBlockFromCM, FileReadDone, etc.) for
    // cancelled or unknown jobs.
    cm_read_job_ids: HashSet<i32>,
    // What the connection manager produced for the peer (file blocks and the messages
    // around them) and the stream has not taken yet. See `cm_file_flow`.
    cm_file_relay: crate::cm_file_flow::CmFileRelay,
    // The file timer runs fast only while the relay holds something.
    cm_file_relay_timer_armed: bool,
    // The list of read jobs goes to the connection manager a few times a second.
    transfer_log_throttle: crate::cm_file_flow::TransferLogThrottle,
    terminal_service_id: String,
    terminal_persistent: bool,
    // The user token must be set when terminal is enabled.
    // 0 indicates SYSTEM user
    // other values indicate current user
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    terminal_user_token: Option<TerminalUserToken>,
    terminal_generic_service: Option<Box<GenericService>>,
    pending_permission_requests: HashMap<u64, PendingPermissionRequest>,
    /// (request id, connect target, token) of a switch-sides request that waits
    /// for the local user.
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pending_switch_sides: Option<(u64, String, uuid::Uuid)>,
    video_feedback_by_display: HashMap<i32, VideoFeedbackDiagnostics>,
    video_feedback_capable: AtomicBool,
    video_delivery: VideoDeliveryController,
    quic_video_sender_snapshot: Option<QuicVideoSenderSnapshot>,
}

impl ConnInner {
    fn notify_video_drops(&self, drops: VideoQueueDrops) {
        for (display, instant) in drops.times.into_iter().enumerate() {
            if let Some(instant) = instant {
                video_service::notify_video_frame_fetched(
                    self.video_source,
                    display,
                    self.id,
                    Some(instant.into()),
                );
            }
        }
    }

    pub(crate) fn new(id: i32, tx: Option<Sender>, tx_video: Option<VideoQueueSender>) -> Self {
        Self {
            id,
            tx,
            tx_video,
            video_source: VideoSource::Monitor,
        }
    }
}

impl Subscriber for ConnInner {
    #[inline]
    fn id(&self) -> i32 {
        self.id
    }

    #[inline]
    fn send(&mut self, msg: Arc<Message>) {
        // Send SwitchDisplay on the same channel as VideoFrame to avoid send order problems.
        let tx_by_video = match &msg.union {
            Some(message::Union::VideoFrame(_)) => true,
            Some(message::Union::Misc(misc)) => match &misc.union {
                Some(misc::Union::SwitchDisplay(_)) => true,
                _ => false,
            },
            _ => false,
        };
        let queued = (Instant::now(), msg);
        if tx_by_video {
            if let Some(tx) = self.tx_video.as_ref() {
                self.notify_video_drops(tx.send(queued));
            }
        } else if let Some(tx) = self.tx.as_ref() {
            allow_err!(tx.send(queued));
        }
    }
}

const TEST_DELAY_TIMEOUT: Duration = Duration::from_secs(1);
/// After this long without an answer a delay measurement counts as lost and a new one starts.
const TEST_DELAY_ANSWER_LOST_AFTER: Duration = Duration::from_secs(5);

/// Whether the measurement that was sent `elapsed` ago has to be given up.
fn test_delay_answer_lost(elapsed: Option<Duration>) -> bool {
    elapsed.is_some_and(|elapsed| elapsed >= TEST_DELAY_ANSWER_LOST_AFTER)
}
const SEC30: Duration = Duration::from_secs(30);
const H1: Duration = Duration::from_secs(3600);
const MILLI1: Duration = Duration::from_millis(1);
const SEND_TIMEOUT_VIDEO: u64 = 12_000;
const SEND_TIMEOUT_OTHER: u64 = SEND_TIMEOUT_VIDEO * 10;
const SEND_TIMEOUT_VIDEO_STARTUP: u64 = 60_000;
const VIDEO_STARTUP_SEND_TIMEOUT_WINDOW: Duration = Duration::from_secs(60);
const SESSION_TIMEOUT: Duration = Duration::from_secs(30);

/// How long a session may wait to become authorized. QUIC sessions read
/// `quic-prelogin-timeout-secs`, TCP and relayed sessions
/// `tcp-prelogin-timeout-secs`; both default to ten minutes, `0` disables.
/// An unreadable value keeps the default instead of lifting the limit.
fn prelogin_timeout_for(is_quic: bool) -> Option<Duration> {
    use hbb_common::config::keys;
    let key = if is_quic {
        keys::OPTION_QUIC_PRELOGIN_TIMEOUT_SECS
    } else {
        keys::OPTION_TCP_PRELOGIN_TIMEOUT_SECS
    };
    prelogin_timeout_from_value(key, &Config::get_option(key))
}

fn prelogin_timeout_from_value(key: &str, value: &str) -> Option<Duration> {
    use hbb_common::transport::configuration::{
        parse_prelogin_timeout, DEFAULT_PRELOGIN_TIMEOUT_SECS,
    };
    match parse_prelogin_timeout(value) {
        Ok(timeout) => timeout,
        Err(error) => {
            log::warn!("Ignoring invalid {key}: {error}");
            Some(Duration::from_secs(DEFAULT_PRELOGIN_TIMEOUT_SECS))
        }
    }
}

fn prelogin_deadline(now: Instant, is_quic: bool) -> Option<Instant> {
    now.checked_add(prelogin_timeout_for(is_quic)?)
}

fn prelogin_expired(authorized: bool, deadline: Option<Instant>, now: Instant) -> bool {
    !authorized && deadline.map_or(false, |deadline| now >= deadline)
}

fn steady_send_timeout_ms(file_transfer: bool, port_forward: bool, terminal: bool) -> u64 {
    if file_transfer || port_forward || terminal {
        SEND_TIMEOUT_OTHER
    } else {
        SEND_TIMEOUT_VIDEO
    }
}

fn initial_send_timeout_ms(file_transfer: bool, port_forward: bool, terminal: bool) -> u64 {
    let steady = steady_send_timeout_ms(file_transfer, port_forward, terminal);
    if steady == SEND_TIMEOUT_VIDEO {
        SEND_TIMEOUT_VIDEO_STARTUP
    } else {
        steady
    }
}

fn stream_message_kind(msg: &Message) -> &'static str {
    match &msg.union {
        Some(message::Union::VideoFrame(_)) => "VideoFrame",
        Some(message::Union::AudioFrame(_)) => "AudioFrame",
        Some(message::Union::Hash(_)) => "Hash",
        Some(message::Union::LoginRequest(_)) => "LoginRequest",
        Some(message::Union::LoginResponse(_)) => "LoginResponse",
        Some(message::Union::PeerInfo(_)) => "PeerInfo",
        Some(message::Union::CursorData(_)) => "CursorData",
        Some(message::Union::CursorPosition(_)) => "CursorPosition",
        Some(message::Union::KeyEvent(_)) => "KeyEvent",
        Some(message::Union::KeyboardInput(_)) => "KeyboardInput",
        Some(message::Union::PointerDeviceEvent(_)) => "PointerDeviceEvent",
        Some(message::Union::MultiClipboards(_)) => "MultiClipboards",
        Some(message::Union::Clipboard(_)) => "Clipboard",
        Some(message::Union::Misc(misc)) => stream_misc_kind(misc),
        Some(_) => "Other",
        None => "None",
    }
}

fn stream_misc_kind(misc: &Misc) -> &'static str {
    match &misc.union {
        Some(misc::Union::RefreshVideo(_)) => "Misc::RefreshVideo",
        Some(misc::Union::RefreshVideoDisplay(_)) => "Misc::RefreshVideoDisplay",
        Some(misc::Union::VideoReferenceRefresh(_)) => "Misc::VideoReferenceRefresh",
        Some(misc::Union::VideoReceived(_)) => "Misc::VideoReceived",
        Some(misc::Union::CloseReason(_)) => "Misc::CloseReason",
        Some(misc::Union::ChatMessage(_)) => "Misc::ChatMessage",
        Some(misc::Union::Option(_)) => "Misc::Option",
        Some(misc::Union::SupportedEncoding(_)) => "Misc::SupportedEncoding",
        Some(misc::Union::SwitchDisplay(_)) => "Misc::SwitchDisplay",
        Some(misc::Union::StopService(_)) => "Misc::StopService",
        Some(misc::Union::SharedViewers(_)) => "Misc::SharedViewers",
        Some(misc::Union::DisconnectSharedViewer(_)) => "Misc::DisconnectSharedViewer",
        Some(misc::Union::DisconnectOtherViewers(_)) => "Misc::DisconnectOtherViewers",
        Some(_) => "Misc::Other",
        None => "Misc::None",
    }
}

impl Connection {
    pub async fn start(
        addr: SocketAddr,
        stream: super::Stream,
        id: i32,
        server: super::ServerPtrWeak,
        control_permissions: Option<ControlPermissions>,
        prelogin_ticket: super::prelogin_admission::PreloginTicket,
    ) {
        // Android is not supported yet, so we always set control_permissions to None.
        #[cfg(target_os = "android")]
        let control_permissions = None;
        let _raii_id = raii::ConnectionID::new(id);
        let prelogin_deadline = prelogin_deadline(Instant::now(), stream.is_quic());
        let stream = stream
            .into_duplex_with_context(SERVER_ASYNC_OUTBOX_CAPACITY, format!("host_conn={id}"));
        // What a rendezvous/relay server sends can lower a permission but not
        // raise one, unless the local setting says otherwise; and nothing it
        // sends is global state until the session has authorized.
        let allow_server_grants =
            Config::get_option(keys::OPTION_ALLOW_SERVER_PERMISSION_GRANTS) == "Y";
        if !allow_server_grants
            && crate::server_mode_policy::has_server_grants(&control_permissions)
        {
            log::warn!(
                "#{} ignoring permission grants sent by the rendezvous server; \
                 set allow-server-permission-grants=Y to honour them",
                id
            );
        }
        let control_permissions = crate::server_mode_policy::strip_server_grants(
            control_permissions,
            allow_server_grants,
        );
        let _raii_control_permissions_id =
            raii::ControlPermissionsID::new(id, &control_permissions);
        let hash = Hash {
            salt: Config::get_salt(),
            challenge: Config::get_auto_password(6),
            ..Default::default()
        };
        let (tx_from_cm_holder, mut rx_from_cm) = mpsc::unbounded_channel::<ipc::Data>();
        // holding tx_from_cm_holder to avoid cpu burning of rx_from_cm.recv when all sender closed
        let tx_from_cm = tx_from_cm_holder.clone();
        let (tx_to_cm, rx_to_cm) = mpsc::unbounded_channel::<ipc::Data>();
        let (tx, mut rx) = mpsc::unbounded_channel::<(Instant, Arc<Message>)>();
        let (tx_video, mut rx_video) = video_queue();
        let (tx_input, _rx_input) = std_mpsc::channel();
        let (tx_from_authed, mut rx_from_authed) = mpsc::unbounded_channel();
        let mut hbbs_rx = crate::hbbs_http::sync::signal_receiver();
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (tx_cm_stream_ready, _rx_cm_stream_ready) = mpsc::channel(1);
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let (_tx_desktop_ready, rx_desktop_ready) = mpsc::channel(1);
        #[cfg(target_os = "linux")]
        let linux_headless_handle =
            LinuxHeadlessHandle::new(_rx_cm_stream_ready, _tx_desktop_ready);

        let (tx_post_seq, rx_post_seq) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            Self::post_seq_loop(rx_post_seq).await;
        });

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let tx_cloned = tx.clone();
        let mut conn = Self {
            inner: ConnInner {
                id,
                tx: Some(tx),
                tx_video: Some(tx_video),
                video_source: VideoSource::Monitor,
            },
            require_2fa: crate::auth_2fa::get_2fa(None),
            two_factor_gate: TwoFactorGate::default(),
            // Login replaces this fallback with the primary index from the same
            // refreshed display snapshot sent to the peer.
            display_idx: 0,
            stream,
            server,
            hash,
            read_jobs: Vec::new(),
            timer: crate::rustdesk_interval(time::interval(SEC30)),
            file_timer: crate::rustdesk_interval(time::interval(SEC30)),
            file_transfer: None,
            view_camera: false,
            terminal: false,
            port_forward_socket: None,
            port_forward_address: "".to_owned(),
            port_forward_rdp: false,
            admitted_conn_type: None,
            tx_to_cm,
            authorized: false,
            keyboard: Self::permission(keys::OPTION_ENABLE_KEYBOARD, &control_permissions),
            #[cfg(target_os = "linux")]
            wayland_session: false,
            #[cfg(target_os = "linux")]
            greeter_view: false,
            #[cfg(target_os = "linux")]
            greeter_input: None,
            clipboard: Self::permission(keys::OPTION_ENABLE_CLIPBOARD, &control_permissions),
            audio: Self::permission(keys::OPTION_ENABLE_AUDIO, &control_permissions),
            // to-do: make sure is the option correct here
            file: Self::permission(keys::OPTION_ENABLE_FILE_TRANSFER, &control_permissions),
            restart: Self::permission(keys::OPTION_ENABLE_REMOTE_RESTART, &control_permissions),
            recording: Self::permission(keys::OPTION_ENABLE_RECORD_SESSION, &control_permissions),
            block_input: Self::permission(keys::OPTION_ENABLE_BLOCK_INPUT, &control_permissions),
            control_permissions,
            last_test_delay: None,
            network_delay: 0,
            lock_after_session_end: false,
            show_remote_cursor: false,
            follow_remote_cursor: false,
            follow_remote_window: false,
            multi_ui_session: false,
            ip: "".to_owned(),
            disable_audio: false,
            #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
            enable_file_transfer: false,
            disable_clipboard: false,
            disable_keyboard: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            show_my_cursor: false,
            tx_input,
            input_pause: permission_prompt::InputPauseFlags::default(),
            video_ack_required: false,
            requested_video_profile: VideoProfile::Standard,
            shared_video_intent: SharedVideoIntent::default(),
            video_suspended: false,
            follow_text_input_focus: false,
            text_input_focus: Default::default(),
            effective_movie_mode: EffectiveMovieMode::Off,
            server_audit_conn: "".to_owned(),
            server_audit_file: "".to_owned(),
            lr: Default::default(),
            peer_argb: 0u32,
            session_last_recv_time: None,
            chat_unanswered: false,
            file_transferred: false,
            #[cfg(windows)]
            portable: Default::default(),
            from_switch: false,
            audio_sender: None,
            voice_call_request_timestamp: None,
            voice_calling: false,
            options_in_login: None,
            #[cfg(not(any(target_os = "ios", target_os = "macos")))]
            pressed_modifiers: Default::default(),
            remote_input_authorization: Default::default(),
            keyboard_input_receive_state: Default::default(),
            #[cfg(target_os = "linux")]
            linux_headless_handle,
            closed: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            start_cm_ipc_para: Some(StartCmIpcPara {
                rx_to_cm,
                tx_from_cm,
                rx_desktop_ready,
                tx_cm_stream_ready,
            }),
            auto_disconnect_timer: None,
            prelogin_deadline,
            prelogin_ticket: Some(prelogin_ticket),
            scope_violations_reported: Default::default(),
            authed_conn_id: None,
            session_auth_kind: SessionAuthKind::Unknown,
            file_remove_log_control: FileRemoveLogControl::new(id),
            last_supported_encoding: None,
            #[cfg(all(
                feature = "hwcodec",
                not(any(target_os = "android", target_os = "ios"))
            ))]
            last_hwcodec_capability_generation: None,
            services_subed: false,
            delayed_read_dir: None,
            #[cfg(target_os = "macos")]
            retina: Retina::default(),
            tx_from_authed,
            printer_data: Vec::new(),
            tx_post_seq,
            cm_read_job_ids: HashSet::new(),
            cm_file_relay: Default::default(),
            cm_file_relay_timer_armed: false,
            transfer_log_throttle: Default::default(),
            terminal_service_id: "".to_owned(),
            terminal_persistent: false,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal_user_token: None,
            terminal_generic_service: None,
            pending_permission_requests: HashMap::new(),
            #[cfg(feature = "flutter")]
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            pending_switch_sides: None,
            video_feedback_by_display: HashMap::new(),
            video_feedback_capable: AtomicBool::new(false),
            video_delivery: VideoDeliveryController::default(),
            quic_video_sender_snapshot: None,
        };
        let addr = hbb_common::try_into_v4(addr);
        log::info!("#{} diag conn accepted: addr={}", conn.inner.id(), addr);
        if !conn.on_open(addr).await {
            log::warn!(
                "#{} diag conn on_open ended before run loop: addr={}",
                conn.inner.id(),
                addr
            );
            conn.closed = true;
            // sleep to ensure msg got received.
            sleep(1.).await;
            return;
        }
        #[cfg(target_os = "android")]
        start_channel(rx_to_cm, tx_from_cm);
        #[cfg(target_os = "android")]
        conn.send_permission(Permission::Keyboard, conn.keyboard)
            .await;
        #[cfg(not(target_os = "android"))]
        if !conn.keyboard {
            conn.send_permission(Permission::Keyboard, false).await;
        }
        if !conn.clipboard {
            conn.send_permission(Permission::Clipboard, false).await;
        }
        if !conn.audio {
            conn.send_permission(Permission::Audio, false).await;
        }
        if !conn.file {
            conn.send_permission(Permission::File, false).await;
        }
        if !conn.restart {
            conn.send_permission(Permission::Restart, false).await;
        }
        if !conn.recording {
            conn.send_permission(Permission::Recording, false).await;
        }
        if !conn.block_input {
            conn.send_permission(Permission::BlockInput, false).await;
        }
        let mut test_delay_timer =
            crate::rustdesk_interval(time::interval_at(Instant::now(), TEST_DELAY_TIMEOUT));
        let mut last_recv_time = Instant::now();

        let file_transfer_conn = conn.file_transfer.is_some();
        let port_forward_conn = conn.port_forward_socket.is_some();
        let terminal_conn = conn.terminal;
        let steady_timeout_ms =
            steady_send_timeout_ms(file_transfer_conn, port_forward_conn, terminal_conn);
        let startup_send_timeout_until = if steady_timeout_ms == SEND_TIMEOUT_VIDEO {
            Some(Instant::now() + VIDEO_STARTUP_SEND_TIMEOUT_WINDOW)
        } else {
            None
        };
        let mut send_timeout_ms =
            initial_send_timeout_ms(file_transfer_conn, port_forward_conn, terminal_conn);
        let tcp_write_pacing = Config::get_option(keys::OPTION_TCP_WRITE_PACING) == "Y";
        conn.stream.set_send_timeout(send_timeout_ms);
        log::info!(
            "#{} diag conn run loop: addr={}, authorized={}, auth_kind={}, remote={}, file_transfer={}, view_camera={}, terminal={}, port_forward={}, display_idx={}, send_timeout_ms={}, steady_send_timeout_ms={}, startup_timeout_window_ms={}, video_ack_required={}, tcp_write_pacing={}",
            conn.inner.id(),
            addr,
            conn.authorized,
            conn.session_auth_kind.as_str(),
            conn.is_remote(),
            conn.file_transfer.is_some(),
            conn.view_camera,
            conn.terminal,
            !conn.port_forward_address.is_empty() || conn.port_forward_socket.is_some(),
            conn.display_idx,
            send_timeout_ms,
            steady_timeout_ms,
            startup_send_timeout_until
                .map(|until| until.saturating_duration_since(Instant::now()).as_millis())
                .unwrap_or(0),
            conn.video_ack_required,
            tcp_write_pacing
        );

        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let input_pause = conn.input_pause.clone();
            std::thread::spawn(move || Self::handle_input(_rx_input, tx_cloned, input_pause, id));
        }
        let mut second_timer = crate::rustdesk_interval(time::interval(Duration::from_secs(1)));
        let mut text_input_focus_timer =
            crate::rustdesk_interval(time::interval(super::text_input_focus::SAMPLE_INTERVAL));
        let mut video_delivery_timer =
            crate::rustdesk_interval(time::interval(VIDEO_DELIVERY_TICK_INTERVAL));
        let mut quic_admission_sample_at = Instant::now();
        let mut first_video_frame_sent = false;
        let mut pending_video_ordering = None;

        #[cfg(feature = "unix-file-copy-paste")]
        let rx_clip_holder;
        let mut rx_clip;
        let _tx_clip: mpsc::UnboundedSender<i32>;
        #[cfg(feature = "unix-file-copy-paste")]
        {
            rx_clip_holder = (
                clipboard::get_rx_cliprdr_server(id),
                crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(move || {
                        clipboard::remove_channel_by_conn_id(id);
                    }),
                },
            );
            rx_clip = rx_clip_holder.0.lock().await;
        }
        #[cfg(not(feature = "unix-file-copy-paste"))]
        {
            (_tx_clip, rx_clip) = mpsc::unbounded_channel::<i32>();
        }

        loop {
            tokio::select! {
                // biased; // video has higher priority // causing test_delay_timer failed while transferring big file

                Some(data) = rx_from_cm.recv() => {
                    match data {
                        ipc::Data::Authorize => {
                            conn.set_session_auth_kind(SessionAuthKind::ClickApproval);
                            log::info!(
                                "Connection {} approved by local user as {} session",
                                conn.inner.id(),
                                conn.session_auth_kind.as_str()
                            );
                            conn.require_2fa.take();
                            if !conn.send_logon_response_and_keep_alive().await {
                                break;
                            }
                            if conn.port_forward_socket.is_some() {
                                break;
                            }
                        }
                        ipc::Data::Close => {
                            conn.chat_unanswered = false; // seen
                            conn.file_transferred = false; //seen
                            conn.revoke_session_connection_grant_on_local_close();
                            conn.send_close_reason("").await;
                            conn.on_close("connection manager", true).await;
                            break;
                        }
                        #[cfg(target_os = "linux")]
                        ipc::Data::CmWindowClosed => {
                            conn.chat_unanswered = false;
                            conn.file_transferred = false;
                            conn.revoke_session_connection_grant_on_local_close();
                            if conn.authorized && conn.is_remote() && conn.wayland_session {
                                conn.close_for_wayland_transition(WAYLAND_DESKTOP_CLOSING_REASON, true).await;
                            } else {
                                conn.send_close_reason("").await;
                                conn.on_close("connection manager window closed", true).await;
                            }
                            break;
                        }
                        ipc::Data::CmErr(e) => {
                            if e != "expected" {
                                // cm closed before connection. The viewer used to get no reason
                                // and reconnected every few seconds, each time logged in again
                                // and closed again (27 times in a user's log, 2026-11-27).
                                conn.send_close_reason(CM_START_FAILED_REASON).await;
                                conn.on_close(&format!("connection manager error: {}", e), false).await;
                                break;
                            }
                        }
                        ipc::Data::ChatMessage{text} => {
                            let mut misc = Misc::new();
                            misc.set_chat_message(ChatMessage {
                                text,
                                ..Default::default()
                            });
                            let mut msg_out = Message::new();
                            msg_out.set_misc(misc);
                            conn.send(msg_out).await;
                            conn.chat_unanswered = false;
                        }
                        ipc::Data::SwitchPermission{name, enabled} => {
                            log::info!("Change permission {} -> {}", name, enabled);
                            // This arm is the local user's own switch. Turning a
                            // permission off suspends it so that a later request
                            // from the peer is shown again; turning it back on is
                            // the local decision that resumes it.
                            if enabled {
                                conn.resume_session_permission(&name);
                            } else {
                                conn.suspend_session_permission(&name);
                            }
                            if let Some(reason) = switch_permission_policy_denial_reason_with_grant(
                                conn.session_auth_kind,
                                &name,
                                enabled,
                                conn.session_permission_granted(&name),
                                conn.session_permission_suspended(&name),
                            ) {
                                log::warn!(
                                    "Denied permission change {} -> {} for {} session: {}",
                                    name,
                                    enabled,
                                    conn.session_auth_kind.as_str(),
                                    reason
                                );
                                if let Some(permission) = switch_permission_from_name(&name) {
                                    conn.send_permission(permission, false).await;
                                }
                                continue;
                            }
                            conn.apply_switch_permission(&name, enabled).await;
                        }
                        ipc::Data::PermissionRequestResult {
                            request_id,
                            name,
                            enabled,
                            approved,
                        } => {
                            if !conn
                                .handle_permission_request_result(
                                    request_id, name, enabled, approved,
                                )
                                .await
                            {
                                break;
                            }
                        }
                        ipc::Data::RawMessage(bytes) => {
                            // Kept in order with the manager's file blocks and retried when
                            // the stream is full, instead of being dropped.
                            match crate::file_message_limit::oversize_listing_reply_for_bytes(
                                &bytes,
                                conn.stream.file_message_limit(),
                            ) {
                                Some(error) => {
                                    log::warn!(
                                        "#{} a directory listing of {} bytes does not fit this stream; an error is sent instead",
                                        conn.inner.id(),
                                        bytes.len()
                                    );
                                    conn.cm_file_relay.push_message(error);
                                }
                                None => conn.cm_file_relay.push_raw(bytes),
                            }
                            conn.flush_cm_file_relay().await;
                        }
                        #[cfg(target_os = "windows")]
                        ipc::Data::ClipboardFile(clip) => {
                            if !conn.is_remote() {
                                continue;
                            }
                            if !conn.can_sub_file_clipboard_service() {
                                log::warn!(
                                    "Blocked clipboard file message to peer for {} session",
                                    conn.session_auth_kind.as_str()
                                );
                                continue;
                            }
                            if !crate::cliprdr_gate::direction_check_passes(
                                &clip,
                                true,
                                crate::clipboard::is_local_to_remote_clipboard_allowed(ClipboardSide::Host),
                                crate::clipboard::is_remote_to_local_clipboard_allowed(ClipboardSide::Host),
                                "host",
                            ) {
                                continue;
                            }
                            match clip {
                                clipboard::ClipboardFile::Files { files } => {
                                    let files = files.into_iter().map(|(f, s)| {
                                        (f, s as i64)
                                    }).collect::<Vec<_>>();
                                    conn.post_file_audit(
                                        FileAuditType::RemoteSend,
                                        "",
                                        files,
                                        json!({}),
                                    );
                                }
                                _ => {
                                    allow_err!(conn.stream.send(&clip_2_msg(clip)).await);
                                }
                            }
                        }
                        ipc::Data::PrivacyModeState((_, state, impl_key)) => {
                            let msg_out = match state {
                                privacy_mode::PrivacyModeState::OffSucceeded => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffSucceeded,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffByPeer => {
                                    crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffByPeer,
                                        impl_key,
                                    )
                                }
                                privacy_mode::PrivacyModeState::OffUnknown => {
                                     crate::common::make_privacy_mode_msg(
                                        back_notification::PrivacyModeState::PrvOffUnknown,
                                        impl_key,
                                    )
                                }
                            };
                            conn.send(msg_out).await;
                        }
                        #[cfg(windows)]
                        ipc::Data::DataPortableService(ipc::DataPortableService::RequestStart) => {
                            if let Err(e) = portable_client::start_portable_service(portable_client::StartPara::ElevatedDirect) {
                                log::error!("Failed to start portable service from cm: {:?}", e);
                            }
                        }
                        #[cfg(feature = "flutter")]
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        ipc::Data::SwitchSidesBack => {
                            let mut misc = Misc::new();
                            misc.set_switch_back(SwitchBack::default());
                            let mut msg = Message::new();
                            msg.set_misc(misc);
                            conn.send(msg).await;
                        }
                        ipc::Data::VoiceCallResponse(accepted) => {
                            conn.handle_voice_call(accepted).await;
                        }
                        ipc::Data::CloseVoiceCall(_reason) => {
                            log::debug!("Close the voice call from the ipc.");
                            conn.close_voice_call().await;
                            // Notify the peer that we closed the voice call.
                            let msg = new_voice_call_request(false);
                            conn.send(msg).await;
                        }
                        ipc::Data::ReadJobInitResult { id, file_num, include_hidden, conn_id, result } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_read_job_init_result(id, file_num, include_hidden, result).await;
                            }
                        }
                        ipc::Data::FileBlockFromCM { id, file_num, data, compressed, conn_id, blk_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_block_from_cm(id, file_num, data, compressed, blk_id).await;
                            }
                        }
                        ipc::Data::FileReadDone { id, file_num, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_read_done(id, file_num).await;
                            }
                        }
                        ipc::Data::FileReadError { id, file_num, err, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_read_error(id, file_num, err).await;
                            }
                        }
                        ipc::Data::FileDigestFromCM { id, file_num, last_modified, file_size, is_resume, conn_id } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_file_digest_from_cm(id, file_num, last_modified, file_size, is_resume).await;
                            }
                        }
                        ipc::Data::AllFilesResult { id, conn_id, path, result } => {
                            if conn_id == conn.inner.id() {
                                conn.handle_all_files_result(id, path, result).await;
                            }
                        }
                        _ => {}
                    }
                },
                res = conn.stream.next() => {
                    if let Some(res) = res {
                        match res {
                            Err(err) => {
                                conn.on_close(&err.to_string(), true).await;
                                break;
                            },
                            Ok(bytes) => {
                                last_recv_time = Instant::now();
                                conn.session_last_recv_time.as_mut().map(|t| *t.lock().unwrap() = Instant::now());
                                if let Ok(msg_in) = Message::parse_from_bytes(&bytes) {
                                    if !conn.on_message(msg_in).await {
                                        break;
                                    }
                                    if conn.port_forward_socket.is_some() && conn.authorized {
                                        log::info!("Port forward, last_test_delay is none: {}", conn.last_test_delay.is_none());
                                        if port_forward_starts(
                                            conn.last_test_delay.is_some(),
                                            conn.stream.is_quic(),
                                        ) {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        conn.on_close("Reset by the peer", true).await;
                        break;
                    }
                },
                _ = conn.file_timer.tick() => {
                    conn.flush_cm_file_relay().await;
                    if !conn.read_jobs.is_empty() {
                        if conn.transfer_log_throttle.due(std::time::Instant::now(), conn.read_jobs.len()) {
                            conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), fs::serialize_transfer_jobs(&conn.read_jobs))));
                        }
                        match fs::handle_read_jobs(&mut conn.read_jobs, &mut conn.stream).await {
                            Ok(log) => {
                                if !log.is_empty() {
                                    conn.send_to_cm(ipc::Data::FileTransferLog(("transfer".to_string(), log)));
                                }
                            }
                            Err(err) =>  {
                                conn.on_close(&err.to_string(), false).await;
                                break;
                            }
                        }
                    } else if conn.cm_file_relay.is_empty() {
                        conn.cm_file_relay_timer_armed = false;
                        conn.file_timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));
                    }
                }
                Ok(conns) = hbbs_rx.recv() => {
                    if conns.contains(&id) {
                        conn.send_close_reason("Closed manually by web console").await;
                        conn.on_close("web console", true).await;
                        break;
                    }
                }
                queued = rx_video.recv(), if pending_video_ordering.is_none() => {
                    let (instant, value) = match queued {
                        Ok(item) => item,
                        Err(reason) => { conn.on_close(reason, false).await; break; }
                    };
                    let is_video_frame = matches!(&value.union, Some(message::Union::VideoFrame(_)));
                    if VideoQueueSender::stale_delta(&(instant, value.clone())) {
                        if let Some(tx) = &conn.inner.tx_video {
                            conn.inner.notify_video_drops(tx.lose(&(instant, value)));
                        }
                        continue;
                    }
                    let send_result = if let Some(message::Union::VideoFrame(frame)) = &value.union {
                        conn.stream
                            .send_video(
                                frame.display,
                                server_video_latest_key(frame),
                                "VideoFrame",
                                &value as &Message,
                            )
                            .await
                    } else {
                        conn.stream
                            .send_ordering_tagged("VideoOrdering", &value as &Message)
                            .await
                    };
                    if let Err(err) = send_result {
                        if err.chain().any(|cause| cause.downcast_ref::<std::io::Error>()
                            .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)) {
                            if is_video_frame {
                                if let Some(tx) = &conn.inner.tx_video {
                                    conn.inner.notify_video_drops(tx.lose(&(instant, value)));
                                }
                            } else {
                                pending_video_ordering = Some((instant, value));
                            }
                            continue;
                        }
                        let kind = stream_message_kind(&value);
                        if is_video_frame {
                            log::warn!(
                                "#{} diag video stream send failed: queue_latency_ms={}, err={}",
                                conn.inner.id(),
                                instant.elapsed().as_millis(),
                                err
                            );
                        } else {
                            log::warn!(
                                "#{} diag stream send failed: kind={}, queue_latency_ms={}, err={}",
                                conn.inner.id(),
                                kind,
                                instant.elapsed().as_millis(),
                                err
                            );
                        }
                        conn.on_close(&err.to_string(), false).await;
                        break;
                    }
                    if is_video_frame
                        && conn
                            .video_feedback_capable
                            .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        if let Some(message::Union::VideoFrame(vf)) = &value.union {
                            conn.video_delivery.on_frame_sent(vf, Instant::now());
                        }
                    }
                    if is_video_frame && !conn.video_ack_required {
                        if let Some(message::Union::VideoFrame(vf)) = &value.union {
                            video_service::notify_video_frame_fetched(
                                conn.video_source(),
                                vf.display as usize,
                                id,
                                Some(instant.into()),
                            );
                        }
                    }
                    if is_video_frame && !first_video_frame_sent {
                        first_video_frame_sent = true;
                        if let Some(message::Union::VideoFrame(vf)) = &value.union {
                            log::info!(
                                "#{} diag first video frame queued to async stream: display={}, stream_id={}, frame_id={}, capture_ms={}, queue_latency_ms={}, video_ack_required={}",
                                conn.inner.id(),
                                vf.display,
                                vf.stream_id,
                                vf.frame_id,
                                vf.capture_time_ms,
                                instant.elapsed().as_millis(),
                                conn.video_ack_required
                            );
                        }
                    }
                },
                Some((instant, value)) = rx.recv() => {
                    let latency = instant.elapsed().as_millis() as i64;
                    #[allow(unused_mut)]
                    let mut msg = value;

                    if latency > 1000 {
                        match &msg.union {
                            Some(message::Union::AudioFrame(_)) => {
                                // log::info!("audio frame latency {}", instant.elapsed().as_secs_f32());
                                continue;
                            }
                            _ => {}
                        }
                    }
                    match &msg.union {
                        Some(message::Union::Misc(m)) => {
                            match &m.union {
                                Some(misc::Union::StopService(_)) => {
                                    conn.send_close_reason("").await;
                                    conn.on_close("stop service", false).await;
                                    break;
                                }
                                _ => {},
                            }
                        }
                        Some(message::Union::PeerInfo(_pi)) => {
                            conn.refresh_video_display(None);
                            #[cfg(target_os = "macos")]
                            conn.retina.set_displays(&_pi.displays);
                        }
                        Some(message::Union::CursorPosition(pos)) => {
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            {
                                if conn.follow_remote_cursor {
                                    conn.handle_cursor_switch_display(pos.clone()).await;
                                }
                            }
                            #[cfg(target_os = "macos")]
                            if let Some(new_msg) = conn.retina.on_cursor_pos(&pos, conn.display_idx) {
                                msg = Arc::new(new_msg);
                            }
                        }
                        Some(message::Union::MultiClipboards(_multi_clipboards)) => {
                            #[cfg(not(target_os = "ios"))]
                            if let Some(msg_out) = crate::clipboard::get_msg_if_not_support_multi_clip(&conn.lr.version, &conn.lr.my_platform, _multi_clipboards) {
                                let kind = stream_message_kind(&msg_out);
                                if let Err(err) = conn.stream.send(&msg_out).await {
                                    log::warn!(
                                        "#{} diag stream send failed: kind={}, queue_latency_ms={}, err={}",
                                        conn.inner.id(),
                                        kind,
                                        instant.elapsed().as_millis(),
                                        err
                                    );
                                    conn.on_close(&err.to_string(), false).await;
                                    break;
                                }
                                continue;
                            }
                        }
                        _ => {}
                    }

                    let msg: &Message = &msg;
                    let kind = stream_message_kind(msg);
                    if let Err(err) = conn.stream.send(msg).await {
                        log::warn!(
                            "#{} diag stream send failed: kind={}, queue_latency_ms={}, err={}",
                            conn.inner.id(),
                            kind,
                            instant.elapsed().as_millis(),
                            err
                        );
                        conn.on_close(&err.to_string(), false).await;
                        break;
                    }
                },
                Some(data) = rx_from_authed.recv() => {
                    match data {
                        AuthedConnectionCommand::Close => {
                            conn.send_close_reason(SHARED_VIEWER_CLOSE_REASON)
                                .await;
                            conn.on_close(
                                "Disconnected manually by another viewer",
                                false,
                            )
                            .await;
                            break;
                        }
                        #[cfg(target_os = "linux")]
                        AuthedConnectionCommand::GreeterHandover(complete) => {
                            if conn.greeter_view {
                                conn.close_for_wayland_transition(GREETER_HANDOVER_REASON, false).await;
                                let _ = complete.send(());
                                break;
                            }
                        }
                        #[cfg(all(target_os = "windows", feature = "flutter"))]
                        AuthedConnectionCommand::PrinterData(data) => {
                            if Self::permission(keys::OPTION_ENABLE_REMOTE_PRINTER, &conn.control_permissions) {
                                conn.send_printer_request(data).await;
                            } else {
                                conn.send_remote_printing_disallowed().await;
                            }
                        }
                    }
                }
                _ = video_delivery_timer.tick() => {
                    if conn.video_suspended {
                        pending_video_ordering = None;
                        continue;
                    }
                    if let Some((_, message)) = pending_video_ordering.as_ref() {
                        match conn.stream.send_ordering_tagged("VideoOrdering", message.as_ref()).await {
                            Ok(()) => pending_video_ordering = None,
                            Err(error) if error.chain().any(|cause| cause.downcast_ref::<std::io::Error>()
                                .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)) => {},
                            Err(error) => { conn.on_close(&error.to_string(), false).await; break; }
                        }
                    }
                    if let Some(tx) = &conn.inner.tx_video {
                        for (display, recovery) in tx.recovery_due(std::time::Instant::now()).into_iter().enumerate() {
                            if let Some((stream_id, loss_events)) = recovery {
                                log::warn!("#{} video queue reference recovery: display={}, stream={}, loss_events={}",
                                    conn.inner.id(), display, stream_id, loss_events);
                                conn.refresh_video_reference(display);
                            }
                        }
                    }
                    if conn
                        .video_feedback_capable
                        .load(std::sync::atomic::Ordering::Relaxed)
                    {
                        let actions = conn
                            .video_delivery
                            .poll_recovery(Instant::now(), conn.network_delay);
                        for action in actions {
                            log::warn!(
                                "#{} diag video delivery recovery: display={}, stream_id={}, sent={}, decoded={}, render_submitted={}, stalled_ms={}, network_delay_ms={}, previous_phase={:?}, generation={}, reissue={}",
                                conn.inner.id(),
                                action.display,
                                action.stream_id,
                                action.highest_sent_frame_id,
                                action.highest_decoded_frame_id,
                                action.highest_render_submitted_frame_id,
                                action.stalled_ms,
                                conn.network_delay,
                                action.previous_phase,
                                action.recovery_generation,
                                action.recovery_reissue
                            );
                            conn.refresh_video_reference(action.display as usize);
                        }
                    }
                    let now = Instant::now();
                    if now.saturating_duration_since(quic_admission_sample_at)
                        >= QUIC_ADMISSION_SAMPLE_INTERVAL
                    {
                        conn.sample_quic_video_admission(now);
                        quic_admission_sample_at = now;
                    }
                }
                _ = text_input_focus_timer.tick(), if conn.follow_text_input_focus => {
                    conn.send_text_input_focus_if_due().await;
                }
                _ = second_timer.tick() => {
                    if send_timeout_ms != steady_timeout_ms
                        && startup_send_timeout_until
                            .map(|until| Instant::now() >= until)
                            .unwrap_or(false)
                    {
                        send_timeout_ms = steady_timeout_ms;
                        conn.stream.set_send_timeout(send_timeout_ms);
                        log::info!(
                            "#{} diag send timeout returned to steady state: send_timeout_ms={}",
                            conn.inner.id(),
                            send_timeout_ms
                        );
                    }
                    #[cfg(windows)]
                    conn.portable_check();
                    raii::AuthedConnID::check_wake_lock_on_setting_changed();
                    if prelogin_expired(conn.authorized, conn.prelogin_deadline, Instant::now()) {
                        log::warn!(
                            "#{} session was not authorized within the pre-login timeout",
                            conn.inner.id()
                        );
                        conn.send_close_reason("Login timed out").await;
                        conn.on_close("Pre-login timeout", true).await;
                        break;
                    }
                    if let Some((instant, minute)) = conn.auto_disconnect_timer.as_ref() {
                        if instant.elapsed().as_secs() > minute * 60 {
                            conn.send_close_reason("Connection failed due to inactivity").await;
                            conn.on_close("auto disconnect", true).await;
                            break;
                        }
                    }
                    conn.file_remove_log_control.on_timer().drain(..).map(|x| conn.send_to_cm(x)).count();
                    conn.update_supported_encoding();
                }
                _ = test_delay_timer.tick() => {
                    if last_recv_time.elapsed() >= SEC30 {
                        conn.on_close("Timeout", true).await;
                        break;
                    }
                    // An answer that never came must not stop the measurement: the peer queues
                    // it without waiting and can drop it. Start again after a while.
                    if test_delay_answer_lost(conn.last_test_delay.map(|sent| sent.elapsed())) {
                        conn.last_test_delay = None;
                    }
                    // The control end will jump out of the loop after receiving LoginResponse and will not reply to the TestDelay
                    if conn.last_test_delay.is_none() && !(conn.port_forward_socket.is_some() && conn.authorized) {
                        let shared_profile = if conn.authorized && matches!(conn.current_conn_type(), AuthConnType::Remote | AuthConnType::ViewCamera) {
                            conn.refresh_effective_movie_mode()
                        } else {
                            conn.requested_video_profile
                        };
                        conn.last_test_delay = Some(Instant::now());
                        // Before login the peer gets the round-trip figure only;
                        // the pipeline details are for an authorized session.
                        let test_delay = test_delay_message(
                            conn.authorized,
                            conn.network_delay,
                            || {
                                let (
                                    target_bitrate,
                                    capture_backend,
                                    capture_frame,
                                    encoder_backend,
                                    encoder_input,
                                    target_fps,
                                    pacing_fps,
                                    host_pipeline_p95_us,
                                ) = {
                                    let video_qos = video_service::VIDEO_QOS.lock().unwrap();
                                    let video_service_name = video_service::get_service_name(
                                        conn.video_source(),
                                        conn.display_idx,
                                    );
                                    let (
                                        capture_backend,
                                        capture_frame,
                                        encoder_backend,
                                        encoder_input,
                                    ) =
                                        video_qos.pipeline_status(&video_service_name);
                                    let (target_fps, pacing_fps, host_pipeline_p95_us) =
                                        video_qos.movie_runtime_status(&video_service_name);
                                    (
                                        video_qos.bitrate(&video_service_name),
                                        capture_backend.unwrap_or_default(),
                                        capture_frame.unwrap_or_default(),
                                        encoder_backend.unwrap_or_default(),
                                        encoder_input.unwrap_or_default(),
                                        target_fps,
                                        pacing_fps,
                                        host_pipeline_p95_us,
                                    )
                                };
                                let delivery_status = conn.video_delivery.status(conn.display_idx as i32);
                                TestDelay{
                                    resource_mode: scrap::codec::host_resource_mode().config_value().to_owned(),
                                    target_bitrate,
                                    capture_backend,
                                    capture_frame,
                                    encoder_backend,
                                    encoder_input,
                                    video_delivery_phase: delivery_status
                                        .map(|status| status.phase.as_str().to_owned())
                                        .unwrap_or_default(),
                                    video_recovery_count: delivery_status
                                        .map(|status| status.recovery_count)
                                        .unwrap_or_default(),
                                    video_stall_ms: delivery_status
                                        .map(|status| status.latest_stall_ms)
                                        .unwrap_or_default(),
                                    requested_video_profile: conn
                                        .requested_video_profile
                                        .config_value()
                                        .to_owned(),
                                    effective_video_profile: conn
                                        .effective_movie_mode
                                        .effective_profile_label(
                                            shared_profile,
                                            scrap::codec::Encoder::text_profile_active(),
                                        )
                                        .to_owned(),
                                    target_fps,
                                    pacing_fps,
                                    host_pipeline_p95_us,
                                    movie_fallback_reason: match conn
                                        .effective_movie_mode
                                        .fallback_reason()
                                    {
                                        "none" => String::new(),
                                        reason => reason.to_owned(),
                                    },
                                    movie_playout_delay_ms: if shared_profile
                                        == VideoProfile::Movie
                                    {
                                        MOVIE_PLAYOUT_DELAY_MS
                                    } else {
                                        0
                                    },
                                    ..Default::default()
                                }
                            },
                        );
                        let mut msg_out = Message::new();
                        msg_out.set_test_delay(test_delay);
                        conn.send(msg_out.into()).await;
                    }
                    if conn.is_authed_remote_conn() || conn.view_camera {
                        if let Some(last_test_delay) = conn.last_test_delay {
                            video_service::VIDEO_QOS.lock().unwrap().user_delay_response_elapsed(id, last_test_delay.elapsed().as_millis());
                        }
                    }
                }
                clip_file = rx_clip.recv() => match clip_file {
                    Some(_clip) => {
                        #[cfg(feature = "unix-file-copy-paste")]
                        if crate::is_support_file_copy_paste(&conn.lr.version)
                        {
                            conn.handle_file_clip(_clip).await;
                        }
                    }
                    None => {
                        //
                    }
                },
            }
        }

        #[cfg(feature = "unix-file-copy-paste")]
        {
            conn.try_empty_file_clipboard();
        }

        if let Some(video_privacy_conn_id) = privacy_mode::get_privacy_mode_conn_id() {
            if video_privacy_conn_id == id {
                let _ = Self::turn_off_privacy_to_msg(id);
            }
        }
        #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        crate::plugin::handle_listen_event(
            crate::plugin::EVENT_ON_CONN_CLOSE_SERVER.to_owned(),
            conn.lr.my_id.clone(),
        );
        video_service::notify_video_frame_fetched_by_conn_id(id, None);
        if conn.authorized {
            password::update_temporary_password();
        }
        if let Err(err) = conn.try_port_forward_loop(&mut rx_from_cm).await {
            conn.on_close(&err.to_string(), false).await;
            raii::AuthedConnID::check_remove_session(conn.inner.id(), conn.session_key());
        }

        conn.post_conn_audit(json!({
            "action": "close",
        }));
        if let Some(s) = conn.server.upgrade() {
            let mut s = s.write().unwrap();
            s.remove_connection(&conn.inner);
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            try_stop_record_cursor_pos();
        }
        conn.on_close("End", true).await;
        log::info!("#{} connection loop exited", id);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn handle_input(
        receiver: std_mpsc::Receiver<MessageInput>,
        tx: Sender,
        input_pause: permission_prompt::InputPauseFlags,
        _conn_id: i32,
    ) {
        let mut block_input_mode = false;
        #[cfg(any(target_os = "windows", target_os = "macos"))]
        {
            rdev::set_mouse_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
            rdev::set_keyboard_extra_info(enigo::ENIGO_INPUT_EXTRA_VALUE);
        }
        loop {
            match receiver.recv_timeout(std::time::Duration::from_millis(500)) {
                Ok(v) => match v {
                    MessageInput::Mouse(mouse_input) => {
                        // Re-checked here: the event may have been queued before a
                        // permission prompt appeared. Releases still pass so that no
                        // button stays held down.
                        if permission_prompt::drop_queued_input(
                            input_pause.paused(),
                            permission_prompt::mouse_is_release_only(&mouse_input.msg),
                        ) {
                            continue;
                        }
                        let simulate = mouse_input.simulate;
                        let left_up = is_left_up(&mouse_input.msg);
                        handle_mouse(
                            &mouse_input.msg,
                            mouse_input.conn_id,
                            mouse_input.username,
                            mouse_input.argb,
                            mouse_input.simulate,
                            mouse_input.show_cursor,
                        );
                        if simulate {
                            // Stamped after the platform call so that the click
                            // window the local prompt checks covers the moment the
                            // OS saw the event, not the moment it was queued.
                            if left_up {
                                CLICK_TIME.store(get_time(), Ordering::SeqCst);
                            } else {
                                MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                            }
                            if input_pause.is_low_priv() {
                                permission_prompt::PERMISSION_PROMPTS
                                    .note_low_priv_input(permission_prompt::mono_ms());
                            }
                        }
                    }
                    MessageInput::Key((mut msg, press)) => {
                        if permission_prompt::drop_queued_input(
                            input_pause.paused(),
                            permission_prompt::key_is_release_only(&msg, press),
                        ) {
                            continue;
                        }
                        if is_enter(&msg) {
                            CLICK_TIME.store(get_time(), Ordering::SeqCst);
                        }
                        #[cfg(target_os = "macos")]
                        {
                            msg.press = press;
                            handle_session_key(_conn_id, msg);
                        }
                        #[cfg(not(target_os = "macos"))]
                        {
                            msg.press = false;
                            if press {
                                msg.down = true;
                            }
                            handle_key(&msg);
                            if press {
                                msg.down = false;
                                handle_key(&msg);
                            }
                        }
                        if input_pause.is_low_priv() {
                            permission_prompt::PERMISSION_PROMPTS
                                .note_low_priv_input(permission_prompt::mono_ms());
                        }
                    }
                    // Releases must also run while a permission prompt pauses new input.
                    #[cfg(target_os = "macos")]
                    MessageInput::ReleaseModifiers => release_session_modifiers(_conn_id),
                    MessageInput::Pointer((msg, id)) => {
                        // Touch contacts have no per-event release flag here, so a
                        // paused pointer event is dropped as a whole; the platform
                        // layer ends stale contacts on the next gesture.
                        if permission_prompt::drop_queued_input(input_pause.paused(), false) {
                            continue;
                        }
                        handle_pointer(&msg, id);
                        if input_pause.is_low_priv() {
                            permission_prompt::PERMISSION_PROMPTS
                                .note_low_priv_input(permission_prompt::mono_ms());
                        }
                    }
                    MessageInput::BlockOn => {
                        let (ok, msg) = crate::platform::block_input(true);
                        if ok {
                            block_input_mode = true;
                        } else {
                            Self::send_block_input_error(
                                &tx,
                                back_notification::BlockInputState::BlkOnFailed,
                                msg,
                            );
                        }
                    }
                    MessageInput::BlockOff => {
                        let (ok, msg) = crate::platform::block_input(false);
                        if ok {
                            block_input_mode = false;
                        } else {
                            Self::send_block_input_error(
                                &tx,
                                back_notification::BlockInputState::BlkOffFailed,
                                msg,
                            );
                        }
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    MessageInput::BlockOnPlugin(_peer) => {
                        let (ok, _msg) = crate::platform::block_input(true);
                        if ok {
                            block_input_mode = true;
                        }
                        let _r = PLUGIN_BLOCK_INPUT_TX_RX
                            .0
                            .lock()
                            .unwrap()
                            .send(block_input_mode);
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    MessageInput::BlockOffPlugin(_peer) => {
                        let (ok, _msg) = crate::platform::block_input(false);
                        if ok {
                            block_input_mode = false;
                        }
                        let _r = PLUGIN_BLOCK_INPUT_TX_RX
                            .0
                            .lock()
                            .unwrap()
                            .send(block_input_mode);
                    }
                },
                Err(err) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if block_input_mode {
                        let _ = crate::platform::block_input(true);
                    }
                    if std_mpsc::RecvTimeoutError::Disconnected == err {
                        break;
                    }
                }
            }
        }
        #[cfg(target_os = "macos")]
        release_session_modifiers(_conn_id);
        #[cfg(target_os = "linux")]
        clear_remapped_keycode();
        log::debug!("Input thread exited");
    }

    async fn post_seq_loop(mut rx: mpsc::UnboundedReceiver<(String, Value)>) {
        while let Some((url, v)) = rx.recv().await {
            allow_err!(Self::post_audit_async(url, v).await);
        }
        log::debug!("post_seq_loop exited");
    }

    async fn try_port_forward_loop(
        &mut self,
        rx_from_cm: &mut mpsc::UnboundedReceiver<Data>,
    ) -> ResultType<()> {
        let mut last_recv_time = Instant::now();
        if let Some(mut forward) = self.port_forward_socket.take() {
            log::info!("Running port forwarding loop");
            self.stream.set_raw();
            let mut hbbs_rx = crate::hbbs_http::sync::signal_receiver();
            loop {
                tokio::select! {
                    Some(data) = rx_from_cm.recv() => {
                        match data {
                            ipc::Data::Close => {
                                bail!("Close requested from connection manager");
                            }
                            #[cfg(target_os = "linux")]
                            ipc::Data::CmWindowClosed => {
                                bail!("Connection manager window closed");
                            }
                            ipc::Data::CmErr(e) => {
                                log::error!("Connection manager error: {e}");
                                bail!("{e}");
                            }
                            _ => {}
                        }
                    }
                    res = forward.next() => {
                        if let Some(res) = res {
                            last_recv_time = Instant::now();
                            self.stream.send_bytes(res?.into()).await?;
                        } else {
                            bail!("Forward reset by the peer");
                        }
                    },
                    res = self.stream.next() => {
                        if let Some(res) = res {
                            last_recv_time = Instant::now();
                            timeout(SEND_TIMEOUT_OTHER, forward.send(res?)).await??;
                        } else {
                            bail!("Stream reset by the peer");
                        }
                    },
                    _ = self.timer.tick() => {
                        if last_recv_time.elapsed() >= H1 {
                            bail!("Timeout");
                        }
                    }
                    Ok(conns) = hbbs_rx.recv() => {
                        if conns.contains(&self.inner.id) {
                            // todo: check reconnect
                            bail!("Closed manually by the web console");
                        }
                    }
                }
            }
        }
        Ok(())
    }

    async fn send_permission(&mut self, permission: Permission, enabled: bool) {
        let mut misc = Misc::new();
        misc.set_permission_info(PermissionInfo {
            permission: permission.into(),
            enabled,
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(msg_out).await;
    }

    async fn send_session_permission_response(
        &mut self,
        request_id: u64,
        name: String,
        enabled: bool,
        approved: bool,
        reason: &str,
    ) {
        let mut misc = Misc::new();
        misc.set_session_permission_response(SessionPermissionResponse {
            request_id,
            name,
            enabled,
            approved,
            reason: reason.to_owned(),
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        self.send(msg_out).await;
    }

    fn local_permission_enabled_for_request(&self, name: &str) -> bool {
        let option = match name {
            "keyboard" => keys::OPTION_ENABLE_KEYBOARD,
            "clipboard" => keys::OPTION_ENABLE_CLIPBOARD,
            "audio" => keys::OPTION_ENABLE_AUDIO,
            "file" | "file_transfer" => keys::OPTION_ENABLE_FILE_TRANSFER,
            "restart" => keys::OPTION_ENABLE_REMOTE_RESTART,
            "recording" => keys::OPTION_ENABLE_RECORD_SESSION,
            "block_input" => keys::OPTION_ENABLE_BLOCK_INPUT,
            "port_forward" => keys::OPTION_ENABLE_TUNNEL,
            "view_camera" => keys::OPTION_ENABLE_CAMERA,
            "terminal" => keys::OPTION_ENABLE_TERMINAL,
            _ => return false,
        };
        Self::permission(option, &self.control_permissions)
    }

    fn permission_request_denial_reason(&self, name: &str) -> Option<&'static str> {
        if name == "privacy_mode" {
            return Some("Privacy mode is available only for unattended access sessions.");
        }
        if switch_permission_from_name(name).is_none()
            && permission_request_connection_type(name).is_none()
        {
            return Some("Unknown permission requested.");
        }
        if !self.local_permission_enabled_for_request(name) {
            return Some("Permission is disabled on this device.");
        }
        None
    }

    fn session_permission_granted(&self, name: &str) -> bool {
        SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.grants.grant_active(name))
            .unwrap_or(false)
    }

    fn session_permission_suspended(&self, name: &str) -> bool {
        SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.grants.is_suspended(name))
            .unwrap_or(false)
    }

    fn suspend_session_permission(&self, name: &str) {
        if hbb_common::config::permission_regrant_without_prompt_enabled() {
            return;
        }
        if let Some(session) = SESSIONS.lock().unwrap().get_mut(&self.session_key()) {
            session.grants.suspend(name);
        }
    }

    fn resume_session_permission(&self, name: &str) {
        if let Some(session) = SESSIONS.lock().unwrap().get_mut(&self.session_key()) {
            session.grants.resume(name);
        }
    }

    /// A connection type the local user closed from the connection manager
    /// needs a new approval the next time it is opened.
    fn revoke_session_connection_grant_on_local_close(&self) {
        if hbb_common::config::permission_regrant_without_prompt_enabled() {
            return;
        }
        let conn_type = self.current_conn_type();
        if conn_type == AuthConnType::Remote {
            return;
        }
        if let Some(session) = SESSIONS.lock().unwrap().get_mut(&self.session_key()) {
            session
                .grants
                .revoke_connection(connection_type_grant_name(conn_type));
        }
    }

    fn session_connection_granted(&self, conn_type: AuthConnType) -> bool {
        let grant_name = connection_type_grant_name(conn_type);
        SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.grants.connection_types.contains(grant_name))
            .unwrap_or(false)
    }

    fn grant_session_permission(&self, name: &str) {
        if let Some(session) = SESSIONS.lock().unwrap().get_mut(&self.session_key()) {
            session.grants.grant(name);
        }
    }

    fn grant_session_connection(&self, conn_type: AuthConnType) {
        if let Some(session) = SESSIONS.lock().unwrap().get_mut(&self.session_key()) {
            session
                .grants
                .connection_types
                .insert(connection_type_grant_name(conn_type).to_owned());
        }
    }

    async fn apply_switch_permission(&mut self, name: &str, enabled: bool) {
        // Input and input blocking are never granted to a session that is not
        // a remote-desktop session (a later grant or an approved request
        // included).
        if enabled
            && matches!(name, "keyboard" | "block_input")
            && self
                .session_conn_type()
                .is_some_and(|conn_type| conn_type != AuthConnType::Remote)
        {
            log::warn!(
                "Not enabling {} for a {:?} session",
                name,
                self.session_conn_type()
            );
            return;
        }
        let applied = if name == "keyboard" {
            self.keyboard = enabled;
            if !enabled {
                self.revoke_remote_input_authorization();
            }
            self.send_permission(Permission::Keyboard, enabled).await;
            if let Some(s) = self.server.upgrade() {
                s.write().unwrap().subscribe(
                    super::clipboard_service::NAME,
                    self.inner.clone(),
                    self.can_sub_clipboard_service(),
                );
                #[cfg(feature = "unix-file-copy-paste")]
                s.write().unwrap().subscribe(
                    super::clipboard_service::FILE_NAME,
                    self.inner.clone(),
                    self.can_sub_file_clipboard_service(),
                );
                s.write().unwrap().subscribe(
                    NAME_CURSOR,
                    self.inner.clone(),
                    self.can_sub_cursor_tracking_services(),
                );
                s.write().unwrap().subscribe(
                    NAME_POS,
                    self.inner.clone(),
                    self.can_sub_cursor_tracking_services(),
                );
            }
            true
        } else if name == "clipboard" {
            self.clipboard = enabled;
            self.send_permission(Permission::Clipboard, enabled).await;
            if let Some(s) = self.server.upgrade() {
                s.write().unwrap().subscribe(
                    super::clipboard_service::NAME,
                    self.inner.clone(),
                    self.can_sub_clipboard_service(),
                );
            }
            true
        } else if name == "audio" {
            self.audio = enabled;
            self.send_permission(Permission::Audio, enabled).await;
            if self.authorized {
                if let Some(s) = self.server.upgrade() {
                    if self.is_authed_view_camera_conn() {
                        if self.voice_calling || !self.audio_enabled() {
                            s.write().unwrap().subscribe(
                                super::audio_service::NAME,
                                self.inner.clone(),
                                self.audio_enabled(),
                            );
                        }
                    } else {
                        s.write().unwrap().subscribe(
                            super::audio_service::NAME,
                            self.inner.clone(),
                            self.audio_enabled(),
                        );
                    }
                }
            }
            true
        } else if name == "file" {
            self.file = enabled;
            self.send_permission(Permission::File, enabled).await;
            #[cfg(feature = "unix-file-copy-paste")]
            if !enabled {
                self.try_empty_file_clipboard();
            }
            #[cfg(feature = "unix-file-copy-paste")]
            if let Some(s) = self.server.upgrade() {
                s.write().unwrap().subscribe(
                    super::clipboard_service::FILE_NAME,
                    self.inner.clone(),
                    self.can_sub_file_clipboard_service(),
                );
            }
            true
        } else if name == "restart" {
            self.restart = enabled;
            self.send_permission(Permission::Restart, enabled).await;
            true
        } else if name == "recording" {
            self.recording = enabled;
            self.send_permission(Permission::Recording, enabled).await;
            true
        } else if name == "block_input" {
            self.block_input = enabled;
            self.send_permission(Permission::BlockInput, enabled).await;
            true
        } else {
            false
        };
        if applied {
            self.send_to_cm(ipc::Data::PermissionUpdate {
                name: name.to_owned(),
                enabled,
            });
        }
    }

    fn cleanup_pending_permission_requests(&mut self) {
        self.pending_permission_requests.retain(|_, r| {
            r.requested_at.elapsed() < Duration::from_secs(PENDING_PERMISSION_REQUEST_TIMEOUT_SECS)
        });
        self.sync_input_pause();
    }

    fn has_active_pending_permission_request(&self) -> bool {
        self.pending_permission_requests.values().any(|request| {
            request.requested_at.elapsed()
                < Duration::from_secs(PENDING_PERMISSION_REQUEST_TIMEOUT_SECS)
        })
    }

    fn should_block_remote_control_for_permission_prompt(&self) -> bool {
        should_block_remote_control_for_permission_prompt(
            self.session_auth_kind,
            self.has_active_pending_permission_request(),
        ) || permission_prompt::should_pause_input(
            self.session_auth_kind.is_low_permission_support(),
            false,
            permission_prompt::global_prompt_active(),
        )
    }

    fn set_session_auth_kind(&mut self, auth_kind: SessionAuthKind) {
        self.session_auth_kind = auth_kind;
        self.input_pause
            .set_low_priv(auth_kind.is_low_permission_support());
        self.sync_input_pause();
    }

    /// Publishes this connection's own prompt state to its input thread.
    fn sync_input_pause(&self) {
        self.input_pause
            .set_own_prompt(should_block_remote_control_for_permission_prompt(
                self.session_auth_kind,
                self.has_active_pending_permission_request(),
            ));
    }

    /// Ends this session and starts the local client that connects back.
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn start_switch_sides(&mut self, connect_target: String, uuid: uuid::Uuid) -> bool {
        crate::server::insert_pending_switch_sides_uuid(connect_target.clone(), uuid);
        // The token travels over the local IPC, not on the command line.
        spawn_switch_sides_client(&connect_target);
        self.on_close("switch sides", false).await;
        false
    }

    /// Asks the local user before this device connects back to a peer.
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn request_switch_sides_approval(&mut self, connect_target: String, uuid: uuid::Uuid) {
        self.cleanup_pending_permission_requests();
        if self.pending_switch_sides.is_some() || self.pending_permission_requests.len() >= 16 {
            log::warn!("Ignored switch sides request: another prompt is already pending");
            return;
        }
        let mut request_id = LOCAL_PERMISSION_REQUEST_ID_BASE;
        while self.pending_permission_requests.contains_key(&request_id) {
            request_id += 1;
        }
        let guard =
            permission_prompt_overlay_available().then(permission_prompt::PromptGuard::register);
        let shown_at_ms = guard
            .as_ref()
            .map(permission_prompt::PromptGuard::started_ms)
            .unwrap_or_else(permission_prompt::mono_ms);
        self.pending_permission_requests.insert(
            request_id,
            PendingPermissionRequest {
                name: SWITCH_SIDES_PERMISSION.to_owned(),
                enabled: true,
                requested_at: Instant::now(),
                shown_at_ms,
                guard,
            },
        );
        self.pending_switch_sides = Some((request_id, connect_target, uuid));
        self.sync_input_pause();
        self.revoke_remote_input_authorization();
        log::info!(
            "Asking the local user to allow switching sides for {} session",
            self.session_auth_kind.as_str()
        );
        self.send_to_cm(ipc::Data::PermissionRequest {
            request_id,
            name: SWITCH_SIDES_PERMISSION.to_owned(),
            enabled: true,
        });
    }

    async fn approve_permission_request(&mut self, request_id: u64, name: String, enabled: bool) {
        if let Some(conn_type) = permission_request_connection_type(&name) {
            self.grant_session_connection(conn_type);
        } else if switch_permission_from_name(&name).is_some() {
            self.grant_session_permission(&name);
            self.apply_switch_permission(&name, enabled).await;
        }
        log::info!(
            "Approved permission request {}: {} -> {} for {} session",
            request_id,
            name,
            enabled,
            self.session_auth_kind.as_str()
        );
        self.send_session_permission_response(request_id, name, enabled, true, "")
            .await;
    }

    async fn deny_permission_request(
        &mut self,
        request_id: u64,
        name: String,
        enabled: bool,
        reason: &str,
    ) {
        log::warn!(
            "Denied permission request {}: {} -> {} for {} session: {}",
            request_id,
            name,
            enabled,
            self.session_auth_kind.as_str(),
            reason
        );
        self.send_session_permission_response(request_id, name, enabled, false, reason)
            .await;
    }

    async fn handle_session_permission_request(&mut self, request: SessionPermissionRequest) {
        self.cleanup_pending_permission_requests();
        let name = request.name;
        let enabled = request.enabled;
        let request_id = request.request_id;
        if request_id == 0 {
            return;
        }
        if !enabled {
            self.deny_permission_request(
                request_id,
                name,
                enabled,
                "Only enabling permissions can be requested.",
            )
            .await;
            return;
        }
        if let Some(reason) = self.permission_request_denial_reason(&name) {
            self.deny_permission_request(request_id, name, enabled, reason)
                .await;
            return;
        }

        let needs_approval = if let Some(conn_type) = permission_request_connection_type(&name) {
            connection_policy_denial_reason_with_grant(
                self.session_auth_kind,
                conn_type,
                self.session_connection_granted(conn_type),
            )
            .is_some()
        } else {
            switch_permission_policy_denial_reason_with_grant(
                self.session_auth_kind,
                &name,
                enabled,
                self.session_permission_granted(&name),
                self.session_permission_suspended(&name),
            )
            .is_some()
        };

        if !needs_approval {
            self.approve_permission_request(request_id, name, enabled)
                .await;
            return;
        }
        if let Some(reason) = permission_request_without_prompt(permission_prompt_ui_available()) {
            self.deny_permission_request(request_id, name, enabled, reason)
                .await;
            return;
        }

        if should_reject_additional_permission_request(
            self.session_auth_kind,
            self.has_active_pending_permission_request(),
        ) {
            self.deny_permission_request(
                request_id,
                name,
                enabled,
                "Another permission request is already pending.",
            )
            .await;
            return;
        }
        if self.pending_permission_requests.len() >= 16 {
            self.deny_permission_request(
                request_id,
                name,
                enabled,
                "Too many pending permission requests.",
            )
            .await;
            return;
        }
        if self.pending_permission_requests.contains_key(&request_id) {
            self.deny_permission_request(
                request_id,
                name,
                enabled,
                "Permission request id is already pending.",
            )
            .await;
            return;
        }
        let guard =
            permission_prompt_overlay_available().then(permission_prompt::PromptGuard::register);
        let shown_at_ms = guard
            .as_ref()
            .map(permission_prompt::PromptGuard::started_ms)
            .unwrap_or_else(permission_prompt::mono_ms);
        self.pending_permission_requests.insert(
            request_id,
            PendingPermissionRequest {
                name: name.clone(),
                enabled,
                requested_at: Instant::now(),
                shown_at_ms,
                guard,
            },
        );
        self.sync_input_pause();
        self.revoke_remote_input_authorization();
        log::info!(
            "Forwarding permission request {} ({}) from {} session to local user",
            request_id,
            permission_request_label(&name),
            self.session_auth_kind.as_str()
        );
        self.send_to_cm(ipc::Data::PermissionRequest {
            request_id,
            name,
            enabled,
        });
    }

    async fn handle_permission_request_result(
        &mut self,
        request_id: u64,
        name: String,
        enabled: bool,
        approved: bool,
    ) -> bool {
        self.cleanup_pending_permission_requests();
        let pending = self.pending_permission_requests.remove(&request_id);
        self.sync_input_pause();
        let Some(pending) = pending else {
            log::warn!("Ignoring unknown permission request result {}", request_id);
            return true;
        };
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if pending.name == SWITCH_SIDES_PERMISSION {
            let Some((pending_id, connect_target, uuid)) = self.pending_switch_sides.take() else {
                return true;
            };
            if pending_id != request_id {
                self.pending_switch_sides = Some((pending_id, connect_target, uuid));
                return true;
            }
            let expired = pending.requested_at.elapsed()
                >= Duration::from_secs(PENDING_PERMISSION_REQUEST_TIMEOUT_SECS);
            let tainted = permission_prompt::approval_blocked_by_input(
                approved,
                permission_prompt::PERMISSION_PROMPTS.low_priv_input_since(pending.shown_at_ms),
                hbb_common::config::permission_prompt_global_input_block_enabled(),
            );
            if !approved || expired || tainted {
                log::info!(
                    "Switch sides not started (approved={approved}, expired={expired}, input_during_prompt={tainted})"
                );
                return true;
            }
            return self.start_switch_sides(connect_target, uuid).await;
        }
        let (pending_name, pending_enabled, metadata_mismatch) =
            pending_permission_response_values(&pending, &name, enabled);
        let pending_name = pending_name.to_owned();
        if metadata_mismatch {
            log::warn!(
                "Permission request result metadata mismatch for {}: expected {} -> {}, got {} -> {}",
                request_id,
                pending_name,
                pending_enabled,
                name,
                enabled
            );
        }
        if pending.requested_at.elapsed() >= Duration::from_secs(120) {
            self.deny_permission_request(
                request_id,
                pending_name,
                pending_enabled,
                "Permission request expired.",
            )
            .await;
            return true;
        }
        if !approved {
            self.deny_permission_request(
                request_id,
                pending_name,
                pending_enabled,
                "Permission request declined.",
            )
            .await;
            return true;
        }
        if permission_prompt::approval_blocked_by_input(
            approved,
            permission_prompt::PERMISSION_PROMPTS.low_priv_input_since(pending.shown_at_ms),
            hbb_common::config::permission_prompt_global_input_block_enabled(),
        ) {
            self.deny_permission_request(
                request_id,
                pending_name,
                pending_enabled,
                "Remote input reached this device while the prompt was open; ask again.",
            )
            .await;
            return true;
        }
        if let Some(reason) = self.permission_request_denial_reason(&pending_name) {
            self.deny_permission_request(request_id, pending_name, pending_enabled, reason)
                .await;
            return true;
        }
        self.approve_permission_request(request_id, pending_name, pending_enabled)
            .await;
        true
    }

    fn apply_session_permission_defaults(&mut self) {
        macro_rules! apply {
            ($name:literal, $field:ident) => {{
                let suspended = self.session_permission_suspended($name);
                let allowed = !suspended
                    && session_default_permission(self.session_auth_kind, $name, self.$field);
                if self.$field != allowed {
                    self.$field = allowed;
                }
            }};
        }

        apply!("keyboard", keyboard);
        apply!("clipboard", clipboard);
        apply!("audio", audio);
        apply!("file", file);
        apply!("restart", restart);
        apply!("recording", recording);
        apply!("block_input", block_input);
    }

    fn effective_permission_updates(&self) -> Vec<(Permission, bool)> {
        vec![
            (Permission::Keyboard, self.keyboard),
            (Permission::Clipboard, self.clipboard),
            (Permission::Audio, self.audio),
            (Permission::File, self.file),
            (Permission::Restart, self.restart),
            (Permission::Recording, self.recording),
            (Permission::BlockInput, self.block_input),
        ]
    }

    async fn send_permission_updates(&mut self, updates: Vec<(Permission, bool)>) {
        for (permission, enabled) in updates {
            self.send_permission(permission, enabled).await;
        }
    }

    fn current_conn_type(&self) -> AuthConnType {
        conn_type_from_selectors(
            self.file_transfer.is_some(),
            self.port_forward_socket.is_some() || !self.port_forward_address.is_empty(),
            self.view_camera,
            self.terminal,
        )
    }

    fn session_connection_policy_denial_reason(&self) -> Option<&'static str> {
        let conn_type = self.current_conn_type();
        connection_policy_denial_reason_with_grant(
            self.session_auth_kind,
            conn_type,
            self.session_connection_granted(conn_type),
        )
    }

    async fn check_privacy_mode_on(&mut self) -> bool {
        if privacy_mode::is_in_privacy_mode() {
            self.send_login_error("Someone turns on privacy mode, exit")
                .await;
            false
        } else {
            true
        }
    }

    async fn check_whitelist(&mut self, addr: &SocketAddr) -> bool {
        if !crate::common::ip_allowed_by_whitelist(&Config::get_option("whitelist"), addr.ip()) {
            self.send_login_error("Your ip is blocked by the peer")
                .await;
            Self::post_alarm_audit(
                AlarmAuditType::IpWhitelist, //"ip whitelist",
                json!({ "ip":addr.ip() }),
            );
            return false;
        }
        true
    }

    async fn on_open(&mut self, addr: SocketAddr) -> bool {
        log::debug!("#{} Connection opened from {}.", self.inner.id, addr);
        if !self.check_whitelist(&addr).await {
            return false;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if crate::is_server() && Config::get_option("allow-only-conn-window-open") == "Y" {
            if !crate::check_process("", !crate::platform::is_root()) {
                self.send_login_error("The main window is not open").await;
                return false;
            }
        }
        self.ip = addr.ip().to_string();
        let mut msg_out = Message::new();
        msg_out.set_hash(self.hash.clone());
        self.send(msg_out).await;
        self.get_api_server();
        self.post_conn_audit(json!({
            "ip": addr.ip(),
            "action": "new",
        }));
        true
    }

    fn get_api_server(&mut self) {
        self.server_audit_conn = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "conn".to_owned(),
        );
        self.server_audit_file = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "file".to_owned(),
        );
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn switch_sides_connect_target(
        &self,
        request: &hbb_common::message_proto::SwitchSidesRequest,
    ) -> Option<String> {
        let peer_ip = self
            .ip
            .split('%')
            .next()
            .unwrap_or(&self.ip)
            .parse::<std::net::IpAddr>()
            .ok();
        let direct = peer_ip.and_then(|peer_ip| {
            crate::common::direct_access_endpoint_for_peer_ip(&request.direct_endpoints, peer_ip)
        });
        let inferred = peer_ip.and_then(|peer_ip| {
            let port = crate::common::get_direct_access_port();
            (port > 0 && port <= u16::MAX as i32)
                .then(|| crate::common::format_direct_access_endpoint(peer_ip, port))
        });
        let allow_id_relay = Config::allow_id_relay_server();
        let target = switch_sides_target(
            direct,
            inferred,
            allow_id_relay,
            &self.lr.my_id,
            &Config::get_option("custom-rendezvous-server"),
        );
        match &target {
            Some(target) => log::info!("switch sides route: {target}"),
            None => log::warn!("switch sides: no acceptable route to the requesting peer"),
        }
        target
    }

    fn post_conn_audit(&self, v: Value) {
        if self.server_audit_conn.is_empty() {
            return;
        }
        let url = self.server_audit_conn.clone();
        let mut v = v;
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["conn_id"] = json!(self.inner.id);
        v["session_id"] = json!(self.lr.session_id);
        allow_err!(self.tx_post_seq.send((url, v)));
    }

    fn get_files_for_audit(job_type: fs::JobType, mut files: Vec<FileEntry>) -> Vec<(String, i64)> {
        files
            .drain(..)
            .map(|f| {
                (
                    if job_type == fs::JobType::Printer {
                        "Remote print".to_owned()
                    } else {
                        f.name
                    },
                    f.size as _,
                )
            })
            .collect()
    }

    fn post_file_audit(
        &self,
        r#type: FileAuditType,
        path: &str,
        files: Vec<(String, i64)>,
        info: Value,
    ) {
        if self.server_audit_file.is_empty() {
            return;
        }
        let url = self.server_audit_file.clone();
        let file_num = files.len();
        let mut files = files;
        files.sort_by(|a, b| b.1.cmp(&a.1));
        files.truncate(10);
        let is_file = files.len() == 1 && files[0].0.is_empty();
        let mut info = info;
        info["ip"] = json!(self.ip.clone());
        info["name"] = json!(self.lr.my_name.clone());
        info["num"] = json!(file_num);
        info["files"] = json!(files);
        let v = json!({
            "id":json!(Config::get_id()),
            "uuid":json!(crate::encode64(hbb_common::get_uuid())),
            "peer_id":json!(self.lr.my_id),
            "type": r#type as i8,
            "path":path,
            "is_file":is_file,
            "info":json!(info).to_string(),
        });
        tokio::spawn(async move {
            allow_err!(Self::post_audit_async(url, v).await);
        });
    }

    pub fn post_alarm_audit(typ: AlarmAuditType, info: Value) {
        let url = crate::get_audit_server(
            Config::get_option("api-server"),
            Config::get_option("custom-rendezvous-server"),
            "alarm".to_owned(),
        );
        if url.is_empty() {
            return;
        }
        let mut v = Value::default();
        v["id"] = json!(Config::get_id());
        v["uuid"] = json!(crate::encode64(hbb_common::get_uuid()));
        v["typ"] = json!(typ as i8);
        v["info"] = serde_json::Value::String(info.to_string());
        tokio::spawn(async move {
            allow_err!(Self::post_audit_async(url, v).await);
        });
    }

    #[inline]
    async fn post_audit_async(url: String, v: Value) -> ResultType<String> {
        crate::post_request(url, v.to_string(), "").await
    }

    fn normalize_port_forward_target(pf: &mut PortForward) -> (String, bool) {
        let mut is_rdp = false;
        if pf.host == "RDP" && pf.port == 0 {
            pf.host = "localhost".to_owned();
            pf.port = 3389;
            is_rdp = true;
        }
        if pf.host.is_empty() {
            pf.host = "localhost".to_owned();
        }
        (format!("{}:{}", pf.host, pf.port), is_rdp)
    }

    async fn connect_port_forward_if_needed(&mut self) -> bool {
        if self.port_forward_socket.is_some() {
            return true;
        }
        let Some(target) =
            port_forward_connect_target(self.current_conn_type(), &self.port_forward_address)
        else {
            return true;
        };
        let mut addr = target.to_owned();
        let is_rdp = self.port_forward_rdp;
        match timeout(3000, TcpStream::connect(&addr)).await {
            Ok(Ok(sock)) => {
                self.port_forward_socket = Some(Framed::new(sock, BytesCodec::new()));
                true
            }
            Ok(Err(e)) => {
                log::warn!("Port forward connect failed for {}: {}", addr, e);
                if is_rdp {
                    addr = "RDP".to_owned();
                }
                self.send_login_error(format!(
                    "Failed to access remote {}. Please make sure it is reachable/open.",
                    addr
                ))
                .await;
                false
            }
            Err(e) => {
                log::warn!("Port forward connect timed out for {}: {}", addr, e);
                if is_rdp {
                    addr = "RDP".to_owned();
                }
                self.send_login_error(format!(
                    "Failed to access remote {}. Please make sure it is reachable/open.",
                    addr
                ))
                .await;
                false
            }
        }
    }

    async fn deny_session_connection(&mut self, reason: &'static str) {
        log::warn!(
            "Denied {} connection for {} session: {}",
            conn_type_label(self.current_conn_type()),
            self.session_auth_kind.as_str(),
            reason
        );
        self.send_login_error(reason).await;
        sleep(1.).await;
    }

    // Returns whether this connection should be kept alive.
    // `true` does not necessarily mean authorization succeeded (e.g. REQUIRE_2FA case).
    async fn send_logon_response_and_keep_alive(&mut self) -> bool {
        if self.authorized {
            return true;
        }
        if self.require_2fa.is_some() && !self.is_recent_session(true) && !self.from_switch {
            self.require_2fa.as_ref().map(|totp| {
                let bot = crate::auth_2fa::TelegramBot::get();
                let bot = match bot {
                    Ok(Some(bot)) => bot,
                    Err(err) => {
                        log::error!("Failed to get telegram bot: {}", err);
                        return;
                    }
                    _ => return,
                };
                let code = totp.generate_current();
                if let Ok(code) = code {
                    let text = format!(
                        "2FA code: {}\n\nA new connection has been established to your device with ID {}. The source IP address is {}.",
                        code,
                        Config::get_id(),
                        self.ip,
                    );
                    tokio::spawn(async move {
                        if let Err(err) =
                            crate::auth_2fa::send_2fa_code_to_telegram(&text, bot).await
                        {
                            log::error!("Failed to send 2fa code to telegram bot: {}", err);
                        }
                    });
                }
            });
            self.two_factor_gate.challenge_sent();
            self.send_login_error(crate::client::REQUIRE_2FA).await;
            // Keep the connection alive so the client can continue with 2FA.
            return true;
        }
        self.two_factor_gate.finished();
        if let Some(reason) = self.session_connection_policy_denial_reason() {
            self.deny_session_connection(reason).await;
            return false;
        }
        // Access has been accepted by now: this is where the account is checked.
        if let Some(keep_alive) = self.prepare_terminal_login_for_authorization(true).await {
            return keep_alive;
        }
        self.apply_session_permission_defaults();
        #[cfg(all(target_os = "linux", feature = "drm"))]
        if self.switch_to_wayland_sign_in().await {
            return false;
        }
        #[cfg(target_os = "linux")]
        let greeter_capture = if self.is_remote() && crate::platform::linux::is_login_screen_wayland() {
            let probe = tokio::task::spawn_blocking(super::greeter::probe).await;
            match probe.unwrap_or_else(|error| Err(error.into())) {
                Ok(capture) => capture,
                Err(error) => {
                    log::warn!("Physical Wayland greeter capture could not start: {error}");
                    self.send_login_error(format!("Wayland greeter capture could not start: {error}"))
                        .await;
                    return false;
                }
            }
        } else {
            None
        };
        #[cfg(target_os = "linux")]
        if let Some(capture) = greeter_capture.as_ref() {
            self.greeter_view = true;
            if self.keyboard {
                match capture.connect_input() {
                    Ok(input) => self.greeter_input = Some(input),
                    Err(error) => log::info!("Physical GDM input unavailable: {error}"),
                }
            }
            self.keyboard = self.greeter_input.is_some();
            self.disable_keyboard = self.options_in_login.as_ref().is_some_and(|options| {
                options.disable_keyboard.enum_value_or_default() == BoolOption::Yes
            });
            self.clipboard = false;
            self.audio = false;
            self.file = false;
            self.restart = false;
            self.recording = false;
            self.block_input = false;
        }
        let permission_updates = self.effective_permission_updates();
        log::info!(
            "Authorized connection {} as {} session, effective permissions: keyboard={}, clipboard={}, audio={}, file={}, restart={}, recording={}, block_input={}",
            self.inner.id(),
            self.session_auth_kind.as_str(),
            self.keyboard,
            self.clipboard,
            self.audio,
            self.file,
            self.restart,
            self.recording,
            self.block_input
        );
        if !self.connect_port_forward_if_needed().await {
            return false;
        }
        // The consent check above ran before the awaits that prepared this
        // connection; check the grant again for the type it ends up with.
        if let Some(reason) = self.session_connection_policy_denial_reason() {
            self.port_forward_socket = None;
            self.deny_session_connection(reason).await;
            return false;
        }
        self.authorized = true;
        #[cfg(target_os = "linux")]
        let greeter_display = greeter_capture.map(|capture| {
            let display = capture.display.clone();
            capture.publish();
            display
        });
        #[cfg(not(target_os = "linux"))]
        let greeter_display: Option<DisplayInfo> = None;
        self.prelogin_ticket = None;
        raii::activate_control_permissions(self.inner.id(), &self.control_permissions);
        let auth_conn_type = self.current_conn_type();
        let conn_type = conn_type_audit_code(auth_conn_type);
        self.authed_conn_id = Some(self::raii::AuthedConnID::new(
            self.inner.id(),
            auth_conn_type,
            self.session_key(),
            self.session_auth_kind,
            self.tx_from_authed.clone(),
            #[cfg(target_os = "linux")]
            self.greeter_view,
            self.inner.tx.clone(),
            self.lr.clone(),
        ));
        self.session_last_recv_time = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.last_recv_time.clone());
        self.post_conn_audit(
            json!({"peer": ((&self.lr.my_id, &self.lr.my_name)), "type": conn_type}),
        );
        #[allow(unused_mut)]
        let mut username = crate::platform::get_active_username();
        let mut res = LoginResponse::new();
        let mut pi = PeerInfo {
            username: username.clone(),
            version: VERSION.to_owned(),
            ..Default::default()
        };

        #[cfg(not(target_os = "android"))]
        {
            pi.hostname = crate::whoami_hostname();
            pi.platform = hbb_common::whoami::platform().to_string();
        }
        #[cfg(target_os = "android")]
        {
            pi.hostname = DEVICE_NAME.lock().unwrap().clone();
            pi.platform = "Android".into();
        }
        let mut platform_additions = serde_json::Map::new();
        platform_additions.insert("full_version".into(), json!(crate::FULL_VERSION));
        // Transport-independent support advertisement; old peers ignore it.
        platform_additions.insert("support_video_reference_refresh".into(), json!(true));
        platform_additions.insert("display_set_starts_capture".into(), json!(true));
        platform_additions.insert("support_resource_mode".into(), json!(true));
        #[cfg(target_os = "linux")]
        {
            // Keep the session's protocol for logout. The active seat can
            // already be switching when the connection manager closes.
            self.wayland_session = crate::platform::current_is_wayland();
            if self.wayland_session {
                platform_additions.insert("is_wayland".into(), json!(true));
            }
            #[cfg(target_os = "linux")]
            if crate::platform::is_headless_allowed() {
                if linux_desktop_manager::is_headless() {
                    platform_additions.insert("headless".into(), json!(true));
                }
            }
        }
        #[cfg(target_os = "windows")]
        {
            platform_additions.insert(
                "is_installed".into(),
                json!(crate::platform::is_installed()),
            );
            if crate::platform::is_installed() {
                platform_additions.extend(virtual_display_manager::get_platform_additions());
            }
            platform_additions.insert(
                "supported_privacy_mode_impl".into(),
                json!(privacy_mode::get_supported_privacy_mode_impl()),
            );
            platform_additions.insert("support_capture_backend".into(), json!(true));
        }
        #[cfg(target_os = "macos")]
        {
            platform_additions.insert(
                "supported_privacy_mode_impl".into(),
                json!(privacy_mode::get_supported_privacy_mode_impl()),
            );
        }

        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        {
            let is_both_windows = cfg!(target_os = "windows")
                && self.lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            #[cfg(feature = "unix-file-copy-paste")]
            let is_unix_and_peer_supported = crate::is_support_file_copy_paste(&self.lr.version);
            #[cfg(not(feature = "unix-file-copy-paste"))]
            let is_unix_and_peer_supported = false;
            let is_both_macos = cfg!(target_os = "macos")
                && self.lr.my_platform == hbb_common::whoami::Platform::MacOS.to_string();
            let is_peer_support_paste_if_macos =
                crate::is_support_file_paste_if_macos(&self.lr.version);
            let has_file_clipboard = is_both_windows
                || (is_unix_and_peer_supported
                    && (!is_both_macos || is_peer_support_paste_if_macos));
            platform_additions.insert("has_file_clipboard".into(), json!(has_file_clipboard));
        }

        #[cfg(any(target_os = "windows", target_os = "linux"))]
        {
            platform_additions.insert("support_view_camera".into(), json!(true));
        }

        if !platform_additions.is_empty() {
            pi.platform_additions = serde_json::to_string(&platform_additions).unwrap_or("".into());
        }

        if self.port_forward_socket.is_some() {
            let mut msg_out = Message::new();
            res.set_peer_info(pi);
            msg_out.set_login_response(res);
            self.send(msg_out).await;
            self.send_permission_updates(permission_updates).await;
            return true;
        }
        #[cfg(target_os = "linux")]
        if self.is_remote() && greeter_display.is_none() {
            let mut msg = "".to_string();
            if crate::platform::linux::is_login_screen_wayland() {
                msg = crate::client::LOGIN_SCREEN_WAYLAND.to_owned()
            } else {
                let dtype = crate::platform::linux::get_display_server();
                if dtype != crate::platform::linux::DISPLAY_SERVER_X11
                    && dtype != crate::platform::linux::DISPLAY_SERVER_WAYLAND
                {
                    msg = format!(
                        "Unsupported display server type \"{}\", x11 or wayland expected",
                        dtype
                    );
                }
            }
            if !msg.is_empty() {
                res.set_error(msg);
                let mut msg_out = Message::new();
                msg_out.set_login_response(res);
                self.send(msg_out).await;
                return true;
            }
        }
        #[allow(unused_mut)]
        let mut sas_enabled = false;
        #[cfg(windows)]
        if crate::platform::is_root() {
            sas_enabled = true;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if self.file_transfer.is_some() {
            if crate::platform::is_prelogin() {
                // }|| self.tx_to_cm.send(ipc::Data::Test).is_err() {
                username = "".to_owned();
            }
        }
        #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        PLUGIN_BLOCK_INPUT_TXS
            .lock()
            .unwrap()
            .insert(self.lr.my_id.clone(), self.tx_input.clone());

        // Terminal feature is supported on desktop only
        #[allow(unused_mut)]
        let mut terminal = cfg!(not(any(target_os = "android", target_os = "ios")));
        #[cfg(target_os = "windows")]
        {
            terminal = terminal && portable_pty::win::check_support().is_ok();
        }
        pi.username = username;
        pi.sas_enabled = sas_enabled;
        pi.features = Some(Features {
            privacy_mode: privacy_mode::is_privacy_mode_supported(),
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            terminal,
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            keyboard: Some(KeyboardCapabilities {
                protocol_version: hbb_common::keyboard::KEYBOARD_INPUT_PROTOCOL_VERSION,
                committed_text: true,
                physical_keyboard_family: cfg!(target_os = "macos"),
                physical_key: cfg!(any(
                    target_os = "windows",
                    target_os = "linux",
                    target_os = "macos"
                )),
                modifier_sync: false,
                clipboard_text_fallback: false,
                secure_desktop_text: cfg!(target_os = "windows"),
                max_committed_text_bytes: hbb_common::keyboard::MAX_COMMITTED_TEXT_BYTES as u32,
                layout_aware_text: cfg!(target_os = "windows"),
                ..Default::default()
            })
            .into(),
            ..Default::default()
        })
        .into();

        let mut sub_service = false;
        #[allow(unused_mut)]
        let mut wait_session_id_confirm = false;
        #[cfg(windows)]
        if !self.terminal {
            self.handle_windows_specific_session(&mut pi, &mut wait_session_id_confirm);
        }
        if self.file_transfer.is_some() || self.terminal {
            res.set_peer_info(pi);
        } else if self.view_camera {
            let supported_encoding =
                supported_encoding_with_movie_mode(scrap::codec::Encoder::supported_encoding());
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();

            pi.displays = camera::Cameras::all_info().unwrap_or(Vec::new());
            pi.current_display = camera::PRIMARY_CAMERA_IDX as _;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                pi.resolutions = Some(SupportedResolutions {
                    resolutions: camera::Cameras::get_camera_resolution(
                        pi.current_display as usize,
                    )
                    .ok()
                    .into_iter()
                    .collect(),
                    ..Default::default()
                })
                .into();
            }
            res.set_peer_info(pi);
            self.update_codec_on_login();
        } else {
            let encoding = if self.uses_greeter_png() {
                // VP9 is the baseline codec and has no flag in SupportedEncoding.
                SupportedEncoding::default()
            } else {
                scrap::codec::Encoder::supported_encoding()
            };
            let supported_encoding = supported_encoding_with_movie_mode(encoding);
            self.last_supported_encoding = Some(supported_encoding.clone());
            log::info!("peer info supported_encoding: {:?}", supported_encoding);
            pi.encoding = Some(supported_encoding).into();
            // An Xrandr query can block the greeter login response after logout.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            let greeter_resolution = greeter_display.as_ref().map(|display| Resolution {
                width: display.width,
                height: display.height,
                ..Default::default()
            });
            let display_result = if let Some(display) = greeter_display {
                super::display_service::publish_displays(std::slice::from_ref(&display));
                Ok((vec![display], 0))
            } else {
                let screen_prompt = super::display_service::is_inited_msg();
                #[cfg(windows)]
                {
                    crate::platform::windows::log_lock_screen_state("connection-login");
                    super::display_service::log_windows_displays("connection-login");
                }
                try_activate_screen().await;
                let displays = super::display_service::update_get_sync_displays_on_login();
                match screen_prompt {
                    #[cfg(target_os = "linux")]
                    Some(message) if scrap::wayland::pipewire::has_restore_token() => {
                        // A valid restore token usually opens capture before a picker is needed.
                        tokio::pin!(displays);
                        match time::timeout(Duration::from_secs(3), &mut displays).await {
                            Ok(result) => result,
                            Err(_) => {
                                self.send(message).await;
                                displays.await
                            }
                        }
                    }
                    Some(message) => {
                        self.send(message).await;
                        displays.await
                    }
                    None => displays.await,
                }
            };
            match display_result {
                Err(err) => {
                    res.set_error(format!("{}", err));
                }
                Ok((displays, primary_display_idx)) => {
                    // For compatibility with old versions, we need to send the displays to the peer.
                    // But the displays may be updated later, before creating the video capturer.
                    #[cfg(target_os = "macos")]
                    {
                        self.retina.set_displays(&displays);
                    }
                    self.display_idx = primary_display_idx;
                    pi.displays = displays;
                    pi.current_display = self.display_idx as _;
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        pi.resolutions = Some(SupportedResolutions {
                            resolutions: match greeter_resolution {
                                Some(resolution) => vec![resolution],
                                None => pi
                                    .displays
                                    .get(self.display_idx)
                                    .map(|d| crate::platform::resolutions(&d.name))
                                    .unwrap_or_default(),
                            },
                            ..Default::default()
                        })
                        .into();
                    }
                    res.set_peer_info(pi);
                    sub_service = true;

                    #[cfg(target_os = "linux")]
                    {
                        // use rdp_input when uinput is not available in wayland. Ex: flatpak
                        if !self.greeter_view && input_service::wayland_use_rdp_input() {
                            let _ = setup_rdp_input().await;
                        }
                    }
                }
            }
            self.on_remote_authorized();
        }
        let mut msg_out = Message::new();
        msg_out.set_login_response(res);
        self.send(msg_out).await;
        self.send_permission_updates(permission_updates).await;
        if let Some(o) = self.options_in_login.take() {
            let o = match self.session_conn_type() {
                Some(conn_type) => super::session_scope::scoped_option(conn_type, &o),
                None => o,
            };
            self.update_options(&o, true).await;
        }
        if let Some((dir, show_hidden)) = self.file_transfer.clone() {
            // A file-transfer session never controls the keyboard and mouse.
            self.keyboard = false;
            let dir = if !dir.is_empty() && std::path::Path::new(&dir).is_dir() {
                &dir
            } else {
                ""
            };
            if !wait_session_id_confirm {
                self.read_dir(dir, show_hidden);
            } else {
                self.delayed_read_dir = Some((dir.to_owned(), show_hidden));
            }
        } else if self.terminal {
            self.keyboard = false;
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            self.init_terminal_service().await;
        } else if self.view_camera {
            if !wait_session_id_confirm {
                self.try_sub_camera_displays();
            }
            self.keyboard = false;
            self.send_permission(Permission::Keyboard, false).await;
        } else if sub_service {
            if !wait_session_id_confirm {
                self.try_sub_monitor_services();
            }
        }
        true
    }

    #[cfg(all(target_os = "linux", feature = "drm"))]
    async fn switch_to_wayland_sign_in(&mut self) -> bool {
        if !self.is_remote()
            || !self.peer_keyboard_enabled()
            || self.options_in_login.as_ref().is_some_and(|options| {
                options.disable_keyboard.enum_value_or_default() == BoolOption::Yes
            })
            || !crate::ipc::drm::enabled()
        {
            return false;
        }
        static LAST_SWITCH: tokio::sync::Mutex<Option<(String, Instant, bool)>> =
            tokio::sync::Mutex::const_new(None);
        let mut last_switch = LAST_SWITCH.lock().await;
        let sign_in = match tokio::task::spawn_blocking(super::greeter::GdmSignIn::prepare).await {
            Ok(Ok(Some(sign_in))) => sign_in,
            Ok(Ok(None)) => return false,
            Ok(Err(error)) => {
                log::warn!("Could not prepare the Wayland sign-in screen: {error}");
                return false;
            }
            Err(error) => {
                log::warn!("Wayland sign-in preparation stopped: {error}");
                return false;
            }
        };
        if self.session_connection_policy_denial_reason().is_some()
            || self.session_permission_suspended("keyboard")
        {
            return false;
        }
        const SWITCH_WINDOW: Duration = Duration::from_secs(5);
        let reason = crate::client::WAYLAND_SIGN_IN_SWITCHING;
        if let Some((id, at, started)) = last_switch.as_ref() {
            if id == &sign_in.session_id && at.elapsed() < SWITCH_WINDOW {
                if *started {
                    self.close_for_wayland_transition(reason, false).await;
                }
                return *started;
            }
        }
        let session_id = sign_in.session_id.clone();
        // Send before switching seats since the supervisor replaces this server.
        self.send_close_reason(reason).await;
        let result = tokio::task::spawn_blocking(move || sign_in.show())
            .await
            .unwrap_or_else(|error| Err(error.into()));
        *last_switch = Some((session_id, Instant::now(), result.is_ok()));
        match result {
            Ok(()) => {
                log::info!("Opened the physical GDM sign-in screen for an authenticated viewer")
            }
            Err(error) => log::warn!("Could not open the physical GDM sign-in screen: {error}"),
        }
        self.on_close(reason, false).await;
        true
    }

    fn try_sub_camera_displays(&mut self) {
        if let Some(s) = self.server.upgrade() {
            let mut s = s.write().unwrap();

            s.try_add_primary_camera_service();
            s.add_camera_connection(self.inner.clone());
        }
    }

    #[inline]
    fn is_remote(&self) -> bool {
        self.file_transfer.is_none()
            && self.port_forward_socket.is_none()
            && !self.view_camera
            && !self.terminal
    }

    fn try_sub_monitor_services(&mut self) {
        let is_remote = self.is_remote();
        if is_remote && !self.services_subed {
            self.services_subed = true;
            if let Some(s) = self.server.upgrade() {
                let mut noperms = Vec::new();
                let can_sub_clipboard = self.can_sub_clipboard_service();
                #[cfg(feature = "unix-file-copy-paste")]
                let can_sub_file_clipboard = self.can_sub_file_clipboard_service();
                #[cfg(not(feature = "unix-file-copy-paste"))]
                let can_sub_file_clipboard = false;
                if !self.can_sub_cursor_tracking_services() {
                    noperms.push(NAME_CURSOR);
                    noperms.push(NAME_POS);
                }
                if !self.follow_remote_window {
                    noperms.push(NAME_WINDOW_FOCUS);
                }
                if !can_sub_clipboard {
                    noperms.push(super::clipboard_service::NAME);
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if !can_sub_file_clipboard {
                    noperms.push(super::clipboard_service::FILE_NAME);
                }
                if !self.audio_enabled() {
                    noperms.push(super::audio_service::NAME);
                }
                let monitor_service_name =
                    video_service::get_service_name(VideoSource::Monitor, self.display_idx);
                log::info!(
                    "#{} diag monitor subscribe start: service={}, display_idx={}, keyboard={}, show_remote_cursor={}, follow_remote_window={}, clipboard={}, file_clipboard={}, audio={}, noperms={:?}",
                    self.inner.id(),
                    monitor_service_name,
                    self.display_idx,
                    self.peer_keyboard_enabled(),
                    self.show_remote_cursor,
                    self.follow_remote_window,
                    can_sub_clipboard,
                    can_sub_file_clipboard,
                    self.audio_enabled(),
                    noperms
                );
                let mut s = s.write().unwrap();
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                let _h = try_start_record_cursor_pos();
                self.auto_disconnect_timer = Self::get_auto_disconenct_timer();
                s.try_add_monitor_service(self.display_idx);
                s.add_monitor_connection(self.inner.clone(), &noperms, self.display_idx);
                log::info!(
                    "#{} diag monitor subscribe added: service={}, services_subed={}, auto_disconnect_timer={}",
                    self.inner.id(),
                    monitor_service_name,
                    self.services_subed,
                    self.auto_disconnect_timer.is_some()
                );
            }
        }
    }

    #[cfg(windows)]
    fn handle_windows_specific_session(
        &mut self,
        pi: &mut PeerInfo,
        wait_session_id_confirm: &mut bool,
    ) {
        let sessions = crate::platform::get_available_sessions(true);
        if let Some(current_sid) = crate::platform::get_current_process_session_id() {
            if crate::platform::is_installed()
                && crate::platform::is_share_rdp()
                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                && sessions.len() > 1
                && sessions.iter().any(|e| e.sid == current_sid)
                && get_version_number(&self.lr.version) >= get_version_number("1.2.4")
            {
                pi.windows_sessions = Some(WindowsSessions {
                    sessions,
                    current_sid,
                    ..Default::default()
                })
                .into();
                *wait_session_id_confirm = true;
            }
        }
    }

    fn on_remote_authorized(&mut self) {
        self.update_codec_on_login();
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        if config::option2bool(
            "allow-remove-wallpaper",
            &Config::get_option("allow-remove-wallpaper"),
        ) {
            // multi connections set once
            let mut wallpaper = WALLPAPER_REMOVER.lock().unwrap();
            if wallpaper.is_none() {
                match crate::platform::WallPaperRemover::new() {
                    Ok(remover) => {
                        *wallpaper = Some(remover);
                    }
                    Err(e) => {
                        log::info!("create wallpaper remover failed: {:?}", e);
                    }
                }
            }
        }
    }

    fn peer_keyboard_enabled(&self) -> bool {
        self.keyboard && !self.disable_keyboard
    }

    #[inline]
    fn can_sub_cursor_tracking_services(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.greeter_view {
            return false;
        }
        cursor_tracking_allowed(self.peer_keyboard_enabled(), self.show_remote_cursor)
    }

    fn clipboard_enabled(&self) -> bool {
        self.clipboard && !self.disable_clipboard
    }

    #[inline]
    fn can_sub_clipboard_service(&self) -> bool {
        text_clipboard_allowed(self.clipboard_enabled(), self.peer_keyboard_enabled())
            && crate::clipboard::is_local_to_remote_clipboard_allowed(ClipboardSide::Host)
    }

    #[inline]
    fn can_apply_remote_clipboard(&self) -> bool {
        text_clipboard_allowed(self.clipboard_enabled(), self.peer_keyboard_enabled())
            && crate::clipboard::is_remote_to_local_clipboard_allowed(ClipboardSide::Host)
    }

    fn audio_enabled(&self) -> bool {
        self.audio && !self.disable_audio
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    fn file_transfer_enabled(&self) -> bool {
        self.file && self.enable_file_transfer
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    fn can_sub_file_clipboard_service(&self) -> bool {
        file_clipboard_allowed(
            self.clipboard_enabled(),
            self.file_transfer_enabled(),
            &crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER),
        )
    }

    fn try_start_cm(&mut self, peer_id: String, name: String, authorized: bool) {
        let cm_auth_kind = if authorized {
            self.session_auth_kind
        } else {
            SessionAuthKind::ClickApproval
        };
        log::info!(
            "#{} start connection manager: peer_id={}, peer_name={}, platform={}, version={}, authorized={}, auth_kind={}",
            self.inner.id(),
            peer_id,
            name,
            self.lr.my_platform,
            self.lr.version,
            authorized,
            cm_auth_kind.as_str()
        );
        self.send_to_cm(ipc::Data::Login {
            id: self.inner.id(),
            is_file_transfer: self.file_transfer.is_some(),
            is_view_camera: self.view_camera,
            is_terminal: self.terminal,
            port_forward: self.port_forward_address.clone(),
            peer_id,
            name,
            avatar: self.lr.avatar.clone(),
            authorized,
            keyboard: session_default_permission(cm_auth_kind, "keyboard", self.keyboard),
            clipboard: session_default_permission(cm_auth_kind, "clipboard", self.clipboard),
            audio: session_default_permission(cm_auth_kind, "audio", self.audio),
            file: session_default_permission(cm_auth_kind, "file", self.file),
            file_transfer_enabled: session_default_permission(cm_auth_kind, "file", self.file),
            restart: session_default_permission(cm_auth_kind, "restart", self.restart),
            recording: session_default_permission(cm_auth_kind, "recording", self.recording),
            block_input: session_default_permission(cm_auth_kind, "block_input", self.block_input),
            from_switch: self.from_switch,
        });
    }

    #[inline]
    fn send_to_cm(&mut self, data: ipc::Data) {
        if self.tx_to_cm.send(data).is_err() {
            log::warn!(
                "#{} failed to send ipc data to connection manager",
                self.inner.id()
            );
        }
    }

    #[inline]
    fn send_fs(&mut self, data: ipc::FS) {
        self.send_to_cm(ipc::Data::FS(data));
    }

    async fn send_login_error<T: std::string::ToString>(&mut self, err: T) {
        let mut msg_out = Message::new();
        let mut res = LoginResponse::new();
        res.set_error(err.to_string());
        if err.to_string() == crate::client::REQUIRE_2FA {
            res.enable_trusted_devices = Self::enable_trusted_devices();
        }
        msg_out.set_login_response(res);
        self.send(msg_out).await;
    }

    #[inline]
    pub fn send_block_input_error(
        s: &Sender,
        state: back_notification::BlockInputState,
        details: String,
    ) {
        let mut misc = Misc::new();
        let mut back_notification = BackNotification {
            details,
            ..Default::default()
        };
        back_notification.set_block_input_state(state);
        misc.set_back_notification(back_notification);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        s.send((Instant::now(), Arc::new(msg_out))).ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_mouse(
        &self,
        msg: MouseEvent,
        conn_id: i32,
        username: String,
        argb: u32,
        simulate: bool,
        show_cursor: bool,
    ) {
        self.tx_input
            .send(MessageInput::Mouse(InputMouse {
                msg,
                conn_id,
                username,
                argb,
                simulate,
                show_cursor,
            }))
            .ok();
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_pointer(&self, msg: PointerDeviceEvent, conn_id: i32) {
        self.tx_input
            .send(MessageInput::Pointer((msg, conn_id)))
            .ok();
    }

    fn authorize_remote_input(&mut self, kind: RemoteInputKind) -> RemoteInputDecision {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let show_cursor = self.show_my_cursor;
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let show_cursor = false;
        // Only a remote-desktop session controls input; any other session type
        // is denied here whatever its permission flags say.
        let not_remote_session = self
            .session_conn_type()
            .is_some_and(|conn_type| conn_type != AuthConnType::Remote);
        let outcome = self.remote_input_authorization.evaluate(
            kind,
            self.is_authed_view_camera_conn() || not_remote_session,
            self.should_block_remote_control_for_permission_prompt(),
            self.peer_keyboard_enabled(),
            show_cursor,
        );
        if outcome.reset_required {
            self.reset_platform_remote_input_state();
        }
        outcome.decision
    }

    fn revoke_remote_input_authorization(&mut self) {
        if self.remote_input_authorization.revoke() {
            self.reset_platform_remote_input_state();
        }
    }

    fn reset_platform_remote_input_state(&mut self) {
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        self.release_pressed_modifiers_via_input();
        #[cfg(target_os = "android")]
        self.release_android_remote_input_state();
    }

    #[cfg(target_os = "android")]
    fn release_android_remote_input_state(&mut self) {
        for key in self.pressed_modifiers.drain() {
            let Some(control_key) = map_key_to_control_key(&key) else {
                continue;
            };
            let mut event = KeyEvent::new();
            event.set_control_key(control_key);
            event.mode = KeyboardMode::Legacy.into();
            event.down = false;
            match event.write_to_bytes() {
                Ok(data) => {
                    if let Err(error) = call_main_service_key_event(&data) {
                        log::debug!("Failed to release Android remote modifier: {error}");
                    }
                }
                Err(error) => {
                    log::debug!("Failed to encode Android remote modifier release: {error}");
                }
            }
        }
        if let Err(error) = call_main_service_release_input() {
            log::debug!("Failed to reset Android remote input state: {error}");
        }
    }

    fn keyboard_input_allowed(&mut self) -> bool {
        if self.authorize_remote_input(RemoteInputKind::Keyboard) != RemoteInputDecision::Control {
            if !self.is_authed_view_camera_conn() {
                self.update_auto_disconnect_timer();
            }
            return false;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
        true
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn accept_keyboard_input(&mut self, input: &KeyboardInput) -> bool {
        if let Err(error) = hbb_common::keyboard::validate_keyboard_input(input) {
            log::warn!(
                "Rejected Keyboard V2 input: sequence={}, reason={}",
                input.sequence,
                error
            );
            return false;
        }
        if !matches!(
            input.union.as_ref(),
            Some(keyboard_input::Union::CommittedText(_))
                | Some(keyboard_input::Union::PhysicalKey(_))
        ) {
            log::warn!(
                "Rejected unsupported Keyboard V2 payload: sequence={}",
                input.sequence
            );
            return false;
        }

        let previous_epoch = self.keyboard_input_receive_state.epoch;
        let previous_sequence = self.keyboard_input_receive_state.last_sequence;
        match update_keyboard_input_sequence(
            &mut self.keyboard_input_receive_state,
            input.input_epoch,
            input.sequence,
        ) {
            KeyboardInputSequenceDecision::ResetEpoch => {
                if previous_epoch != 0 {
                    self.release_pressed_modifiers_via_input();
                }
                true
            }
            KeyboardInputSequenceDecision::RejectDuplicateOrStale => {
                log::warn!(
                    "Rejected duplicate or stale Keyboard V2 input: epoch={}, sequence={}, last={}",
                    input.input_epoch,
                    input.sequence,
                    previous_sequence
                );
                false
            }
            KeyboardInputSequenceDecision::Accept => {
                if input.sequence > previous_sequence.saturating_add(1) {
                    log::debug!(
                        "Keyboard V2 sequence gap: epoch={}, sequence={}, last={}",
                        input.input_epoch,
                        input.sequence,
                        previous_sequence
                    );
                }
                true
            }
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_keyboard_v2(&mut self, input: KeyboardInput) {
        match input.union {
            Some(keyboard_input::Union::CommittedText(text)) => {
                for _ in 0..text.delete_before_graphemes {
                    let mut event = KeyEvent::new();
                    event.set_control_key(ControlKey::Backspace);
                    event.mode = KeyboardMode::Legacy.into();
                    event.press = true;
                    self.dispatch_key_event(event);
                }
                for _ in 0..text.delete_after_graphemes {
                    let mut event = KeyEvent::new();
                    event.set_control_key(ControlKey::Delete);
                    event.mode = KeyboardMode::Legacy.into();
                    event.press = true;
                    self.dispatch_key_event(event);
                }
                if !text.text.is_empty() {
                    let mut event = KeyEvent::new();
                    event.set_seq(text.text);
                    event.mode = KeyboardMode::Translate.into();
                    event.scan_code_text = false;
                    event.source_language_tag = text.source_language_tag;
                    event.source_layout_type = text.source_layout_type;
                    event.source_layout_text = text.prefer_physical;
                    self.dispatch_key_event(event);
                }
            }
            Some(keyboard_input::Union::PhysicalKey(key)) => {
                let Some(event) = physical_key_to_key_event(&key) else {
                    log::warn!(
                        "Rejected unmappable Keyboard V2 HID usage: sequence={}, usage=0x{:x}",
                        input.sequence,
                        key.usb_hid_usage
                    );
                    return;
                };
                self.dispatch_key_event(event);
            }
            _ => {}
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn dispatch_key_event(&mut self, mut me: KeyEvent) {
        if me.mode.enum_value_or_default() == KeyboardMode::Map {
            let Ok(family) = me.keyboard_family.enum_value() else {
                return;
            };
            if me.usb_hid_usage != 0 {
                if !crate::keyboard_hid::valid_usage(me.usb_hid_usage) {
                    return;
                }
                let Some(code) = platform_keycode_from_usb_hid(me.usb_hid_usage, family) else {
                    return;
                };
                me.set_chr(code);
            }
        }
        #[cfg(target_os = "linux")]
        if self.greeter_view {
            self.send_greeter_input(|input| input.key(&me));
            return;
        }
        if is_enter(&me) {
            CLICK_TIME.store(get_time(), Ordering::SeqCst);
        }

        // macOS accounts for both native and V2 modifiers after the queue's
        // permission check, where overlapping connections can be reconciled.
        #[cfg(target_os = "macos")]
        let is_press = me.press;
        #[cfg(not(target_os = "macos"))]
        let is_press = Self::track_modifier(&mut self.pressed_modifiers, &me);
        if is_press {
            match me.union {
                Some(key_event::Union::Unicode(_)) | Some(key_event::Union::Seq(_)) => {
                    self.input_key(me, false);
                }
                _ => self.input_key(me, true),
            }
        } else {
            self.input_key(me, false);
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn track_modifier(held: &mut HashSet<rdev::Key>, me: &KeyEvent) -> bool {
        let key = match me.mode.enum_value() {
            Ok(KeyboardMode::Map) => Some(crate::keyboard::keycode_to_rdev_key(me.chr())),
            Ok(KeyboardMode::Translate) => {
                if let Some(key_event::Union::Chr(code)) = me.union {
                    Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                } else {
                    None
                }
            }
            _ => None,
        }
        .filter(crate::keyboard::is_modifier);

        let is_press = if cfg!(target_os = "linux") {
            (me.press || me.down) && !(crate::is_modifier(me) || key.is_some())
        } else {
            me.press
        };

        if let Some(key) = key {
            // Native and V2 key-downs both need cleanup. A synthetic tap
            // already includes its release and must not leave a held key.
            if me.down && !is_press {
                held.insert(key);
            } else {
                held.remove(&key);
            }
        }

        is_press
    }

    #[cfg(target_os = "macos")]
    fn release_pressed_modifiers_via_input(&mut self) {
        self.tx_input.send(MessageInput::ReleaseModifiers).ok();
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn release_pressed_modifiers_via_input(&mut self) {
        #[cfg(target_os = "linux")]
        if self.greeter_view {
            self.send_greeter_input(super::greeter::GreeterInput::reset);
            return;
        }
        let pressed = self.pressed_modifiers.drain().collect::<Vec<_>>();
        for key in pressed {
            if let Some(code) = platform_keycode_from_rdev_key(key) {
                let mut event = KeyEvent::new();
                event.set_chr(code);
                event.mode = KeyboardMode::Map.into();
                self.input_key(event, false);
            } else {
                rdev::simulate(&rdev::EventType::KeyRelease(key)).ok();
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn send_greeter_input(
        &mut self,
        send: impl FnOnce(&mut super::greeter::GreeterInput) -> std::io::Result<()>,
    ) {
        if let Some(input) = self.greeter_input.as_mut() {
            if let Err(error) = send(input) {
                log::info!("Physical GDM input disconnected: {error}");
                self.greeter_input = None;
                self.keyboard = false;
            }
        }
    }

    #[inline]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn input_key(&self, msg: KeyEvent, press: bool) {
        // to-do: if is the legacy mode, and the key is function key "LockScreen".
        // Switch to the primary display.
        self.tx_input.send(MessageInput::Key((msg, press))).ok();
    }

    fn verify_h1(&self, h1: &[u8]) -> bool {
        let mut hasher2 = Sha256::new();
        hasher2.update(h1);
        hasher2.update(self.hash.challenge.as_bytes());
        // A normal `==` on slices may short-circuit on the first mismatch, which can leak how many leading
        // bytes matched via timing. In typical remote scenarios this is difficult to exploit due to network
        // jitter, changing challenges, and login attempt throttling, but a constant-time comparison here is
        // low-cost defensive programming.
        constant_time_eq(&hasher2.finalize()[..], &self.lr.password[..])
    }

    fn validate_password_plain(&self, password: &str) -> bool {
        if password.is_empty() {
            return false;
        }

        let mut hasher = Sha256::new();
        hasher.update(password.as_bytes());
        hasher.update(self.hash.salt.as_bytes());
        let h1_plain = hasher.finalize();
        self.verify_h1(&h1_plain[..])
    }

    fn validate_password_storage(&self, storage: &str) -> bool {
        if storage.is_empty() {
            return false;
        }

        // Use strict decode success to detect hashed storage.
        // If decode fails, treat as legacy plaintext storage for compatibility.
        if let Some(h1) = decode_permanent_password_h1_from_storage(storage) {
            return self.verify_h1(&h1[..]);
        }

        // Legacy plaintext storage path.
        self.validate_password_plain(storage)
    }

    // This is coarse brute-force protection for the current temporary password value.
    // We only care whether the active temporary password itself was presented correctly,
    // not whether later authorization steps succeed. A successful temporary-password
    // match clears this state immediately, and the counter also resets whenever the
    // temporary password changes or is rotated.
    fn check_update_temporary_password(&self, temporary_password_success: bool) {
        const MAX_CONSECUTIVE_FAILURES: i32 = 10;
        #[derive(Default)]
        struct State {
            password: String,
            failures: i32,
        }
        lazy_static::lazy_static! {
            static ref TEMPORARY_PASSWORD_FAILURES: Mutex<State> =
                Mutex::new(State::default());
        }

        if !password::temporary_enabled() {
            return;
        }

        let mut state = TEMPORARY_PASSWORD_FAILURES.lock().unwrap();
        let current_password = password::temporary_password();
        if current_password.is_empty() {
            return;
        }
        if state.password != current_password {
            state.password = current_password;
            state.failures = 0;
        }

        if temporary_password_success {
            state.failures = 0;
            return;
        }
        state.failures += 1;

        if state.failures < MAX_CONSECUTIVE_FAILURES {
            return;
        }

        password::update_temporary_password();
        let new_password = password::temporary_password();
        log::warn!(
            "Temporary password rotated after too many consecutive wrong attempts: failures={}, ip={}",
            state.failures,
            self.ip,
        );
        state.password = new_password;
        state.failures = 0;
    }

    fn update_or_insert_session_auth(
        &mut self,
        auth_kind: SessionAuthKind,
        password: Option<String>,
        tfa: Option<bool>,
    ) {
        self.set_session_auth_kind(auth_kind);
        raii::AuthedConnID::update_or_insert_session(
            self.session_key(),
            password,
            tfa,
            Some(auth_kind),
        );
    }

    fn validate_password(&mut self, allow_permanent_password: bool) -> bool {
        if password::temporary_enabled() {
            let password = password::temporary_password();
            if self.validate_password_plain(&password) {
                self.update_or_insert_session_auth(
                    SessionAuthKind::OneTimePassword,
                    Some(password),
                    Some(false),
                );
                self.check_update_temporary_password(true);
                return true;
            }
        }
        if password::permanent_enabled() || allow_permanent_password {
            let print_fallback = || {
                if allow_permanent_password && !password::permanent_enabled() {
                    log::info!("Permanent password accepted via logon-screen fallback");
                }
            };
            // Since hashed storage uses a prefix-based encoding, a hard plaintext that
            // happens to look like hashed storage could be mis-detected. Validate local storage
            // and hard/preset plaintext via separate paths to avoid that ambiguity.
            let (local_storage, _) = Config::get_local_permanent_password_storage_and_salt();
            if !local_storage.is_empty() {
                if self.validate_password_storage(&local_storage) {
                    print_fallback();
                    self.update_or_insert_session_auth(
                        SessionAuthKind::UnattendedPassword,
                        None,
                        None,
                    );
                    return true;
                }
            } else {
                let hard = config::HARD_SETTINGS
                    .read()
                    .unwrap()
                    .get("password")
                    .cloned()
                    .unwrap_or_default();
                if !hard.is_empty() && self.validate_password_plain(&hard) {
                    print_fallback();
                    self.update_or_insert_session_auth(
                        SessionAuthKind::UnattendedPassword,
                        None,
                        None,
                    );
                    return true;
                }
            }
        }
        false
    }

    fn is_recent_session(&mut self, tfa: bool) -> bool {
        SESSIONS
            .lock()
            .unwrap()
            .retain(|_, s| s.last_recv_time.lock().unwrap().elapsed() < SESSION_TIMEOUT);
        let session = SESSIONS
            .lock()
            .unwrap()
            .get(&self.session_key())
            .map(|s| s.to_owned());
        // last_recv_time is a mutex variable shared with connection, can be updated lively.
        if let Some(session) = session {
            if !self.lr.password.is_empty()
                && (tfa && session.tfa
                    || !tfa && self.validate_password_plain(&session.random_password))
            {
                self.set_session_auth_kind(session.auth_kind);
                log::info!("is recent session");
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn is_permission_enabled_locally(enable_prefix_option: &str) -> bool {
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            let access_mode = Config::get_option("access-mode");
            if access_mode == "full" {
                return true;
            } else if access_mode == "view" {
                return false;
            }
        }
        config::option2bool(
            enable_prefix_option,
            &Config::get_option(enable_prefix_option),
        )
    }

    fn permission(
        enable_prefix_option: &str,
        control_permissions: &Option<ControlPermissions>,
    ) -> bool {
        use hbb_common::rendezvous_proto::control_permissions::Permission;
        if let Some(control_permissions) = control_permissions {
            let permission = match enable_prefix_option {
                keys::OPTION_ENABLE_KEYBOARD => Some(Permission::keyboard),
                keys::OPTION_ENABLE_REMOTE_PRINTER => Some(Permission::remote_printer),
                keys::OPTION_ENABLE_CLIPBOARD => Some(Permission::clipboard),
                keys::OPTION_ENABLE_FILE_TRANSFER => Some(Permission::file),
                keys::OPTION_ENABLE_AUDIO => Some(Permission::audio),
                keys::OPTION_ENABLE_CAMERA => Some(Permission::camera),
                keys::OPTION_ENABLE_TERMINAL => Some(Permission::terminal),
                keys::OPTION_ENABLE_TUNNEL => Some(Permission::tunnel),
                keys::OPTION_ENABLE_REMOTE_RESTART => Some(Permission::restart),
                keys::OPTION_ENABLE_RECORD_SESSION => Some(Permission::recording),
                keys::OPTION_ENABLE_BLOCK_INPUT => Some(Permission::block_input),
                _ => None,
            };
            if let Some(permission) = permission {
                if let Some(enabled) =
                    crate::get_control_permission(control_permissions.permissions, permission)
                {
                    return enabled;
                }
            }
        }
        Self::is_permission_enabled_locally(enable_prefix_option)
    }

    fn uses_greeter_png(&self) -> bool {
        #[cfg(target_os = "linux")]
        return self.greeter_view && super::greeter::uses_png_capture();
        #[cfg(not(target_os = "linux"))]
        false
    }

    fn update_codec_on_login(&mut self) {
        use scrap::codec::{Encoder, EncodingUpdate::*};
        if self.uses_greeter_png() {
            let feedback = self
                .lr
                .option
                .as_ref()
                .and_then(|option| option.supported_decoding.as_ref())
                .is_some_and(|decoding| decoding.video_feedback);
            self.set_video_feedback_capability(feedback);
            Encoder::update(NewOnlyVP9(self.inner.id()));
            log::info!("Physical GDM PNG capture uses software VP9");
            return;
        }
        if let Some(o) = self.lr.clone().option.as_ref() {
            if let Some(q) = o.supported_decoding.clone().take() {
                log::info!(
                    "#{} supported_decoding on login: h264={}, h265={}, vp9={}, av1={}, video_feedback={}, prefer={:?}",
                    self.inner.id(),
                    q.ability_h264,
                    q.ability_h265,
                    q.ability_vp9,
                    q.ability_av1,
                    q.video_feedback,
                    q.prefer.enum_value_or(PreferCodec::Auto)
                );
                self.set_video_feedback_capability(q.video_feedback);
                Encoder::update(Update(self.inner.id(), q));
                log::info!(
                    "#{} diag negotiated codec on login: codec={:?}, usable={:?}",
                    self.inner.id(),
                    Encoder::negotiated_codec(),
                    Encoder::usable_encoding()
                );
            } else {
                log::info!(
                    "#{} supported_decoding missing on login, forcing VP9 only",
                    self.inner.id()
                );
                Encoder::update(NewOnlyVP9(self.inner.id()));
                log::info!(
                    "#{} diag negotiated codec on login: codec={:?}, usable={:?}",
                    self.inner.id(),
                    Encoder::negotiated_codec(),
                    Encoder::usable_encoding()
                );
            }
        } else {
            log::info!(
                "#{} login options missing, forcing VP9 only",
                self.inner.id()
            );
            Encoder::update(NewOnlyVP9(self.inner.id()));
            log::info!(
                "#{} diag negotiated codec on login: codec={:?}, usable={:?}",
                self.inner.id(),
                Encoder::negotiated_codec(),
                Encoder::usable_encoding()
            );
        }
    }

    #[inline]
    fn enable_trusted_devices() -> bool {
        config::option2bool(
            keys::OPTION_ENABLE_TRUSTED_DEVICES,
            &Config::get_option(keys::OPTION_ENABLE_TRUSTED_DEVICES),
        )
    }

    // The selectors reset here decide the connection type, so every
    // pre-authorization `LoginRequest` starts from a clean slate instead of adding
    // to what an earlier request left behind.
    fn reset_session_scope_for_login(&mut self) {
        self.file_transfer = None;
        self.view_camera = false;
        self.inner.video_source = VideoSource::Monitor;
        self.terminal = false;
        self.terminal_persistent = false;
        self.terminal_service_id.clear();
        self.port_forward_address.clear();
        self.port_forward_rdp = false;
    }

    async fn handle_login_request_without_validation(&mut self, lr: &LoginRequest) {
        self.lr = lr.clone();
        self.peer_argb = crate::str2color(&format!("{}{}", &lr.my_id, &lr.my_platform), 0xff);
        if let Some(o) = lr.option.as_ref() {
            self.options_in_login = Some(o.clone());
        }
        if self.require_2fa.is_some() && !lr.hwid.is_empty() && Self::enable_trusted_devices() {
            let devices = Config::get_trusted_devices();
            if let Some(device) = devices.iter().find(|d| d.hwid == lr.hwid) {
                if !device.outdate()
                    && device.id == lr.my_id
                    && device.name == lr.my_name
                    && device.platform == lr.my_platform
                {
                    log::info!("2FA bypassed by trusted devices");
                    self.require_2fa = None;
                }
            }
        }
        self.video_ack_required = lr.video_ack_required;
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn try_start_cm_ipc(&mut self) {
        if let Some(p) = self.start_cm_ipc_para.take() {
            tokio::spawn(async move {
                #[cfg(windows)]
                let tx_from_cm_clone = p.tx_from_cm.clone();
                if let Err(err) = start_ipc(
                    p.rx_to_cm,
                    p.tx_from_cm,
                    p.rx_desktop_ready,
                    p.tx_cm_stream_ready,
                )
                .await
                {
                    log::warn!("ipc to connection manager exit: {}", err);
                    // https://github.com/rustdesk/rustdesk-server-pro/discussions/382#discussioncomment-10525725, cm may start failed
                    #[cfg(windows)]
                    if !crate::platform::is_prelogin()
                        && !err.to_string().contains(crate::platform::EXPLORER_EXE)
                        && !crate::hbbs_http::sync::is_pro()
                    {
                        allow_err!(tx_from_cm_clone.send(Data::CmErr(err.to_string())));
                    }
                }
            });
            #[cfg(all(windows, feature = "flutter"))]
            std::thread::spawn(move || {
                if crate::is_server() && !crate::check_process("--tray", false) {
                    crate::platform::run_as_user(vec!["--tray"]).ok();
                }
            });
        }
    }

    fn handle_video_feedback(&mut self, feedback: VideoFeedback) {
        if !valid_video_feedback(&feedback) {
            log::warn!(
                "#{} ignored invalid video feedback: display={}, stream_id={}, received={}, decoded={}, render_submitted={}, queue={}, dropped={}",
                self.inner.id(),
                feedback.display,
                feedback.stream_id,
                feedback.received_frame_id,
                feedback.decoded_frame_id,
                feedback.render_submitted_frame_id,
                feedback.queue_depth_frames,
                feedback.dropped_frames
            );
            return;
        }

        let previous = self
            .video_feedback_by_display
            .get(&feedback.display)
            .cloned();
        if previous
            .as_ref()
            .is_some_and(|state| video_feedback_regressed(&state.feedback, &feedback))
        {
            log::warn!(
                "#{} ignored regressed video feedback: display={}, stream_id={}, received={}, decoded={}, render_submitted={}, dropped={}",
                self.inner.id(),
                feedback.display,
                feedback.stream_id,
                feedback.received_frame_id,
                feedback.decoded_frame_id,
                feedback.render_submitted_frame_id,
                feedback.dropped_frames
            );
            return;
        }
        if previous.is_none() && self.video_feedback_by_display.len() >= MAX_VIDEO_FEEDBACK_DISPLAYS
        {
            log::warn!(
                "#{} ignored video feedback for excess display {}",
                self.inner.id(),
                feedback.display
            );
            return;
        }

        // Revision 084 viewers already send valid feedback but predate the
        // explicit capability bit. Accept the message itself as proof.
        self.set_video_feedback_capability(true);
        let video_service_name =
            video_service::get_service_name(self.video_source(), feedback.display as usize);
        video_service::VIDEO_QOS
            .lock()
            .unwrap()
            .user_video_feedback(self.inner.id(), &video_service_name, &feedback);

        let now = Instant::now();
        let new_stream = previous
            .as_ref()
            .map(|state| state.feedback.stream_id != feedback.stream_id)
            .unwrap_or(true);
        let dropped_increased = previous
            .as_ref()
            .map(|state| feedback.dropped_frames > state.feedback.dropped_frames)
            .unwrap_or(feedback.dropped_frames > 0);
        let should_log = new_stream
            || dropped_increased
            || previous.as_ref().map_or(true, |state| {
                now.saturating_duration_since(state.last_log) >= VIDEO_FEEDBACK_LOG_INTERVAL
            });
        let last_log = if should_log {
            now
        } else {
            previous.as_ref().map(|state| state.last_log).unwrap_or(now)
        };

        if should_log {
            log::info!(
                "#{} diag video feedback: display={}, stream_id={}, received={}, decoded={}, render_submitted={}, queue={}, decode_us={}, render_submit_us={}, dropped={}, new_stream={}",
                self.inner.id(),
                feedback.display,
                feedback.stream_id,
                feedback.received_frame_id,
                feedback.decoded_frame_id,
                feedback.render_submitted_frame_id,
                feedback.queue_depth_frames,
                feedback.decode_time_us,
                feedback.render_submit_time_us,
                feedback.dropped_frames,
                new_stream
            );
        }
        self.video_feedback_by_display.insert(
            feedback.display,
            VideoFeedbackDiagnostics {
                feedback: feedback.clone(),
                last_log,
            },
        );
        if self.video_delivery.on_feedback(&feedback, now)
            && video_service::VIDEO_QOS
                .lock()
                .unwrap()
                .user_video_frame_rendered_for_service(
                    self.inner.id(),
                    &video_service_name,
                    feedback.stream_id,
                )
        {
            log::info!(
                "#{} diag video stream first render submitted: display={}, stream_id={}, frame_id={}",
                self.inner.id(),
                feedback.display,
                feedback.stream_id,
                feedback.render_submitted_frame_id
            );
        }
    }

    fn handle_video_reference_refresh(&mut self, request: VideoReferenceRefresh) {
        let now = Instant::now();
        #[cfg(feature = "quic-transport")]
        let previous_delivery_state = self.video_delivery.snapshot_display(request.display);
        self.video_delivery.set_answer_loss_after_keyframe(
            Config::get_option(config::keys::OPTION_VIDEO_RECOVERY_AFTER_KEYFRAME) != "N",
        );
        let result =
            self.video_delivery
                .on_reference_refresh_request(&request, now, self.network_delay);
        if should_record_transport_loss(&result) && request.dropped_frames > 0 {
            video_service::VIDEO_QOS
                .lock()
                .unwrap()
                .user_transport_loss(
                    self.inner.id(),
                    VideoTransportLossSample {
                        display: request.display,
                        stream_id: request.stream_id,
                        received_frame_id: request.received_frame_id,
                        dropped_frames: request.dropped_frames,
                    },
                );
        }
        match result {
            Ok(Some(action)) => {
                #[cfg(feature = "quic-transport")]
                if let Some(stats) = self.stream.quic_stats() {
                    if should_coalesce_quic_strict_refresh(
                        &request,
                        stats.reliable_keyframe_last_mark,
                    ) {
                        if let Some(mark) = stats.reliable_keyframe_last_mark {
                            log::warn!(
                                "#{} coalesced strict video reference refresh with reliable keyframe already in flight: display={}, stream_id={}, received={}, barrier_epoch={}, keyframe_age_us={}, generation={}",
                                self.inner.id(),
                                request.display,
                                request.stream_id,
                                request.received_frame_id,
                                mark.barrier_epoch,
                                mark.age_us,
                                action.recovery_generation,
                            );
                        }
                        return;
                    }
                    if should_suppress_quic_advisory_refresh(
                        request.dropped_frames,
                        request.strict_recovery,
                        action.recovery_reissue,
                        stats.congestion_window_bytes,
                        stats.reliable_keyframe_last_bytes,
                        previous_delivery_state
                            .as_ref()
                            .is_some_and(|state| state.viewer_continues_deltas_after_loss),
                    ) {
                        self.video_delivery
                            .restore_display(request.display, previous_delivery_state);
                        log::warn!(
                            "#{} suppressed advisory video reference refresh under QUIC congestion without consuming recovery state: display={}, stream_id={}, received={}, dropped={}, cwnd={}, reliable_keyframe_last_bytes={}, required_cwnd={}, generation={}",
                            self.inner.id(),
                            request.display,
                            request.stream_id,
                            request.received_frame_id,
                            request.dropped_frames,
                            stats.congestion_window_bytes,
                            stats.reliable_keyframe_last_bytes,
                            stats
                                .reliable_keyframe_last_bytes
                                .saturating_mul(QUIC_ADVISORY_REFRESH_CWND_MULTIPLIER),
                            action.recovery_generation,
                        );
                        return;
                    }
                }
                log::warn!(
                    "#{} diag video reference refresh request accepted: display={}, stream_id={}, received={}, dropped={}, strict={}, sent={}, decoded={}, render_submitted={}, stalled_ms={}, previous_phase={:?}, generation={}, reissue={}",
                    self.inner.id(),
                    request.display,
                    request.stream_id,
                    request.received_frame_id,
                    request.dropped_frames,
                    request.strict_recovery,
                    action.highest_sent_frame_id,
                    action.highest_decoded_frame_id,
                    action.highest_render_submitted_frame_id,
                    action.stalled_ms,
                    action.previous_phase,
                    action.recovery_generation,
                    action.recovery_reissue
                );
                self.refresh_video_reference(action.display as usize);
            }
            Ok(None) => {
                log::debug!(
                    "#{} suppressed video reference refresh in current recovery cycle or cooldown: display={}, stream_id={}, received={}, dropped={}, strict={}",
                    self.inner.id(),
                    request.display,
                    request.stream_id,
                    request.received_frame_id,
                    request.dropped_frames,
                    request.strict_recovery,
                );
            }
            Err(reason) => {
                log::warn!(
                    "#{} ignored video reference refresh: reason={}, display={}, stream_id={}, received={}, dropped={}, strict={}",
                    self.inner.id(),
                    reason.as_str(),
                    request.display,
                    request.stream_id,
                    request.received_frame_id,
                    request.dropped_frames,
                    request.strict_recovery,
                );
            }
        }
    }

    fn sample_quic_video_admission(&mut self, now: Instant) {
        #[cfg(feature = "quic-transport")]
        {
            let Some(stats) = self.stream.quic_stats() else {
                return;
            };
            let snapshot = QuicVideoSenderSnapshot {
                replacements: stats.video_sender_replacements,
                reference_resets: stats.video_sender_reference_resets,
                reliable_keyframes: stats.reliable_keyframes_sent,
                lost_packets: stats.lost_packets,
                sent_packets: stats.sent_packets,
            };
            if let Some(previous) = self.quic_video_sender_snapshot {
                let replacements =
                    transport_counter_delta(snapshot.replacements, previous.replacements);
                let reference_resets =
                    transport_counter_delta(snapshot.reference_resets, previous.reference_resets);
                if replacements > 0 || reference_resets > 0 {
                    log::warn!(
                        "#{} diag QUIC video sender replacement: replacements_delta={}, replacements_total={}, reference_resets_delta={}, reference_resets_total={}, reliable_keyframes_delta={}, lost_packets_delta={}, sent_packets_delta={}, cwnd={}, queued_bytes={}, queue_budget_bytes={}",
                        self.inner.id(),
                        replacements,
                        snapshot.replacements,
                        reference_resets,
                        snapshot.reference_resets,
                        transport_counter_delta(
                            snapshot.reliable_keyframes,
                            previous.reliable_keyframes,
                        ),
                        transport_counter_delta(snapshot.lost_packets, previous.lost_packets),
                        transport_counter_delta(snapshot.sent_packets, previous.sent_packets),
                        stats.congestion_window_bytes,
                        stats.datagram_send_buffer_queued,
                        stats.video_datagram_queue_budget,
                    );
                }
            }
            self.quic_video_sender_snapshot = Some(snapshot);
            if self.effective_movie_mode != EffectiveMovieMode::Full {
                return;
            }
            let sample = VideoDatagramAdmissionSample {
                rejected_active: stats.video_datagram_frames_rejected_active,
                frames_sent: stats.video_datagram_frames_sent,
                queue_delay_us: stats.video_datagram_queue_delay_us,
                queue_budget_bytes: stats.video_datagram_queue_budget,
                queued_bytes: stats.datagram_send_buffer_queued,
                datagram_bytes_p99: stats.video_datagram_frame_bytes_p99,
                required_bytes_p99: stats.video_datagram_required_bytes_p99,
            };
            video_service::VIDEO_QOS
                .lock()
                .unwrap()
                .user_datagram_admission_for_user_at(self.inner.id(), sample, now.into());
        }
    }

    fn movie_transport_capable(&self) -> bool {
        #[cfg(feature = "quic-transport")]
        if let Some(stats) = self.stream.quic_stats() {
            return full_movie_quic_features_capable(
                stats.application_protocol,
                stats.reliable_keyframes,
                stats.reliable_keyframe_barrier,
            );
        }
        false
    }

    fn refresh_effective_movie_mode(&mut self) -> VideoProfile {
        let transport_capable = self.movie_transport_capable();
        let feedback_capable = self
            .video_feedback_capable
            .load(std::sync::atomic::Ordering::Relaxed);
        let service = video_service::get_service_name(self.video_source(), self.display_idx);
        let (profile, full_movie_mode) = {
            let mut qos = video_service::VIDEO_QOS.lock().unwrap();
            qos.user_movie_transport_capability(self.inner.id(), transport_capable);
            (
                qos.shared_requested_profile(&service)
                    .unwrap_or(self.requested_video_profile),
                qos.full_movie_mode(&service),
            )
        };
        self.effective_movie_mode = match profile {
            VideoProfile::Standard | VideoProfile::Text => EffectiveMovieMode::Off,
            VideoProfile::Movie
                if scrap::codec::host_resource_mode()
                    != hbb_common::resource_policy::ResourceMode::Normal =>
            {
                EffectiveMovieMode::ResourceLimited
            }
            VideoProfile::Movie if !MOVIE_MODE_HOST_CAPABLE => EffectiveMovieMode::UnsupportedPeer,
            VideoProfile::Movie if !feedback_capable => EffectiveMovieMode::ViewerOnly,
            VideoProfile::Movie if !transport_capable => EffectiveMovieMode::CompatibilityTransport,
            VideoProfile::Movie if !full_movie_mode => EffectiveMovieMode::MixedSubscribers,
            VideoProfile::Movie => EffectiveMovieMode::Full,
        };
        #[cfg(feature = "quic-transport")]
        {
            use hbb_common::transport::datagram::{
                DEFAULT_VIDEO_DATAGRAM_QUEUE_TARGET, MIN_VIDEO_DATAGRAM_QUEUE_BYTES,
                MOVIE_MIN_VIDEO_DATAGRAM_QUEUE_BYTES, MOVIE_VIDEO_DATAGRAM_QUEUE_TARGET,
            };
            let (target, minimum_bytes) = if self.effective_movie_mode == EffectiveMovieMode::Full {
                (
                    MOVIE_VIDEO_DATAGRAM_QUEUE_TARGET,
                    MOVIE_MIN_VIDEO_DATAGRAM_QUEUE_BYTES,
                )
            } else {
                (
                    DEFAULT_VIDEO_DATAGRAM_QUEUE_TARGET,
                    MIN_VIDEO_DATAGRAM_QUEUE_BYTES,
                )
            };
            if self
                .stream
                .set_quic_video_datagram_queue_policy(target, minimum_bytes)
            {
                log::info!(
                    "#{} Movie QUIC video queue policy: effective={}, target_ms={}, minimum_bytes={}",
                    self.inner.id(),
                    self.effective_movie_mode.profile_label(),
                    target.as_millis(),
                    minimum_bytes
                );
            }
        }
        profile
    }

    fn set_video_feedback_capability(&mut self, capable: bool) {
        let previous = self
            .video_feedback_capable
            .swap(capable, std::sync::atomic::Ordering::Relaxed);
        if previous == capable {
            return;
        }
        video_service::VIDEO_QOS
            .lock()
            .unwrap()
            .user_video_feedback_capability(self.inner.id(), capable);
        self.refresh_effective_movie_mode();
        log::info!(
            "#{} diag video feedback capability: {}",
            self.inner.id(),
            capable
        );
    }

    async fn on_message(&mut self, msg: Message) -> bool {
        if let Some(message::Union::Misc(misc)) = &msg.union {
            // Move the CloseReason forward, as this message needs to be received when unauthorized, especially for kcp.
            if let Some(misc::Union::CloseReason(s)) = &misc.union {
                log::info!("receive close reason: {}", s);
                self.on_close("Peer close", true).await;
                raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
                return false;
            }
        }
        // After handling CloseReason messages, proceed to process other message types
        if let Some(message::Union::LoginRequest(lr)) = msg.union {
            // An authorized connection keeps the identity and type it was authorized with; a
            // later LoginRequest must not rebind them.
            if self.authorized {
                return true;
            }
            self.two_factor_gate.login_request_received();
            self.handle_login_request_without_validation(&lr).await;
            let requested_conn_type = login_request_conn_type(lr.union.as_ref());
            if login_conn_type_change_denied(self.admitted_conn_type, requested_conn_type) {
                log::warn!(
                    "Rejected login request for {} on a connection that asked for {}",
                    conn_type_label(requested_conn_type),
                    self.admitted_conn_type
                        .map(conn_type_label)
                        .unwrap_or("remote")
                );
                self.send_login_error("Connection not allowed").await;
                sleep(1.).await;
                return false;
            }
            self.admitted_conn_type = Some(requested_conn_type);
            self.reset_session_scope_for_login();
            match lr.union {
                Some(login_request::Union::FileTransfer(ft)) => {
                    if !Self::permission(
                        keys::OPTION_ENABLE_FILE_TRANSFER,
                        &self.control_permissions,
                    ) {
                        self.send_login_error("No permission of file transfer")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.file_transfer = Some((ft.dir, ft.show_hidden));
                }
                Some(login_request::Union::ViewCamera(_vc)) => {
                    if !Self::permission(keys::OPTION_ENABLE_CAMERA, &self.control_permissions) {
                        self.send_login_error("No permission of viewing camera")
                            .await;
                        sleep(1.).await;
                        return false;
                    }
                    self.view_camera = true;
                    self.inner.video_source = VideoSource::Camera;
                }
                Some(login_request::Union::Terminal(terminal)) => {
                    if !Self::permission(keys::OPTION_ENABLE_TERMINAL, &self.control_permissions) {
                        self.send_login_error("No permission of terminal").await;
                        sleep(1.).await;
                        return false;
                    }
                    #[cfg(target_os = "windows")]
                    if !lr.os_login.username.is_empty() && !crate::platform::is_installed() {
                        self.send_login_error("Supported only in the installed version.")
                            .await;
                        sleep(1.).await;
                        return false;
                    }

                    self.terminal = true;
                    if let Some(o) = self.options_in_login.as_ref() {
                        self.terminal_persistent =
                            o.terminal_persistent.enum_value() == Ok(BoolOption::Yes);
                    }
                    self.terminal_service_id = terminal.service_id;
                }
                Some(login_request::Union::PortForward(mut pf)) => {
                    if !Self::permission(keys::OPTION_ENABLE_TUNNEL, &self.control_permissions) {
                        self.send_login_error("No permission of IP tunneling").await;
                        sleep(1.).await;
                        return false;
                    }
                    let (addr, is_rdp) = Self::normalize_port_forward_target(&mut pf);
                    if !port_forward_port_valid(pf.port) {
                        self.send_login_error("Invalid port").await;
                        sleep(1.).await;
                        return false;
                    }
                    self.port_forward_address = addr;
                    self.port_forward_rdp = is_rdp;
                }
                _ => {
                    if !self.check_privacy_mode_on().await {
                        return false;
                    }
                }
            }

            if !hbb_common::is_ip_str(&lr.username)
                && !hbb_common::is_domain_port_str(&lr.username)
                && lr.username != Config::get_id()
            {
                self.send_login_error(crate::client::LOGIN_MSG_OFFLINE)
                    .await;
                return false;
            }

            #[cfg(target_os = "windows")]
            if self.terminal
                && lr.os_login.username.trim().is_empty()
                && crate::platform::is_prelogin()
            {
                self.send_login_error(
                    "No active console user logged on, please connect and logon first.",
                )
                .await;
                sleep(1.).await;
                return false;
            }

            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            if !should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username)
                || !Config::get_bool_option(
                    keys::OPTION_ALLOW_TERMINAL_OS_LOGIN_BEFORE_AUTHORIZATION,
                )
            {
                // With the account check after authorization the manager must be
                // up before it, so that the local user can be asked.
                self.try_start_cm_ipc();
            }

            #[cfg(target_os = "linux")]
            if should_check_linux_headless_os_auth_before_desktop_start(
                self.linux_headless_handle.is_headless_allowed,
                &lr.os_login.username,
            ) {
                let (_failure, res) = self.check_failure(0).await;
                if !res {
                    return true;
                }
            }

            #[cfg(not(target_os = "linux"))]
            let err_msg = "".to_owned();
            #[cfg(target_os = "linux")]
            let err_msg = self
                .linux_headless_handle
                .try_start_desktop(lr.os_login.as_ref());

            // If err is LOGIN_MSG_DESKTOP_SESSION_NOT_READY, just keep this msg and go on checking password.
            if !err_msg.is_empty() && err_msg != crate::client::LOGIN_MSG_DESKTOP_SESSION_NOT_READY
            {
                #[cfg(target_os = "linux")]
                if should_record_linux_headless_os_auth_failure(
                    self.linux_headless_handle.is_headless_allowed,
                    &lr.os_login.username,
                    &err_msg,
                ) {
                    let (failure, res) = self.check_failure(0).await;
                    if !res {
                        return true;
                    }
                    self.update_failure(failure, false, 0);
                }
                self.send_login_error(err_msg).await;
                return true;
            }

            // https://github.com/rustdesk/rustdesk-server-pro/discussions/646
            // `is_logon` is used to check login with `OPTION_ALLOW_LOGON_SCREEN_PASSWORD` == "Y".
            // `is_logon_ui()` is a fallback for logon UI detection on Windows.
            #[cfg(target_os = "windows")]
            let is_logon = || {
                crate::platform::is_prelogin() || crate::platform::is_locked() || {
                    match crate::platform::is_logon_ui() {
                        Ok(result) => result,
                        Err(e) => {
                            log::error!("Failed to detect logon UI: {:?}", e);
                            false
                        }
                    }
                }
            };
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            let is_logon = || crate::platform::is_prelogin() || crate::platform::is_locked();
            #[cfg(any(target_os = "android", target_os = "ios"))]
            let is_logon = || crate::platform::is_prelogin();

            let allow_logon_screen_password =
                crate::get_builtin_option(keys::OPTION_ALLOW_LOGON_SCREEN_PASSWORD) == "Y"
                    && is_logon();

            if (password::approve_mode() == ApproveMode::Click && !allow_logon_screen_password)
                || password::approve_mode() == ApproveMode::Both && !password::has_valid_password()
            {
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                    if let Some(keep_alive) =
                        self.prepare_terminal_login_for_authorization(false).await
                    {
                        return keep_alive;
                    }
                }
                self.try_start_cm(lr.my_id, lr.my_name, false);
                if hbb_common::get_version_number(&lr.version)
                    >= hbb_common::get_version_number("1.2.0")
                {
                    self.send_login_error(crate::client::LOGIN_MSG_NO_PASSWORD_ACCESS)
                        .await;
                }
                return true;
            } else if self.is_recent_session(false) {
                if err_msg.is_empty() {
                    #[cfg(target_os = "linux")]
                    self.linux_headless_handle.wait_desktop_cm_ready().await;
                    if !self.send_logon_response_and_keep_alive().await {
                        return false;
                    }
                    self.try_start_cm(lr.my_id.clone(), lr.my_name.clone(), self.authorized);
                } else {
                    self.send_login_error(err_msg).await;
                }
            } else if lr.password.is_empty() {
                if err_msg.is_empty() {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if should_use_terminal_os_login_scope(self.terminal, &lr.os_login.username) {
                        if let Some(keep_alive) =
                            self.prepare_terminal_login_for_authorization(false).await
                        {
                            return keep_alive;
                        }
                    }
                    self.try_start_cm(lr.my_id, lr.my_name, false);
                } else {
                    self.send_login_error(
                        crate::client::LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_EMPTY,
                    )
                    .await;
                }
            } else {
                let (failure, res) = self.check_failure(0).await;
                if !res {
                    return true;
                }
                if !self.validate_password(allow_logon_screen_password) {
                    self.update_failure_with_scope(failure, false, 0, FailureScope::Default);
                    self.check_update_temporary_password(false);
                    if err_msg.is_empty() {
                        self.send_login_error(crate::client::LOGIN_MSG_PASSWORD_WRONG)
                            .await;
                        self.try_start_cm(lr.my_id, lr.my_name, false);
                    } else {
                        self.send_login_error(
                            crate::client::LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_WRONG,
                        )
                        .await;
                    }
                } else {
                    self.update_failure_with_scope(failure, true, 0, FailureScope::Default);
                    if err_msg.is_empty() {
                        #[cfg(target_os = "linux")]
                        self.linux_headless_handle.wait_desktop_cm_ready().await;
                        if !self.send_logon_response_and_keep_alive().await {
                            return false;
                        }
                        self.try_start_cm(lr.my_id, lr.my_name, self.authorized);
                    } else {
                        self.send_login_error(err_msg).await;
                    }
                }
            }
        } else if let Some(message::Union::Auth2fa(tfa)) = msg.union {
            // A 2FA response counts only while this connection is waiting for one; it can
            // neither replace the first factor nor arrive after authorization.
            if !self.two_factor_gate.accepts_response() {
                log::warn!("Ignored 2FA response without a pending challenge");
                return true;
            }
            let (failure, res) = self.check_failure(1).await;
            if !res {
                return true;
            }
            if let Some(totp) = self.require_2fa.as_ref() {
                if let Ok(res) = totp.check_current(&tfa.code) {
                    if res {
                        self.update_failure(failure, true, 1);
                        self.require_2fa.take();
                        raii::AuthedConnID::set_session_2fa(
                            self.session_key(),
                            self.session_auth_kind,
                        );
                        if !self.send_logon_response_and_keep_alive().await {
                            return false;
                        }
                        self.try_start_cm(
                            self.lr.my_id.to_owned(),
                            self.lr.my_name.to_owned(),
                            self.authorized,
                        );
                        if !tfa.hwid.is_empty() && Self::enable_trusted_devices() {
                            Config::add_trusted_device(TrustedDevice {
                                hwid: tfa.hwid,
                                time: hbb_common::get_time(),
                                id: self.lr.my_id.clone(),
                                name: self.lr.my_name.clone(),
                                platform: self.lr.my_platform.clone(),
                            });
                        }
                    } else {
                        self.update_failure(failure, false, 1);
                        self.send_login_error(crate::client::LOGIN_MSG_2FA_WRONG)
                            .await;
                    }
                }
            }
        } else if let Some(message::Union::TestDelay(t)) = msg.union {
            if t.from_client {
                let mut msg_out = Message::new();
                msg_out.set_test_delay(t);
                self.inner.send(msg_out.into());
            } else {
                if let Some(tm) = self.last_test_delay {
                    self.last_test_delay = None;
                    let new_delay = tm.elapsed().as_millis() as u32;
                    video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_network_delay(self.inner.id(), new_delay);
                    self.network_delay = new_delay;
                }
            }
        } else if let Some(message::Union::SwitchSidesResponse(_s)) = msg.union {
            #[cfg(feature = "flutter")]
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                // A response can only finish a login that has not happened yet.
                if self.authorized {
                    log::warn!("Ignored switch sides response on an authorized connection");
                    return true;
                }
                let Some(lr) = _s.lr.clone().take() else {
                    return true;
                };
                let Ok(uuid) = uuid::Uuid::from_slice(_s.uuid.to_vec().as_ref()) else {
                    return true;
                };
                // The token is checked, and consumed, before anything of the
                // request is applied to this connection.
                let accepted = take_switch_sides_token(
                    &mut SWITCH_SIDES_UUID.lock().unwrap(),
                    &uuid,
                    tokio::time::Instant::now(),
                );
                if !accepted {
                    log::warn!("Ignored switch sides response with an unknown or expired token");
                    return true;
                }
                // A switch-sides response only ever opens a remote-desktop session.
                if lr.union.is_some()
                    || self
                        .admitted_conn_type
                        .is_some_and(|conn_type| conn_type != AuthConnType::Remote)
                {
                    log::warn!(
                        "Rejected switch sides response that carries a non-remote login type"
                    );
                    self.send_login_error("Connection not allowed").await;
                    return false;
                }
                self.handle_login_request_without_validation(&lr).await;
                self.admitted_conn_type = Some(AuthConnType::Remote);
                self.reset_session_scope_for_login();
                self.from_switch = true;
                if !self.send_logon_response_and_keep_alive().await {
                    return false;
                }
                self.try_start_cm(lr.my_id.clone(), lr.my_name.clone(), self.authorized);
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                self.try_start_cm_ipc();
            }
        } else if self.authorized {
            if self.port_forward_socket.is_some() {
                return true;
            }
            #[cfg(target_os = "linux")]
            if self.greeter_view && !super::greeter::accepts_viewer_message(&msg) {
                return true;
            }
            // What this kind of session may send is checked before any handler.
            if let Some(conn_type) = self.session_conn_type() {
                match super::session_scope::decide(conn_type, &msg) {
                    super::session_scope::ScopeDecision::Permit => {}
                    super::session_scope::ScopeDecision::Ignore => return true,
                    super::session_scope::ScopeDecision::Violation(family) => {
                        self.note_scope_violation(conn_type, family);
                        if Self::session_scope_filter_enabled() {
                            return true;
                        }
                    }
                }
            }
            match msg.union {
                #[allow(unused_mut)]
                Some(message::Union::MouseEvent(mut me)) => {
                    let decision = self.authorize_remote_input(RemoteInputKind::Mouse);
                    #[cfg(target_os = "linux")]
                    if self.greeter_view {
                        if decision == RemoteInputDecision::Control {
                            self.send_greeter_input(|input| input.mouse(&me));
                        }
                        self.update_auto_disconnect_timer();
                        return true;
                    }
                    if decision == RemoteInputDecision::Deny {
                        if !self.is_authed_view_camera_conn() {
                            self.update_auto_disconnect_timer();
                        }
                        return true;
                    }
                    if self.follow_text_input_focus
                        && decision == RemoteInputDecision::Control
                        && me.mask & crate::input::MOUSE_TYPE_MASK == crate::input::MOUSE_TYPE_UP
                    {
                        self.text_input_focus.clicked(std::time::Instant::now());
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    if decision == RemoteInputDecision::Control {
                        if let Err(e) =
                            call_main_service_pointer_input("mouse", me.mask, me.x, me.y)
                        {
                            log::debug!("call_main_service_pointer_input fail:{}", e);
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    match decision {
                        RemoteInputDecision::Control => {
                            if is_left_up(&me) {
                                CLICK_TIME.store(get_time(), Ordering::SeqCst);
                            } else {
                                MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                            }
                            #[cfg(target_os = "macos")]
                            self.retina.on_mouse_event(&mut me, self.display_idx);
                            self.input_mouse(
                                me,
                                self.inner.id(),
                                self.lr.my_name.clone(),
                                self.peer_argb,
                                true,
                                self.show_my_cursor,
                            );
                        }
                        RemoteInputDecision::CursorOnly => {
                            #[cfg(target_os = "macos")]
                            self.retina.on_mouse_event(&mut me, self.display_idx);
                            self.input_mouse(
                                me,
                                self.inner.id(),
                                self.lr.my_name.clone(),
                                self.peer_argb,
                                false,
                                true,
                            );
                        }
                        RemoteInputDecision::Deny => {}
                    }
                    self.update_auto_disconnect_timer();
                }
                Some(message::Union::PointerDeviceEvent(pde)) => {
                    if self.authorize_remote_input(RemoteInputKind::Pointer)
                        != RemoteInputDecision::Control
                    {
                        if !self.is_authed_view_camera_conn() {
                            self.update_auto_disconnect_timer();
                        }
                        return true;
                    }
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    if let Err(e) = match pde.union {
                        Some(pointer_device_event::Union::TouchEvent(touch)) => match touch.union {
                            Some(touch_event::Union::PanStart(pan_start)) => {
                                call_main_service_pointer_input(
                                    "touch",
                                    4,
                                    pan_start.x,
                                    pan_start.y,
                                )
                            }
                            Some(touch_event::Union::PanUpdate(pan_update)) => {
                                call_main_service_pointer_input(
                                    "touch",
                                    5,
                                    pan_update.x,
                                    pan_update.y,
                                )
                            }
                            Some(touch_event::Union::PanEnd(pan_end)) => {
                                call_main_service_pointer_input("touch", 6, pan_end.x, pan_end.y)
                            }
                            _ => Ok(()),
                        },
                        _ => Ok(()),
                    } {
                        log::debug!("call_main_service_pointer_input fail:{}", e);
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.peer_keyboard_enabled() {
                        MOUSE_MOVE_TIME.store(get_time(), Ordering::SeqCst);
                        self.input_pointer(pde, self.inner.id());
                    }
                    self.update_auto_disconnect_timer();
                }
                #[cfg(any(target_os = "ios"))]
                Some(message::Union::KeyEvent(..)) => {}
                #[cfg(any(target_os = "android"))]
                Some(message::Union::KeyEvent(mut me)) => {
                    if !self.keyboard_input_allowed() {
                        return true;
                    }
                    let key = match me.mode.enum_value() {
                        Ok(KeyboardMode::Map) => {
                            Some(crate::keyboard::keycode_to_rdev_key(me.chr()))
                        }
                        Ok(KeyboardMode::Translate) => {
                            if let Some(key_event::Union::Chr(code)) = me.union {
                                Some(crate::keyboard::keycode_to_rdev_key(code & 0x0000FFFF))
                            } else {
                                None
                            }
                        }
                        _ => None,
                    }
                    .filter(crate::keyboard::is_modifier);

                    let is_press =
                        (me.press || me.down) && !(crate::is_modifier(&me) || key.is_some());

                    if let Some(key) = key {
                        if is_press {
                            self.pressed_modifiers.insert(key);
                        } else {
                            self.pressed_modifiers.remove(&key);
                        }
                    }

                    let mut modifiers = vec![];

                    for key in self.pressed_modifiers.iter() {
                        if let Some(control_key) = map_key_to_control_key(key) {
                            modifiers.push(EnumOrUnknown::new(control_key));
                        }
                    }

                    me.modifiers = modifiers;

                    let encode_result = me.write_to_bytes();

                    match encode_result {
                        Ok(data) => {
                            let result = call_main_service_key_event(&data);
                            if let Err(e) = result {
                                log::debug!("call_main_service_key_event fail: {}", e);
                            }
                        }
                        Err(e) => {
                            log::debug!("encode key event fail: {}", e);
                        }
                    }
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                Some(message::Union::KeyEvent(me)) => {
                    if !self.keyboard_input_allowed() {
                        return true;
                    }
                    self.dispatch_key_event(me);
                    self.update_auto_disconnect_timer();
                }
                #[cfg(any(target_os = "android", target_os = "ios"))]
                Some(message::Union::KeyboardInput(input)) => {
                    if !self.keyboard_input_allowed() {
                        return true;
                    }
                    log::warn!(
                        "Rejected Keyboard V2 input on unsupported controlled platform: sequence={}",
                        input.sequence
                    );
                    self.update_auto_disconnect_timer();
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                Some(message::Union::KeyboardInput(input)) => {
                    if !self.keyboard_input_allowed() {
                        return true;
                    }
                    if self.accept_keyboard_input(&input) {
                        self.input_keyboard_v2(input);
                    }
                    self.update_auto_disconnect_timer();
                }
                Some(message::Union::Clipboard(cb)) => {
                    if self.can_apply_remote_clipboard() {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        update_clipboard(vec![cb], ClipboardSide::Host);
                        // ios as the controlled side is actually not supported for now.
                        // The following code is only used to preserve the logic of handling text clipboard on mobile.
                        #[cfg(target_os = "ios")]
                        {
                            let content = if cb.compress {
                                hbb_common::compress::decompress(&cb.content)
                            } else {
                                cb.content.into()
                            };
                            if let Ok(content) = String::from_utf8(content) {
                                let data =
                                    HashMap::from([("name", "clipboard"), ("content", &content)]);
                                if let Ok(data) = serde_json::to_string(&data) {
                                    let _ = crate::flutter::push_global_event(
                                        crate::flutter::APP_TYPE_MAIN,
                                        data,
                                    );
                                }
                            }
                        }
                        #[cfg(target_os = "android")]
                        crate::clipboard::handle_msg_clipboard(cb);
                    } else {
                        log::warn!(
                            "Blocked clipboard update from peer for {} session",
                            self.session_auth_kind.as_str()
                        );
                    }
                }
                Some(message::Union::MultiClipboards(_mcb)) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    if self.can_apply_remote_clipboard() {
                        update_clipboard(_mcb.clipboards, ClipboardSide::Host);
                    } else {
                        log::warn!(
                            "Blocked multi-clipboard update from peer for {} session",
                            self.session_auth_kind.as_str()
                        );
                    }
                    #[cfg(target_os = "android")]
                    if self.can_apply_remote_clipboard() {
                        crate::clipboard::handle_msg_multi_clipboards(_mcb);
                    } else {
                        log::warn!(
                            "Blocked multi-clipboard update from peer for {} session",
                            self.session_auth_kind.as_str()
                        );
                    }
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                Some(message::Union::Cliprdr(clip)) => {
                    if !self.can_sub_file_clipboard_service() {
                        log::warn!(
                            "Blocked clipboard file message from peer for {} session",
                            self.session_auth_kind.as_str()
                        );
                        return true;
                    }
                    if let Some(cliprdr::Union::Files(files)) = &clip.union {
                        self.post_file_audit(
                            FileAuditType::RemoteReceive,
                            "",
                            files
                                .files
                                .iter()
                                .map(|f| (f.name.clone(), f.size as i64))
                                .collect::<Vec<(String, i64)>>(),
                            json!({}),
                        );
                    } else if let Some(clip) = msg_2_clip(clip) {
                        #[cfg(target_os = "windows")]
                        {
                            if let Some(size) =
                                crate::cliprdr_gate::note_file_contents_request(&clip)
                            {
                                log::info!(
                                    "#{} largest file contents request from the peer so far: {} bytes",
                                    self.inner.id(),
                                    size
                                );
                            }
                            if let Some(refusal) =
                                crate::cliprdr_gate::refusal_for_oversize_request(&clip)
                            {
                                log::warn!(
                                    "#{} a file contents request above the limit from the peer is refused",
                                    self.inner.id()
                                );
                                self.send(crate::clipboard_file::clip_2_msg(refusal)).await;
                                return true;
                            }
                            if !crate::cliprdr_gate::direction_check_passes(
                                &clip,
                                false,
                                crate::clipboard::is_local_to_remote_clipboard_allowed(
                                    ClipboardSide::Host,
                                ),
                                crate::clipboard::is_remote_to_local_clipboard_allowed(
                                    ClipboardSide::Host,
                                ),
                                "host",
                            ) {
                                return true;
                            }
                            self.send_to_cm(ipc::Data::ClipboardFile(clip));
                        }
                        #[cfg(feature = "unix-file-copy-paste")]
                        if crate::is_support_file_copy_paste(&self.lr.version) {
                            let mut out_msgs = vec![];

                            #[cfg(target_os = "macos")]
                            if clipboard::platform::unix::macos::should_handle_msg(&clip) {
                                if let Err(e) = clipboard::ContextSend::make_sure_enabled() {
                                    log::error!("failed to restart clipboard context: {}", e);
                                } else {
                                    let _ =
                                        clipboard::ContextSend::proc(|context| -> ResultType<()> {
                                            context
                                                .server_clip_file(self.inner.id(), clip)
                                                .map_err(|e| e.into())
                                        });
                                }
                            } else {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            #[cfg(not(target_os = "macos"))]
                            {
                                out_msgs = unix_file_clip::serve_clip_messages(
                                    ClipboardSide::Host,
                                    clip,
                                    self.inner.id(),
                                );
                            }

                            for msg in out_msgs.into_iter() {
                                if let Some(message::Union::Cliprdr(cliprdr)) = msg.union.as_ref() {
                                    if let Some(cliprdr::Union::Files(files)) =
                                        cliprdr.union.as_ref()
                                    {
                                        self.post_file_audit(
                                            FileAuditType::RemoteSend,
                                            "",
                                            files
                                                .files
                                                .iter()
                                                .map(|f| (f.name.clone(), f.size as i64))
                                                .collect::<Vec<(String, i64)>>(),
                                            json!({}),
                                        );
                                        continue;
                                    }
                                }
                                self.send(msg).await;
                            }
                        }
                    }
                }
                Some(message::Union::FileAction(fa)) => {
                    let mut handle_fa = self.file_transfer.is_some();
                    if !handle_fa {
                        if let Some(file_action::Union::Send(s)) = fa.union.as_ref() {
                            if JobType::from_proto(s.file_type) == JobType::Printer {
                                handle_fa = true;
                            }
                        }
                    }
                    if handle_fa {
                        if self.delayed_read_dir.is_some() {
                            if let Some(file_action::Union::ReadDir(rd)) = fa.union {
                                self.delayed_read_dir = Some((rd.path, rd.include_hidden));
                            }
                            return true;
                        }
                        if crate::get_builtin_option(keys::OPTION_ONE_WAY_FILE_TRANSFER) == "Y" {
                            let mut job_id = None;
                            match &fa.union {
                                Some(file_action::Union::Send(s)) => {
                                    job_id = Some(s.id);
                                }
                                Some(file_action::Union::RemoveFile(rf)) => {
                                    job_id = Some(rf.id);
                                }
                                Some(file_action::Union::Rename(r)) => {
                                    job_id = Some(r.id);
                                }
                                Some(file_action::Union::Create(c)) => {
                                    job_id = Some(c.id);
                                }
                                Some(file_action::Union::RemoveDir(rd)) => {
                                    job_id = Some(rd.id);
                                }
                                _ => {}
                            }
                            if let Some(job_id) = job_id {
                                self.send(fs::new_error(job_id, "one-way-file-transfer-tip", 0))
                                    .await;
                                return true;
                            }
                        }
                        #[cfg(target_os = "android")]
                        if let Some((path, id)) = fa.union.as_ref().and_then(file_action_path) {
                            if android_app_private_path(path) {
                                log::warn!("refused a file action on the app's own data: {path}");
                                self.send(fs::new_error(
                                    id,
                                    "This folder belongs to the app and is not shared.",
                                    0,
                                ))
                                .await;
                                return true;
                            }
                        }
                        match fa.union {
                            Some(file_action::Union::ReadEmptyDirs(rd)) => {
                                self.read_empty_dirs(&rd.path, rd.include_hidden);
                            }
                            Some(file_action::Union::ReadDir(rd)) => {
                                self.read_dir(&rd.path, rd.include_hidden);
                            }
                            Some(file_action::Union::AllFiles(f)) => {
                                if crate::common::need_fs_cm_send_files() {
                                    self.send_fs(ipc::FS::ReadAllFiles {
                                        path: f.path,
                                        id: f.id,
                                        include_hidden: f.include_hidden,
                                        conn_id: self.inner.id(),
                                    });
                                } else {
                                    // Stops as soon as the limit is passed. The walk reads
                                    // the disk, so it runs off the async threads.
                                    let walk_path = f.path.clone();
                                    let include_hidden = f.include_hidden;
                                    let max_files =
                                        crate::ui_cm_interface::get_max_validated_files();
                                    let walked =
                                        hbb_common::tokio::task::spawn_blocking(move || {
                                            fs::get_recursive_files_limited(
                                                &walk_path,
                                                include_hidden,
                                                max_files,
                                            )
                                        })
                                        .await
                                        .unwrap_or_else(
                                            |err| {
                                                Err(hbb_common::anyhow::anyhow!(
                                                    "walk failed: {}",
                                                    err
                                                ))
                                            },
                                        );
                                    match walked {
                                        Err(err) => {
                                            log::error!(
                                                "Failed to get recursive files for {}: {}",
                                                f.path,
                                                err
                                            );
                                            let err =
                                                crate::ui_cm_interface::walk_error_message(&err);
                                            self.send(fs::new_error(f.id, err, -1)).await;
                                        }
                                        Ok(files) => {
                                            if let Err(msg) =
                                                crate::ui_cm_interface::check_file_count_limit(
                                                    files.len(),
                                                )
                                            {
                                                self.send(fs::new_error(f.id, msg, -1)).await;
                                            } else {
                                                self.send(fs::new_dir(f.id, f.path, files)).await;
                                            }
                                        }
                                    }
                                }
                            }
                            Some(file_action::Union::Send(s)) => {
                                // server to client
                                let id = s.id;
                                let path = s.path.clone();
                                let job_type = JobType::from_proto(s.file_type);
                                match job_type {
                                    JobType::Generic => {
                                        let od = can_enable_overwrite_detection(
                                            get_version_number(&self.lr.version),
                                        );
                                        if crate::common::need_fs_cm_send_files() {
                                            // Delegate file reading to CM on Windows
                                            self.cm_read_job_ids.insert(id);
                                            self.send_fs(ipc::FS::ReadFile {
                                                path,
                                                id,
                                                file_num: s.file_num,
                                                include_hidden: s.include_hidden,
                                                conn_id: self.inner.id(),
                                                overwrite_detection: od,
                                            });
                                        } else {
                                            // Handle file reading in Connection on non-Windows
                                            let data_source =
                                                fs::DataSource::FilePath(PathBuf::from(&path));
                                            self.create_and_start_read_job(
                                                id,
                                                job_type,
                                                data_source,
                                                s.file_num,
                                                s.include_hidden,
                                                od,
                                                path,
                                                true, // check file count limit
                                            )
                                            .await;
                                        }
                                    }
                                    JobType::Printer => {
                                        if let Some((_, _, data)) = self
                                            .printer_data
                                            .iter()
                                            .position(|(_, p, _)| *p == path)
                                            .map(|index| self.printer_data.remove(index))
                                        {
                                            let data_source = fs::DataSource::MemoryCursor(
                                                std::io::Cursor::new(data),
                                            );
                                            // Printer jobs don't need file count limit check
                                            self.create_and_start_read_job(
                                                id,
                                                job_type,
                                                data_source,
                                                s.file_num,
                                                s.include_hidden,
                                                true, // always enable overwrite detection for printer
                                                path,
                                                false, // no file count limit for printer
                                            )
                                            .await;
                                        } else {
                                            // Ignore this message if the printer data is not found
                                            return true;
                                        }
                                    }
                                }
                                self.file_transferred = true;
                            }
                            Some(file_action::Union::Receive(r)) => {
                                // client to server
                                // note: 1.1.10 introduced identical file detection, which breaks original logic of send/recv files
                                // whenever got send/recv request, check peer version to ensure old version of rustdesk
                                let od = can_enable_overwrite_detection(get_version_number(
                                    &self.lr.version,
                                ));
                                self.send_fs(ipc::FS::NewWrite {
                                    path: r.path.clone(),
                                    id: r.id,
                                    file_num: r.file_num,
                                    files: r
                                        .files
                                        .to_vec()
                                        .drain(..)
                                        .map(|f| (f.name, f.modified_time))
                                        .collect(),
                                    overwrite_detection: od,
                                    total_size: r.total_size,
                                    conn_id: self.inner.id(),
                                });
                                self.post_file_audit(
                                    FileAuditType::RemoteReceive,
                                    &r.path,
                                    Self::get_files_for_audit(fs::JobType::Generic, r.files),
                                    json!({}),
                                );
                                self.file_transferred = true;
                            }
                            Some(file_action::Union::RemoveDir(d)) => {
                                self.send_fs(ipc::FS::RemoveDir {
                                    path: d.path.clone(),
                                    id: d.id,
                                    recursive: d.recursive,
                                });
                                self.file_remove_log_control.on_remove_dir(d);
                            }
                            Some(file_action::Union::RemoveFile(f)) => {
                                self.send_fs(ipc::FS::RemoveFile {
                                    path: f.path.clone(),
                                    id: f.id,
                                    file_num: f.file_num,
                                });
                                self.file_remove_log_control.on_remove_file(f);
                            }
                            Some(file_action::Union::Create(c)) => {
                                self.send_fs(ipc::FS::CreateDir {
                                    path: c.path.clone(),
                                    id: c.id,
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "create_dir".to_string(),
                                    serde_json::to_string(&FileActionLog {
                                        id: c.id,
                                        conn_id: self.inner.id(),
                                        path: c.path,
                                        dir: true,
                                    })
                                    .unwrap_or_default(),
                                )));
                            }
                            Some(file_action::Union::Cancel(c)) => {
                                self.send_fs(ipc::FS::CancelWrite { id: c.id });
                                let _ = self.cm_read_job_ids.remove(&c.id);
                                self.send_fs(ipc::FS::CancelRead {
                                    id: c.id,
                                    conn_id: self.inner.id(),
                                });
                                if let Some(job) = fs::remove_job(c.id, &mut self.read_jobs) {
                                    self.send_to_cm(ipc::Data::FileTransferLog((
                                        "transfer".to_string(),
                                        fs::serialize_transfer_job(&job, false, true, ""),
                                    )));
                                }
                            }
                            Some(file_action::Union::SendConfirm(r)) => {
                                if let Some(job) = fs::get_job(r.id, &mut self.read_jobs) {
                                    job.confirm(&r).await;
                                } else if self.cm_read_job_ids.contains(&r.id) {
                                    // Forward to CM for CM-read jobs
                                    self.send_fs(ipc::FS::SendConfirmForRead {
                                        id: r.id,
                                        file_num: r.file_num,
                                        skip: r.skip(),
                                        offset_blk: r.offset_blk(),
                                        conn_id: self.inner.id(),
                                    });
                                } else {
                                    if let Ok(sc) = r.write_to_bytes() {
                                        self.send_fs(ipc::FS::SendConfirm(sc));
                                    }
                                }
                            }
                            Some(file_action::Union::Rename(r)) => {
                                self.send_fs(ipc::FS::Rename {
                                    id: r.id,
                                    path: r.path.clone(),
                                    new_name: r.new_name.clone(),
                                });
                                self.send_to_cm(ipc::Data::FileTransferLog((
                                    "rename".to_string(),
                                    serde_json::to_string(&FileRenameLog {
                                        conn_id: self.inner.id(),
                                        path: r.path,
                                        new_name: r.new_name,
                                    })
                                    .unwrap_or_default(),
                                )));
                            }
                            _ => {}
                        }
                    }
                }
                Some(message::Union::FileResponse(_))
                    if !crate::cm_file_flow::file_response_allowed(
                        self.file_transfer.is_some(),
                    ) =>
                {
                    // Only a file-transfer connection can have a job such a message belongs to.
                    log::warn!(
                        "#{} a file response on a connection that is not a file transfer is ignored",
                        self.inner.id()
                    );
                }
                Some(message::Union::FileResponse(fr)) => match fr.union {
                    Some(file_response::Union::Block(block)) => {
                        self.send_fs(ipc::FS::WriteBlock {
                            id: block.id,
                            file_num: block.file_num,
                            data: block.data,
                            compressed: block.compressed,
                            blk_id: block.blk_id,
                        });
                    }
                    Some(file_response::Union::Done(d)) => {
                        self.send_fs(ipc::FS::WriteDone {
                            id: d.id,
                            file_num: d.file_num,
                        });
                    }
                    Some(file_response::Union::Digest(d)) => self.send_fs(ipc::FS::CheckDigest {
                        id: d.id,
                        file_num: d.file_num,
                        file_size: d.file_size,
                        last_modified: d.last_modified,
                        is_upload: true,
                        is_resume: d.is_resume,
                    }),
                    Some(file_response::Union::Error(e)) => {
                        self.send_fs(ipc::FS::WriteError {
                            id: e.id,
                            file_num: e.file_num,
                            err: e.error,
                        });
                    }
                    _ => {}
                },
                Some(message::Union::Misc(misc)) => match misc.union {
                    Some(misc::Union::DisconnectOtherViewers(true)) => {
                        let queued = disconnect_other_shared_viewers(self.inner.id());
                        log::info!(
                            "#{} shared viewer disconnect-all request: queued={}",
                            self.inner.id(),
                            queued
                        );
                    }
                    Some(misc::Union::DisconnectSharedViewer(target_id)) => {
                        let accepted = disconnect_shared_viewer(self.inner.id(), target_id);
                        log::info!(
                            "#{} shared viewer disconnect request: target={}, accepted={}",
                            self.inner.id(),
                            target_id,
                            accepted
                        );
                    }
                    Some(misc::Union::SwitchDisplay(s)) => {
                        log::info!(
                            "#{} recv SwitchDisplay: display={}",
                            self.inner.id(),
                            s.display
                        );
                        self.handle_switch_display(s).await;
                    }
                    Some(misc::Union::CaptureDisplays(displays)) => {
                        let add = displays.add.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let sub = displays.sub.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        let set = displays.set.iter().map(|d| *d as usize).collect::<Vec<_>>();
                        log::info!(
                            "#{} recv CaptureDisplays: add={:?}, sub={:?}, set={:?}",
                            self.inner.id(),
                            add,
                            sub,
                            set
                        );
                        self.capture_displays(&add, &sub, &set).await;
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ToggleVirtualDisplay(t)) => {
                        self.toggle_virtual_display(t).await;
                    }
                    Some(misc::Union::TogglePrivacyMode(t)) => {
                        self.toggle_privacy_mode(t).await;
                    }
                    Some(misc::Union::SessionPermissionRequest(request)) => {
                        self.handle_session_permission_request(request).await;
                    }
                    Some(misc::Union::ChatMessage(c)) => {
                        self.send_to_cm(ipc::Data::ChatMessage { text: c.text });
                        self.chat_unanswered = true;
                        self.update_auto_disconnect_timer();
                    }
                    Some(misc::Union::DebugEvent(event)) => {
                        crate::clipboard::log_remote_debug_event(event);
                    }
                    Some(misc::Union::Option(o)) => {
                        let o = match self.session_conn_type() {
                            Some(conn_type) => super::session_scope::scoped_option(conn_type, &o),
                            None => o,
                        };
                        self.update_options(&o, false).await;
                    }
                    Some(misc::Union::RefreshVideo(r)) => {
                        if r {
                            // Refresh all videos.
                            // Compatibility with old versions and sciter(remote).
                            self.refresh_video_display(None);
                        }
                        self.update_auto_disconnect_timer();
                    }
                    Some(misc::Union::RefreshVideoDisplay(display)) => {
                        self.refresh_video_display(Some(display as usize));
                        self.update_auto_disconnect_timer();
                    }
                    Some(misc::Union::VideoReceived(_)) => {
                        video_service::notify_video_frame_fetched_by_conn_id(
                            self.inner.id,
                            Some(Instant::now().into()),
                        );
                    }
                    Some(misc::Union::VideoFeedback(feedback)) => {
                        self.handle_video_feedback(feedback);
                    }
                    Some(misc::Union::VideoReferenceRefresh(request)) => {
                        self.handle_video_reference_refresh(request);
                    }
                    Some(misc::Union::RestartRemoteDevice(_)) => {
                        #[cfg(not(any(target_os = "android", target_os = "ios")))]
                        if self.restart {
                            // force_reboot, not work on linux vm and macos 14
                            #[cfg(any(target_os = "linux", target_os = "windows"))]
                            match system_shutdown::force_reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            match system_shutdown::reboot() {
                                Ok(_) => log::info!("Restart by the peer"),
                                Err(e) => log::error!("Failed to restart: {}", e),
                            }
                        }
                    }
                    #[cfg(windows)]
                    Some(misc::Union::ElevationRequest(r)) => match r.union {
                        Some(elevation_request::Union::Direct(_)) => {
                            self.handle_elevation_request(
                                portable_client::StartPara::ElevatedDirect,
                            )
                            .await;
                        }
                        Some(elevation_request::Union::Logon(r)) => {
                            self.handle_elevation_request(portable_client::StartPara::Logon(
                                r.username, r.password,
                            ))
                            .await;
                        }
                        _ => {}
                    },
                    Some(misc::Union::AudioFormat(format)) => {
                        if !self.disable_audio {
                            // Drop the audio sender previously.
                            drop(std::mem::replace(&mut self.audio_sender, None));
                            self.audio_sender = Some(start_audio_thread());
                            self.audio_sender
                                .as_ref()
                                .map(|a| allow_err!(a.send(MediaData::AudioFormat(format))));
                        }
                    }
                    #[cfg(feature = "flutter")]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::SwitchSidesRequest(s)) => {
                        if let Ok(uuid) = uuid::Uuid::from_slice(&s.uuid.to_vec()[..]) {
                            let decision = switch_sides_policy(
                                self.session_auth_kind,
                                self.current_conn_type(),
                                self.session_permission_granted(SWITCH_SIDES_PERMISSION),
                                Config::get_bool_option(keys::OPTION_ALLOW_UNAPPROVED_SWITCH_SIDES),
                            );
                            if let SwitchSidesDecision::Deny(reason) = decision {
                                log::warn!("Denied switch sides request: {reason}");
                                return true;
                            }
                            let Some(connect_target) = self.switch_sides_connect_target(&s) else {
                                return true;
                            };
                            if decision == SwitchSidesDecision::Allow {
                                return self.start_switch_sides(connect_target, uuid).await;
                            }
                            self.request_switch_sides_approval(connect_target, uuid)
                                .await;
                        }
                    }
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeResolution(r)) => self.change_resolution(None, &r),
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::ChangeDisplayResolution(dr)) => {
                        self.change_resolution(Some(dr.display as _), &dr.resolution)
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::PluginRequest(p)) => {
                        let msg =
                            crate::plugin::handle_client_event(&p.id, &self.lr.my_id, &p.content);
                        self.send(msg).await;
                    }
                    Some(misc::Union::AutoAdjustFps(fps)) => video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_auto_adjust_fps(self.inner.id(), fps),
                    Some(misc::Union::ClientRecordStatus(status)) => video_service::VIDEO_QOS
                        .lock()
                        .unwrap()
                        .user_record(self.inner.id(), status),
                    #[cfg(windows)]
                    Some(misc::Union::SelectedSid(sid)) => {
                        if let Some(current_process_sid) =
                            crate::platform::get_current_process_session_id()
                        {
                            let sessions = crate::platform::get_available_sessions(false);
                            if crate::platform::is_installed()
                                && crate::platform::is_share_rdp()
                                && raii::AuthedConnID::non_port_forward_conn_count() == 1
                                && sessions.len() > 1
                                && current_process_sid != sid
                                && sessions.iter().any(|e| e.sid == sid)
                            {
                                std::thread::spawn(move || {
                                    let _ = ipc::connect_to_user_session(Some(sid));
                                });
                                return false;
                            }
                            if self.file_transfer.is_some() {
                                if let Some((dir, show_hidden)) = self.delayed_read_dir.take() {
                                    self.read_dir(&dir, show_hidden);
                                }
                            } else if self.view_camera {
                                self.try_sub_camera_displays();
                            } else if !self.terminal {
                                self.try_sub_monitor_services();
                            }
                        }
                    }
                    Some(misc::Union::MessageQuery(mq)) => {
                        if let Some(msg_out) = video_service::make_display_changed_msg(
                            mq.switch_display as _,
                            None,
                            self.video_source(),
                        ) {
                            self.send(msg_out).await;
                        }
                    }
                    _ => {}
                },
                Some(message::Union::AudioFrame(frame)) => {
                    if !self.disable_audio {
                        if let Some(sender) = &self.audio_sender {
                            allow_err!(sender.send(MediaData::AudioFrame(Box::new(frame))));
                        } else {
                            log::warn!(
                                "Processing audio frame without the voice call audio sender."
                            );
                        }
                    }
                }
                Some(message::Union::VoiceCallRequest(request)) => {
                    if request.is_connect {
                        self.voice_call_request_timestamp = Some(
                            NonZeroI64::new(request.req_timestamp)
                                .unwrap_or(NonZeroI64::new(get_time()).unwrap()),
                        );
                        // Notify the connection manager.
                        self.send_to_cm(Data::VoiceCallIncoming);
                    } else {
                        self.close_voice_call().await;
                    }
                }
                Some(message::Union::VoiceCallResponse(_response)) => {
                    // TODO: Maybe we can do a voice call from cm directly.
                }
                Some(message::Union::ScreenshotRequest(request)) => {
                    if let Some(tx) = self.inner.tx.clone() {
                        crate::video_service::set_take_screenshot(
                            request.display as _,
                            request.sid.clone(),
                            tx,
                        );
                        self.refresh_video_display(Some(request.display as usize));
                    }
                }
                Some(message::Union::TerminalAction(action)) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    allow_err!(self.handle_terminal_action(action).await);
                    #[cfg(any(target_os = "android", target_os = "ios"))]
                    log::warn!("Terminal action received but not supported on this platform");
                }
                _ => {}
            }
        }
        true
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn fill_terminal_user_token(
        &mut self,
        _username: &str,
        _password: &str,
    ) -> Option<&'static str> {
        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    // Try to fill user token for terminal connection.
    // If username is empty, use the user token of the current session.
    // If username is not empty, try to logon and check if the user is an administrator.
    //    If the user is an administrator, use the user token of current process (SYSTEM).
    //    If the user is not an administrator, return an error message.
    // Note: Only local and domain users are supported, Microsoft account (online account) not supported for now.
    #[cfg(target_os = "windows")]
    fn fill_terminal_user_token(&mut self, username: &str, password: &str) -> Option<&'static str> {
        // No need to check if the password is empty.
        if !username.is_empty() {
            return self.handle_administrator_check(username, password);
        }

        if crate::platform::is_prelogin() {
            self.terminal_user_token = None;
            return Some("No active console user logged on, please connect and logon first.");
        }

        if crate::platform::is_installed() {
            return self.handle_installed_user();
        }

        self.terminal_user_token = Some(TerminalUserToken::SelfUser);
        None
    }

    #[cfg(target_os = "windows")]
    fn handle_administrator_check(
        &mut self,
        username: &str,
        password: &str,
    ) -> Option<&'static str> {
        match verify_os_admin(username, password) {
            Ok(()) => {
                self.terminal_user_token = Some(TerminalUserToken::SelfUser);
                None
            }
            Err(msg) => Some(msg),
        }
    }

    #[cfg(target_os = "windows")]
    fn handle_installed_user(&mut self) -> Option<&'static str> {
        let session_id = crate::platform::get_current_session_id(true);
        if session_id == 0xFFFFFFFF {
            return Some("Failed to get current session id.");
        }
        let token = crate::platform::get_user_token(session_id, true);
        if !token.is_null() {
            match crate::platform::ensure_primary_token(token) {
                Ok(t) => {
                    self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(
                        crate::terminal_service::UserToken::new(t as usize),
                    ));
                }
                Err(e) => {
                    log::error!("Failed to ensure primary token: {}", e);
                    self.terminal_user_token = Some(TerminalUserToken::CurrentLogonUser(
                        crate::terminal_service::UserToken::new(token as usize),
                    ));
                }
            }
            None
        } else {
            log::error!(
                "Failed to get user token for terminal action, {}",
                std::io::Error::last_os_error()
            );
            Some("Failed to get user token.")
        }
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn prepare_terminal_login_for_authorization(
        &mut self,
        access_verified: bool,
    ) -> Option<bool> {
        if !self.terminal || self.terminal_user_token.is_some() {
            return None;
        }
        let legacy_order =
            Config::get_bool_option(keys::OPTION_ALLOW_TERMINAL_OS_LOGIN_BEFORE_AUTHORIZATION);
        if !terminal_os_login_check_allowed(
            should_use_terminal_os_login_scope(self.terminal, &self.lr.os_login.username),
            access_verified,
            legacy_order,
        ) {
            return None;
        }

        #[derive(Copy, Clone)]
        enum TerminalAuthorizationMode {
            OsLogin {
                failure: ((i32, i32, i32), i32),
                scope: FailureScope,
            },
            SessionUser,
        }

        let normalized_username = self.lr.os_login.username.trim().to_owned();
        let auth_mode = if should_use_terminal_os_login_scope(self.terminal, &normalized_username) {
            let failure_scope = FailureScope::TerminalOsLogin;
            let (failure, res) = self.check_failure_with_scope(0, failure_scope).await;
            if !res {
                log::warn!(
                    "OS credential login blocked by failure policy: ip={} conn_id={} scope={:?}",
                    self.ip,
                    self.inner.id(),
                    failure_scope
                );
                return Some(false);
            }
            TerminalAuthorizationMode::OsLogin {
                failure,
                scope: failure_scope,
            }
        } else {
            TerminalAuthorizationMode::SessionUser
        };

        let is_terminal_os_login = matches!(auth_mode, TerminalAuthorizationMode::OsLogin { .. });
        let failure_scope = match auth_mode {
            TerminalAuthorizationMode::OsLogin { scope, .. } => scope,
            TerminalAuthorizationMode::SessionUser => FailureScope::Default,
        };

        let username = normalized_username;
        let password = self.lr.os_login.password.clone();
        // Before authorization (legacy order only) the account is guessable by
        // anyone who can connect, so failures are also counted per source and
        // account, on top of the host-wide back-off.
        let keyed = (is_terminal_os_login && !access_verified).then(|| {
            super::login_failure_check::OsCredentialKey::new(self.ip.parse().ok(), &username)
        });
        if let Some(key) = keyed.as_ref() {
            let wait_ms = super::login_failure_check::keyed_backoff_remaining_ms(key, get_time());
            if wait_ms > 0 {
                log::warn!(
                    "OS credential login blocked by per-source back-off: ip={} conn_id={}",
                    self.ip,
                    self.inner.id()
                );
                self.send_login_error(format!(
                    "Please try again in {} seconds.",
                    (wait_ms + 999) / 1_000
                ))
                .await;
                sleep(1.).await;
                return Some(false);
            }
        }
        let terminal_login_error = {
            #[cfg(target_os = "windows")]
            {
                let os_login_gate = if is_terminal_os_login {
                    let guard = try_acquire_os_credential_login_gate();
                    if guard.is_err() {
                        log::warn!(
                            "OS credential login blocked by concurrency gate: ip={} conn_id={} scope={:?}",
                            self.ip,
                            self.inner.id(),
                            failure_scope
                        );
                        self.send_login_error("Please try 1 minute later").await;
                        sleep(1.).await;
                        Self::post_alarm_audit(
                            AlarmAuditType::TerminalOsLoginConcurrency,
                            json!({
                                "ip": self.ip,
                                "id": self.lr.my_id.clone(),
                                "name": self.lr.my_name.clone(),
                            }),
                        );
                        return Some(false);
                    }
                    guard.ok()
                } else {
                    None
                };
                if is_terminal_os_login {
                    // The logon call blocks; keep it off the runtime. The gate
                    // moves into the task and stays held until it returns, even
                    // when this side stops waiting.
                    let (user, pass) = (username.clone(), password.clone());
                    let task = tokio::task::spawn_blocking(move || {
                        let _gate = os_login_gate;
                        verify_os_admin(&user, &pass)
                    });
                    match tokio::time::timeout(Duration::from_secs(45), task).await {
                        Ok(Ok(Ok(()))) => {
                            self.terminal_user_token = Some(TerminalUserToken::SelfUser);
                            None
                        }
                        Ok(Ok(Err(msg))) => Some(msg),
                        // Not an answer about the credentials, so not a failure.
                        Ok(Err(_)) | Err(_) => {
                            log::warn!(
                                "OS credential verification did not complete: ip={} conn_id={}",
                                self.ip,
                                self.inner.id()
                            );
                            self.send_login_error(
                                "Windows account check did not complete, try again later",
                            )
                            .await;
                            sleep(1.).await;
                            return Some(false);
                        }
                    }
                } else {
                    self.fill_terminal_user_token(&username, &password)
                }
            }
            #[cfg(not(target_os = "windows"))]
            {
                self.fill_terminal_user_token(&username, &password)
            }
        };

        if let Some(msg) = terminal_login_error {
            if let TerminalAuthorizationMode::OsLogin { failure, scope } = auth_mode {
                self.update_failure_with_scope(failure, false, 0, scope);
            }
            if let Some(key) = keyed.as_ref() {
                super::login_failure_check::keyed_record_failure(key, get_time());
            }
            let auth_context = if is_terminal_os_login {
                "OS credential login verification"
            } else {
                "Terminal session-user authorization"
            };
            log::warn!(
                "{} failed: ip={} conn_id={} scope={:?} msg='{}'",
                auth_context,
                self.ip,
                self.inner.id(),
                failure_scope,
                msg
            );
            self.send_login_error(msg).await;
            sleep(1.).await;
            return Some(false);
        }
        if let TerminalAuthorizationMode::OsLogin { failure, scope } = auth_mode {
            self.update_failure_with_scope(failure, true, 0, scope);
        }
        if let Some(key) = keyed.as_ref() {
            super::login_failure_check::keyed_record_success(key);
        }

        if let Some(is_user) =
            terminal_service::is_service_specified_user(&self.terminal_service_id)
        {
            if let Some(user_token) = &self.terminal_user_token {
                let has_service_token = user_token.to_terminal_service_token().is_some();
                if is_user != has_service_token {
                    log::error!(
                        "Terminal service user mismatch: ip={} conn_id={} service_is_user={} has_service_token={}. The service ID may have been manually changed in the configuration, causing validation to fail.",
                        self.ip,
                        self.inner.id(),
                        is_user,
                        has_service_token
                    );
                    self.send_login_error("Terminal service user mismatch detected.")
                        .await;
                    sleep(1.).await;
                    return Some(false);
                }
            }
        }
        if is_terminal_os_login {
            self.try_start_cm_ipc();
        }
        None
    }

    #[cfg(any(target_os = "android", target_os = "ios"))]
    async fn prepare_terminal_login_for_authorization(
        &mut self,
        _access_verified: bool,
    ) -> Option<bool> {
        None
    }

    // Try to parse connection IP as IPv6 address, returning /64, /56, and /48 prefixes.
    // Parsing an IPv4 address just returns None.
    // note: we specifically don't use hbb_common::is_ipv6_str to avoid divergence issues
    // between its regex and the system std::net::Ipv6Addr implementation.
    fn get_ipv6_prefixes(&self) -> Option<(String, String, String)> {
        fn mask_u128(addr: u128, prefix: u8) -> u128 {
            let mask = if prefix == 0 || prefix > 128 {
                0
            } else {
                (!0u128) << (128 - prefix)
            };
            addr & mask
        }
        // eliminate zone-ids like "fe80::1%eth0"
        let ip_only = self.ip.split('%').next().unwrap_or(&self.ip).trim();
        let ip = Ipv6Addr::from_str(ip_only).ok()?;

        let as_u128 = u128::from_be_bytes(ip.octets());

        let p64 = Ipv6Addr::from(mask_u128(as_u128, 64).to_be_bytes()).to_string() + "/64";
        let p56 = Ipv6Addr::from(mask_u128(as_u128, 56).to_be_bytes()).to_string() + "/56";
        let p48 = Ipv6Addr::from(mask_u128(as_u128, 48).to_be_bytes()).to_string() + "/48";

        Some((p64, p56, p48))
    }

    fn bump_failure_entry(mut cur: (i32, i32, i32), time: i32) -> (i32, i32, i32) {
        if cur.0 == time {
            cur.1 += 1;
            cur.2 += 1;
        } else {
            cur.0 = time;
            cur.1 = 1;
            cur.2 += 1;
        }
        cur
    }

    fn update_failure(&self, failure: ((i32, i32, i32), i32), remove: bool, i: usize) {
        self.update_failure_with_scope(failure, remove, i, FailureScope::Default);
    }

    fn update_failure_with_scope(
        &self,
        (failure, time): ((i32, i32, i32), i32),
        remove: bool,
        i: usize,
        scope: FailureScope,
    ) {
        if matches!(scope, FailureScope::TerminalOsLogin) {
            if !remove {
                record_os_credential_failure(scope);
            }
            return;
        }

        let map_mutex = &LOGIN_FAILURES[i];
        if remove {
            if failure.0 != 0 {
                if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
                    let mut m = map_mutex.lock().unwrap();
                    m.remove(&p64);
                    m.remove(&p56);
                    m.remove(&p48);
                    m.remove(&self.ip);
                } else {
                    map_mutex.lock().unwrap().remove(&self.ip);
                }
            }
            return;
        }
        // Bump the prefixes, fetching existing values
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            let mut m = map_mutex.lock().unwrap();
            for key in [p64, p56, p48] {
                let cur = m.get(&key).copied().unwrap_or((0, 0, 0));
                m.insert(key, Self::bump_failure_entry(cur, time));
            }
            let current_ip = m.get(&self.ip).copied().unwrap_or((0, 0, 0));
            m.insert(self.ip.clone(), Self::bump_failure_entry(current_ip, time));
        } else {
            let mut m = map_mutex.lock().unwrap();
            let current_ip = m.get(&self.ip).copied().unwrap_or((0, 0, 0));
            m.insert(self.ip.clone(), Self::bump_failure_entry(current_ip, time));
        }
    }

    async fn check_failure_ipv6_prefix(
        &mut self,
        i: usize,
        time: i32,
        prefix: &str,
        prefix_num: i8,
        thresh: i32,
    ) -> Option<(((i32, i32, i32), i32), bool)> {
        let failure_prefix = LOGIN_FAILURES[i]
            .lock()
            .unwrap()
            .get(prefix)
            .copied()
            .unwrap_or((0, 0, 0));

        if failure_prefix.2 > thresh {
            self.send_login_error(format!(
                "Too many wrong attempts for IPv6 prefix /{}",
                prefix_num
            ))
            .await;
            Self::post_alarm_audit(
                AlarmAuditType::ExceedIPv6PrefixAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            Some(((failure_prefix, time), false))
        } else {
            None
        }
    }

    async fn check_failure(&mut self, i: usize) -> (((i32, i32, i32), i32), bool) {
        self.check_failure_with_scope(i, FailureScope::Default)
            .await
    }

    async fn check_failure_with_scope(
        &mut self,
        i: usize,
        scope: FailureScope,
    ) -> (((i32, i32, i32), i32), bool) {
        let time = (get_time() / 60_000) as i32;

        if matches!(scope, FailureScope::TerminalOsLogin) {
            let decision = evaluate_os_credential_policy(scope, get_time());
            let res = if decision.allowed {
                true
            } else {
                log::warn!(
                    "OS credential login blocked by policy: ip={} conn_id={} i={} msg='{}'",
                    self.ip,
                    self.inner.id(),
                    i,
                    decision.login_error.as_deref().unwrap_or("")
                );
                if let Some(login_error) = decision.login_error {
                    self.send_login_error(login_error).await;
                }
                if let Some(audit) = decision.audit {
                    Self::post_alarm_audit(
                        audit,
                        json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                        }),
                    );
                }
                false
            };
            return (((0, 0, 0), time), res);
        }

        // IPv6 addresses are cheap to make so we check prefix/netblock as well
        if let Some((p64, p56, p48)) = self.get_ipv6_prefixes() {
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p64, 64, 60).await {
                return res;
            }
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p56, 56, 80).await {
                return res;
            }
            if let Some(res) = self.check_failure_ipv6_prefix(i, time, &p48, 48, 100).await {
                return res;
            }
        }

        // checks IPv6 and IPv4 direct addresses
        let failure = LOGIN_FAILURES[i]
            .lock()
            .unwrap()
            .get(&self.ip)
            .copied()
            .unwrap_or((0, 0, 0));

        let res = if failure.2 > 30 {
            self.send_login_error("Too many wrong attempts").await;
            Self::post_alarm_audit(
                AlarmAuditType::ExceedThirtyAttempts,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else if time == failure.0 && failure.1 > 6 {
            self.send_login_error("Please try 1 minute later").await;
            Self::post_alarm_audit(
                AlarmAuditType::SixAttemptsWithinOneMinute,
                json!({
                            "ip": self.ip,
                            "id": self.lr.my_id.clone(),
                            "name": self.lr.my_name.clone(),
                }),
            );
            false
        } else {
            true
        };
        ((failure, time), res)
    }

    fn refresh_video_display(&self, display: Option<usize>) {
        if self.video_suspended {
            return;
        }
        log::info!(
            "#{} diag refresh_video_display: source={:?}, display={:?}",
            self.inner.id(),
            self.video_source(),
            display
        );
        video_service::refresh();
        self.server.upgrade().map(|s| {
            s.read().unwrap().set_video_service_opt(
                display.map(|d| (self.video_source(), d)),
                video_service::OPTION_REFRESH,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        });
    }

    fn refresh_video_reference(&self, display: usize) {
        if self.video_suspended {
            return;
        }
        self.server.upgrade().map(|s| {
            s.read().unwrap().set_video_service_opt(
                Some((self.video_source(), display)),
                video_service::OPTION_REFERENCE_REFRESH,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        });
    }

    async fn handle_switch_display(&mut self, s: SwitchDisplay) {
        let display_idx = s.display as usize;
        if self.display_idx != display_idx {
            if let Some(server) = self.server.upgrade() {
                if !self.switch_display_to(display_idx, server.clone()) {
                    return;
                }

                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                if !self.view_camera && s.width != 0 && s.height != 0 {
                    self.change_resolution(
                        None,
                        &Resolution {
                            width: s.width,
                            height: s.height,
                            ..Default::default()
                        },
                    );
                }
            }

            // Send display changed message.
            // 1. For compatibility with old versions ( < 1.2.4 ).
            // 2. Sciter version.
            // 3. Update `SupportedResolutions`.
            if let Some(msg_out) =
                video_service::make_display_changed_msg(self.display_idx, None, self.video_source())
            {
                self.send(msg_out).await;
            }
        }
    }

    fn video_source(&self) -> VideoSource {
        if self.view_camera {
            VideoSource::Camera
        } else {
            VideoSource::Monitor
        }
    }

    fn video_source_count(video_source: VideoSource) -> usize {
        match video_source {
            VideoSource::Monitor => display_service::get_sync_displays().len(),
            VideoSource::Camera => camera::Cameras::get_sync_cameras().len(),
        }
    }

    fn switch_display_to(&mut self, display_idx: usize, server: Arc<RwLock<Server>>) -> bool {
        let video_source = self.video_source();
        let source_count = Self::video_source_count(video_source);
        if display_idx >= source_count {
            log::warn!(
                "#{} ignore switch to invalid {:?} index {}, available source count: {}",
                self.inner.id(),
                video_source,
                display_idx,
                source_count
            );
            return false;
        }
        let new_service_name = video_service::get_service_name(self.video_source(), display_idx);
        let old_service_name =
            video_service::get_service_name(self.video_source(), self.display_idx);
        log::info!(
            "#{} diag switch display: source={:?}, old_display={}, new_display={}, old_service={}, new_service={}",
            self.inner.id(),
            self.video_source(),
            self.display_idx,
            display_idx,
            old_service_name,
            new_service_name
        );
        let mut lock = server.write().unwrap();
        if !lock.contains(&new_service_name) {
            lock.add_service(Box::new(video_service::new(
                self.video_source(),
                display_idx,
            )));
        }
        // For versions greater than 1.2.4, a `CaptureDisplays` message will be sent immediately.
        // Unnecessary capturers will be removed then.
        if !crate::common::is_support_multi_ui_session(&self.lr.version) {
            lock.subscribe(&old_service_name, self.inner.clone(), false);
        }
        lock.subscribe(&new_service_name, self.inner.clone(), true);
        if let Some(tx) = self.inner.tx_video.as_ref() {
            let subscribed: Vec<_> = (0..source_count)
                .filter(|display| {
                    lock.services
                        .get(&video_service::get_service_name(self.video_source(), *display))
                        .is_some_and(|service| service.is_subed(self.inner.id()))
                })
                .collect();
            self.inner.notify_video_drops(tx.set_displays(&subscribed));
        }
        self.display_idx = display_idx;
        true
    }

    #[cfg(windows)]
    async fn handle_elevation_request(&mut self, para: portable_client::StartPara) {
        let mut err;
        if let Some(reason) = elevation_policy_denial_reason(self.session_auth_kind) {
            err = reason.to_string();
            log::warn!(
                "Elevation denied: conn={}, auth_kind={}, reason={}",
                self.inner.id,
                self.session_auth_kind.as_str(),
                reason
            );
        } else if !self.keyboard {
            err = "No permission".to_string();
        } else {
            err = "No need to elevate".to_string();
            if !crate::platform::is_installed() && !portable_client::running() {
                err = portable_client::start_portable_service(para)
                    .err()
                    .map_or("".to_string(), |e| e.to_string());
            }
        }

        let mut misc = Misc::new();
        misc.set_elevation_response(err);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(msg).await;
        self.update_auto_disconnect_timer();
    }

    async fn capture_displays(&mut self, add: &[usize], sub: &[usize], set: &[usize]) {
        let video_source = self.video_source();
        log::info!(
            "#{} capture_displays: source={:?}, add={:?}, sub={:?}, set={:?}",
            self.inner.id(),
            video_source,
            add,
            sub,
            set
        );
        let source_count = Self::video_source_count(video_source);
        let Some((operation, displays)) =
            super::CaptureDisplaysOperation::validated_request(add, sub, set, source_count)
        else {
            log::warn!(
                "#{} ignore invalid {:?} capture request, available source count: {}",
                self.inner.id(),
                video_source,
                source_count
            );
            return;
        };
        if let Some(server) = self.server.upgrade() {
            let mut lock = server.write().unwrap();
            for display in displays
                .iter()
                .filter(|_| operation != super::CaptureDisplaysOperation::ExcludeListed)
            {
                let service_name = video_service::get_service_name(video_source, *display);
                if !lock.contains(&service_name) {
                    log::info!(
                        "#{} add video service from capture_displays: {}",
                        self.inner.id(),
                        service_name
                    );
                    lock.add_service(Box::new(video_service::new(video_source, *display)));
                }
            }
            lock.capture_displays(self.inner.clone(), video_source, &displays, operation);
            if let Some(tx) = &self.inner.tx_video {
                let subscribed: Vec<_> = (0..source_count)
                    .filter(|display| {
                        lock.services
                            .get(&video_service::get_service_name(video_source, *display))
                            .is_some_and(|service| service.is_subed(self.inner.id()))
                    })
                    .collect();
                self.inner.notify_video_drops(tx.set_displays(&subscribed));
            }
            self.multi_ui_session = lock.get_subbed_displays_count(self.inner.id()) > 1;
            if self.follow_remote_window {
                lock.subscribe(
                    NAME_WINDOW_FOCUS,
                    self.inner.clone(),
                    !self.multi_ui_session,
                );
            }
            drop(lock);
        }
    }

    #[cfg(windows)]
    async fn toggle_virtual_display(&mut self, t: ToggleVirtualDisplay) {
        let make_msg = |text: String| {
            let mut msg_out = Message::new();
            let res = MessageBox {
                msgtype: "nook-nocancel-hasclose".to_owned(),
                title: "Virtual display".to_owned(),
                text,
                link: "".to_owned(),
                ..Default::default()
            };
            msg_out.set_message_box(res);
            msg_out
        };

        if t.on {
            if !virtual_display_manager::is_virtual_display_supported() {
                self.send(make_msg("idd_not_support_under_win10_2004_tip".to_string()))
                    .await;
            } else {
                if let Err(e) = virtual_display_manager::plug_in_monitor(t.display as _, Vec::new())
                {
                    log::error!("Failed to plug in virtual display: {}", e);
                    self.send(make_msg(format!(
                        "Failed to plug in virtual display: {}",
                        e
                    )))
                    .await;
                }
            }
        } else {
            if let Err(e) = virtual_display_manager::plug_out_monitor(t.display, false, true) {
                log::error!("Failed to plug out virtual display {}: {}", t.display, e);
                self.send(make_msg(format!(
                    "Failed to plug out virtual displays: {}",
                    e
                )))
                .await;
            }
        }
    }

    async fn toggle_privacy_mode(&mut self, t: TogglePrivacyMode) {
        if t.on {
            self.turn_on_privacy(t.impl_key).await;
        } else {
            self.turn_off_privacy(t.impl_key).await;
        }
    }

    fn privacy_mode_policy_denial_reason(&self) -> Option<&'static str> {
        privacy_mode_policy_denial_reason(
            self.session_auth_kind,
            &Config::get_option(keys::OPTION_ENABLE_PRIVACY_MODE),
        )
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn change_resolution(&mut self, d: Option<usize>, r: &Resolution) {
        if self.keyboard {
            if let Ok(displays) = display_service::try_get_displays() {
                let display_idx = d.unwrap_or(self.display_idx);
                if let Some(display) = displays.get(display_idx) {
                    let name = display.name();
                    #[cfg(windows)]
                    if let Some(_ok) =
                        virtual_display_manager::rustdesk_idd::change_resolution_if_is_virtual_display(
                            &name,
                            r.width as _,
                            r.height as _,
                        )
                    {
                        return;
                    }
                    #[allow(unused_mut)]
                    let mut record_changed = true;
                    #[cfg(windows)]
                    if virtual_display_manager::amyuni_idd::is_my_display(&name) {
                        record_changed = false;
                    }
                    #[cfg(not(target_os = "macos"))]
                    let scale = 1.0;
                    #[cfg(target_os = "macos")]
                    let scale = display.scale();
                    let original = (
                        ((display.width() as f64) / scale).round() as _,
                        (display.height() as f64 / scale).round() as _,
                    );
                    if record_changed {
                        display_service::set_last_changed_resolution(
                            &name,
                            original,
                            (r.width, r.height),
                        );
                    }
                    if let Err(e) =
                        crate::platform::change_resolution(&name, r.width as _, r.height as _)
                    {
                        log::error!(
                            "Failed to change resolution '{}' to ({},{}): {:?}",
                            &name,
                            r.width,
                            r.height,
                            e
                        );
                    }
                }
            }
        }
    }

    pub async fn handle_voice_call(&mut self, accepted: bool) {
        if let Some(ts) = self.voice_call_request_timestamp.take() {
            let msg = new_voice_call_response(ts.get(), accepted);
            if accepted {
                crate::audio_service::set_voice_call_input_device(
                    crate::get_default_sound_input(),
                    false,
                );
                self.send_to_cm(Data::StartVoiceCall);
            } else {
                self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
            }
            self.send(msg).await;
            self.voice_calling = accepted;
            if self.is_authed_view_camera_conn() {
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::audio_service::NAME,
                        self.inner.clone(),
                        self.audio_enabled() && accepted,
                    );
                }
            }
        } else {
            log::warn!("Possible a voice call attack.");
        }
    }

    pub async fn close_voice_call(&mut self) {
        crate::audio_service::set_voice_call_input_device(None, true);
        // Notify the connection manager that the voice call has been closed.
        self.send_to_cm(Data::CloseVoiceCall("".to_owned()));
        self.voice_calling = false;
        if self.is_authed_view_camera_conn() {
            if let Some(s) = self.server.upgrade() {
                s.write()
                    .unwrap()
                    .subscribe(super::audio_service::NAME, self.inner.clone(), false);
            }
        }
    }

    /// Restarts the monitor capture services (cameras are not affected by the
    /// capture backend) so that a changed preference takes effect.
    fn refresh_monitor_video_services(&self) {
        video_service::refresh();
        if let Some(s) = self.server.upgrade() {
            s.read().unwrap().set_monitor_video_service_opt(
                video_service::OPTION_REFRESH,
                super::service::SERVICE_OPTION_VALUE_TRUE,
            );
        }
    }

    fn set_video_suspended(&mut self, suspended: bool) {
        if self.video_suspended == suspended {
            return;
        }
        self.video_suspended = suspended;
        // Delivery progress belongs to the old viewing interval, even when a
        // different viewer keeps the same encoder and stream id alive.
        self.video_delivery = VideoDeliveryController::default();
        self.video_feedback_by_display.clear();
        if let Some(server) = self.server.upgrade() {
            let mut server = server.write().unwrap();
            server.set_monitor_video_suspended(self.inner.clone(), suspended);
            if let Some(tx) = self.inner.tx_video.as_ref() {
                let count = Self::video_source_count(VideoSource::Monitor);
                let displays = (0..count).filter(|display| {
                    server.services.get(&video_service::get_service_name(VideoSource::Monitor, *display))
                        .is_some_and(|service| service.is_subed(self.inner.id()))
                }).collect::<Vec<_>>();
                self.inner.notify_video_drops(tx.set_displays(&displays));
            }
        }
        log::info!("#{} monitor video suspended={suspended}", self.inner.id());
    }

    /// Tells a session that follows the focus whether a text field has it: on a change, and
    /// once after each of its clicks.
    async fn send_text_input_focus_if_due(&mut self) {
        if !self.authorized || self.current_conn_type() != AuthConnType::Remote {
            return;
        }
        let state = super::text_input_focus::probe();
        let Some(editable) = self.text_input_focus.next(state, std::time::Instant::now()) else {
            return;
        };
        let mut misc = Misc::new();
        misc.set_text_input_focus(TextInputFocus {
            editable,
            ..Default::default()
        });
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.send(msg).await;
    }

    async fn update_options(&mut self, o: &OptionMessage, at_login: bool) {
        log::info!("Option update: {:?}", o);
        let kind = self.current_conn_type();
        let desktop = self.authorized && kind == AuthConnType::Remote;
        let video = desktop || (self.authorized && kind == AuthConnType::ViewCamera);
        let id = self.inner.id();
        #[cfg(target_os = "linux")]
        let greeter_view = self.greeter_view;
        if desktop {
            if let Ok(suspended) = o.video_suspended.enum_value() {
                if suspended != BoolOption::NotSet {
                    self.set_video_suspended(suspended == BoolOption::Yes);
                }
            }
            if let Ok(follow) = o.follow_text_input_focus.enum_value() {
                if follow != BoolOption::NotSet {
                    let follow = follow == BoolOption::Yes;
                    if follow != self.follow_text_input_focus {
                        log::info!("#{} follow text input focus: {}", id, follow);
                        self.follow_text_input_focus = follow;
                        self.text_input_focus = if follow {
                            super::text_input_focus::TextInputFocusFollower::following()
                        } else {
                            Default::default()
                        };
                    }
                }
            }
        }
        if video {
            if let Some(decoding) = o.supported_decoding.as_ref() {
                self.set_video_feedback_capability(decoding.video_feedback);
                // The PNG compatibility path advertises the VP9 baseline.
                if !self.uses_greeter_png() {
                    scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Update(
                        id, decoding.clone(),
                    ));
                }
            }
            let profile = VideoProfile::from_wire_update(o.video_profile);
            let profile_changed = profile.is_some_and(|p| p != self.requested_video_profile);
            if let Some(profile) = profile {
                self.requested_video_profile = profile;
                scrap::codec::Encoder::set_text_profile(id, profile == VideoProfile::Text);
            }
            let claimed = desktop && self.shared_video_intent.claims_settings(o, at_login);
            if claimed {
                if video_service::apply_shared_video_options(id, o) {
                    self.refresh_monitor_video_services();
                }
            } else if !desktop {
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .apply_connection_options(id, o);
            }
            if profile_changed {
                scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Check);
                self.refresh_video_display(None);
            }
            if claimed || profile_changed {
                self.refresh_effective_movie_mode();
            }
        }
        #[cfg(target_os = "linux")]
        if greeter_view {
            // Only video settings and the viewer's input toggle apply at GDM.
            match o.disable_keyboard.enum_value_or_default() {
                BoolOption::Yes => {
                    self.disable_keyboard = true;
                    self.revoke_remote_input_authorization();
                }
                BoolOption::No => self.disable_keyboard = false,
                BoolOption::NotSet => {}
            }
            return;
        }
        if let Ok(q) = o.lock_after_session_end.enum_value() {
            if q != BoolOption::NotSet {
                self.lock_after_session_end = q == BoolOption::Yes;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.show_remote_cursor = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.can_sub_cursor_tracking_services(),
                    );
                    s.write().unwrap().subscribe(
                        NAME_POS,
                        self.inner.clone(),
                        self.can_sub_cursor_tracking_services(),
                    );
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.follow_remote_cursor.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_cursor = q == BoolOption::Yes;
            }
        }
        if let Ok(q) = o.follow_remote_window.enum_value() {
            if q != BoolOption::NotSet {
                self.follow_remote_window = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        NAME_WINDOW_FOCUS,
                        self.inner.clone(),
                        self.follow_remote_window,
                    );
                }
            }
        }
        if let Ok(q) = o.disable_audio.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_audio = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    if self.is_authed_view_camera_conn() {
                        if self.voice_calling || !self.audio_enabled() {
                            s.write().unwrap().subscribe(
                                super::audio_service::NAME,
                                self.inner.clone(),
                                self.audio_enabled(),
                            );
                        }
                    } else {
                        s.write().unwrap().subscribe(
                            super::audio_service::NAME,
                            self.inner.clone(),
                            self.audio_enabled(),
                        );
                    }
                }
            }
        }
        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        if let Ok(q) = o.enable_file_transfer.enum_value() {
            if q != BoolOption::NotSet {
                self.enable_file_transfer = q == BoolOption::Yes;
                #[cfg(target_os = "windows")]
                self.send_to_cm(ipc::Data::ClipboardFileEnabled(
                    self.file_transfer_enabled(),
                ));
                #[cfg(feature = "unix-file-copy-paste")]
                if !self.enable_file_transfer {
                    self.try_empty_file_clipboard();
                }
                #[cfg(feature = "unix-file-copy-paste")]
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_clipboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_clipboard = q == BoolOption::Yes;
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                }
            }
        }
        if let Ok(q) = o.disable_keyboard.enum_value() {
            if q != BoolOption::NotSet {
                self.disable_keyboard = q == BoolOption::Yes;
                if self.disable_keyboard {
                    self.revoke_remote_input_authorization();
                }
                if let Some(s) = self.server.upgrade() {
                    s.write().unwrap().subscribe(
                        super::clipboard_service::NAME,
                        self.inner.clone(),
                        self.can_sub_clipboard_service(),
                    );
                    #[cfg(feature = "unix-file-copy-paste")]
                    s.write().unwrap().subscribe(
                        super::clipboard_service::FILE_NAME,
                        self.inner.clone(),
                        self.can_sub_file_clipboard_service(),
                    );
                    s.write().unwrap().subscribe(
                        NAME_CURSOR,
                        self.inner.clone(),
                        self.can_sub_cursor_tracking_services(),
                    );
                    s.write().unwrap().subscribe(
                        NAME_POS,
                        self.inner.clone(),
                        self.can_sub_cursor_tracking_services(),
                    );
                }
            }
        }
        // For compatibility with old versions ( < 1.2.4 ).
        if hbb_common::get_version_number(&self.lr.version)
            < hbb_common::get_version_number("1.2.4")
        {
            if let Ok(q) = o.privacy_mode.enum_value() {
                if self.keyboard {
                    match q {
                        BoolOption::Yes => {
                            self.turn_on_privacy("".to_owned()).await;
                        }
                        BoolOption::No => {
                            self.turn_off_privacy("".to_owned()).await;
                        }
                        _ => {}
                    }
                }
            }
        }
        if let Ok(q) = o.block_input.enum_value() {
            if self.keyboard && self.block_input {
                match q {
                    BoolOption::Yes => {
                        self.tx_input.send(MessageInput::BlockOn).ok();
                    }
                    BoolOption::No => {
                        self.tx_input.send(MessageInput::BlockOff).ok();
                    }
                    _ => {}
                }
            } else {
                if q != BoolOption::NotSet {
                    let state = if q == BoolOption::Yes {
                        back_notification::BlockInputState::BlkOnFailed
                    } else {
                        back_notification::BlockInputState::BlkOffFailed
                    };
                    if let Some(tx) = &self.inner.tx {
                        Self::send_block_input_error(tx, state, "No permission".to_string());
                    }
                }
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.terminal_persistent.enum_value() {
            if q != BoolOption::NotSet {
                self.update_terminal_persistence(q == BoolOption::Yes).await;
            }
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Ok(q) = o.show_my_cursor.enum_value() {
            if q != BoolOption::NotSet {
                use crate::whiteboard;
                self.show_my_cursor = q == BoolOption::Yes;
                #[cfg(target_os = "windows")]
                let is_lower_win10 = !crate::platform::windows::is_win_10_or_greater();
                #[cfg(not(target_os = "windows"))]
                let is_lower_win10 = false;
                #[cfg(target_os = "linux")]
                let is_linux_supported = crate::whiteboard::is_supported();
                #[cfg(not(target_os = "linux"))]
                let is_linux_supported = false;
                let not_support_msg = if is_lower_win10 {
                    "Windows 10 or greater is required."
                } else if cfg!(target_os = "linux") && !is_linux_supported {
                    "This feature is not supported on native Wayland, please install XWayland or switch to X11."
                } else {
                    ""
                };
                if q == BoolOption::Yes {
                    if not_support_msg.is_empty() {
                        whiteboard::register_whiteboard(whiteboard::get_key_cursor(self.inner.id));
                    } else {
                        let mut msg_out = Message::new();
                        let res = MessageBox {
                            msgtype: "nook-nocancel-hasclose".to_owned(),
                            title: "Show my cursor".to_owned(),
                            text: not_support_msg.to_owned(),
                            link: "".to_owned(),
                            ..Default::default()
                        };
                        msg_out.set_message_box(res);
                        self.send(msg_out).await;
                    }
                } else {
                    if not_support_msg.is_empty() {
                        whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(
                            self.inner.id,
                        ));
                    }
                }
            }
        }
    }

    async fn turn_on_privacy(&mut self, impl_key: String) {
        #[cfg(windows)]
        if crate::platform::is_prelogin()
            || crate::platform::is_locked()
            || crate::platform::windows::desktop_changed()
        {
            let reason = "Privacy mode is not available on the Windows logon or locked desktop.";
            log::warn!(
                "Privacy mode denied: conn={}, auth_kind={}, reason={}",
                self.inner.id,
                self.session_auth_kind.as_str(),
                reason
            );
            let msg_out = crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvOnFailed,
                reason.to_owned(),
                impl_key,
            );
            self.send(msg_out).await;
            return;
        }
        if let Some(reason) = self.privacy_mode_policy_denial_reason() {
            log::warn!(
                "Privacy mode denied: conn={}, auth_kind={}, reason={}",
                self.inner.id,
                self.session_auth_kind.as_str(),
                reason
            );
            let msg_out = crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvOnFailed,
                reason.to_owned(),
                impl_key,
            );
            self.send(msg_out).await;
            return;
        }
        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            let is_pre_privacy_on = privacy_mode::is_in_privacy_mode();
            let pre_impl_key = privacy_mode::get_cur_impl_key();

            if is_pre_privacy_on {
                if let Some(pre_impl_key) = pre_impl_key {
                    if !privacy_mode::is_current_privacy_mode_impl(&pre_impl_key) {
                        let off_msg = crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOffSucceeded,
                            pre_impl_key,
                        );
                        self.send(off_msg).await;
                    }
                }
            }

            let turn_on_res = privacy_mode::turn_on_privacy(&impl_key, self.inner.id).await;
            match turn_on_res {
                Some(Ok(res)) => {
                    if res {
                        let err_msg = privacy_mode::check_privacy_mode_err(
                            self.inner.id,
                            self.display_idx,
                            5_000,
                        );
                        if err_msg.is_empty() {
                            crate::common::make_privacy_mode_msg(
                                back_notification::PrivacyModeState::PrvOnSucceeded,
                                impl_key,
                            )
                        } else {
                            log::error!(
                                "Check privacy mode failed: {}, turn off privacy mode.",
                                &err_msg
                            );
                            let _ = Self::turn_off_privacy_to_msg(self.inner.id);
                            crate::common::make_privacy_mode_msg_with_details(
                                back_notification::PrivacyModeState::PrvOnFailed,
                                err_msg,
                                impl_key,
                            )
                        }
                    } else {
                        crate::common::make_privacy_mode_msg(
                            back_notification::PrivacyModeState::PrvOnFailedPlugin,
                            impl_key,
                        )
                    }
                }
                Some(Err(e)) => {
                    log::error!("Failed to turn on privacy mode. {}", e);
                    if privacy_mode::is_in_privacy_mode() {
                        let _ = Self::turn_off_privacy_to_msg(
                            privacy_mode::INVALID_PRIVACY_MODE_CONN_ID,
                        );
                    }
                    crate::common::make_privacy_mode_msg_with_details(
                        back_notification::PrivacyModeState::PrvOnFailed,
                        e.to_string(),
                        impl_key,
                    )
                }
                None => crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    "Not supported".to_string(),
                    impl_key,
                ),
            }
        };
        self.send(msg_out).await;
    }

    async fn turn_off_privacy(&mut self, impl_key: String) {
        let msg_out = if !privacy_mode::is_privacy_mode_supported() {
            crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvNotSupported,
                // This error message is used for magnifier. It is ok to use it here.
                "Unsupported. 1 Multi-screen is not supported. 2 Please confirm the license is activated.".to_string(),
                impl_key,
            )
        } else {
            Self::turn_off_privacy_to_msg(self.inner.id)
        };
        self.send(msg_out).await;
    }

    pub fn turn_off_privacy_to_msg(_conn_id: i32) -> Message {
        let impl_key = "".to_owned();
        match privacy_mode::turn_off_privacy(_conn_id, None) {
            Some(Ok(_)) => crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOffSucceeded,
                impl_key,
            ),
            Some(Err(e)) => {
                log::error!("Failed to turn off privacy mode {}", e);
                crate::common::make_privacy_mode_msg_with_details(
                    back_notification::PrivacyModeState::PrvOffFailed,
                    e.to_string(),
                    impl_key,
                )
            }
            None => crate::common::make_privacy_mode_msg_with_details(
                back_notification::PrivacyModeState::PrvOffFailed,
                "Not supported".to_string(),
                impl_key,
            ),
        }
    }

    async fn on_close(&mut self, reason: &str, lock: bool) {
        if self.closed {
            return;
        }
        self.closed = true;
        #[cfg(feature = "quic-transport")]
        self.stream
            .begin_quic_teardown(b"rustadmin connection closing");
        // If voice A,B -> C, and A,B has voice call
        // B disconnects, C will reset the voice call input.
        //
        // It may be acceptable, because it's not a common case,
        // and it's immediately known when the input device changes.
        // C can change the input device manually in cm interface.
        //
        // We can add a (Vec<conn_id>, input device) to avoid this.
        // But it's not necessary now and we have to consider two audio services(client, server).
        crate::audio_service::set_voice_call_input_device(None, true);
        log::info!(
            "#{} Connection closed: {}; diag close: lock={}, authorized={}, auth_kind={}, remote={}, file_transfer={}, view_camera={}, terminal={}, port_forward={}, display_idx={}, services_subed={}, video_ack_required={}, requested_video_profile={}, effective_video_profile={}, movie_fallback={}, last_supported_encoding={:?}, negotiated_codec={:?}, usable_encoding={:?}",
            self.inner.id(),
            reason,
            lock,
            self.authorized,
            self.session_auth_kind.as_str(),
            self.is_remote(),
            self.file_transfer.is_some(),
            self.view_camera,
            self.terminal,
            !self.port_forward_address.is_empty() || self.port_forward_socket.is_some(),
            self.display_idx,
            self.services_subed,
            self.video_ack_required,
            self.requested_video_profile.config_value(),
            self.effective_movie_mode.profile_label(),
            self.effective_movie_mode.fallback_reason(),
            &self.last_supported_encoding,
            scrap::codec::Encoder::negotiated_codec(),
            scrap::codec::Encoder::usable_encoding()
        );
        if lock && self.lock_after_session_end && self.keyboard {
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            lock_screen().await;
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let data = if self.chat_unanswered || self.file_transferred && cfg!(feature = "flutter") {
            ipc::Data::Disconnected
        } else {
            ipc::Data::Close
        };
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let data = ipc::Data::Close;
        self.tx_to_cm.send(data).ok();
        self.port_forward_socket.take();
    }

    #[cfg(target_os = "linux")]
    async fn close_for_wayland_transition(&mut self, reason: &str, lock: bool) {
        log::info!("#{} notifying viewer of Wayland transition: {reason}", self.inner.id());
        self.send_close_reason(reason).await;
        // Leave the transport up briefly for the viewer to consume the notice.
        let _ = time::timeout(Duration::from_millis(200), async {
            while let Some(Ok(_)) = self.stream.next().await {}
        })
        .await;
        self.on_close(reason, lock).await;
    }

    // The `reason` should be consistent with `check_if_retry` if not empty
    async fn send_close_reason(&mut self, reason: &str) {
        let mut misc = Misc::new();
        if reason.is_empty() {
            misc.set_close_reason("Closed manually by the peer".to_string());
        } else {
            misc.set_close_reason(reason.to_string());
        }
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        match time::timeout(
            SERVER_CLOSE_SEND_TIMEOUT,
            self.stream.send_tagged_and_wait("CloseReason", &msg_out),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log::warn!(
                "#{} failed to send close reason: {}",
                self.inner.id(),
                error
            ),
            Err(_) => log::warn!(
                "#{} timed out waiting for close reason write after {}ms",
                self.inner.id(),
                SERVER_CLOSE_SEND_TIMEOUT.as_millis()
            ),
        }
        raii::AuthedConnID::check_remove_session(self.inner.id(), self.session_key());
    }

    async fn handle_read_job_init_result(
        &mut self,
        id: i32,
        _file_num: i32,
        _include_hidden: bool,
        result: Result<Vec<u8>, String>,
    ) {
        // Check if this response is still expected (not stale/cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::warn!(
                "Received ReadJobInitResult for unknown or stale job id={}, ignoring",
                id
            );
            return;
        }

        match result {
            Err(error) => {
                self.cm_read_job_ids.remove(&id);
                self.send(fs::new_error(id, error, 0)).await;
            }
            Ok(dir_bytes) => {
                // Deserialize FileDirectory from protobuf bytes
                let dir = match FileDirectory::parse_from_bytes(&dir_bytes) {
                    Ok(d) => d,
                    Err(e) => {
                        log::error!("Failed to parse FileDirectory: {}", e);
                        self.cm_read_job_ids.remove(&id);
                        self.send(fs::new_error(id, "internal error".to_string(), 0))
                            .await;
                        return;
                    }
                };

                let path_str = dir.path.clone();
                let file_entries: Vec<FileEntry> = dir.entries.into();

                let listing = fs::new_dir(id, path_str.clone(), file_entries.clone());
                if let Some(error) = crate::file_message_limit::oversize_listing_reply(
                    &listing,
                    self.stream.file_message_limit(),
                ) {
                    // The peer cannot be told which files are coming, so nothing is sent.
                    log::warn!(
                        "#{} read job {}: the list of {} files does not fit this stream",
                        self.inner.id(),
                        id,
                        file_entries.len()
                    );
                    self.cm_read_job_ids.remove(&id);
                    self.send_fs(ipc::FS::CancelRead {
                        id,
                        conn_id: self.inner.id(),
                    });
                    self.cm_file_relay.push_message(error);
                    self.flush_cm_file_relay().await;
                    return;
                }
                // Send file directory to client, ahead of the blocks that follow it.
                self.cm_file_relay.push_message(listing);
                self.flush_cm_file_relay().await;

                // Post audit for file transfer
                self.post_file_audit(
                    FileAuditType::RemoteSend,
                    &path_str,
                    Self::get_files_for_audit(fs::JobType::Generic, file_entries),
                    json!({}),
                );

                // CM will handle the actual file reading and send blocks via IPC
                self.file_transferred = true;
            }
        }
    }

    async fn handle_file_block_from_cm(
        &mut self,
        id: i32,
        file_num: i32,
        data: bytes::Bytes,
        compressed: bool,
        blk_id: u32,
    ) {
        // Check if the job is still valid (not cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::debug!(
                "Dropping file block for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            // The manager counted this block as in flight; give the credit back.
            self.send_to_cm(ipc::Data::FileBlockAck {
                conn_id: self.inner.id(),
                count: 1,
            });
            return;
        }

        // Forward file block to client
        let mut block = FileTransferBlock::new();
        block.id = id;
        block.file_num = file_num;
        block.data = data.to_vec().into();
        block.compressed = compressed;
        block.blk_id = blk_id;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_block(block);
        msg.set_file_response(fr);
        self.cm_file_relay.push_block(msg);
        self.flush_cm_file_relay().await;
    }

    /// Passes what the connection manager produced on to the stream, in order and for as long
    /// as the stream has room, and returns the read credit for the blocks that left.
    ///
    /// `Stream::send` does not wait: when the outbound queue is full it fails. Sending these
    /// messages directly lost file blocks on any link slower than the disk.
    async fn flush_cm_file_relay(&mut self) {
        use crate::cm_file_flow::Relayed;
        let mut released = 0usize;
        while self.stream.file_send_ready() {
            let result = match self.cm_file_relay.front() {
                None => break,
                Some(Relayed::Message(message)) => self.stream.send(message).await,
                Some(Relayed::Raw(bytes)) => self.stream.send_raw(bytes.clone()).await,
            };
            match result {
                Ok(()) => {
                    if self.cm_file_relay.pop_sent() {
                        released += 1;
                    }
                }
                Err(err) if fs::is_would_block(&err) => break,
                Err(err) => {
                    log::warn!(
                        "#{} file relay from the connection manager stopped: {}",
                        self.inner.id(),
                        err
                    );
                    released += self.cm_file_relay.clear();
                    break;
                }
            }
        }
        if released > 0 {
            self.send_to_cm(ipc::Data::FileBlockAck {
                conn_id: self.inner.id(),
                count: released as u32,
            });
        }
        if !self.cm_file_relay.is_empty() && !self.cm_file_relay_timer_armed {
            self.cm_file_relay_timer_armed = true;
            self.file_timer = crate::rustdesk_interval(time::interval(MILLI1));
        }
    }

    async fn handle_file_read_done(&mut self, id: i32, file_num: i32) {
        // Drop stale completions for cancelled/unknown jobs
        if !self.cm_read_job_ids.remove(&id) {
            log::debug!(
                "Dropping FileReadDone for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        // Forward done message to client
        let mut done = FileTransferDone::new();
        done.id = id;
        done.file_num = file_num;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_done(done);
        msg.set_file_response(fr);
        self.cm_file_relay.push_message(msg);
        self.flush_cm_file_relay().await;
    }

    async fn handle_file_read_error(&mut self, id: i32, file_num: i32, err: String) {
        // Drop stale errors for cancelled/unknown jobs
        if !self.cm_read_job_ids.remove(&id) {
            log::debug!(
                "Dropping FileReadError for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        // Forward error to client
        self.cm_file_relay
            .push_message(fs::new_error(id, err, file_num));
        self.flush_cm_file_relay().await;
    }

    async fn handle_file_digest_from_cm(
        &mut self,
        id: i32,
        file_num: i32,
        last_modified: u64,
        file_size: u64,
        is_resume: bool,
    ) {
        // Check if the job is still valid (not cancelled)
        if !self.cm_read_job_ids.contains(&id) {
            log::debug!(
                "Dropping digest for cancelled/unknown job id={}, file_num={}",
                id,
                file_num
            );
            return;
        }

        // Forward digest to client for overwrite detection
        let mut digest = FileTransferDigest::new();
        digest.id = id;
        digest.file_num = file_num;
        digest.last_modified = last_modified;
        digest.file_size = file_size;
        digest.is_upload = false; // Server sending to client
        digest.is_resume = is_resume;

        let mut msg = Message::new();
        let mut fr = FileResponse::new();
        fr.set_digest(digest);
        msg.set_file_response(fr);
        self.cm_file_relay.push_message(msg);
        self.flush_cm_file_relay().await;
    }

    async fn process_new_read_job(&mut self, mut job: fs::TransferJob, path: String) {
        let files = job.files().to_owned();
        let job_type = job.r#type;
        let listing = fs::new_dir(job.id, path.clone(), files.clone());
        if let Some(error) = crate::file_message_limit::oversize_listing_reply(
            &listing,
            self.stream.file_message_limit(),
        ) {
            // The peer cannot be told which files are coming, so the job does not start.
            log::warn!(
                "#{} read job {}: the list of {} files does not fit this stream",
                self.inner.id(),
                job.id,
                files.len()
            );
            self.send(error).await;
            return;
        }
        self.send(listing).await;
        job.is_remote = true;
        job.conn_id = self.inner.id();
        self.read_jobs.push(job);
        self.file_timer = crate::rustdesk_interval(time::interval(MILLI1));
        let audit_path = if job_type == fs::JobType::Printer {
            "Remote print".to_owned()
        } else {
            path
        };
        self.post_file_audit(
            FileAuditType::RemoteSend,
            &audit_path,
            Self::get_files_for_audit(job_type, files),
            json!({}),
        );
    }

    async fn handle_all_files_result(
        &mut self,
        id: i32,
        path: String,
        result: Result<Vec<u8>, String>,
    ) {
        match result {
            Err(err) => {
                self.send(fs::new_error(id, err, -1)).await;
            }
            Ok(bytes) => {
                // Deserialize FileDirectory from protobuf bytes and send as FileResponse
                match FileDirectory::parse_from_bytes(&bytes) {
                    Ok(fd) => {
                        let mut msg = Message::new();
                        let mut fr = FileResponse::new();
                        fr.set_dir(fd);
                        msg.set_file_response(fr);
                        self.send(msg).await;
                    }
                    Err(e) => {
                        self.send(fs::new_error(
                            id,
                            format!("deserialize failed for {}: {}", path, e),
                            -1,
                        ))
                        .await;
                    }
                }
            }
        }
    }

    fn read_empty_dirs(&mut self, dir: &str, include_hidden: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadEmptyDirs {
            dir,
            include_hidden,
        });
    }

    fn read_dir(&mut self, dir: &str, include_hidden: bool) {
        let dir = dir.to_string();
        self.send_fs(ipc::FS::ReadDir {
            dir,
            include_hidden,
        });
    }

    /// Create a new read job and start processing it (Connection-side).
    ///
    /// This is a generic Connection-side read job creation helper used for:
    /// - Generic file transfers on non-Windows platforms
    /// - Printer jobs on all platforms (including Windows)
    ///
    /// On Windows, generic file reads are delegated to CM via `start_read_job()` in
    /// `src/ui_cm_interface.rs` for elevated access. Printer jobs bypass this delegation
    /// since they read from in-memory data (`MemoryCursor`), not the filesystem.
    ///
    /// Both Connection-side and CM-side implementations use `TransferJob::new_read()`
    /// with similar parameters. When modifying job creation logic, ensure both paths
    /// stay in sync.
    async fn create_and_start_read_job(
        &mut self,
        id: i32,
        job_type: fs::JobType,
        data_source: fs::DataSource,
        file_num: i32,
        include_hidden: bool,
        overwrite_detection: bool,
        path: String,
        check_file_limit: bool,
    ) {
        // With the limit the walk stops as soon as it is passed.
        let max_files = if check_file_limit {
            crate::ui_cm_interface::get_max_validated_files()
        } else {
            usize::MAX
        };
        // Listing the files reads the disk, so it runs off the async threads.
        let job = hbb_common::tokio::task::spawn_blocking(move || {
            fs::TransferJob::new_read_limited(
                id,
                job_type,
                "".to_string(),
                data_source,
                file_num,
                include_hidden,
                false,
                overwrite_detection,
                max_files,
            )
        })
        .await
        .unwrap_or_else(|err| Err(hbb_common::anyhow::anyhow!("walk failed: {}", err)));
        match job {
            Err(err) => {
                let err = crate::ui_cm_interface::walk_error_message(&err);
                self.send(fs::new_error(id, err, 0)).await;
            }
            Ok(job) => {
                if check_file_limit {
                    if let Err(msg) =
                        crate::ui_cm_interface::check_file_count_limit(job.files().len())
                    {
                        self.send(fs::new_error(id, msg, -1)).await;
                        return;
                    }
                }
                self.process_new_read_job(job, path).await;
            }
        }
    }

    #[inline]
    async fn send(&mut self, msg: Message) {
        // A directory listing that this stream cannot carry would be refused by `send` and
        // the peer would wait for it forever; it gets an error it can show instead.
        let msg = match crate::file_message_limit::oversize_listing_reply(
            &msg,
            self.stream.file_message_limit(),
        ) {
            Some(error) => {
                log::warn!(
                    "#{} a directory listing does not fit this stream; an error is sent instead",
                    self.inner.id()
                );
                error
            }
            None => msg,
        };
        allow_err!(self.stream.send(&msg).await);
    }

    pub fn alive_conns() -> Vec<i32> {
        ALIVE_CONNS.lock().unwrap().clone()
    }

    #[cfg(windows)]
    fn portable_check(&mut self) {
        if self.portable.is_installed || !self.is_remote() || !self.keyboard {
            return;
        }
        let running = portable_client::running();
        let show_elevation = crate::ui_cm_interface::can_elevate();
        self.send_to_cm(ipc::Data::DataPortableService(
            ipc::DataPortableService::CmShowElevation(show_elevation),
        ));
        if self.authorized {
            let p = &mut self.portable;
            if Some(running) != p.last_running {
                p.last_running = Some(running);
                let mut misc = Misc::new();
                misc.set_portable_service_running(running);
                let mut msg = Message::new();
                msg.set_misc(misc);
                self.inner.send(msg.into());
            }
            let uac = crate::video_service::IS_UAC_RUNNING.lock().unwrap().clone();
            if p.last_uac != uac {
                p.last_uac = uac;
                if !uac || !running {
                    let mut misc = Misc::new();
                    misc.set_uac(uac);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
            let foreground_window_elevated = crate::video_service::IS_FOREGROUND_WINDOW_ELEVATED
                .lock()
                .unwrap()
                .clone();
            if p.last_foreground_window_elevated != foreground_window_elevated {
                p.last_foreground_window_elevated = foreground_window_elevated;
                if !foreground_window_elevated || !running {
                    let mut misc = Misc::new();
                    misc.set_foreground_window_elevated(foreground_window_elevated);
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.inner.send(msg.into());
                }
            }
        }
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn release_pressed_modifiers(&mut self) {
        for modifier in self.pressed_modifiers.iter() {
            rdev::simulate(&rdev::EventType::KeyRelease(*modifier)).ok();
        }
        self.pressed_modifiers.clear();
    }

    fn get_auto_disconenct_timer() -> Option<(Instant, u64)> {
        if Config::get_option("allow-auto-disconnect") == "Y" {
            let mut minute: u64 = Config::get_option("auto-disconnect-timeout")
                .parse()
                .unwrap_or(10);
            if minute == 0 {
                minute = 10;
            }
            Some((Instant::now(), minute))
        } else {
            None
        }
    }

    fn update_auto_disconnect_timer(&mut self) {
        self.auto_disconnect_timer
            .as_mut()
            .map(|t| t.0 = Instant::now());
    }

    fn update_supported_encoding(&mut self) {
        let Some(last) = &self.last_supported_encoding else {
            return;
        };
        #[cfg(all(
            feature = "hwcodec",
            not(any(target_os = "android", target_os = "ios"))
        ))]
        if (self.is_authed_remote_conn() || self.is_authed_view_camera_conn())
            && scrap::codec::host_resource_mode().hardware_allowed()
        {
            // A host started in Minimize GPU may have skipped its initial probe.
            scrap::hwcodec::ensure_local_hwcodec_config();
            let generation = scrap::hwcodec::HwCodecConfig::capability_generation();
            if self.last_hwcodec_capability_generation != Some(generation) {
                self.last_hwcodec_capability_generation = Some(generation);
                scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Check);
            }
        }
        let usable = scrap::codec::Encoder::usable_encoding();
        let Some(usable) = usable else {
            return;
        };
        if usable.vp8 != last.vp8
            || usable.av1 != last.av1
            || usable.av1_hw != last.av1_hw
            || usable.h264 != last.h264
            || usable.h265 != last.h265
            || usable.h264_hq != last.h264_hq
            || usable.h265_hq != last.h265_hq
        {
            let mut misc: Misc = Misc::new();
            let supported_encoding = SupportedEncoding {
                vp8: usable.vp8,
                av1: usable.av1,
                av1_hw: usable.av1_hw,
                h264: usable.h264,
                h265: usable.h265,
                h264_hq: usable.h264_hq,
                h265_hq: usable.h265_hq,
                ..last.clone()
            };
            log::info!("update supported encoding: {:?}", supported_encoding);
            self.last_supported_encoding = Some(supported_encoding.clone());
            misc.set_supported_encoding(supported_encoding);
            let mut msg = Message::new();
            msg.set_misc(misc);
            self.inner.send(msg.into());
        };
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_cursor_switch_display(&mut self, pos: CursorPosition) {
        if self.multi_ui_session {
            return;
        }
        let displays = super::display_service::get_sync_displays();
        let d_index = displays.iter().position(|d| {
            let scale = d.scale;
            pos.x >= d.x
                && pos.y >= d.y
                && (pos.x - d.x) as f64 * scale < d.width as f64
                && (pos.y - d.y) as f64 * scale < d.height as f64
        });
        if let Some(d_index) = d_index {
            if self.display_idx != d_index {
                let mut misc = Misc::new();
                misc.set_follow_current_display(d_index as i32);
                let mut msg_out = Message::new();
                msg_out.set_misc(misc);
                self.send(msg_out).await;
            }
        }
    }

    #[inline]
    fn session_key(&self) -> SessionKey {
        SessionKey {
            peer_id: self.lr.my_id.clone(),
            name: self.lr.my_name.clone(),
            session_id: self.lr.session_id,
        }
    }

    /// The connection type of an authorized session, if it is authorized.
    fn session_conn_type(&self) -> Option<AuthConnType> {
        self.authed_conn_id.as_ref().map(|id| id.conn_type())
    }

    /// `session-scope-filter=N` only reports violations instead of dropping the
    /// messages (the kill switch).
    fn session_scope_filter_enabled() -> bool {
        Config::get_option("session-scope-filter") != "N"
    }

    /// Reports a message family a session type has no business sending, once
    /// per family and connection.
    fn note_scope_violation(&mut self, conn_type: AuthConnType, family: &'static str) {
        if self.scope_violations_reported.insert(family) {
            log::warn!(
                "#{} {:?} session sent a {} message outside its scope{}",
                self.inner.id(),
                conn_type,
                family,
                if Self::session_scope_filter_enabled() {
                    ": dropped"
                } else {
                    " (session-scope-filter=N: not dropped)"
                }
            );
        }
    }

    fn is_authed_remote_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::Remote;
        }
        false
    }

    fn is_authed_view_camera_conn(&self) -> bool {
        if let Some(id) = self.authed_conn_id.as_ref() {
            return id.conn_type() == AuthConnType::ViewCamera;
        }
        false
    }

    #[cfg(feature = "unix-file-copy-paste")]
    async fn handle_file_clip(&mut self, clip: clipboard::ClipboardFile) {
        let is_stopping_allowed = clip.is_stopping_allowed();
        let file_transfer_enabled = self.file_transfer_enabled();
        let stop = is_stopping_allowed && !file_transfer_enabled;
        log::debug!(
            "Process clipboard message from clip, stop: {}, is_stopping_allowed: {}, file_transfer_enabled: {}",
            stop, is_stopping_allowed, file_transfer_enabled);
        if !stop {
            use hbb_common::config::keys::OPTION_ONE_WAY_FILE_TRANSFER;
            // Note: Code will not reach here if `crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"` is true.
            // Because `file-clipboard` service will not be subscribed.
            // But we still check it here to keep the same logic to windows version in `ui_cm_interface.rs`.
            if clip.is_beginning_message()
                && crate::get_builtin_option(OPTION_ONE_WAY_FILE_TRANSFER) == "Y"
            {
                // If one way file transfer is enabled, don't send clipboard file to client
            } else {
                // Maybe we should end the connection, because copy&paste files causes everything to wait.
                allow_err!(
                    self.stream
                        .send(&crate::clipboard_file::clip_2_msg(clip))
                        .await
                );
            }
        }
    }

    #[inline]
    #[cfg(feature = "unix-file-copy-paste")]
    fn try_empty_file_clipboard(&mut self) {
        try_empty_clipboard_files(ClipboardSide::Host, self.inner.id());
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_printer_request(&mut self, data: Vec<u8>) {
        // This path is only used to identify the printer job.
        let path = format!("RustDesk://FsJob//Printer/{}", get_time());

        let msg = fs::new_send(0, fs::JobType::Printer, path.clone(), 1, false);
        self.send(msg).await;
        self.printer_data
            .retain(|(t, _, _)| t.elapsed().as_secs() < 60);
        self.printer_data.push((Instant::now(), path, data));
    }

    #[cfg(all(target_os = "windows", feature = "flutter"))]
    async fn send_remote_printing_disallowed(&mut self) {
        let mut msg_out = Message::new();
        let res = MessageBox {
            msgtype: "custom-nook-nocancel-hasclose".to_owned(),
            title: "remote-printing-disallowed-tile-tip".to_owned(),
            text: "remote-printing-disallowed-text-tip".to_owned(),
            link: "".to_owned(),
            ..Default::default()
        };
        msg_out.set_message_box(res);
        self.send(msg_out).await;
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn update_terminal_persistence(&mut self, persistent: bool) {
        self.terminal_persistent = persistent;
        terminal_service::set_persistent(&self.terminal_service_id, persistent).ok();
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn init_terminal_service(&mut self) {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreachable, but keep it for safety
            log::error!("Terminal user token is not set.");
            return;
        };
        if self.terminal_service_id.is_empty() {
            self.terminal_service_id = terminal_service::generate_service_id();
        }
        let s = Box::new(terminal_service::new(
            self.terminal_service_id.clone(),
            self.terminal_persistent,
            user_token.to_terminal_service_token(),
        ));
        s.on_subscribe(self.inner.clone());
        self.terminal_generic_service = Some(s);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    async fn handle_terminal_action(&mut self, action: TerminalAction) -> ResultType<()> {
        debug_assert!(self.terminal_user_token.is_some());
        let Some(user_token) = self.terminal_user_token.clone() else {
            // unreacheable, but keep it for safety
            bail!("Terminal user token is not set.");
        };
        let mut proxy = terminal_service::TerminalServiceProxy::new(
            self.terminal_service_id.clone(),
            Some(self.terminal_persistent),
            user_token.to_terminal_service_token(),
        );

        match proxy.handle_action(&action) {
            Ok(Some(response)) => {
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
            Ok(None) => {
                // No response needed
            }
            Err(err) => {
                let mut response = TerminalResponse::new();
                let mut error = TerminalError::new();
                error.message = format!("Failed to handle action: {}", err);
                response.set_error(error);
                let mut msg_out = Message::new();
                msg_out.set_terminal_response(response);
                self.send(msg_out).await;
            }
        }

        Ok(())
    }
}

/// Starts the client that connects back. A service that runs as root or SYSTEM
/// starts it in the logged-in user's session instead of its own.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn spawn_switch_sides_client(connect_target: &str) {
    // The token itself is fetched from this process over the local IPC.
    let args = vec!["--connect", connect_target, "--switch_uuid", "pending"];
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    if crate::platform::is_root() {
        allow_err!(crate::platform::run_as_user(args));
        return;
    }
    allow_err!(crate::run_me(args));
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn insert_switch_sides_uuid(id: String, uuid: uuid::Uuid) {
    insert_switch_sides_token(
        &mut SWITCH_SIDES_UUID.lock().unwrap(),
        id,
        uuid,
        tokio::time::Instant::now(),
    );
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn insert_pending_switch_sides_uuid(id: String, uuid: uuid::Uuid) {
    insert_switch_sides_token(
        &mut PENDING_SWITCH_SIDES_UUID.lock().unwrap(),
        switch_sides_key(&id),
        uuid,
        tokio::time::Instant::now(),
    );
}

/// Hands the local client that was started for a switch its token, once.
#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn take_pending_switch_sides_uuid(id: &str) -> Option<uuid::Uuid> {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    let now = tokio::time::Instant::now();
    uuids
        .retain(|_, (created, _)| now.saturating_duration_since(*created) < SWITCH_SIDES_TOKEN_TTL);
    uuids.remove(&switch_sides_key(id)).map(|(_, uuid)| uuid)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn remove_pending_switch_sides_uuid(id: &str, uuid: &uuid::Uuid) -> bool {
    let mut uuids = PENDING_SWITCH_SIDES_UUID.lock().unwrap();
    let key = switch_sides_key(id);
    let now = tokio::time::Instant::now();
    uuids
        .retain(|_, (created, _)| now.saturating_duration_since(*created) < SWITCH_SIDES_TOKEN_TTL);
    if uuids.get(&key).map(|(_, stored)| stored == uuid) == Some(true) {
        uuids.remove(&key);
        true
    } else {
        false
    }
}

/// What the viewer is told when the connection manager does not start here. It has
/// "failed" in it, so the viewer shows it instead of reconnecting (`check_if_retry`).
const CM_START_FAILED_REASON: &str =
    "The connection manager failed to start on the remote computer";

#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn start_ipc(
    mut rx_to_cm: mpsc::UnboundedReceiver<ipc::Data>,
    tx_from_cm: mpsc::UnboundedSender<ipc::Data>,
    mut _rx_desktop_ready: mpsc::Receiver<()>,
    tx_stream_ready: mpsc::Sender<()>,
) -> ResultType<()> {
    use hbb_common::anyhow::anyhow;

    loop {
        if !crate::platform::is_prelogin() {
            break;
        }
        sleep(1.).await;
    }
    let mut stream = None;
    if let Ok(s) = crate::ipc::connect(1000, "_cm").await {
        stream = Some(s);
    } else {
        #[allow(unused_mut)]
        #[allow(unused_assignments)]
        let mut args = vec!["--cm"];
        #[allow(unused_mut)]
        #[cfg(target_os = "linux")]
        let mut user = None;

        // Cm run as user, wait until desktop session is ready.
        #[cfg(target_os = "linux")]
        if crate::platform::is_headless_allowed() && linux_desktop_manager::is_headless() {
            let mut username = linux_desktop_manager::get_username();
            loop {
                if !username.is_empty() {
                    break;
                }
                let _res = timeout(1_000, _rx_desktop_ready.recv()).await;
                username = linux_desktop_manager::get_username();
            }
            let uid = match linux_desktop_manager::get_uid_by_username(&username) {
                Some(uid) => uid.to_string(),
                None => bail!("Invalid username {}", &username),
            };
            user = Some((uid, username));
            args = vec!["--cm-no-ui"];
        }
        let run_done;
        // The connection manager started in the user's session, to see it exit before it
        // opens its channel: the launch itself reports success either way.
        #[cfg(windows)]
        let mut cm_process: Option<crate::platform::SessionProcess> = None;
        if crate::platform::is_root() {
            let mut res = Ok(None);
            for _ in 0..10 {
                #[cfg(windows)]
                {
                    log::debug!("Start cm");
                    res = crate::platform::run_as_user_watched(args.clone()).map(|process| {
                        cm_process = process;
                        None
                    });
                }
                #[cfg(not(any(target_os = "linux", windows)))]
                {
                    log::debug!("Start cm");
                    res = crate::platform::run_as_user(args.clone());
                }
                #[cfg(target_os = "linux")]
                {
                    log::debug!("Start cm");
                    res = crate::platform::run_as_user(
                        args.clone(),
                        user.clone(),
                        None::<(&str, &str)>,
                    );
                }
                if res.is_ok() {
                    break;
                }
                log::error!("Failed to run cm: {res:?}");
                sleep(1.).await;
            }
            if let Some(task) = res? {
                super::CHILD_PROCESS.lock().unwrap().push(task);
            }
            run_done = true;
        } else {
            run_done = false;
        }
        if !run_done {
            log::debug!("Start cm");
            super::CHILD_PROCESS
                .lock()
                .unwrap()
                .push(crate::run_me(args)?);
        }
        for _ in 0..20 {
            sleep(0.3).await;
            #[cfg(target_os = "linux")]
            let connected = match user
                .as_ref()
                .and_then(|(uid, _)| uid.parse::<u32>().ok())
                .filter(|_| crate::platform::is_root())
            {
                // A root server started the connection manager as that user: it
                // listens under the user's directory, not root's.
                Some(uid) => crate::ipc::connect_for_uid(1000, uid, "_cm").await,
                None => crate::ipc::connect(1000, "_cm").await,
            };
            #[cfg(not(target_os = "linux"))]
            let connected = crate::ipc::connect(1000, "_cm").await;
            if let Ok(s) = connected {
                stream = Some(s);
                break;
            }
            #[cfg(windows)]
            if let Some(code) = cm_process.as_ref().and_then(|process| process.exit_code()) {
                log::error!(
                    "The connection manager exited with code {code:#x} ({code}) before it opened its channel"
                );
                bail!("Failed to connect to connection manager: it exited with code {code:#x}");
            }
        }
        if stream.is_none() {
            #[cfg(windows)]
            if let Some(process) = cm_process.as_ref() {
                log::error!(
                    "The connection manager (pid {}) is running but did not open its channel within 6 s",
                    process.id()
                );
            }
            bail!("Failed to connect to connection manager");
        }
    }

    let _res = tx_stream_ready.send(()).await;
    let mut stream = stream.ok_or(anyhow!("none stream"))?;
    loop {
        tokio::select! {
            res = stream.next() => {
                match res {
                    Err(err) => {
                        return Err(err.into());
                    }
                    Ok(Some(data)) => {
                        match data {
                            ipc::Data::ClickTime(_)=> {
                                let ct = CLICK_TIME.load(Ordering::SeqCst);
                                let data = ipc::Data::ClickTime(ct);
                                stream.send(&data).await?;
                            }
                            // FileBlockFromCM: data is always sent separately via send_raw.
                            // The data field has #[serde(skip)], so it's empty after deserialization.
                            // Read the raw data bytes following this message.
                            //
                            // Note: Empty data (for empty files) is correctly handled. BytesCodec with
                            // raw=false adds a length prefix, so next_raw() returns empty BytesMut for
                            // zero-length frames. This mirrors the WriteBlock pattern below.
                            ipc::Data::FileBlockFromCM { id, file_num, data: _, compressed, conn_id, blk_id } => {
                                let raw_data = stream.next_raw().await?;
                                tx_from_cm.send(ipc::Data::FileBlockFromCM {
                                    id,
                                    file_num,
                                    data: raw_data.into(),
                                    compressed,
                                    conn_id,
                                    blk_id,
                                })?;
                            }
                            _ => {
                                if matches!(&data, ipc::Data::Close) {
                                    log::info!("cm ipc bridge: close received from connection manager");
                                }
                                tx_from_cm.send(data)?;
                            }
                        }
                    }
                    _ => {}
                }
            }
            res = rx_to_cm.recv() => {
                match res {
                    Some(data) => {
                        if matches!(&data, ipc::Data::Close) {
                            log::info!("cm ipc bridge: close sent to connection manager");
                        }
                        if let Data::FS(ipc::FS::WriteBlock{id,
                            file_num,
                            data,
                            compressed,
                            blk_id}) = data {
                                stream.send(&Data::FS(ipc::FS::WriteBlock{id, file_num, data: Bytes::new(), compressed, blk_id})).await?;
                                stream.send_raw(data).await?;
                        } else {
                            stream.send(&data).await?;
                        }
                    }
                    None => {
                        bail!("expected");
                    }
                }
            }
        }
    }
}

// in case screen is sleep and blank, here to activate it
async fn try_activate_screen() {
    #[cfg(windows)]
    std::thread::spawn(|| {
        mouse_move_relative(-6, -6);
        std::thread::sleep(std::time::Duration::from_millis(30));
        mouse_move_relative(6, 6);
    });
    #[cfg(target_os = "linux")]
    if crate::platform::linux::is_x11() {
        let result = tokio::task::spawn_blocking(crate::platform::linux::wake_x11_display).await;
        match result {
            Ok(Ok(())) => {}
            Ok(Err(error)) => log::debug!("Could not wake the X11 display: {error}"),
            Err(error) => log::debug!("X11 display wake task failed: {error}"),
        }
    }
}

pub enum AlarmAuditType {
    IpWhitelist = 0,
    ExceedThirtyAttempts = 1,
    SixAttemptsWithinOneMinute = 2,
    // ExceedThirtyLoginAttempts = 3,
    // MultipleLoginsAttemptsWithinOneMinute = 4,
    // MultipleLoginsAttemptsWithinOneHour = 5,
    ExceedIPv6PrefixAttempts = 6,
    TerminalOsLoginBackoff = 7,
    TerminalOsLoginConcurrency = 8,
}

pub enum FileAuditType {
    RemoteSend = 0,
    RemoteReceive = 1,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileActionLog {
    id: i32,
    conn_id: i32,
    path: String,
    dir: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct FileRenameLog {
    conn_id: i32,
    path: String,
    new_name: String,
}

struct FileRemoveLogControl {
    conn_id: i32,
    instant: Instant,
    removed_files: Vec<FileRemoveFile>,
    removed_dirs: Vec<FileRemoveDir>,
}

impl FileRemoveLogControl {
    fn new(conn_id: i32) -> Self {
        FileRemoveLogControl {
            conn_id,
            instant: Instant::now(),
            removed_files: vec![],
            removed_dirs: vec![],
        }
    }

    fn on_remove_file(&mut self, f: FileRemoveFile) -> Option<ipc::Data> {
        self.instant = Instant::now();
        self.removed_files.push(f.clone());
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: f.id,
                conn_id: self.conn_id,
                path: f.path,
                dir: false,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_remove_dir(&mut self, d: FileRemoveDir) -> Option<ipc::Data> {
        self.instant = Instant::now();
        let direct_child = |parent: &str, child: &str| {
            PathBuf::from(child).parent().map(|x| x.to_path_buf()) == Some(PathBuf::from(parent))
        };
        self.removed_files
            .retain(|f| !direct_child(&f.path, &d.path));
        self.removed_dirs
            .retain(|x| !direct_child(&d.path, &x.path));
        if !self
            .removed_dirs
            .iter()
            .any(|x| direct_child(&x.path, &d.path))
        {
            self.removed_dirs.push(d.clone());
        }
        Some(ipc::Data::FileTransferLog((
            "remove".to_string(),
            serde_json::to_string(&FileActionLog {
                id: d.id,
                conn_id: self.conn_id,
                path: d.path,
                dir: true,
            })
            .unwrap_or_default(),
        )))
    }

    fn on_timer(&mut self) -> Vec<ipc::Data> {
        if self.instant.elapsed().as_secs() < 1 {
            return vec![];
        }
        let mut v: Vec<ipc::Data> = vec![];
        self.removed_files
            .drain(..)
            .map(|f| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: f.id,
                        conn_id: self.conn_id,
                        path: f.path,
                        dir: false,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        self.removed_dirs
            .drain(..)
            .map(|d| {
                v.push(ipc::Data::FileTransferLog((
                    "remove".to_string(),
                    serde_json::to_string(&FileActionLog {
                        id: d.id,
                        conn_id: self.conn_id,
                        path: d.path,
                        dir: true,
                    })
                    .unwrap_or_default(),
                )));
            })
            .count();
        v
    }
}

fn start_wakelock_thread() -> std::sync::mpsc::Sender<(usize, usize)> {
    // Check if we should keep awake during incoming sessions
    use crate::platform::{get_wakelock, WakeLock};
    let (tx, rx) = std::sync::mpsc::channel::<(usize, usize)>();
    std::thread::spawn(move || {
        let mut wakelock: Option<WakeLock> = None;
        let mut last_display = false;
        loop {
            match rx.recv() {
                Ok((conn_count, remote_count)) => {
                    let keep_awake = config::Config::get_bool_option(
                        keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS,
                    );
                    *WAKELOCK_KEEP_AWAKE_OPTION.lock().unwrap() = Some(keep_awake);
                    if conn_count == 0 || !keep_awake {
                        if wakelock.is_some() {
                            wakelock = None;
                            log::info!("drop wakelock");
                        }
                    } else {
                        let mut display = remote_count > 0;
                        if let Some(_w) = wakelock.as_mut() {
                            if display != last_display {
                                #[cfg(any(target_os = "windows", target_os = "macos"))]
                                {
                                    log::info!("set wakelock display to {display}");
                                    if let Err(e) = _w.set_display(display) {
                                        log::error!(
                                            "failed to set wakelock display to {display}: {e:?}"
                                        );
                                    }
                                }
                            }
                        } else {
                            if cfg!(target_os = "linux") {
                                display = true;
                            }
                            wakelock = Some(get_wakelock(display));
                        }
                        last_display = display;
                    }
                }
                Err(e) => {
                    log::error!("wakelock receive error: {e:?}");
                    break;
                }
            }
        }
    });
    tx
}

#[cfg(all(target_os = "windows", feature = "flutter"))]
pub fn on_printer_data(data: Vec<u8>) {
    crate::server::AUTHED_CONNS
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.printer)
        .next()
        .map(|c| {
            c.sender.send(AuthedConnectionCommand::PrinterData(data)).ok();
        });
}

#[cfg(windows)]
pub struct PortableState {
    pub last_uac: bool,
    pub last_foreground_window_elevated: bool,
    pub last_running: Option<bool>,
    pub is_installed: bool,
}

#[cfg(windows)]
impl Default for PortableState {
    fn default() -> Self {
        Self {
            is_installed: crate::platform::is_installed(),
            last_uac: Default::default(),
            last_foreground_window_elevated: Default::default(),
            last_running: Default::default(),
        }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if self.authed_conn_id.as_ref().is_some_and(|conn| {
            matches!(conn.conn_type(), AuthConnType::Remote | AuthConnType::ViewCamera)
        }) {
            let id = self.inner.id();
            scrap::codec::Encoder::update(scrap::codec::EncodingUpdate::Remove(id));
            if video_service::remove_shared_video_options(id) {
                self.refresh_monitor_video_services();
            }
        }
        self.revoke_remote_input_authorization();
        #[cfg(any(windows, target_os = "linux"))]
        self.release_pressed_modifiers();

        if let Some(s) = self.terminal_generic_service.as_ref() {
            s.join();
        }

        #[cfg(target_os = "windows")]
        if let Some(TerminalUserToken::CurrentLogonUser(token)) = self.terminal_user_token.take() {
            if token.as_raw() != 0 {
                unsafe {
                    hbb_common::allow_err!(CloseHandle(HANDLE(token.as_raw() as _)));
                };
            }
        }
    }
}

#[cfg(target_os = "linux")]
struct LinuxHeadlessHandle {
    pub is_headless_allowed: bool,
    pub is_headless: bool,
    pub wait_ipc_timeout: u64,
    pub rx_cm_stream_ready: mpsc::Receiver<()>,
    pub tx_desktop_ready: mpsc::Sender<()>,
}

#[cfg(target_os = "linux")]
impl LinuxHeadlessHandle {
    pub fn new(rx_cm_stream_ready: mpsc::Receiver<()>, tx_desktop_ready: mpsc::Sender<()>) -> Self {
        let is_headless_allowed = crate::is_server() && crate::platform::is_headless_allowed();
        let is_headless = is_headless_allowed && linux_desktop_manager::is_headless();
        Self {
            is_headless_allowed,
            is_headless,
            wait_ipc_timeout: 10_000,
            rx_cm_stream_ready,
            tx_desktop_ready,
        }
    }

    pub fn try_start_desktop(&mut self, os_login: Option<&OSLogin>) -> String {
        if self.is_headless_allowed {
            match os_login {
                Some(os_login) => {
                    linux_desktop_manager::try_start_desktop(&os_login.username, &os_login.password)
                }
                None => linux_desktop_manager::try_start_desktop("", ""),
            }
        } else {
            "".to_string()
        }
    }

    pub async fn wait_desktop_cm_ready(&mut self) {
        if self.is_headless {
            self.tx_desktop_ready.send(()).await.ok();
            let _res = timeout(self.wait_ipc_timeout, self.rx_cm_stream_ready.recv()).await;
        }
    }
}

extern "C" fn connection_shutdown_hook() {
    // https://stackoverflow.com/questions/35980148/why-does-an-atexit-handler-panic-when-it-accesses-stdout
    // Please make sure there is no print in the call stack
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    {
        *WALLPAPER_REMOVER.lock().unwrap() = None;
    }
}

#[cfg(target_os = "macos")]
#[derive(Debug, Default)]
struct Retina {
    displays: Vec<DisplayInfo>,
}

#[cfg(target_os = "macos")]
impl Retina {
    #[inline]
    fn set_displays(&mut self, displays: &Vec<DisplayInfo>) {
        self.displays = displays.clone();
    }

    #[inline]
    fn on_mouse_event(&mut self, e: &mut MouseEvent, current: usize) {
        let evt_type = e.mask & crate::input::MOUSE_TYPE_MASK;
        // Delta-based events do not contain absolute coordinates.
        // Avoid applying Retina coordinate scaling to them.
        if evt_type == crate::input::MOUSE_TYPE_WHEEL
            || evt_type == crate::input::MOUSE_TYPE_TRACKPAD
            || evt_type == crate::input::MOUSE_TYPE_MOVE_RELATIVE
        {
            return;
        }
        let Some(d) = self.displays.get(current) else {
            return;
        };
        let s = d.scale;
        if s > 1.0 && e.x >= d.x && e.y >= d.y && e.x < d.x + d.width && e.y < d.y + d.height {
            e.x = d.x + ((e.x - d.x) as f64 / s) as i32;
            e.y = d.y + ((e.y - d.y) as f64 / s) as i32;
        }
    }

    #[inline]
    fn on_cursor_pos(&mut self, pos: &CursorPosition, current: usize) -> Option<Message> {
        let Some(d) = self.displays.get(current) else {
            return None;
        };
        let s = d.scale;
        if s > 1.0
            && pos.x >= d.x
            && pos.y >= d.y
            && (pos.x - d.x) as f64 * s < d.width as f64
            && (pos.y - d.y) as f64 * s < d.height as f64
        {
            let mut pos = pos.clone();
            pos.x = d.x + ((pos.x - d.x) as f64 * s) as i32;
            pos.y = d.y + ((pos.y - d.y) as f64 * s) as i32;
            let mut msg = Message::new();
            msg.set_cursor_position(pos);
            return Some(msg);
        }
        None
    }
}

/// Get control permission state from CONTROL_PERMISSIONS_ARRAY.
/// Returns: Some(false) if any disable, Some(true) if any enable (and no disable), None if not set.
pub fn get_control_permission_state(
    permission: hbb_common::rendezvous_proto::control_permissions::Permission,
    disable_if_has_disabled: bool,
) -> Option<bool> {
    let control_permissions = CONTROL_PERMISSIONS_ARRAY.lock().unwrap();
    let mut has_enable = false;
    let mut has_disable = false;
    for (_, cp) in control_permissions.iter() {
        match crate::get_control_permission(cp.permissions, permission) {
            Some(false) => has_disable = true,
            Some(true) => has_enable = true,
            None => {}
        }
    }
    if disable_if_has_disabled {
        if has_disable {
            Some(false)
        } else if has_enable {
            Some(true)
        } else {
            None
        }
    } else {
        if has_enable {
            Some(true)
        } else if has_disable {
            Some(false)
        } else {
            None
        }
    }
}

enum AuthedConnectionCommand {
    Close,
    #[cfg(target_os = "linux")]
    GreeterHandover(tokio::sync::oneshot::Sender<()>),
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    PrinterData(Vec<u8>),
}

pub struct AuthedConn {
    pub conn_id: i32,
    pub conn_type: AuthConnType,
    pub session_key: SessionKey,
    pub auth_kind: SessionAuthKind,
    /// The per-connection input queue paired with `rx_from_authed` in the
    /// target server loop. This is not the connection-manager/UI queue.
    sender: mpsc::UnboundedSender<AuthedConnectionCommand>,
    #[cfg(target_os = "linux")]
    greeter_view: bool,
    /// A bounded, control-free label captured at authorization time. This is
    /// the device name for new clients and the legacy account name otherwise.
    pub viewer_name: String,
    /// The stream output queue used for roster updates.
    pub wire_sender: Option<Sender>,
    pub printer: bool,
}

#[cfg(target_os = "linux")]
pub(crate) async fn notify_greeter_viewers() {
    let pending: Vec<_> = AUTHED_CONNS
        .lock()
        .unwrap()
        .iter()
        .filter(|connection| connection.greeter_view)
        .filter_map(|connection| {
            let (complete, completed) = tokio::sync::oneshot::channel();
            connection
                .sender
                .send(AuthedConnectionCommand::GreeterHandover(complete))
                .ok()?;
            Some(completed)
        })
        .collect();
    for completed in pending {
        let _ = completed.await;
    }
}

fn should_block_rustadmin_gui_for_remote_auth_kinds(
    auth_kinds: impl IntoIterator<Item = SessionAuthKind>,
) -> bool {
    auth_kinds
        .into_iter()
        .any(|auth_kind| !auth_kind.is_unattended_access())
}

pub fn should_block_rustadmin_gui_for_active_sessions() -> bool {
    let authed_conns = AUTHED_CONNS.lock().unwrap();
    should_block_rustadmin_gui_for_remote_auth_kinds(
        authed_conns
            .iter()
            .filter(|c| c.conn_type == AuthConnType::Remote)
            .map(|c| c.auth_kind),
    )
}

const SHARED_VIEWER_NAME_MAX_BYTES: usize = 80;

fn bounded_shared_viewer_name(value: &str) -> String {
    let mut name = String::with_capacity(value.len().min(SHARED_VIEWER_NAME_MAX_BYTES));
    for ch in value.chars() {
        if ch.is_control() {
            continue;
        }
        let size = ch.len_utf8();
        if name.len() + size > SHARED_VIEWER_NAME_MAX_BYTES {
            break;
        }
        name.push(ch);
    }
    name
}

fn shared_viewer_label(device_name: &str, session_name: &str, conn_id: i32) -> String {
    for label in [device_name, session_name] {
        let name = bounded_shared_viewer_name(label.trim());
        if !name.trim().is_empty() {
            return name;
        }
    }
    format!("Viewer #{conn_id}")
}

fn shared_viewer_message(self_id: i32, can_disconnect: bool, viewers: &[&AuthedConn]) -> Message {
    let mut shared_viewers = SharedViewers {
        self_id,
        can_disconnect,
        supports_disconnect_others: true,
        viewers: Vec::with_capacity(viewers.len()),
        ..Default::default()
    };
    for connection in viewers.iter() {
        shared_viewers.viewers.push(SharedViewer {
            id: connection.conn_id,
            name: connection.viewer_name.clone(),
            ..Default::default()
        });
    }
    let mut misc = Misc::new();
    misc.set_shared_viewers(shared_viewers);
    let mut message = Message::new();
    message.set_misc(misc);
    message
}

fn broadcast_shared_viewers_for(connections: &[AuthedConn]) {
    let mut viewers = connections
        .iter()
        .filter(|connection| connection.conn_type == AuthConnType::Remote)
        .collect::<Vec<_>>();
    viewers.sort_by_key(|connection| connection.conn_id);
    for connection in viewers.iter() {
        let Some(sender) = connection.wire_sender.as_ref() else {
            continue;
        };
        let message = shared_viewer_message(
            connection.conn_id,
            connection.auth_kind.is_unattended_access(),
            &viewers,
        );
        allow_err!(sender.send((Instant::now(), Arc::new(message))));
    }
}

fn broadcast_shared_viewers() {
    // Keep the lock through the nonblocking sends so concurrent join/drop events cannot
    // enqueue an older snapshot after a newer one.
    // The new Misc oneof field is optional on the wire; old peers skip it as unknown.
    let connections = AUTHED_CONNS.lock().unwrap();
    broadcast_shared_viewers_for(&connections);
}

fn disconnect_shared_viewer(requester_id: i32, target_id: i32) -> bool {
    let connections = AUTHED_CONNS.lock().unwrap();
    queue_shared_viewer_disconnects(&connections, requester_id, Some(target_id)) == 1
}

fn disconnect_other_shared_viewers(requester_id: i32) -> usize {
    let connections = AUTHED_CONNS.lock().unwrap();
    queue_shared_viewer_disconnects(&connections, requester_id, None)
}

fn queue_shared_viewer_disconnects(
    connections: &[AuthedConn],
    requester_id: i32,
    target_id: Option<i32>,
) -> usize {
    let requester_allowed = connections.iter().any(|connection| {
        connection.conn_id == requester_id
            && connection.conn_type == AuthConnType::Remote
            && connection.auth_kind.is_unattended_access()
    });
    if !requester_allowed {
        return 0;
    }
    connections
        .iter()
        .filter(|connection| {
            connection.conn_id != requester_id && connection.conn_type == AuthConnType::Remote
        })
        .filter(|connection| target_id.map_or(true, |target| connection.conn_id == target))
        .filter(|connection| connection.sender.send(AuthedConnectionCommand::Close).is_ok())
        .count()
}

mod raii {
    // ALIVE_CONNS: all connections, including unauthorized connections
    // AUTHED_CONNS: all authorized connections
    // CONTROL_PERMISSIONS_ARRAY: all non-None control permissions

    use super::*;
    pub struct ConnectionID(i32);

    impl ConnectionID {
        pub fn new(id: i32) -> Self {
            ALIVE_CONNS.lock().unwrap().push(id);
            Self(id)
        }
    }

    impl Drop for ConnectionID {
        fn drop(&mut self) {
            let mut active_conns_lock = ALIVE_CONNS.lock().unwrap();
            active_conns_lock.retain(|&c| c != self.0);
        }
    }

    pub struct AuthedConnID(i32, AuthConnType);

    impl AuthedConnID {
        pub(super) fn new(
            conn_id: i32,
            conn_type: AuthConnType,
            session_key: SessionKey,
            auth_kind: SessionAuthKind,
            sender: mpsc::UnboundedSender<AuthedConnectionCommand>,
            #[cfg(target_os = "linux")]
            greeter_view: bool,
            wire_sender: Option<Sender>,
            lr: LoginRequest,
        ) -> Self {
            let viewer_name = shared_viewer_label(&lr.device_name, &session_key.name, conn_id);
            let printer = conn_type == crate::server::AuthConnType::Remote
                && crate::is_support_remote_print(&lr.version)
                && lr.my_platform == hbb_common::whoami::Platform::Windows.to_string();
            AUTHED_CONNS.lock().unwrap().push(AuthedConn {
                conn_id,
                conn_type,
                session_key,
                auth_kind,
                sender,
                #[cfg(target_os = "linux")]
                greeter_view,
                viewer_name,
                wire_sender,
                printer,
            });
            if conn_type == AuthConnType::Remote {
                broadcast_shared_viewers();
            }
            Self::check_wake_lock();
            use std::sync::Once;
            static _ONCE: Once = Once::new();
            _ONCE.call_once(|| {
                shutdown_hooks::add_shutdown_hook(connection_shutdown_hook);
            });
            if conn_type == AuthConnType::Remote || conn_type == AuthConnType::ViewCamera {
                video_service::VIDEO_QOS
                    .lock()
                    .unwrap()
                    .on_connection_open(conn_id);
            }
            Self(conn_id, conn_type)
        }

        fn check_wake_lock() {
            let conn_count = AUTHED_CONNS.lock().unwrap().len();
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            allow_err!(WAKELOCK_SENDER
                .lock()
                .unwrap()
                .send((conn_count, remote_count)));
        }

        pub fn check_wake_lock_on_setting_changed() {
            let current =
                config::Config::get_bool_option(keys::OPTION_KEEP_AWAKE_DURING_INCOMING_SESSIONS);
            let cached = *WAKELOCK_KEEP_AWAKE_OPTION.lock().unwrap();
            if cached != Some(current) {
                Self::check_wake_lock();
            }
        }

        #[cfg(windows)]
        pub fn non_port_forward_conn_count() -> usize {
            AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type != AuthConnType::PortForward)
                .count()
        }

        pub fn check_remove_session(conn_id: i32, key: SessionKey) {
            let mut lock = SESSIONS.lock().unwrap();
            let contains = lock.contains_key(&key);
            if contains {
                // No two remote connections with the same session key, just for ensure.
                let is_remote = AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|c| c.conn_id == conn_id && c.conn_type == AuthConnType::Remote);
                // If there are 2 connections with the same peer_id and session_id, a remote connection and a file transfer or port forward connection,
                // If any of the connections is closed allowing retry, this will not be called;
                // If the file transfer/port forward connection is closed with no retry, the session should be kept for remote control menu action;
                // If the remote connection is closed with no retry, keep the session is not reasonable in case there is a retry button in the remote side, and ignore network fluctuations.
                let another_remote = AUTHED_CONNS.lock().unwrap().iter().any(|c| {
                    c.conn_id != conn_id
                        && c.session_key == key
                        && c.conn_type == AuthConnType::Remote
                });
                if is_remote || !another_remote {
                    lock.remove(&key);
                    log::info!("remove session");
                } else {
                    // Keep the session if there is another remote connection with same peer_id and session_id.
                    log::info!("skip remove session");
                }
            }
        }

        pub fn update_or_insert_session(
            key: SessionKey,
            password: Option<String>,
            tfa: Option<bool>,
            auth_kind: Option<SessionAuthKind>,
        ) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                if let Some(password) = password {
                    session.random_password = password;
                }
                if let Some(tfa) = tfa {
                    session.tfa = tfa;
                }
                if let Some(auth_kind) = auth_kind {
                    session.auth_kind = auth_kind;
                }
            } else {
                lock.insert(
                    key,
                    Session {
                        random_password: password.unwrap_or_default(),
                        tfa: tfa.unwrap_or_default(),
                        auth_kind: auth_kind.unwrap_or_default(),
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                        grants: SessionPermissionGrants::default(),
                    },
                );
            }
        }

        pub fn set_session_2fa(key: SessionKey, auth_kind: SessionAuthKind) {
            let mut lock = SESSIONS.lock().unwrap();
            let session = lock.get_mut(&key);
            if let Some(session) = session {
                session.tfa = true;
                session.auth_kind = auth_kind;
            } else {
                lock.insert(
                    key,
                    Session {
                        last_recv_time: Arc::new(Mutex::new(Instant::now())),
                        random_password: "".to_owned(),
                        tfa: true,
                        auth_kind,
                        grants: SessionPermissionGrants::default(),
                    },
                );
            }
        }

        pub fn conn_type(&self) -> AuthConnType {
            self.1
        }
    }

    impl Drop for AuthedConnID {
        fn drop(&mut self) {
            // Clear per-connection state to avoid stale behavior if conn ids are reused.
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            clear_relative_mouse_active(self.0);
            AUTHED_CONNS.lock().unwrap().retain(|c| c.conn_id != self.0);
            if self.1 == AuthConnType::Remote {
                broadcast_shared_viewers();
            }
            let remote_count = AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|c| c.conn_type == AuthConnType::Remote)
                .count();
            if remote_count == 0 {
                #[cfg(any(target_os = "windows", target_os = "linux"))]
                {
                    *WALLPAPER_REMOVER.lock().unwrap() = None;
                }
                #[cfg(not(any(target_os = "android", target_os = "ios")))]
                display_service::restore_resolutions();
                #[cfg(windows)]
                let _ = virtual_display_manager::reset_all();
                #[cfg(target_os = "linux")]
                super::super::wayland::try_close_portal_session();
            }
            Self::check_wake_lock();
            #[cfg(not(any(target_os = "android", target_os = "ios")))]
            {
                use crate::whiteboard;
                whiteboard::unregister_whiteboard(whiteboard::get_key_cursor(self.0));
            }
        }
    }

    pub struct ControlPermissionsID {
        id: i32,
        control_permissions: Option<ControlPermissions>,
    }

    impl Drop for ControlPermissionsID {
        fn drop(&mut self) {
            if self.control_permissions.is_some() {
                let mut lock = CONTROL_PERMISSIONS_ARRAY.lock().unwrap();
                lock.retain(|(conn_id, _)| *conn_id != self.id);
            }
        }
    }
    impl ControlPermissionsID {
        /// The permissions are remembered with the guard but only become
        /// visible to the rest of the process through `activate`, after the
        /// session has authorized.
        pub fn new(id: i32, control_permissions: &Option<ControlPermissions>) -> Self {
            Self {
                id,
                control_permissions: control_permissions.clone(),
            }
        }
    }

    /// Makes a session's control permissions visible to the process-wide
    /// state. Repeated calls keep one entry.
    pub fn activate_control_permissions(id: i32, control_permissions: &Option<ControlPermissions>) {
        if let Some(s) = control_permissions {
            let mut lock = CONTROL_PERMISSIONS_ARRAY.lock().unwrap();
            lock.retain(|(conn_id, _)| *conn_id != id);
            lock.push((id, s.clone()));
        }
    }
}

mod test {
    #[allow(unused)]
    use super::*;

    #[test]
    fn shared_video_claims_ignore_visibility_audio_and_capability_refreshes() {
        let mut intent = SharedVideoIntent::default();
        let mut option = OptionMessage::new();
        hbb_common::resource_policy::ResourceMode::Normal.write_option(&mut option);
        option.supported_decoding = Some(SupportedDecoding::default()).into();
        assert!(intent.claims_settings(&option, true));
        option.video_suspended = BoolOption::Yes.into();
        option.disable_audio = BoolOption::Yes.into();
        assert!(!intent.claims_settings(&option, false));
        option.supported_decoding.mut_or_insert_default().ability_av1 = 1;
        assert!(!intent.claims_settings(&option, false));
        option.supported_decoding.mut_or_insert_default().prefer = PreferCodec::H264.into();
        assert!(intent.claims_settings(&option, false)); // Older viewer selected a codec.
        option.claim_video_settings = BoolOption::No.into();
        option.supported_decoding.mut_or_insert_default().prefer = PreferCodec::Auto.into();
        assert!(!intent.claims_settings(&option, false)); // Local decoder policy changed.
        option.claim_video_settings = BoolOption::Yes.into();
        assert!(intent.claims_settings(&option, false)); // Explicitly chose Auto.
        option = OptionMessage::new();
        option.text_grayscale = BoolOption::No.into();
        assert!(intent.claims_settings(&option, false));
    }

    #[test]
    fn control_permissions_are_global_only_after_authorization() {
        let id = i32::MAX - 7;
        let permissions = Some(ControlPermissions {
            permissions: 0b01,
            ..Default::default()
        });
        let count = || {
            CONTROL_PERMISSIONS_ARRAY
                .lock()
                .unwrap()
                .iter()
                .filter(|(conn_id, _)| *conn_id == id)
                .count()
        };
        {
            let _guard = raii::ControlPermissionsID::new(id, &permissions);
            assert_eq!(count(), 0, "an unauthorized session must not be visible");
            raii::activate_control_permissions(id, &permissions);
            raii::activate_control_permissions(id, &permissions);
            assert_eq!(count(), 1);
        }
        assert_eq!(count(), 0, "the entry goes with the connection");
    }

    #[test]
    fn two_factor_response_needs_an_outstanding_challenge() {
        let mut gate = TwoFactorGate::default();
        // A bare Auth2fa on a new connection must not authorize anything.
        assert!(!gate.accepts_response());
        gate.login_request_received();
        assert!(!gate.accepts_response());
        // Password accepted, REQUIRE_2FA sent: the response is now expected.
        gate.challenge_sent();
        assert!(gate.accepts_response());
        // A new LoginRequest starts the exchange over.
        gate.login_request_received();
        assert!(!gate.accepts_response());
        // Click authorization finished before the 2FA response arrived.
        gate.challenge_sent();
        gate.finished();
        assert!(!gate.accepts_response());
    }

    #[test]
    fn login_request_conn_type_follows_the_requested_union() {
        use hbb_common::message_proto::{FileTransfer, PortForward, Terminal, ViewCamera};
        assert_eq!(login_request_conn_type(None), AuthConnType::Remote);
        assert_eq!(
            login_request_conn_type(Some(&login_request::Union::FileTransfer(
                FileTransfer::new()
            ))),
            AuthConnType::FileTransfer
        );
        assert_eq!(
            login_request_conn_type(Some(&login_request::Union::PortForward(PortForward::new()))),
            AuthConnType::PortForward
        );
        assert_eq!(
            login_request_conn_type(Some(&login_request::Union::ViewCamera(ViewCamera::new()))),
            AuthConnType::ViewCamera
        );
        assert_eq!(
            login_request_conn_type(Some(&login_request::Union::Terminal(Terminal::new()))),
            AuthConnType::Terminal
        );
    }

    #[test]
    fn conn_type_from_selectors_maps_one_selector_and_defaults_to_remote() {
        use AuthConnType::*;
        assert_eq!(conn_type_from_selectors(false, false, false, false), Remote);
        assert_eq!(
            conn_type_from_selectors(true, false, false, false),
            FileTransfer
        );
        assert_eq!(
            conn_type_from_selectors(false, true, false, false),
            PortForward
        );
        assert_eq!(
            conn_type_from_selectors(false, false, true, false),
            ViewCamera
        );
        assert_eq!(
            conn_type_from_selectors(false, false, false, true),
            Terminal
        );
    }

    #[test]
    fn audit_and_log_names_cover_every_connection_type() {
        use AuthConnType::*;
        let all = [Remote, FileTransfer, PortForward, ViewCamera, Terminal];
        let codes: Vec<i32> = all.iter().map(|t| conn_type_audit_code(*t)).collect();
        assert_eq!(codes, vec![0, 1, 2, 3, 4]);
        let labels: Vec<&str> = all.iter().map(|t| conn_type_label(*t)).collect();
        assert_eq!(
            labels,
            vec![
                "remote",
                "file-transfer",
                "port-forward",
                "view-camera",
                "terminal"
            ]
        );
    }

    #[test]
    fn connection_type_cannot_change_after_the_first_login_request() {
        use AuthConnType::*;
        // The first request selects the type; repeating it (password retry) is fine.
        assert!(!login_conn_type_change_denied(None, PortForward));
        assert!(!login_conn_type_change_denied(
            Some(PortForward),
            PortForward
        ));
        assert!(!login_conn_type_change_denied(Some(Remote), Remote));
        // Consent for tunnels, then a terminal request with a valid one-time password.
        assert!(login_conn_type_change_denied(Some(PortForward), Terminal));
        // Consent for file transfer, then a tunnel to an arbitrary address.
        assert!(login_conn_type_change_denied(
            Some(FileTransfer),
            PortForward
        ));
        assert!(login_conn_type_change_denied(Some(ViewCamera), Remote));
        assert!(login_conn_type_change_denied(Some(Remote), Terminal));
        // No pair of different types is ever accepted.
        let all = [Remote, FileTransfer, PortForward, ViewCamera, Terminal];
        for a in all {
            for b in all {
                assert_eq!(login_conn_type_change_denied(Some(a), b), a != b);
            }
        }
    }

    #[test]
    fn port_forward_target_comes_only_from_a_port_forward_session() {
        use AuthConnType::*;
        assert_eq!(
            port_forward_connect_target(PortForward, "10.0.0.5:22"),
            Some("10.0.0.5:22")
        );
        // A stale target left by an earlier request must not be dialed for another type.
        for conn_type in [Remote, FileTransfer, ViewCamera, Terminal] {
            assert_eq!(port_forward_connect_target(conn_type, "10.0.0.5:22"), None);
        }
        assert_eq!(port_forward_connect_target(PortForward, ""), None);
    }

    #[test]
    fn consent_policy_checks_the_type_the_selectors_end_up_with() {
        use AuthConnType::*;
        // A one-time-password session with a grant for tunnels only.
        let granted_for = |conn_type: AuthConnType| conn_type == PortForward;
        let denial = |ft: bool, pf: bool, vc: bool, term: bool| {
            let conn_type = conn_type_from_selectors(ft, pf, vc, term);
            connection_policy_denial_reason_with_grant(
                SessionAuthKind::OneTimePassword,
                conn_type,
                granted_for(conn_type),
            )
        };
        assert_eq!(denial(false, true, false, false), None);
        assert!(denial(false, false, false, true).is_some());
        assert!(denial(true, false, false, false).is_some());
        assert!(denial(false, false, true, false).is_some());
        // Remote desktop needs no grant.
        assert_eq!(denial(false, false, false, false), None);
    }

    #[test]
    fn switch_sides_needs_local_approval_unless_unattended_or_rolled_back() {
        use SwitchSidesDecision::*;
        let policy = |auth, conn, granted, legacy| switch_sides_policy(auth, conn, granted, legacy);
        for auth in [
            SessionAuthKind::OneTimePassword,
            SessionAuthKind::ClickApproval,
            SessionAuthKind::Unknown,
        ] {
            assert_eq!(
                policy(auth, AuthConnType::Remote, false, false),
                NeedsApproval
            );
            assert_eq!(policy(auth, AuthConnType::Remote, true, false), Allow);
            assert_eq!(policy(auth, AuthConnType::Remote, false, true), Allow);
        }
        assert_eq!(
            policy(
                SessionAuthKind::UnattendedPassword,
                AuthConnType::Remote,
                false,
                false
            ),
            Allow
        );
        // Only a remote-desktop session may ask, whatever else is set.
        for conn in [
            AuthConnType::FileTransfer,
            AuthConnType::PortForward,
            AuthConnType::ViewCamera,
            AuthConnType::Terminal,
        ] {
            assert!(matches!(
                policy(SessionAuthKind::UnattendedPassword, conn, true, true),
                Deny(_)
            ));
        }
    }

    #[test]
    fn switch_sides_peer_ids_are_checked_before_they_reach_the_command_line() {
        assert_eq!(
            switch_sides_peer_id("123456789", ""),
            Some("123456789".to_owned())
        );
        assert_eq!(
            switch_sides_peer_id("my-host_01", ""),
            Some("my-host_01".to_owned())
        );
        for bad in [
            "",
            "12345",
            "12345678901234567",
            "--password",
            "-123456",
            "123 456",
            "123456;rm",
            "123456/../x",
            "12345?6",
            "123456=1",
            "1234&5678",
            "1234567\n",
        ] {
            assert_eq!(switch_sides_peer_id(bad, ""), None, "{bad:?}");
        }
        // An @server must be the configured one.
        assert_eq!(
            switch_sides_peer_id("123456789@rdv.example", "rdv.example"),
            Some("123456789@rdv.example".to_owned())
        );
        assert_eq!(
            switch_sides_peer_id("123456789@evil.example", "rdv.example"),
            None
        );
        assert_eq!(switch_sides_peer_id("123456789@rdv.example", ""), None);
    }

    #[test]
    fn switch_sides_route_never_falls_back_to_the_id_route_when_it_is_disabled() {
        let direct = Some("192.0.2.5:21118".to_owned());
        let inferred = Some("192.0.2.5:21118".to_owned());
        assert_eq!(
            switch_sides_target(direct.clone(), None, false, "123456789", ""),
            direct
        );
        assert_eq!(
            switch_sides_target(None, inferred.clone(), false, "123456789", ""),
            inferred
        );
        // ID/relay route disabled and nothing to infer: refuse.
        assert_eq!(
            switch_sides_target(None, None, false, "123456789", ""),
            None
        );
        // ID/relay route allowed: a valid id is used, an invalid one is refused.
        assert_eq!(
            switch_sides_target(None, None, true, "123456789", ""),
            Some("123456789".to_owned())
        );
        assert_eq!(switch_sides_target(None, None, true, "--evil", ""), None);
    }

    #[test]
    fn switch_sides_tokens_are_consumed_only_by_their_own_uuid() {
        let now = Instant::now();
        let mut tokens = HashMap::new();
        let right = uuid::Uuid::new_v4();
        let wrong = uuid::Uuid::new_v4();
        insert_switch_sides_token(&mut tokens, "peer".to_owned(), right, now);
        // A wrong token neither succeeds nor burns the real one.
        assert!(!take_switch_sides_token(&mut tokens, &wrong, now));
        assert!(!take_switch_sides_token(&mut tokens, &wrong, now));
        assert_eq!(tokens.len(), 1);
        assert!(take_switch_sides_token(&mut tokens, &right, now));
        // One use only.
        assert!(!take_switch_sides_token(&mut tokens, &right, now));
    }

    #[test]
    fn switch_sides_tokens_expire_and_stay_bounded() {
        let now = Instant::now();
        let mut tokens = HashMap::new();
        let old = uuid::Uuid::new_v4();
        insert_switch_sides_token(&mut tokens, "a".to_owned(), old, now);
        assert!(!take_switch_sides_token(
            &mut tokens,
            &old,
            now + SWITCH_SIDES_TOKEN_TTL
        ));
        assert!(tokens.is_empty());
        for index in 0..(SWITCH_SIDES_MAX_TOKENS * 3) {
            insert_switch_sides_token(
                &mut tokens,
                format!("peer{index}"),
                uuid::Uuid::new_v4(),
                now + Duration::from_millis(index as u64),
            );
        }
        assert_eq!(tokens.len(), SWITCH_SIDES_MAX_TOKENS);
        // The key a spawned client uses ignores the server part and padding.
        assert_eq!(switch_sides_key(" 123456789@srv "), "123456789");
    }

    #[test]
    fn port_forward_ports_are_range_checked() {
        for port in [1, 22, 3389, 65535] {
            assert!(port_forward_port_valid(port), "{port}");
        }
        for port in [-1, 0, 65536, i32::MAX, i32::MIN] {
            assert!(!port_forward_port_valid(port), "{port}");
        }
    }

    #[test]
    fn test_delay_before_login_carries_only_the_round_trip() {
        let telemetry = || TestDelay {
            target_bitrate: 5000,
            capture_backend: "dxgi".to_owned(),
            encoder_backend: "nvenc".to_owned(),
            requested_video_profile: "movie".to_owned(),
            last_delay: 999,
            ..Default::default()
        };
        let before = test_delay_message(false, 42, telemetry);
        assert_eq!(before.last_delay, 42);
        assert_eq!(before.target_bitrate, 0);
        assert!(before.capture_backend.is_empty());
        assert!(before.encoder_backend.is_empty());
        assert!(before.requested_video_profile.is_empty());
        let after = test_delay_message(true, 42, telemetry);
        assert_eq!(after.last_delay, 42);
        assert_eq!(after.target_bitrate, 5000);
        assert_eq!(after.capture_backend, "dxgi");
        // Telemetry is not collected at all before login.
        let mut collected = false;
        test_delay_message(false, 1, || {
            collected = true;
            TestDelay::default()
        });
        assert!(!collected);
    }

    #[test]
    fn terminal_account_is_checked_only_after_access_is_accepted() {
        // Windows terminal login, access not accepted yet: no oracle.
        assert!(!terminal_os_login_check_allowed(true, false, false));
        // Access accepted: the account is checked.
        assert!(terminal_os_login_check_allowed(true, true, false));
        // Legacy order restores the early check.
        assert!(terminal_os_login_check_allowed(true, false, true));
        // Everything that is not an OS-account login is unaffected.
        assert!(terminal_os_login_check_allowed(false, false, false));
    }

    #[test]
    fn prelogin_timeout_defaults_apply_to_every_transport_and_fail_closed() {
        let ten_minutes = Some(Duration::from_secs(600));
        assert_eq!(prelogin_timeout_from_value("tcp", ""), ten_minutes);
        assert_eq!(prelogin_timeout_from_value("quic", ""), ten_minutes);
        assert_eq!(prelogin_timeout_from_value("tcp", "0"), None);
        assert_eq!(
            prelogin_timeout_from_value("tcp", "120"),
            Some(Duration::from_secs(120))
        );
        // Unreadable or out-of-range values keep the default, never "no limit".
        for bad in ["abc", "-5", "5", "999999", "1.5"] {
            assert_eq!(
                prelogin_timeout_from_value("tcp", bad),
                ten_minutes,
                "{bad}"
            );
        }
        let now = Instant::now();
        assert!(prelogin_deadline(now, false).is_some() || prelogin_timeout_for(false).is_none());
    }

    #[test]
    fn prelogin_deadline_only_closes_unauthorized_sessions_after_it_passes() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(30);
        assert!(!prelogin_expired(false, None, now + H1));
        assert!(!prelogin_expired(false, Some(deadline), now));
        assert!(prelogin_expired(false, Some(deadline), deadline));
        assert!(!prelogin_expired(true, Some(deadline), deadline + H1));
    }

    #[test]
    fn cursor_tracking_follows_control_or_explicit_visibility() {
        assert!(!cursor_tracking_allowed(false, false));
        assert!(cursor_tracking_allowed(true, false));
        assert!(cursor_tracking_allowed(false, true));
        assert!(cursor_tracking_allowed(true, true));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn retina() {
        let mut retina = Retina {
            displays: vec![DisplayInfo {
                x: 10,
                y: 10,
                width: 1000,
                height: 1000,
                scale: 2.0,
                ..Default::default()
            }],
        };
        let mut mouse: MouseEvent = MouseEvent {
            x: 510,
            y: 510,
            ..Default::default()
        };
        retina.on_mouse_event(&mut mouse, 0);
        assert_eq!(mouse.x, 260);
        assert_eq!(mouse.y, 260);
        let pos = CursorPosition {
            x: 260,
            y: 260,
            ..Default::default()
        };
        let msg = retina.on_cursor_pos(&pos, 0).unwrap();
        let pos = msg.cursor_position();
        assert_eq!(pos.x, 510);
        assert_eq!(pos.y, 510);
    }

    #[test]
    fn ipv6() {
        assert!(Ipv6Addr::from_str("::1").is_ok());
        assert!(Ipv6Addr::from_str("127.0.0.1").is_err());
        assert!(Ipv6Addr::from_str("0").is_err());
    }

    #[test]
    fn media_connections_get_startup_tolerant_send_timeout() {
        assert_eq!(
            steady_send_timeout_ms(false, false, false),
            SEND_TIMEOUT_VIDEO
        );
        assert_eq!(
            initial_send_timeout_ms(false, false, false),
            SEND_TIMEOUT_VIDEO_STARTUP
        );
    }

    #[test]
    fn non_media_connections_keep_long_control_send_timeout() {
        for (file_transfer, port_forward, terminal) in [
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ] {
            assert_eq!(
                steady_send_timeout_ms(file_transfer, port_forward, terminal),
                SEND_TIMEOUT_OTHER
            );
            assert_eq!(
                initial_send_timeout_ms(file_transfer, port_forward, terminal),
                SEND_TIMEOUT_OTHER
            );
        }
    }

    #[test]
    fn video_latest_key_changes_with_stream_and_has_zero_id_fallback() {
        let mut frame = VideoFrame {
            stream_id: 7,
            display: 3,
            ..Default::default()
        };
        assert_eq!(server_video_latest_key(&frame), 7);
        frame.stream_id = 8;
        assert_eq!(server_video_latest_key(&frame), 8);
        frame.stream_id = 0;
        assert_eq!(
            server_video_latest_key(&frame),
            SERVER_VIDEO_LATEST_KEY_FALLBACK | 3
        );
    }

    #[test]
    fn video_feedback_requires_ordered_pipeline_progress() {
        assert!(valid_video_feedback(&VideoFeedback {
            stream_id: 7,
            display: 0,
            received_frame_id: 3,
            decoded_frame_id: 2,
            render_submitted_frame_id: 2,
            ..Default::default()
        }));
        assert!(!valid_video_feedback(&VideoFeedback {
            stream_id: 7,
            display: 0,
            received_frame_id: 2,
            decoded_frame_id: 3,
            render_submitted_frame_id: 2,
            ..Default::default()
        }));
        assert!(!valid_video_feedback(&VideoFeedback {
            stream_id: 0,
            display: 0,
            received_frame_id: 1,
            ..Default::default()
        }));
    }

    #[test]
    fn video_feedback_rejects_progress_regression_within_a_stream() {
        let previous = VideoFeedback {
            stream_id: 7,
            display: 0,
            received_frame_id: 5,
            decoded_frame_id: 4,
            render_submitted_frame_id: 4,
            dropped_frames: 1,
            ..Default::default()
        };
        let mut next = previous.clone();
        next.received_frame_id = 6;
        next.decoded_frame_id = 5;
        next.render_submitted_frame_id = 5;
        assert!(!video_feedback_regressed(&previous, &next));

        next.decoded_frame_id = 3;
        assert!(video_feedback_regressed(&previous, &next));

        next.stream_id = 8;
        assert!(!video_feedback_regressed(&previous, &next));

        next.stream_id = 6;
        assert!(video_feedback_regressed(&previous, &next));
    }

    /// A quiet desktop as in the archives of 2026-11-24 (AV1 at 2 to 6 frames a second): the
    /// host sends a frame, nothing for 0.6 s, then three frames within 20 ms. The viewer
    /// reports the first of them and its rate limit holds back the rest; the decoded frame id
    /// the host sees stays three behind, and once the progress timeout has run out while the
    /// host still sends, it asks for a keyframe although the viewer decoded every frame.
    /// Returns the recoveries the host asked for, with and without the viewer's trailing
    /// feedback.
    #[cfg(test)]
    fn recoveries_after_a_burst(trailing_feedback: bool) -> Vec<VideoRecoveryAction> {
        use crate::client::{TrailingFeedback, VideoFeedbackTracker};
        const ONE_WAY_MS: u64 = 5;
        const DECODE_MS: u64 = 10;
        const STREAM: u64 = 9;
        // The host's controller runs on tokio's clock, the viewer's tracker on std's.
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let viewer_start = std::time::Instant::now();
        let viewer_at = |ms: u64| viewer_start + Duration::from_millis(ms);
        let frame = |frame_id: u64| VideoFrame {
            stream_id: STREAM,
            frame_id,
            display: 0,
            ..Default::default()
        };
        let sends = [(0, 1), (600, 2), (610, 3), (620, 4)];
        // (time, frame, decoded): arrivals at the viewer and the ends of their decoding.
        let mut viewer_events = Vec::new();
        let mut decoder_free_at = 0;
        for (sent_at, frame_id) in sends {
            let arrival = sent_at + ONE_WAY_MS;
            viewer_events.push((arrival, frame_id, false));
            decoder_free_at = decoder_free_at.max(arrival) + DECODE_MS;
            viewer_events.push((decoder_free_at, frame_id, true));
        }
        let mut controller = VideoDeliveryController::default();
        let mut tracker = VideoFeedbackTracker::default();
        let mut in_flight: Vec<(u64, VideoFeedback)> = Vec::new();
        let mut recoveries = Vec::new();
        for ms in 0..=3_000u64 {
            for (sent_at, frame_id) in sends {
                if sent_at == ms {
                    controller.on_frame_sent(&frame(frame_id), at(ms));
                }
            }
            in_flight.retain(|(arrives_at, feedback)| {
                if *arrives_at != ms {
                    return true;
                }
                controller.on_feedback(feedback, at(ms));
                false
            });
            for &(event_at, frame_id, decoded) in &viewer_events {
                if event_at != ms {
                    continue;
                }
                if decoded {
                    tracker.record_decoded(STREAM, frame_id, Duration::from_millis(DECODE_MS));
                } else {
                    tracker.record_received(&frame(frame_id));
                }
                if let Some(feedback) = tracker.take_due_at(viewer_at(ms), false) {
                    in_flight.push((ms + ONE_WAY_MS, feedback));
                }
            }
            if trailing_feedback {
                if let TrailingFeedback::Send(feedback) = tracker.take_trailing_at(viewer_at(ms)) {
                    in_flight.push((ms + ONE_WAY_MS, feedback));
                }
            }
            if ms % 10 == 0 {
                recoveries.extend(controller.poll_recovery(at(ms), (2 * ONE_WAY_MS) as u32));
            }
        }
        recoveries
    }

    #[test]
    fn a_burst_on_a_quiet_desktop_is_not_taken_for_a_stalled_viewer() {
        let without_trailing = recoveries_after_a_burst(false);
        assert_eq!(
            without_trailing.len(),
            1,
            "the field case: {without_trailing:?}"
        );
        assert_eq!(
            without_trailing[0].highest_sent_frame_id
                - without_trailing[0].highest_decoded_frame_id,
            3
        );
        assert_eq!(recoveries_after_a_burst(true), Vec::new());
    }

    #[test]
    fn video_delivery_recovery_cycle_is_not_reopened_without_decode_progress() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=4 {
            controller.on_frame_sent(
                &VideoFrame {
                    stream_id: 7,
                    frame_id,
                    display: 0,
                    ..Default::default()
                },
                start,
            );
        }
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 1,
                ..Default::default()
            },
            start,
        );
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 5,
                display: 0,
                ..Default::default()
            },
            start + Duration::from_millis(400),
        );

        assert!(controller
            .poll_recovery(
                start + VIDEO_DELIVERY_MIN_PROGRESS_TIMEOUT - Duration::from_millis(1),
                10,
            )
            .is_empty());
        let actions = controller.poll_recovery(start + VIDEO_DELIVERY_MIN_PROGRESS_TIMEOUT, 10);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].display, 0);
        assert_eq!(actions[0].previous_phase, VideoDeliveryPhase::Starting);
        assert_eq!(actions[0].recovery_generation, 1);
        assert_eq!(actions[0].recovery_reissue, 0);
        assert_eq!(
            controller.status(0),
            Some(VideoDeliveryStatus {
                phase: VideoDeliveryPhase::Recovering,
                recovery_count: 1,
                latest_stall_ms: VIDEO_DELIVERY_MIN_PROGRESS_TIMEOUT.as_millis() as u64,
            })
        );

        assert!(controller
            .poll_recovery(
                start + VIDEO_DELIVERY_MIN_PROGRESS_TIMEOUT + Duration::from_millis(999),
                10,
            )
            .is_empty());
        let retry = controller.poll_recovery(start + Duration::from_secs(2), 10);
        assert!(retry.is_empty());
        assert_eq!(controller.status(0).unwrap().recovery_count, 1);
    }

    #[test]
    fn video_reference_refresh_request_is_issued_once_per_unresolved_cycle() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 10,
                display: 0,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 8,
                decoded_frame_id: 8,
                render_submitted_frame_id: 8,
                ..Default::default()
            },
            start,
        );
        let request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 9,
            dropped_frames: 1,
            ..Default::default()
        };
        let action = controller
            .on_reference_refresh_request(&request, start + Duration::from_millis(10), 10)
            .unwrap()
            .unwrap();
        assert_eq!(action.display, 0);
        assert_eq!(action.stream_id, 7);
        assert_eq!(action.recovery_generation, 1);
        assert_eq!(controller.status(0).unwrap().recovery_count, 1);

        assert!(controller
            .on_reference_refresh_request(&request, start + Duration::from_secs(2), 10)
            .unwrap()
            .is_none());
        assert_eq!(controller.status(0).unwrap().recovery_count, 1);

        let reissue = controller
            .on_reference_refresh_request(
                &request,
                start
                    + Duration::from_millis(10)
                    + VideoDeliveryController::recovery_reissue_timeout(10),
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(reissue.recovery_generation, 1);
        assert_eq!(reissue.recovery_reissue, 1);

        let mut newer_retry = request;
        newer_retry.received_frame_id = 10;
        assert!(controller
            .on_reference_refresh_request(
                &newer_retry,
                start
                    + Duration::from_millis(10)
                    + VideoDeliveryController::recovery_reissue_timeout(10)
                    + Duration::from_secs(1),
                10,
            )
            .unwrap()
            .is_none());
        assert_eq!(controller.status(0).unwrap().recovery_count, 2);
    }

    #[test]
    fn video_reference_refresh_request_rejects_stale_stream() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 8,
                frame_id: 10,
                display: 0,
                ..Default::default()
            },
            start,
        );
        let request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 9,
            dropped_frames: 1,
            ..Default::default()
        };
        assert_eq!(
            controller.on_reference_refresh_request(&request, start, 10),
            Err(VideoReferenceRefreshError::StaleStream)
        );
    }

    #[test]
    fn video_reference_refresh_request_rejects_already_decoded_frame() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 10,
                display: 0,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 9,
                decoded_frame_id: 9,
                render_submitted_frame_id: 9,
                ..Default::default()
            },
            start,
        );
        assert_eq!(
            controller.on_reference_refresh_request(
                &VideoReferenceRefresh {
                    display: 0,
                    stream_id: 7,
                    received_frame_id: 9,
                    dropped_frames: 1,
                    ..Default::default()
                },
                start + Duration::from_secs(1),
                10,
            ),
            Err(VideoReferenceRefreshError::StaleRequest)
        );
    }

    #[test]
    fn video_stream_replacement_resets_recovery_generation_and_request_history() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 10,
                display: 0,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 8,
                decoded_frame_id: 8,
                render_submitted_frame_id: 8,
                ..Default::default()
            },
            start,
        );
        assert!(controller
            .on_reference_refresh_request(
                &VideoReferenceRefresh {
                    display: 0,
                    stream_id: 7,
                    received_frame_id: 9,
                    dropped_frames: 1,
                    ..Default::default()
                },
                start,
                10,
            )
            .unwrap()
            .is_some());

        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 8,
                frame_id: 1,
                display: 0,
                ..Default::default()
            },
            start + Duration::from_secs(1),
        );
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 8,
                display: 0,
                received_frame_id: 1,
                ..Default::default()
            },
            start + Duration::from_secs(1),
        );
        let action = controller
            .on_reference_refresh_request(
                &VideoReferenceRefresh {
                    display: 0,
                    stream_id: 8,
                    received_frame_id: 1,
                    dropped_frames: 1,
                    ..Default::default()
                },
                start + Duration::from_secs(2),
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(action.stream_id, 8);
        assert_eq!(action.recovery_generation, 1);
    }

    #[test]
    fn decoded_feedback_allows_a_newer_recovery_cycle_after_cooldown() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 10,
                display: 0,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 8,
                decoded_frame_id: 8,
                render_submitted_frame_id: 8,
                ..Default::default()
            },
            start,
        );
        let request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 9,
            dropped_frames: 1,
            ..Default::default()
        };
        assert!(controller
            .on_reference_refresh_request(&request, start + Duration::from_millis(10), 10)
            .unwrap()
            .is_some());

        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 11,
                decoded_frame_id: 11,
                render_submitted_frame_id: 11,
                ..Default::default()
            },
            start + Duration::from_millis(20),
        );
        for frame_id in 12..=14 {
            controller.on_frame_sent(
                &VideoFrame {
                    display: 0,
                    stream_id: 7,
                    frame_id,
                    ..Default::default()
                },
                start + Duration::from_secs(2),
            );
        }
        let next_request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 13,
            dropped_frames: 1,
            ..Default::default()
        };
        let action = controller
            .on_reference_refresh_request(&next_request, start + Duration::from_secs(2), 10)
            .unwrap()
            .unwrap();
        assert_eq!(action.recovery_generation, 2);
        assert_eq!(controller.status(0).unwrap().recovery_count, 2);
    }

    #[test]
    fn unresolved_recovery_reissues_are_bounded() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                display: 0,
                stream_id: 7,
                frame_id: 10,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 8,
                decoded_frame_id: 8,
                render_submitted_frame_id: 8,
                ..Default::default()
            },
            start,
        );
        let request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 9,
            dropped_frames: 1,
            ..Default::default()
        };
        let first = controller
            .on_reference_refresh_request(&request, start, 10)
            .unwrap()
            .unwrap();
        assert_eq!(first.recovery_reissue, 0);

        let retry_delay = VideoDeliveryController::recovery_reissue_timeout(10);
        let first_retry = controller.poll_recovery(start + retry_delay, 10);
        assert_eq!(first_retry.len(), 1);
        assert_eq!(first_retry[0].recovery_reissue, 1);
        let second_retry = controller.poll_recovery(start + retry_delay * 2, 10);
        assert_eq!(second_retry.len(), 1);
        assert_eq!(second_retry[0].recovery_reissue, 2);
        assert!(controller
            .poll_recovery(start + retry_delay * 3, 10)
            .is_empty());
        assert_eq!(controller.status(0).unwrap().recovery_count, 3);
        assert!(controller.by_display[&0].recovery_target_frame_id.is_none());

        let next_cycle = controller
            .on_reference_refresh_request(
                &VideoReferenceRefresh {
                    received_frame_id: 10,
                    ..request
                },
                start + retry_delay * 3 + VIDEO_DELIVERY_RECOVERY_CYCLE_COOLDOWN,
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(next_cycle.recovery_generation, 2);
    }

    #[test]
    fn reference_refresh_without_feedback_keeps_legacy_cooldown() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                display: 0,
                stream_id: 7,
                frame_id: 10,
                ..Default::default()
            },
            start,
        );
        let request = VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 9,
            dropped_frames: 1,
            ..Default::default()
        };
        assert!(controller
            .on_reference_refresh_request(&request, start, 10)
            .unwrap()
            .is_some());
        assert!(controller
            .on_reference_refresh_request(
                &request,
                start + VideoDeliveryController::refresh_cooldown(10),
                10,
            )
            .unwrap()
            .is_some());
        assert!(controller.by_display[&0].recovery_target_frame_id.is_none());
    }

    #[test]
    fn recovery_target_uses_host_sent_frontier_not_peer_feedback() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                display: 0,
                stream_id: 7,
                frame_id: 10,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 100,
                decoded_frame_id: 8,
                render_submitted_frame_id: 8,
                ..Default::default()
            },
            start,
        );
        let action = controller
            .on_reference_refresh_request(
                &VideoReferenceRefresh {
                    display: 0,
                    stream_id: 7,
                    received_frame_id: 99,
                    dropped_frames: 1,
                    ..Default::default()
                },
                start,
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(action.highest_sent_frame_id, 10);
        assert_eq!(controller.by_display[&0].recovery_target_frame_id, Some(10));
    }

    #[cfg(test)]
    fn vp9_delivery_frame(frame_id: u64, key: bool) -> VideoFrame {
        VideoFrame {
            display: 0,
            stream_id: 7,
            frame_id,
            union: Some(video_frame::Union::Vp9s(EncodedVideoFrames {
                frames: vec![EncodedVideoFrame {
                    data: vec![0u8; 4].into(),
                    key,
                    pts: frame_id as i64,
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    #[cfg(test)]
    fn decoded_up_to(frame_id: u64) -> VideoFeedback {
        VideoFeedback {
            display: 0,
            stream_id: 7,
            received_frame_id: frame_id,
            decoded_frame_id: frame_id,
            render_submitted_frame_id: frame_id,
            ..Default::default()
        }
    }

    /// Ten VP9 frames are sent, the viewer has decoded eight and asks for a reference refresh.
    #[cfg(test)]
    fn vp9_stream_with_a_recovery_request(start: Instant) -> VideoDeliveryController {
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=10 {
            controller.on_frame_sent(&vp9_delivery_frame(frame_id, frame_id == 1), start);
        }
        controller.on_feedback(&decoded_up_to(8), start);
        controller
            .on_reference_refresh_request(
                &VideoReferenceRefresh {
                    display: 0,
                    stream_id: 7,
                    received_frame_id: 10,
                    dropped_frames: 1,
                    ..Default::default()
                },
                start,
                10,
            )
            .unwrap()
            .unwrap();
        assert_eq!(controller.by_display[&0].recovery_target_frame_id, Some(10));
        controller
    }

    /// A VP8/VP9 viewer keeps decoding deltas after a loss. A delta that was already on its
    /// way must not end the recovery: only the keyframe sent for the request heals the stream.
    #[test]
    fn vpx_recovery_ends_with_the_keyframe_not_with_a_delta_in_flight() {
        let start = Instant::now();
        let mut controller = vp9_stream_with_a_recovery_request(start);

        let later = start + Duration::from_millis(20);
        controller.on_frame_sent(&vp9_delivery_frame(11, false), later);
        controller.on_feedback(&decoded_up_to(11), later);
        assert!(
            controller.by_display[&0].recovery_target_frame_id.is_some(),
            "a delta decoded on a damaged reference ended the recovery"
        );

        controller.on_frame_sent(&vp9_delivery_frame(12, true), later);
        controller.on_feedback(&decoded_up_to(12), later + Duration::from_millis(20));
        assert!(controller.by_display[&0].recovery_target_frame_id.is_none());
        assert_eq!(controller.by_display[&0].phase, VideoDeliveryPhase::Healthy);
    }

    /// While no keyframe has been sent for the request, the deltas such a viewer goes on
    /// decoding are not progress: the request is issued again.
    #[test]
    fn vpx_recovery_is_reissued_while_no_keyframe_was_sent() {
        let start = Instant::now();
        let mut controller = vp9_stream_with_a_recovery_request(start);

        let mut reissued = false;
        for step in 1..=250u64 {
            let now = start + Duration::from_millis(step * 20);
            controller.on_frame_sent(&vp9_delivery_frame(10 + step, false), now);
            controller.on_feedback(&decoded_up_to(10 + step), now);
            if !controller.poll_recovery(now, 10).is_empty() {
                reissued = true;
                break;
            }
        }
        assert!(reissued, "five seconds of deltas and no second request");
    }

    #[cfg(test)]
    fn h264_delivery_frame(frame_id: u64, key: bool) -> VideoFrame {
        VideoFrame {
            display: 0,
            stream_id: 7,
            frame_id,
            union: Some(video_frame::Union::H264s(EncodedVideoFrames {
                frames: vec![EncodedVideoFrame {
                    data: vec![0u8; 4].into(),
                    key,
                    pts: frame_id as i64,
                    ..Default::default()
                }],
                ..Default::default()
            })),
            ..Default::default()
        }
    }

    /// Feedback of a viewer that shows a frame only when the next one arrives: it has
    /// received up to `received` and decoded up to `decoded`.
    #[cfg(test)]
    fn received_and_decoded(received: u64, decoded: u64) -> VideoFeedback {
        VideoFeedback {
            display: 0,
            stream_id: 7,
            received_frame_id: received,
            decoded_frame_id: decoded,
            render_submitted_frame_id: decoded,
            ..Default::default()
        }
    }

    #[cfg(test)]
    fn strict_request(received_frame_id: u64) -> VideoReferenceRefresh {
        VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id,
            strict_recovery: true,
            ..Default::default()
        }
    }

    /// The session of 2026-11-21. Ten H.264 frames are sent and eight decoded when the viewer
    /// asks strictly; the host sends keyframe 12 and two deltas. Then the viewer, which shows
    /// a frame only when the next one arrives and so has reported nothing new, asks again and
    /// names `second_request_names`. Returns how long after the first request the host asks
    /// its encoder for the next keyframe, polled every 100 ms as the connection does.
    #[cfg(test)]
    fn next_keyframe_after_a_second_request(
        controller: &mut VideoDeliveryController,
        second_request_names: u64,
    ) -> Duration {
        let start = Instant::now();
        let ms = Duration::from_millis;
        for frame_id in 1..=10 {
            controller.on_frame_sent(&h264_delivery_frame(frame_id, frame_id == 1), start);
        }
        controller.on_feedback(&decoded_up_to(8), start);
        assert!(controller
            .on_reference_refresh_request(&strict_request(10), start, 10)
            .unwrap()
            .is_some());
        controller.on_frame_sent(&h264_delivery_frame(11, false), start + ms(20));
        controller.on_frame_sent(&h264_delivery_frame(12, true), start + ms(50));
        controller.on_frame_sent(&h264_delivery_frame(13, false), start + ms(83));
        controller.on_frame_sent(&h264_delivery_frame(14, false), start + ms(116));
        // The frame before the loss comes out of the viewer's decoder with the keyframe.
        controller.on_feedback(&decoded_up_to(9), start + ms(150));
        assert!(
            controller
                .on_reference_refresh_request(
                    &strict_request(second_request_names),
                    start + ms(200),
                    10
                )
                .unwrap()
                .is_none(),
            "a second keyframe within the refresh cooldown"
        );
        let mut frame_id = 14;
        for tick in 3..=40u64 {
            let now = start + ms(tick * 100);
            frame_id += 3;
            controller.on_frame_sent(&h264_delivery_frame(frame_id, false), now);
            // The viewer asks again a second after its request, as its transport does.
            let asked_again = tick == 12
                && controller
                    .on_reference_refresh_request(&strict_request(frame_id), now, 10)
                    .unwrap()
                    .is_some();
            if asked_again || !controller.poll_recovery(now, 10).is_empty() {
                return now.saturating_duration_since(start);
            }
        }
        panic!("no keyframe was asked for in four seconds");
    }

    /// A viewer that lost a frame right behind the recovery keyframe stands still until the
    /// next keyframe. It names a frame beyond the keyframe, so the keyframe is not what it
    /// waits for: the host answers when the refresh cooldown is over, not two seconds later.
    #[test]
    fn loss_right_behind_a_recovery_keyframe_is_answered_after_one_cooldown() {
        let mut controller = VideoDeliveryController::default();
        let waited = next_keyframe_after_a_second_request(&mut controller, 14);
        assert!(
            waited >= VIDEO_DELIVERY_MIN_REFRESH_COOLDOWN,
            "keyframes closer together than the cooldown: {waited:?}"
        );
        assert!(
            waited <= VIDEO_DELIVERY_MIN_REFRESH_COOLDOWN + Duration::from_millis(100),
            "the viewer stood still for {waited:?}"
        );
        let state = &controller.by_display[&0];
        assert_eq!(state.recovery_reissues, 0, "a new loss is not a reissue");
        assert_eq!(state.phase, VideoDeliveryPhase::Recovering);
    }

    /// The kill switch gives back the wait for a reissue: three refresh cooldowns.
    #[test]
    fn loss_right_behind_a_recovery_keyframe_waits_for_a_reissue_when_switched_off() {
        let mut controller = VideoDeliveryController::default();
        controller.set_answer_loss_after_keyframe(false);
        let waited = next_keyframe_after_a_second_request(&mut controller, 14);
        assert!(
            waited
                >= VIDEO_DELIVERY_MIN_REFRESH_COOLDOWN * VIDEO_DELIVERY_REISSUE_COOLDOWN_MULTIPLIER,
            "{waited:?}"
        );
        assert_eq!(controller.by_display[&0].recovery_reissues, 1);
    }

    /// A request that names nothing beyond the keyframe may be about a keyframe that is still
    /// on its way, and so may the viewer's repeat of it a second later, whatever frame that
    /// names: both wait for the reissue, as before.
    #[test]
    fn request_that_names_no_frame_beyond_the_recovery_keyframe_waits_for_a_reissue() {
        let mut controller = VideoDeliveryController::default();
        let waited = next_keyframe_after_a_second_request(&mut controller, 11);
        assert!(
            waited
                >= VIDEO_DELIVERY_MIN_REFRESH_COOLDOWN * VIDEO_DELIVERY_REISSUE_COOLDOWN_MULTIPLIER,
            "{waited:?}"
        );
        assert_eq!(controller.by_display[&0].recovery_reissues, 1);
    }

    /// A slow link: the keyframe is still on its way a second after it was asked for, while
    /// deltas sent after it have arrived. The viewer repeats its request and names one of
    /// them. Nothing shows that the keyframe is there, so no second keyframe is put behind
    /// the first: the request waits for the reissue.
    #[test]
    fn repeat_of_a_request_whose_keyframe_is_still_on_its_way_waits_for_a_reissue() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=10 {
            controller.on_frame_sent(&h264_delivery_frame(frame_id, frame_id == 1), start);
        }
        controller.on_feedback(&decoded_up_to(8), start);
        assert!(controller
            .on_reference_refresh_request(&strict_request(10), start, 10)
            .unwrap()
            .is_some());
        controller.on_frame_sent(&h264_delivery_frame(12, true), start + ms(50));
        let mut frame_id = 12;
        let mut asked_at = None;
        for tick in 1..=40u64 {
            let now = start + ms(tick * 100);
            frame_id += 3;
            controller.on_frame_sent(&h264_delivery_frame(frame_id, false), now);
            // The repeats of the viewer's transport: after one second, then after two more.
            let repeated = (tick == 10 || tick == 30)
                && controller
                    .on_reference_refresh_request(&strict_request(frame_id), now, 10)
                    .unwrap()
                    .is_some();
            if repeated || !controller.poll_recovery(now, 10).is_empty() {
                asked_at = Some(tick * 100);
                break;
            }
        }
        assert_eq!(
            asked_at,
            Some(3000),
            "the reissue, three cooldowns after the keyframe"
        );
        assert!(!controller.by_display[&0].viewer_lost_frames_after_keyframe);
        assert_eq!(controller.by_display[&0].recovery_reissues, 1);
    }

    /// The viewer's repeat comes a second after its request, so its timing says nothing; but
    /// its feedback has named the keyframe as received. That is enough.
    #[test]
    fn feedback_that_names_the_keyframe_shows_that_it_arrived() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=10 {
            controller.on_frame_sent(&h264_delivery_frame(frame_id, frame_id == 1), start);
        }
        controller.on_feedback(&decoded_up_to(8), start);
        assert!(controller
            .on_reference_refresh_request(&strict_request(10), start, 10)
            .unwrap()
            .is_some());
        controller.on_frame_sent(&h264_delivery_frame(12, true), start + ms(50));
        controller.on_frame_sent(&h264_delivery_frame(13, false), start + ms(83));
        // The keyframe is in the decoder; the frame before the loss comes out.
        controller.on_feedback(&received_and_decoded(12, 9), start + ms(150));
        assert!(
            controller
                .on_reference_refresh_request(&strict_request(15), start + ms(1_000), 10)
                .unwrap()
                .is_some(),
            "the cooldown is over and the viewer has the keyframe"
        );
        assert_eq!(controller.by_display[&0].recovery_reissues, 0);
    }

    /// The viewer named a frame beyond the keyframe and then decoded on: the recovery is
    /// over, and no keyframe is sent when the cooldown ends.
    #[test]
    fn loss_behind_a_recovery_keyframe_is_forgotten_when_the_viewer_decodes_on() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=10 {
            controller.on_frame_sent(&h264_delivery_frame(frame_id, frame_id == 1), start);
        }
        controller.on_feedback(&decoded_up_to(8), start);
        assert!(controller
            .on_reference_refresh_request(&strict_request(10), start, 10)
            .unwrap()
            .is_some());
        controller.on_frame_sent(&h264_delivery_frame(12, true), start + ms(50));
        controller.on_frame_sent(&h264_delivery_frame(13, false), start + ms(83));
        assert!(controller
            .on_reference_refresh_request(&strict_request(13), start + ms(100), 10)
            .unwrap()
            .is_none());
        assert!(controller.by_display[&0].viewer_lost_frames_after_keyframe);
        controller.on_feedback(&decoded_up_to(13), start + ms(150));
        let state = &controller.by_display[&0];
        assert!(state.recovery_target_frame_id.is_none());
        assert!(!state.viewer_lost_frames_after_keyframe);
        for tick in 2..=40u64 {
            let now = start + ms(tick * 100);
            controller.on_frame_sent(&h264_delivery_frame(13 + tick, false), now);
            controller.on_feedback(&decoded_up_to(13 + tick), now);
            assert!(controller.poll_recovery(now, 10).is_empty(), "tick {tick}");
        }
    }

    /// Every loss right behind a keyframe gets its keyframe one cooldown after the last one,
    /// again and again: none of them counts as a reissue, so the host does not give up after
    /// two and leave the viewer without a picture for the cycle cooldown.
    #[test]
    fn repeated_losses_behind_recovery_keyframes_get_one_keyframe_per_cooldown() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=10 {
            controller.on_frame_sent(&h264_delivery_frame(frame_id, frame_id == 1), start);
        }
        controller.on_feedback(&decoded_up_to(8), start);
        assert!(controller
            .on_reference_refresh_request(&strict_request(10), start, 10)
            .unwrap()
            .is_some());
        let mut frame_id = 10;
        let mut keyframes_asked_at = vec![0u64];
        let mut keyframe_due = true;
        for tick in 1..=60u64 {
            let now = start + ms(tick * 100);
            frame_id += 1;
            controller.on_frame_sent(&h264_delivery_frame(frame_id, keyframe_due), now);
            if keyframe_due {
                keyframe_due = false;
                // The keyframe goes into the viewer's decoder and the frame before it comes
                // out. The delta behind the keyframe is lost; the viewer names the one after.
                controller.on_feedback(&received_and_decoded(frame_id, 9), now + ms(40));
                frame_id += 2;
                controller.on_frame_sent(&h264_delivery_frame(frame_id, false), now + ms(60));
                let _ = controller.on_reference_refresh_request(
                    &strict_request(frame_id),
                    now + ms(70),
                    10,
                );
            }
            if !controller.poll_recovery(now, 10).is_empty() {
                keyframes_asked_at.push(tick * 100);
                keyframe_due = true;
            }
        }
        assert!(keyframes_asked_at.len() >= 6, "{keyframes_asked_at:?}");
        for pair in keyframes_asked_at.windows(2) {
            let apart = pair[1] - pair[0];
            assert!((1000..=1200).contains(&apart), "{keyframes_asked_at:?}");
        }
        assert_eq!(controller.by_display[&0].recovery_reissues, 0);
    }

    #[test]
    fn delay_measurement_without_an_answer_starts_again() {
        assert!(!test_delay_answer_lost(None), "nothing was sent");
        assert!(!test_delay_answer_lost(Some(Duration::from_secs(1))));
        assert!(!test_delay_answer_lost(Some(Duration::from_millis(4_999))));
        assert!(test_delay_answer_lost(Some(TEST_DELAY_ANSWER_LOST_AFTER)));
        assert!(test_delay_answer_lost(Some(Duration::from_secs(60))));
    }

    #[test]
    fn recovery_reissue_stall_age_uses_cycle_progress_not_session_age() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                display: 0,
                stream_id: 7,
                frame_id: 10,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 8,
                decoded_frame_id: 8,
                render_submitted_frame_id: 8,
                ..Default::default()
            },
            start,
        );
        let opened_at = start + Duration::from_secs(100);
        controller
            .on_reference_refresh_request(
                &VideoReferenceRefresh {
                    display: 0,
                    stream_id: 7,
                    received_frame_id: 9,
                    dropped_frames: 1,
                    ..Default::default()
                },
                opened_at,
                10,
            )
            .unwrap()
            .unwrap();
        let retry_delay = VideoDeliveryController::recovery_reissue_timeout(10);
        let action = controller.poll_recovery(opened_at + retry_delay, 10);
        assert_eq!(action.len(), 1);
        assert_eq!(action[0].stalled_ms, retry_delay.as_millis());
    }

    #[test]
    fn idle_feedback_gap_does_not_start_automatic_recovery_cycle() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=5 {
            controller.on_frame_sent(
                &VideoFrame {
                    display: 0,
                    stream_id: 7,
                    frame_id,
                    ..Default::default()
                },
                start,
            );
        }
        controller.on_feedback(
            &VideoFeedback {
                display: 0,
                stream_id: 7,
                received_frame_id: 5,
                decoded_frame_id: 2,
                render_submitted_frame_id: 2,
                ..Default::default()
            },
            start + Duration::from_millis(10),
        );
        assert!(controller
            .poll_recovery(start + Duration::from_secs(1), 10)
            .is_empty());
        assert_eq!(controller.status(0).unwrap().recovery_count, 0);
    }

    #[test]
    fn transport_loss_accounting_keeps_valid_stale_samples() {
        assert!(should_record_transport_loss(&Ok(None)));
        assert!(should_record_transport_loss(&Err(
            VideoReferenceRefreshError::StaleRequest
        )));
        for error in [
            VideoReferenceRefreshError::InvalidRequest,
            VideoReferenceRefreshError::UnknownDisplay,
            VideoReferenceRefreshError::StaleStream,
        ] {
            assert!(!should_record_transport_loss(&Err(error)));
        }
    }

    #[test]
    fn video_delivery_uses_conservative_timeout_before_first_rtt_sample() {
        assert_eq!(
            VideoDeliveryController::progress_timeout(0),
            Duration::from_millis(
                u64::from(VIDEO_DELIVERY_DEFAULT_NETWORK_DELAY_MS).saturating_mul(3)
            )
        );
        assert_eq!(
            VideoDeliveryController::progress_timeout(10),
            VIDEO_DELIVERY_MIN_PROGRESS_TIMEOUT
        );
        assert_eq!(
            VideoDeliveryController::progress_timeout(2_000),
            VIDEO_DELIVERY_MAX_PROGRESS_TIMEOUT
        );
    }

    #[test]
    fn video_delivery_small_pipeline_gap_remains_healthy() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 1,
                display: 0,
                ..Default::default()
            },
            start,
        );
        let feedback = VideoFeedback {
            stream_id: 7,
            display: 0,
            received_frame_id: 1,
            decoded_frame_id: 1,
            render_submitted_frame_id: 1,
            ..Default::default()
        };
        assert!(controller.on_feedback(&feedback, start + Duration::from_millis(100)));
        assert!(!controller.on_feedback(&feedback, start + Duration::from_millis(200)));
        assert!(controller
            .poll_recovery(start + Duration::from_secs(2), 10)
            .is_empty());

        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 2,
                display: 0,
                ..Default::default()
            },
            start + Duration::from_millis(250),
        );
        assert!(controller
            .poll_recovery(start + Duration::from_secs(2), 10)
            .is_empty());

        let mut recovered = feedback;
        recovered.received_frame_id = 2;
        recovered.decoded_frame_id = 2;
        recovered.render_submitted_frame_id = 2;
        assert!(!controller.on_feedback(&recovered, start + Duration::from_millis(800)));
        assert!(controller
            .poll_recovery(start + Duration::from_secs(2), 10)
            .is_empty());
    }

    #[test]
    fn video_delivery_idle_pipeline_slack_does_not_request_recovery() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 1,
                display: 0,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 1,
                decoded_frame_id: 1,
                render_submitted_frame_id: 1,
                ..Default::default()
            },
            start + Duration::from_millis(100),
        );

        let fresh_frame_sent_at = start + Duration::from_secs(10);
        assert!(controller.poll_recovery(fresh_frame_sent_at, 10).is_empty());
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 2,
                display: 0,
                ..Default::default()
            },
            fresh_frame_sent_at,
        );
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 3,
                display: 0,
                ..Default::default()
            },
            fresh_frame_sent_at + Duration::from_millis(1),
        );

        let polled_at = fresh_frame_sent_at + Duration::from_millis(1);
        assert!(controller.poll_recovery(polled_at, 10).is_empty());
        assert!(controller
            .poll_recovery(fresh_frame_sent_at + Duration::from_secs(10), 10)
            .is_empty());
        assert_eq!(
            polled_at.saturating_duration_since(fresh_frame_sent_at),
            Duration::from_millis(1)
        );
    }

    #[test]
    fn video_delivery_decoder_progress_does_not_recover_a_render_only_gap() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 1,
                display: 0,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 1,
                decoded_frame_id: 1,
                render_submitted_frame_id: 1,
                ..Default::default()
            },
            start + Duration::from_millis(100),
        );

        let fresh_frame_sent_at = start + Duration::from_secs(10);
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 2,
                display: 0,
                ..Default::default()
            },
            fresh_frame_sent_at,
        );
        assert!(!controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 2,
                decoded_frame_id: 2,
                render_submitted_frame_id: 1,
                ..Default::default()
            },
            fresh_frame_sent_at + Duration::from_millis(1),
        ));

        assert!(controller
            .poll_recovery(fresh_frame_sent_at + Duration::from_secs(2), 10)
            .is_empty());
    }

    #[test]
    fn video_delivery_one_frame_pipeline_gap_does_not_recover_while_decode_advances() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=100 {
            let sent_at = start + Duration::from_millis(frame_id * 100);
            controller.on_frame_sent(
                &VideoFrame {
                    stream_id: 7,
                    frame_id,
                    display: 0,
                    ..Default::default()
                },
                sent_at,
            );
            controller.on_feedback(
                &VideoFeedback {
                    stream_id: 7,
                    display: 0,
                    received_frame_id: frame_id,
                    decoded_frame_id: frame_id - 1,
                    render_submitted_frame_id: frame_id - 1,
                    ..Default::default()
                },
                sent_at + Duration::from_millis(10),
            );
            assert!(controller
                .poll_recovery(sent_at + Duration::from_millis(20), 10)
                .is_empty());
        }

        assert_eq!(
            controller.status(0),
            Some(VideoDeliveryStatus {
                phase: VideoDeliveryPhase::Healthy,
                recovery_count: 0,
                latest_stall_ms: 0,
            })
        );
    }

    #[test]
    fn video_delivery_fast_link_progress_never_requests_recovery() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        for frame_id in 1..=120 {
            let now = start + Duration::from_millis(frame_id * 16);
            controller.on_frame_sent(
                &VideoFrame {
                    stream_id: 7,
                    frame_id,
                    display: 0,
                    ..Default::default()
                },
                now,
            );
            controller.on_feedback(
                &VideoFeedback {
                    stream_id: 7,
                    display: 0,
                    received_frame_id: frame_id,
                    decoded_frame_id: frame_id,
                    render_submitted_frame_id: frame_id,
                    ..Default::default()
                },
                now + Duration::from_millis(2),
            );
            assert!(controller
                .poll_recovery(now + Duration::from_millis(3), 10)
                .is_empty());
        }

        assert_eq!(
            controller.status(0),
            Some(VideoDeliveryStatus {
                phase: VideoDeliveryPhase::Healthy,
                recovery_count: 0,
                latest_stall_ms: 0,
            })
        );
    }

    #[test]
    fn video_delivery_high_rtt_waits_for_scaled_timeout() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 1,
                display: 0,
                ..Default::default()
            },
            start,
        );

        assert!(controller
            .poll_recovery(start + Duration::from_millis(1_799), 600)
            .is_empty());
        let actions = controller.poll_recovery(start + Duration::from_millis(1_800), 600);
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].stalled_ms, 1_800);
    }

    #[test]
    fn video_delivery_repeated_stalls_recover_after_progress_resumes() {
        let start = Instant::now();
        let mut controller = VideoDeliveryController::default();
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 1,
                display: 0,
                ..Default::default()
            },
            start,
        );
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 1,
                decoded_frame_id: 1,
                render_submitted_frame_id: 1,
                ..Default::default()
            },
            start + Duration::from_millis(100),
        );

        for frame_id in 2..=3 {
            controller.on_frame_sent(
                &VideoFrame {
                    stream_id: 7,
                    frame_id,
                    display: 0,
                    ..Default::default()
                },
                start + Duration::from_millis(150),
            );
        }
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 4,
                display: 0,
                ..Default::default()
            },
            start + Duration::from_millis(600),
        );
        assert!(controller
            .poll_recovery(start + Duration::from_millis(649), 10)
            .is_empty());
        assert_eq!(
            controller
                .poll_recovery(start + Duration::from_millis(650), 10)
                .len(),
            1
        );
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 5,
                display: 0,
                ..Default::default()
            },
            start + Duration::from_millis(700),
        );
        controller.on_feedback(
            &VideoFeedback {
                stream_id: 7,
                display: 0,
                received_frame_id: 5,
                decoded_frame_id: 5,
                render_submitted_frame_id: 5,
                ..Default::default()
            },
            start + Duration::from_millis(700),
        );
        for frame_id in 6..=7 {
            controller.on_frame_sent(
                &VideoFrame {
                    stream_id: 7,
                    frame_id,
                    display: 0,
                    ..Default::default()
                },
                start + Duration::from_millis(750),
            );
        }
        controller.on_frame_sent(
            &VideoFrame {
                stream_id: 7,
                frame_id: 8,
                display: 0,
                ..Default::default()
            },
            start + Duration::from_millis(1_600),
        );
        assert!(controller
            .poll_recovery(start + Duration::from_millis(1_649), 10)
            .is_empty());
        assert_eq!(
            controller
                .poll_recovery(start + Duration::from_millis(1_650), 10)
                .len(),
            1
        );

        let status = controller.status(0).unwrap();
        assert_eq!(status.phase, VideoDeliveryPhase::Recovering);
        assert_eq!(status.recovery_count, 2);
        assert_eq!(status.latest_stall_ms, 900);
    }

    #[test]
    fn stream_message_kind_identifies_refresh_messages() {
        let mut misc = Misc::new();
        misc.set_refresh_video(true);
        let mut msg = Message::new();
        msg.set_misc(misc);
        assert_eq!(stream_message_kind(&msg), "Misc::RefreshVideo");

        let mut misc = Misc::new();
        misc.set_refresh_video_display(0);
        let mut msg = Message::new();
        msg.set_misc(misc);
        assert_eq!(stream_message_kind(&msg), "Misc::RefreshVideoDisplay");

        let mut misc = Misc::new();
        misc.set_video_reference_refresh(VideoReferenceRefresh {
            display: 0,
            stream_id: 7,
            received_frame_id: 1,
            ..Default::default()
        });
        let mut msg = Message::new();
        msg.set_misc(misc);
        assert_eq!(stream_message_kind(&msg), "Misc::VideoReferenceRefresh");
    }

    #[test]
    fn privacy_mode_policy_requires_unattended_access() {
        assert_eq!(
            privacy_mode_policy_denial_reason(SessionAuthKind::OneTimePassword, "Y"),
            Some("Privacy mode is available only for unattended access sessions.")
        );
        assert_eq!(
            privacy_mode_policy_denial_reason(SessionAuthKind::ClickApproval, "Y"),
            Some("Privacy mode is available only for unattended access sessions.")
        );
        assert_eq!(
            privacy_mode_policy_denial_reason(SessionAuthKind::Unknown, "Y"),
            Some("Privacy mode is available only for unattended access sessions.")
        );
    }

    #[test]
    fn privacy_mode_policy_requires_explicit_enable_for_unattended_access() {
        assert_eq!(
            privacy_mode_policy_denial_reason(SessionAuthKind::UnattendedPassword, ""),
            Some("Privacy mode is disabled on this device.")
        );
        assert_eq!(
            privacy_mode_policy_denial_reason(SessionAuthKind::UnattendedPassword, "N"),
            Some("Privacy mode is disabled on this device.")
        );
        assert_eq!(
            privacy_mode_policy_denial_reason(SessionAuthKind::UnattendedPassword, "Y"),
            None
        );
    }

    #[test]
    fn low_permission_defaults_allow_only_interactive_help() {
        assert!(session_default_permission(
            SessionAuthKind::OneTimePassword,
            "keyboard",
            true
        ));
        assert!(!session_default_permission(
            SessionAuthKind::OneTimePassword,
            "keyboard",
            false
        ));
        for name in [
            "clipboard",
            "audio",
            "file",
            "restart",
            "recording",
            "block_input",
        ] {
            assert!(!session_default_permission(
                SessionAuthKind::OneTimePassword,
                name,
                true
            ));
            assert!(!session_default_permission(
                SessionAuthKind::ClickApproval,
                name,
                true
            ));
            assert!(session_default_permission(
                SessionAuthKind::UnattendedPassword,
                name,
                true
            ));
        }
    }

    #[test]
    fn file_clipboard_requires_clipboard_and_file_permissions() {
        assert!(file_clipboard_allowed(true, true, "N"));
        assert!(!file_clipboard_allowed(false, true, "N"));
        assert!(!file_clipboard_allowed(true, false, "N"));
        assert!(!file_clipboard_allowed(true, true, "Y"));
    }

    #[test]
    fn text_clipboard_requires_clipboard_and_keyboard_permissions() {
        assert!(text_clipboard_allowed(true, true));
        assert!(!text_clipboard_allowed(false, true));
        assert!(!text_clipboard_allowed(true, false));
        assert!(!text_clipboard_allowed(false, false));
    }

    #[test]
    fn low_permission_sessions_cannot_directly_upgrade_sensitive_permissions() {
        assert_eq!(
            switch_permission_policy_denial_reason(
                SessionAuthKind::OneTimePassword,
                "clipboard",
                true
            ),
            Some("Permission upgrades require local approval for this session.")
        );
        assert_eq!(
            switch_permission_policy_denial_reason(SessionAuthKind::ClickApproval, "file", true),
            Some("Permission upgrades require local approval for this session.")
        );
        assert_eq!(
            switch_permission_policy_denial_reason(SessionAuthKind::Unknown, "block_input", true),
            Some("Permission upgrades require local approval for this session.")
        );
        assert_eq!(
            switch_permission_policy_denial_reason(
                SessionAuthKind::OneTimePassword,
                "clipboard",
                false
            ),
            None
        );
        assert_eq!(
            switch_permission_policy_denial_reason(
                SessionAuthKind::OneTimePassword,
                "keyboard",
                true
            ),
            None
        );
        assert_eq!(
            switch_permission_policy_denial_reason(
                SessionAuthKind::UnattendedPassword,
                "clipboard",
                true
            ),
            None
        );
    }

    #[test]
    fn approved_low_permission_sessions_can_upgrade_requested_permissions() {
        assert_eq!(
            switch_permission_policy_denial_reason_with_grant(
                SessionAuthKind::OneTimePassword,
                "clipboard",
                true,
                true,
                false,
            ),
            None
        );
        assert_eq!(
            switch_permission_policy_denial_reason_with_grant(
                SessionAuthKind::ClickApproval,
                "block_input",
                true,
                true,
                false,
            ),
            None
        );
    }

    #[test]
    fn locally_suspended_permissions_need_approval_even_with_a_grant() {
        // Negative case of the silent re-grant: the grant exists, the local
        // user switched the permission off, the peer asks again.
        for name in ["keyboard", "clipboard", "file"] {
            assert!(
                switch_permission_policy_denial_reason_with_grant(
                    SessionAuthKind::OneTimePassword,
                    name,
                    true,
                    true,
                    true,
                )
                .is_some(),
                "{name}"
            );
        }
        // Unattended sessions are not low-permission and are not affected.
        assert_eq!(
            switch_permission_policy_denial_reason_with_grant(
                SessionAuthKind::UnattendedPassword,
                "keyboard",
                true,
                true,
                true,
            ),
            None
        );
        // Turning something off is never refused.
        assert_eq!(
            switch_permission_policy_denial_reason_with_grant(
                SessionAuthKind::OneTimePassword,
                "keyboard",
                false,
                false,
                true,
            ),
            None
        );
    }

    #[test]
    fn grants_suspend_resume_and_regrant() {
        let mut grants = SessionPermissionGrants::default();
        grants.grant("clipboard");
        assert!(grants.grant_active("clipboard"));
        grants.suspend("clipboard");
        assert!(!grants.grant_active("clipboard"));
        assert!(grants.is_suspended("clipboard"));
        // Resuming is the local user switching it back on.
        grants.resume("clipboard");
        assert!(grants.grant_active("clipboard"));
        // A new approval clears a suspension as well.
        grants.suspend("clipboard");
        grants.grant("clipboard");
        assert!(grants.grant_active("clipboard"));
        // Suspending without a grant (keyboard default) is remembered.
        grants.suspend("keyboard");
        assert!(grants.is_suspended("keyboard"));
        assert!(!grants.grant_active("keyboard"));
        grants.resume("keyboard");
        assert!(!grants.is_suspended("keyboard"));
    }

    #[test]
    fn closing_a_connection_type_locally_revokes_only_that_grant() {
        let mut grants = SessionPermissionGrants::default();
        grants
            .connection_types
            .insert(connection_type_grant_name(AuthConnType::FileTransfer).to_owned());
        grants
            .connection_types
            .insert(connection_type_grant_name(AuthConnType::Terminal).to_owned());
        grants.revoke_connection(connection_type_grant_name(AuthConnType::FileTransfer));
        assert!(!grants
            .connection_types
            .contains(connection_type_grant_name(AuthConnType::FileTransfer)));
        assert!(grants
            .connection_types
            .contains(connection_type_grant_name(AuthConnType::Terminal)));
    }

    #[test]
    fn low_permission_sessions_require_approval_for_sensitive_connection_types() {
        for conn_type in [
            AuthConnType::FileTransfer,
            AuthConnType::PortForward,
            AuthConnType::ViewCamera,
            AuthConnType::Terminal,
        ] {
            assert!(
                connection_policy_denial_reason(SessionAuthKind::OneTimePassword, conn_type)
                    .is_some()
            );
            assert!(
                connection_policy_denial_reason(SessionAuthKind::ClickApproval, conn_type)
                    .is_some()
            );
            assert_eq!(
                connection_policy_denial_reason(SessionAuthKind::UnattendedPassword, conn_type),
                None
            );
        }
        assert_eq!(
            connection_policy_denial_reason(SessionAuthKind::OneTimePassword, AuthConnType::Remote),
            None
        );
    }

    #[test]
    fn approved_low_permission_sessions_can_open_sensitive_connection_types() {
        for conn_type in [
            AuthConnType::FileTransfer,
            AuthConnType::PortForward,
            AuthConnType::ViewCamera,
            AuthConnType::Terminal,
        ] {
            assert_eq!(
                connection_policy_denial_reason_with_grant(
                    SessionAuthKind::OneTimePassword,
                    conn_type,
                    true,
                ),
                None
            );
        }
        assert_eq!(
            permission_request_connection_type("terminal"),
            Some(AuthConnType::Terminal)
        );
        assert_eq!(permission_request_connection_type("clipboard"), None);
    }

    /// The Android host refuses file actions inside the app's data directory, also through a
    /// symbolic link and for paths that do not exist yet.
    #[test]
    fn a_path_inside_a_directory_is_found_through_links_and_missing_parts() {
        let base = std::env::temp_dir().join(format!(
            "rustadmin-private-path-{}-{}",
            std::process::id(),
            hbb_common::rand::random::<u64>()
        ));
        let private = base.join("data").join("package");
        let shared = base.join("storage");
        std::fs::create_dir_all(private.join("app_flutter")).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        assert!(path_is_inside(&private.join("app_flutter"), &private));
        assert!(path_is_inside(
            &private.join("not-yet").join("file"),
            &private
        ));
        assert!(!path_is_inside(&shared, &private));
        assert!(!path_is_inside(&shared.join("not-yet"), &private));
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&private, shared.join("link")).unwrap();
            assert!(path_is_inside(
                &shared.join("link").join("app_flutter"),
                &private
            ));
        }
        let actions = [
            file_action::Union::ReadDir(ReadDir {
                path: "/a".into(),
                ..Default::default()
            }),
            file_action::Union::Create(FileDirCreate {
                id: 5,
                path: "/b".into(),
                ..Default::default()
            }),
        ];
        let ids: Vec<_> = actions.iter().map(file_action_path).collect();
        assert_eq!(ids, vec![Some(("/a", 0)), Some(("/b", 5))]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn a_quic_port_forward_does_not_wait_for_a_test_delay_answer() {
        assert!(port_forward_starts(false, false));
        assert!(!port_forward_starts(true, false));
        assert!(port_forward_starts(true, true));
    }

    /// An Android host has no prompt for a viewer's permission request: the request is denied
    /// at once instead of waiting two minutes, unseen, with the viewer's input paused.
    #[test]
    fn a_host_without_a_prompt_denies_requests_that_need_approval_at_once() {
        assert!(permission_request_without_prompt(false).is_some());
        assert_eq!(permission_request_without_prompt(true), None);
        assert!(permission_prompt_ui_available());
    }

    #[test]
    fn permission_request_result_uses_host_pending_metadata() {
        let pending = PendingPermissionRequest {
            name: "clipboard".to_owned(),
            enabled: true,
            requested_at: Instant::now(),
            shown_at_ms: 0,
            guard: None,
        };
        let (name, enabled, mismatch) =
            pending_permission_response_values(&pending, "terminal", false);

        assert_eq!(name, "clipboard");
        assert!(enabled);
        assert!(mismatch);
    }

    #[test]
    fn low_permission_prompt_blocks_remote_control_until_resolved() {
        assert!(should_block_remote_control_for_permission_prompt(
            SessionAuthKind::OneTimePassword,
            true
        ));
        assert!(should_block_remote_control_for_permission_prompt(
            SessionAuthKind::ClickApproval,
            true
        ));
        assert!(should_block_remote_control_for_permission_prompt(
            SessionAuthKind::Unknown,
            true
        ));
        assert!(!should_block_remote_control_for_permission_prompt(
            SessionAuthKind::UnattendedPassword,
            true
        ));
        assert!(!should_block_remote_control_for_permission_prompt(
            SessionAuthKind::OneTimePassword,
            false
        ));
    }

    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn keyboard_native_down_is_held_until_release_and_taps_do_not_latch() {
        let key = rdev::Key::ControlLeft;
        for mode in [KeyboardMode::Map, KeyboardMode::Translate] {
            let mut held = HashSet::new();
            let mut event = KeyEvent::new();
            event.mode = mode.into();
            event.set_chr(platform_keycode_from_rdev_key(key).unwrap());
            event.down = true;
            assert!(!Connection::track_modifier(&mut held, &event));
            assert!(held.contains(&key));
            event.down = false;
            Connection::track_modifier(&mut held, &event);
            assert!(held.is_empty());
            event.press = true;
            Connection::track_modifier(&mut held, &event);
            assert!(held.is_empty());
        }
    }

    #[test]
    fn keyboard_v2_keeps_session_and_permission_gates() {
        let decision = |view_camera, permission_prompt, keyboard_enabled| {
            RemoteInputAuthorizationGate::default()
                .evaluate(
                    RemoteInputKind::Keyboard,
                    view_camera,
                    permission_prompt,
                    keyboard_enabled,
                    false,
                )
                .decision
        };
        assert_eq!(decision(false, false, true), RemoteInputDecision::Control);
        assert_eq!(decision(true, false, true), RemoteInputDecision::Deny);
        assert_eq!(decision(false, true, true), RemoteInputDecision::Deny);
        assert_eq!(decision(false, false, false), RemoteInputDecision::Deny);
    }

    #[test]
    fn keyboard_v2_sequence_rejects_replays_but_allows_gaps_and_new_epochs() {
        let mut state = KeyboardInputReceiveState::default();
        assert_eq!(
            update_keyboard_input_sequence(&mut state, 7, 10),
            KeyboardInputSequenceDecision::ResetEpoch
        );
        assert_eq!(
            update_keyboard_input_sequence(&mut state, 7, 12),
            KeyboardInputSequenceDecision::Accept
        );
        assert_eq!(
            update_keyboard_input_sequence(&mut state, 7, 12),
            KeyboardInputSequenceDecision::RejectDuplicateOrStale
        );
        assert_eq!(
            update_keyboard_input_sequence(&mut state, 8, 1),
            KeyboardInputSequenceDecision::ResetEpoch
        );
    }

    #[test]
    fn keyboard_v2_international_down_repeat_and_up_keep_the_same_native_code() {
        #[cfg(target_os = "windows")]
        let expected = [(0x88, 0x70), (0x90, 0xf2), (0x91, 0xf1)];
        #[cfg(target_os = "linux")]
        let expected = [(0x88, 101), (0x90, 130), (0x91, 131)];
        #[cfg(target_os = "macos")]
        let expected = [(0x87, 0x5e), (0x90, 0x68), (0x91, 0x66)];
        for (usage, code) in expected {
            for (down, repeat) in [(true, false), (true, true), (false, false)] {
                let event = physical_key_to_key_event(&PhysicalKey {
                    usb_hid_usage: usage,
                    down,
                    repeat,
                    ..Default::default()
                }).unwrap();
                assert_eq!(event.chr(), code);
                assert_eq!(event.down, down);
                assert!(!event.press);
                assert_eq!(event.mode.enum_value().unwrap(), KeyboardMode::Map);
            }
        }
        #[cfg(target_os = "macos")]
        for usage in [0x88, 0x8a, 0x8b, 0x94] {
            assert!(
                platform_keycode_from_usb_hid(usage, KeyboardFamily::KeyboardFamilyUnknown)
                    .is_none()
            );
        }
    }

    #[test]
    fn keyboard_v2_maps_standard_hid_keys_and_lock_state() {
        assert!(
            platform_keycode_from_usb_hid(0x04, KeyboardFamily::KeyboardFamilyUnknown).is_some()
        );
        assert!(platform_keycode_from_rdev_key(rdev::usb_hid_key_from_code(0xe0)).is_some());
        let event = physical_key_to_key_event(&PhysicalKey {
            usb_hid_usage: 0x04,
            down: true,
            repeat: true,
            lock_mask: hbb_common::keyboard::KEYBOARD_LOCK_CAPS,
            ..Default::default()
        })
        .unwrap();
        assert!(event.down);
        assert!(!event.press);
        assert!(event
            .modifiers
            .iter()
            .any(|modifier| modifier.value() == ControlKey::CapsLock.value()));
    }

    #[test]
    fn low_permission_sessions_allow_only_one_pending_prompt() {
        assert!(should_reject_additional_permission_request(
            SessionAuthKind::OneTimePassword,
            true
        ));
        assert!(should_reject_additional_permission_request(
            SessionAuthKind::ClickApproval,
            true
        ));
        assert!(!should_reject_additional_permission_request(
            SessionAuthKind::UnattendedPassword,
            true
        ));
        assert!(!should_reject_additional_permission_request(
            SessionAuthKind::OneTimePassword,
            false
        ));
    }

    #[cfg(windows)]
    #[test]
    fn elevation_policy_requires_unattended_access() {
        assert_eq!(
            elevation_policy_denial_reason(SessionAuthKind::OneTimePassword),
            Some("Elevation requests are available only for unattended access sessions.")
        );
        assert_eq!(
            elevation_policy_denial_reason(SessionAuthKind::ClickApproval),
            Some("Elevation requests are available only for unattended access sessions.")
        );
        assert_eq!(
            elevation_policy_denial_reason(SessionAuthKind::UnattendedPassword),
            None
        );
    }

    #[test]
    fn rustadmin_gui_block_policy_keeps_support_sessions_protected() {
        assert!(!should_block_rustadmin_gui_for_remote_auth_kinds([]));
        assert!(!should_block_rustadmin_gui_for_remote_auth_kinds([
            SessionAuthKind::UnattendedPassword,
            SessionAuthKind::UnattendedPassword,
        ]));
        assert!(should_block_rustadmin_gui_for_remote_auth_kinds([
            SessionAuthKind::OneTimePassword
        ]));
        assert!(should_block_rustadmin_gui_for_remote_auth_kinds([
            SessionAuthKind::ClickApproval
        ]));
        assert!(should_block_rustadmin_gui_for_remote_auth_kinds([
            SessionAuthKind::Unknown
        ]));
        assert!(should_block_rustadmin_gui_for_remote_auth_kinds([
            SessionAuthKind::UnattendedPassword,
            SessionAuthKind::OneTimePassword,
        ]));
    }

    fn test_authed_conn_with_wire(
        conn_id: i32,
        conn_type: AuthConnType,
        auth_kind: SessionAuthKind,
        peer_id: &str,
        session_name: &str,
        device_name: &str,
    ) -> (
        AuthedConn,
        mpsc::UnboundedReceiver<AuthedConnectionCommand>,
        mpsc::UnboundedReceiver<(Instant, Arc<Message>)>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (wire_sender, wire_receiver) = mpsc::unbounded_channel();
        (
            AuthedConn {
                conn_id,
                conn_type,
                session_key: SessionKey {
                    peer_id: peer_id.to_owned(),
                    name: session_name.to_owned(),
                    session_id: conn_id as u64,
                },
                auth_kind,
                sender,
                #[cfg(target_os = "linux")]
                greeter_view: false,
                viewer_name: shared_viewer_label(device_name, session_name, conn_id),
                wire_sender: Some(wire_sender),
                printer: false,
            },
            receiver,
            wire_receiver,
        )
    }

    fn test_authed_conn_with_device_name(
        conn_id: i32,
        conn_type: AuthConnType,
        auth_kind: SessionAuthKind,
        peer_id: &str,
        session_name: &str,
        device_name: &str,
    ) -> (AuthedConn, mpsc::UnboundedReceiver<AuthedConnectionCommand>) {
        let (connection, receiver, _wire_receiver) = test_authed_conn_with_wire(
            conn_id,
            conn_type,
            auth_kind,
            peer_id,
            session_name,
            device_name,
        );
        (connection, receiver)
    }

    fn test_authed_conn(
        conn_id: i32,
        conn_type: AuthConnType,
        auth_kind: SessionAuthKind,
        peer_id: &str,
        name: &str,
    ) -> (AuthedConn, mpsc::UnboundedReceiver<AuthedConnectionCommand>) {
        test_authed_conn_with_device_name(conn_id, conn_type, auth_kind, peer_id, name, name)
    }

    fn receive_shared_viewers(
        receiver: &mut mpsc::UnboundedReceiver<(Instant, Arc<Message>)>,
    ) -> SharedViewers {
        let (_, message) = receiver.try_recv().expect("recipient has a roster update");
        match message.union.as_ref() {
            Some(message::Union::Misc(misc)) => match misc.union.as_ref() {
                Some(misc::Union::SharedViewers(viewers)) => viewers.clone(),
                other => panic!("expected SharedViewers, got {other:?}"),
            },
            other => panic!("expected Misc, got {other:?}"),
        }
    }

    #[test]
    fn shared_viewer_broadcast_filters_orders_and_personalizes_registered_sessions() {
        let (admin, _admin_rx, mut admin_wire_rx) = test_authed_conn_with_wire(
            42,
            AuthConnType::Remote,
            SessionAuthKind::UnattendedPassword,
            "admin-id",
            "Alice",
            "Admin Mac",
        );
        let (support, _support_rx, mut support_wire_rx) = test_authed_conn_with_wire(
            8,
            AuthConnType::Remote,
            SessionAuthKind::ClickApproval,
            "support-id",
            "Bob",
            "Support Mac",
        );
        let (otp, _otp_rx, mut otp_wire_rx) = test_authed_conn_with_wire(
            4,
            AuthConnType::Remote,
            SessionAuthKind::OneTimePassword,
            "otp-id",
            "",
            "",
        );
        let (file, _file_rx, mut file_wire_rx) = test_authed_conn_with_wire(
            2,
            AuthConnType::FileTransfer,
            SessionAuthKind::UnattendedPassword,
            "file-id",
            "File transfer",
            "File transfer",
        );
        let (camera, _camera_rx, mut camera_wire_rx) = test_authed_conn_with_wire(
            3,
            AuthConnType::ViewCamera,
            SessionAuthKind::UnattendedPassword,
            "camera-id",
            "Camera",
            "Camera",
        );
        let connections = vec![admin, file, support, camera, otp];
        broadcast_shared_viewers_for(&connections);

        let support_roster = receive_shared_viewers(&mut support_wire_rx);
        assert_eq!(support_roster.self_id, 8);
        assert!(!support_roster.can_disconnect);
        assert_eq!(
            support_roster
                .viewers
                .iter()
                .map(|viewer| (viewer.id, viewer.name.as_str()))
                .collect::<Vec<_>>(),
            vec![(4, "Viewer #4"), (8, "Support Mac"), (42, "Admin Mac")]
        );

        let admin_roster = receive_shared_viewers(&mut admin_wire_rx);
        assert_eq!(admin_roster.self_id, 42);
        assert!(admin_roster.can_disconnect);
        assert!(admin_roster.supports_disconnect_others);
        let otp_roster = receive_shared_viewers(&mut otp_wire_rx);
        assert_eq!(otp_roster.self_id, 4);
        assert!(!otp_roster.can_disconnect);
        assert!(file_wire_rx.try_recv().is_err());
        assert!(camera_wire_rx.try_recv().is_err());
    }

    #[test]
    fn shared_viewer_broadcast_updates_after_a_viewer_leaves() {
        let (admin, _admin_rx, mut admin_wire_rx) = test_authed_conn_with_wire(
            10,
            AuthConnType::Remote,
            SessionAuthKind::UnattendedPassword,
            "admin",
            "Admin",
            "Admin",
        );
        let (first, _first_rx, mut first_wire_rx) = test_authed_conn_with_wire(
            20,
            AuthConnType::Remote,
            SessionAuthKind::OneTimePassword,
            "first",
            "First",
            "First",
        );
        let (second, _second_rx, mut second_wire_rx) = test_authed_conn_with_wire(
            30,
            AuthConnType::Remote,
            SessionAuthKind::ClickApproval,
            "second",
            "Second",
            "Second",
        );

        let mut connections = vec![admin, first, second];
        broadcast_shared_viewers_for(&connections);
        assert_eq!(receive_shared_viewers(&mut admin_wire_rx).viewers.len(), 3);
        assert_eq!(receive_shared_viewers(&mut first_wire_rx).viewers.len(), 3);
        assert_eq!(receive_shared_viewers(&mut second_wire_rx).viewers.len(), 3);

        let removed = connections.remove(1);
        drop(removed);
        broadcast_shared_viewers_for(&connections);
        let after = receive_shared_viewers(&mut admin_wire_rx);
        assert_eq!(
            after
                .viewers
                .iter()
                .map(|viewer| viewer.id)
                .collect::<Vec<_>>(),
            vec![10, 30]
        );
        assert_eq!(receive_shared_viewers(&mut second_wire_rx).self_id, 30);
        assert!(first_wire_rx.try_recv().is_err());
    }

    #[test]
    fn shared_viewer_disconnect_requires_unattended_requester_and_targets_real_server_channel() {
        let (admin, _admin_rx) = test_authed_conn(
            10,
            AuthConnType::Remote,
            SessionAuthKind::UnattendedPassword,
            "admin",
            "Admin",
        );
        let (click, mut click_rx) = test_authed_conn(
            20,
            AuthConnType::Remote,
            SessionAuthKind::ClickApproval,
            "click",
            "Click",
        );
        let (otp, _otp_rx) = test_authed_conn(
            30,
            AuthConnType::Remote,
            SessionAuthKind::OneTimePassword,
            "otp",
            "OTP",
        );
        let (file, _file_rx) = test_authed_conn(
            40,
            AuthConnType::FileTransfer,
            SessionAuthKind::UnattendedPassword,
            "file",
            "File",
        );
        let connections = vec![admin, click, otp, file];

        assert_eq!(
            queue_shared_viewer_disconnects(&connections, 10, Some(20)),
            1,
            "unattended remote requester may close another remote viewer"
        );
        assert!(matches!(click_rx.try_recv(), Ok(AuthedConnectionCommand::Close)));

        assert_eq!(queue_shared_viewer_disconnects(&connections, 20, Some(10)), 0);
        assert_eq!(queue_shared_viewer_disconnects(&connections, 30, Some(10)), 0);
        assert_eq!(queue_shared_viewer_disconnects(&connections, 10, Some(10)), 0);
        assert_eq!(queue_shared_viewer_disconnects(&connections, 10, Some(999)), 0);
        assert_eq!(queue_shared_viewer_disconnects(&connections, 10, Some(40)), 0);
    }

    #[test]
    fn shared_viewer_disconnect_other_targets_all_remote_viewers_and_excludes_requester() {
        let (admin, mut admin_rx) = test_authed_conn(
            10,
            AuthConnType::Remote,
            SessionAuthKind::UnattendedPassword,
            "admin",
            "Admin",
        );
        let (first, mut first_rx) = test_authed_conn(
            20,
            AuthConnType::Remote,
            SessionAuthKind::OneTimePassword,
            "first",
            "First",
        );
        let (second, mut second_rx) = test_authed_conn(
            30,
            AuthConnType::Remote,
            SessionAuthKind::ClickApproval,
            "second",
            "Second",
        );
        let (camera, mut camera_rx) = test_authed_conn(
            40,
            AuthConnType::ViewCamera,
            SessionAuthKind::UnattendedPassword,
            "camera",
            "Camera",
        );
        let connections = vec![admin, first, second, camera];
        assert_eq!(queue_shared_viewer_disconnects(&connections, 10, None), 2);
        assert!(matches!(first_rx.try_recv(), Ok(AuthedConnectionCommand::Close)));
        assert!(matches!(second_rx.try_recv(), Ok(AuthedConnectionCommand::Close)));
        assert!(admin_rx.try_recv().is_err());
        assert!(camera_rx.try_recv().is_err());

        // Only an unattended remote requester can issue the bulk operation.
        assert_eq!(queue_shared_viewer_disconnects(&connections, 20, None), 0);
        assert_eq!(queue_shared_viewer_disconnects(&connections, 999, None), 0);
        // The target list is evaluated from the live registry and never includes self.
        assert_eq!(queue_shared_viewer_disconnects(&connections, 10, None), 2);
    }

    #[test]
    fn shared_viewer_disconnect_other_continues_after_a_stale_target() {
        let (admin, _admin_rx) = test_authed_conn(
            10,
            AuthConnType::Remote,
            SessionAuthKind::UnattendedPassword,
            "admin",
            "Admin",
        );
        let (stale, stale_rx) = test_authed_conn(
            20,
            AuthConnType::Remote,
            SessionAuthKind::OneTimePassword,
            "stale",
            "Stale",
        );
        drop(stale_rx);
        let (live, mut live_rx) = test_authed_conn(
            30,
            AuthConnType::Remote,
            SessionAuthKind::ClickApproval,
            "live",
            "Live",
        );
        let connections = vec![admin, stale, live];
        assert_eq!(queue_shared_viewer_disconnects(&connections, 10, None), 1);
        assert!(matches!(live_rx.try_recv(), Ok(AuthedConnectionCommand::Close)));
    }

    #[test]
    fn shared_viewer_close_reason_is_not_retryable() {
        assert!(!crate::client::check_if_retry(
            "error",
            "Connection Error",
            SHARED_VIEWER_CLOSE_REASON,
            false,
        ));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wayland_transition_close_reasons_retry_in_the_same_viewer() {
        for reason in [
            GREETER_HANDOVER_REASON,
            WAYLAND_DESKTOP_CLOSING_REASON,
            crate::client::WAYLAND_SIGN_IN_SWITCHING,
        ] {
            assert!(crate::client::check_if_retry(
                "error",
                "Connection Error",
                reason,
                false,
            ));
        }
    }

    #[test]
    fn shared_viewer_label_prefers_device_name_and_has_safe_fallbacks() {
        assert_eq!(shared_viewer_label("Mac\nMini", "Alice", 7), "MacMini");
        assert_eq!(shared_viewer_label("", "Alice", 7), "Alice");
        assert_eq!(shared_viewer_label("\u{7}", " Alice ", 7), "Alice");
        assert_eq!(shared_viewer_label("\n", "", 7), "Viewer #7");

        let long_name = "x".repeat(SHARED_VIEWER_NAME_MAX_BYTES + 10);
        let label = shared_viewer_label(&long_name, "Alice", 7);
        assert_eq!(label.len(), SHARED_VIEWER_NAME_MAX_BYTES);
    }
}

#[cfg(all(test, not(any(target_os = "android", target_os = "ios"))))]
mod cm_start_failure_tests {
    use super::CM_START_FAILED_REASON;

    /// The viewer shows the reason and does not reconnect: reconnecting to a host whose
    /// connection manager does not start only repeats the login and the close.
    #[test]
    fn the_viewer_does_not_retry_after_the_connection_manager_failed() {
        assert!(!crate::client::check_if_retry(
            "error",
            "Connection Error",
            CM_START_FAILED_REASON,
            false,
        ));
        // A plain lost connection is still retried.
        assert!(crate::client::check_if_retry(
            "error",
            "Connection Error",
            "Connection lost",
            false,
        ));
    }
}

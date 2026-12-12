#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::clipboard_listener;
use async_trait::async_trait;
use bytes::Bytes;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use clipboard_master::CallbackResult;
#[cfg(not(any(target_os = "linux", target_os = "ios")))]
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    Device, Host, StreamConfig,
};
use magnum_opus::{Channels::*, Decoder as AudioDecoder};
#[cfg(not(any(target_os = "linux", target_os = "ios")))]
use ringbuf::{ring_buffer::RbBase, Rb};
use serde::{Deserialize, Serialize};
#[cfg(all(feature = "flutter", not(target_os = "ios")))]
use std::collections::HashSet;
use std::{
    collections::HashMap,
    ffi::c_void,
    net::SocketAddr,
    ops::Deref,
    str::FromStr,
    sync::{
        mpsc::{self, RecvTimeoutError},
        Arc, Mutex, RwLock,
    },
};
use uuid::Uuid;

use crate::{
    check_port,
    common::input::{MOUSE_BUTTON_LEFT, MOUSE_TYPE_DOWN, MOUSE_TYPE_UP},
    decode_direct_id_pk, decode_id_pk, decode_secure_signed_id, get_rs_pk,
    is_direct_handshake_ack_ok, is_keyboard_mode_supported,
    kcp_stream::KcpStream,
    secure_tcp,
    ui_interface::{get_builtin_option, resolve_avatar_url, use_texture_render},
    ui_session_interface::{InvokeUiSession, Session},
    video_profile::{text_bitrate_kbps, VideoProfile, MOVIE_DEFAULT_TARGET_FPS, TEXT_MAX_FPS},
    wrap_direct_public_key_symmetric_value_with_identity,
};

#[cfg(not(target_os = "ios"))]
mod clipboard_lifecycle;
#[cfg(feature = "unix-file-copy-paste")]
use crate::{clipboard::check_clipboard_files, clipboard_file::unix_file_clip};
#[cfg(all(feature = "flutter", not(target_os = "ios")))]
use clipboard_lifecycle::{ClipboardChannelPolicy, ClipboardSnapshotOrigin};
#[cfg(not(target_os = "ios"))]
use clipboard_lifecycle::{ClipboardCoordinator, ClipboardPayloadKind};
pub use file_trait::FileManager;
#[cfg(not(feature = "flutter"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::tokio::sync::mpsc::UnboundedSender;
use hbb_common::{
    allow_err,
    anyhow::{anyhow, Context},
    bail,
    config::{
        self, keys, use_ws, Config, LocalConfig, PeerConfig, PeerInfoSerde, Resolution,
        CONNECT_TIMEOUT, READ_TIMEOUT, RELAY_PORT, RENDEZVOUS_PORT,
    },
    fs::JobType,
    futures::future::{select_ok, FutureExt},
    get_version_number, log,
    message_proto::{
        option_message::{BoolOption, CaptureBackend},
        supported_decoding::PreferCodec,
        *,
    },
    resource_policy::ResourceMode,
    protobuf::{Message as _, MessageField},
    rand,
    rendezvous_proto::*,
    sha2::{Digest, Sha256},
    socket_client::{connect_tcp, connect_tcp_local, ipv4_to_ipv6, new_direct_udp_for},
    sodiumoxide::{
        base64,
        crypto::{box_, sign},
    },
    timeout,
    tokio::{
        self,
        net::UdpSocket,
        sync::{
            mpsc::{unbounded_channel, UnboundedReceiver},
            oneshot,
        },
        time::{interval, Duration, Instant},
    },
    AddrMangle, ResultType, Stream,
};
pub use helper::*;
use scrap::{
    codec::{DecodeOutcome, Decoder},
    record::{Recorder, RecorderContext},
    CodecFormat, ImageFormat, ImageRgb, ImageTexture,
};

#[cfg(not(target_os = "ios"))]
use crate::clipboard::CLIPBOARD_INTERVAL;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{check_clipboard, ClipboardSide};
#[cfg(not(feature = "flutter"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::ui_session_interface::SessionPermissionConfig;

pub use super::lang::*;

mod cursor_delay;
mod decoder_recovery;
mod display_control;
mod startup_recovery;
mod movie_playout;
mod texture_fallback;
mod undrawn_frames;
mod video_ingress;
mod video_timing;
pub mod file_trait;
pub mod helper;
pub mod io_loop;
pub mod screenshot;
pub(crate) mod screen_authority;

pub const MILLI1: Duration = Duration::from_millis(1);
pub const SEC30: Duration = Duration::from_secs(30);
pub const VIDEO_QUEUE_SIZE: usize = 120;
pub(crate) const MOVIE_VIDEO_QUEUE_MAX_AGE_MS: u64 = 100;
/// Android: after a packet went into the hardware decoder, it is asked for a frame it still
/// owes this often and for this long while no further packet arrives.
#[cfg(all(target_os = "android", feature = "mediacodec"))]
const MEDIACODEC_DRAIN_POLL: Duration = Duration::from_millis(8);
#[cfg(all(target_os = "android", feature = "mediacodec"))]
const MEDIACODEC_DRAIN_WINDOW: Duration = Duration::from_millis(500);
const MOVIE_VIDEO_REFRESH_COOLDOWN: Duration = Duration::from_millis(500);
pub(crate) use cursor_delay::{CursorDelay, CursorEvent};
pub(crate) use movie_playout::{
    set_viewer_display_refresh_millihz, viewer_display_refresh_millihz,
};
pub(crate) use video_ingress::{
    KeyframeWait, VideoIngress, KEYFRAME_FALLBACK_DELAY, MOVIE_KEYFRAME_FALLBACK_DELAY,
};
const VIDEO_FEEDBACK_INTERVAL: std::time::Duration = std::time::Duration::from_millis(50);
const DEFAULT_CUSTOM_IMAGE_QUALITY: i32 = 50;
const MIN_CUSTOM_IMAGE_QUALITY: i32 = 10;
const MAX_CUSTOM_IMAGE_QUALITY: i32 = 0xFFF;
const DEFAULT_CUSTOM_FPS: i32 = 30;
const MIN_CUSTOM_FPS: i32 = 5;
const MAX_CUSTOM_FPS: i32 = 120;
#[cfg(feature = "quic-transport")]
const AUTO_QUIC_RACE_TIMEOUT: Duration = Duration::from_millis(1_500);

fn bool_option(value: bool) -> hbb_common::protobuf::EnumOrUnknown<BoolOption> {
    if value {
        BoolOption::Yes
    } else {
        BoolOption::No
    }
    .into()
}

fn movie_video_frame_obsolete(frame: &VideoFrame, newest_capture_time_ms: u64) -> bool {
    frame.capture_time_ms > 0
        && newest_capture_time_ms > frame.capture_time_ms
        && newest_capture_time_ms.saturating_sub(frame.capture_time_ms)
            > MOVIE_VIDEO_QUEUE_MAX_AGE_MS
}

pub(crate) fn movie_source_clock_regressed(
    previous_received_frame_id: u64,
    frame: &VideoFrame,
    previous_capture_time_ms: u64,
) -> bool {
    frame.frame_id > previous_received_frame_id
        && frame.capture_time_ms > 0
        && previous_capture_time_ms > frame.capture_time_ms
        && previous_capture_time_ms.saturating_sub(frame.capture_time_ms)
            > MOVIE_VIDEO_QUEUE_MAX_AGE_MS
}

pub(crate) fn movie_video_refresh_due(
    last_refresh: &Mutex<Option<std::time::Instant>>,
    now: std::time::Instant,
) -> bool {
    let mut last_refresh = last_refresh.lock().unwrap();
    if last_refresh
        .is_some_and(|last| now.saturating_duration_since(last) < MOVIE_VIDEO_REFRESH_COOLDOWN)
    {
        return false;
    }
    *last_refresh = Some(now);
    true
}

#[cfg(target_os = "linux")]
pub const LOGIN_MSG_DESKTOP_NOT_INITED: &str = "Desktop env is not inited";
pub const LOGIN_MSG_DESKTOP_SESSION_NOT_READY: &str = "Desktop session not ready";
pub const LOGIN_MSG_DESKTOP_XSESSION_FAILED: &str = "Desktop xsession failed";
pub const LOGIN_MSG_DESKTOP_SESSION_ANOTHER_USER: &str = "Desktop session another user login";
pub const LOGIN_MSG_DESKTOP_XORG_NOT_FOUND: &str = "Desktop xorg not found";
// ls /usr/share/xsessions/
pub const LOGIN_MSG_DESKTOP_NO_DESKTOP: &str = "Desktop none";
pub const LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_EMPTY: &str =
    "Desktop session not ready, password empty";
pub const LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_WRONG: &str =
    "Desktop session not ready, password wrong";
pub const LOGIN_MSG_PASSWORD_EMPTY: &str = "Empty Password";
pub const LOGIN_MSG_PASSWORD_WRONG: &str = "Wrong Password";
pub const LOGIN_MSG_2FA_WRONG: &str = "Wrong 2FA Code";
pub const REQUIRE_2FA: &'static str = "2FA Required";
pub const LOGIN_MSG_NO_PASSWORD_ACCESS: &str = "No Password Access";
pub const LOGIN_MSG_OFFLINE: &str = "Offline";
pub const LOGIN_SCREEN_WAYLAND: &str = "Wayland login screen is not supported";
pub const WAYLAND_DESKTOP_LOCKED: &str =
    "The remote Wayland desktop is locked. Unlock it to share the screen.";
pub const WAYLAND_SIGN_IN_SWITCHING: &str = "Switching to the Wayland sign-in screen";
pub const WAYLAND_CAPTURE_PAUSED_TYPE: &str = "custom-nook-nocancel-hasclose-wayland-capture";
pub const WAYLAND_CAPTURE_PAUSED_TITLE: &str = "Wayland screen sharing paused";
pub const WAYLAND_CAPTURE_STOPPED: &str =
    "The desktop stopped screen sharing. Reconnect to share the screen again.";
#[cfg(target_os = "linux")]
pub const SCRAP_UBUNTU_HIGHER_REQUIRED: &str = "ubuntu-21-04-required";
#[cfg(target_os = "linux")]
pub const SCRAP_OTHER_VERSION_OR_X11_REQUIRED: &str = "wayland-requires-higher-linux-version";
#[cfg(target_os = "linux")]
pub const SCRAP_XDP_PORTAL_UNAVAILABLE: &str = "xdp-portal-unavailable";
#[cfg(target_os = "linux")]
pub const SCRAP_X11_REQUIRED: &str = "x11 expected";
pub const CLIPBOARD_DIRECTION_TOGGLE_PREFIX: &str = "clipboard-direction:";

#[cfg(not(any(target_os = "linux", target_os = "ios")))]
pub const AUDIO_BUFFER_MS: usize = 3000;

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) struct ClientClipboardContext;

#[cfg(not(feature = "flutter"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub(crate) struct ClientClipboardContext {
    pub cfg: SessionPermissionConfig,
    pub tx: UnboundedSender<Data>,
    #[cfg(feature = "unix-file-copy-paste")]
    pub is_file_supported: bool,
}

/// Client of the remote desktop.
pub struct Client;

/// Message-box types only this application raises itself (the security and the
/// credential prompts). Kept in step with `kCoreOnlyMessageBoxTypes` in the UI.
pub fn is_core_only_msgbox_type(msgtype: &str) -> bool {
    matches!(
        msgtype,
        "input-pairing-passphrase"
            | "input-direct-pairing-passphrase"
            | "confirm-peer-trust"
            | "confirm-direct-trust"
            | "re-input-password"
            | "input-password"
            | "input-2fa"
            | "session-login"
            | "session-re-login"
            | "session-login-password"
            | "terminal-admin-login"
            | "terminal-admin-login-password"
    )
}

/// Pure rule behind [`LoginConfigHandler::remote_clipboard_apply_allowed`].
pub(crate) fn remote_clipboard_apply_allowed(
    disable_clipboard: bool,
    view_only: bool,
    direction_allows_remote_to_local: bool,
) -> bool {
    !disable_clipboard && !view_only && direction_allows_remote_to_local
}

struct PendingPeerTrust {
    fingerprint: String,
    trust_phrase: String,
    replace_existing_pin: bool,
    /// Fingerprint of the key that is pinned now, when it is being replaced
    /// (empty when the pinned value is unreadable).
    previous_fingerprint: Option<String>,
}

/// What the user is asked to approve: a device seen for the first time, or a
/// device whose key differs from the one pinned earlier.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerTrustContext {
    pub key_change: bool,
    pub previous_fingerprint: String,
}

impl PeerTrustContext {
    pub fn first_contact() -> Self {
        Self {
            key_change: false,
            previous_fingerprint: String::new(),
        }
    }

    pub fn key_change(previous_fingerprint: &str) -> Self {
        Self {
            key_change: true,
            previous_fingerprint: previous_fingerprint.to_owned(),
        }
    }
}

impl PendingPeerTrust {
    fn new(pk: &[u8], previous_fingerprint: Option<String>, replace_existing_pin: bool) -> Self {
        let fingerprint = crate::common::pk_to_fingerprint(pk.to_vec());
        let trust_phrase = crate::common::fingerprint_to_trust_phrase(&fingerprint);
        Self {
            fingerprint,
            trust_phrase,
            replace_existing_pin,
            previous_fingerprint,
        }
    }

    fn context(&self) -> PeerTrustContext {
        match (&self.previous_fingerprint, self.replace_existing_pin) {
            (Some(previous), true) => PeerTrustContext::key_change(previous),
            (None, true) => PeerTrustContext::key_change(""),
            _ => PeerTrustContext::first_contact(),
        }
    }
}

fn pending_peer_trust_from_status(
    status: crate::common::TrustedPeerSigningKeyStatus,
    pk: &[u8],
) -> Option<PendingPeerTrust> {
    match status {
        crate::common::TrustedPeerSigningKeyStatus::Trusted => None,
        crate::common::TrustedPeerSigningKeyStatus::Missing => {
            Some(PendingPeerTrust::new(pk, None, false))
        }
        crate::common::TrustedPeerSigningKeyStatus::Changed {
            expected_fingerprint,
            ..
        } => Some(PendingPeerTrust::new(pk, Some(expected_fingerprint), true)),
        crate::common::TrustedPeerSigningKeyStatus::InvalidPinnedKey { .. } => {
            Some(PendingPeerTrust::new(pk, Some(String::new()), true))
        }
    }
}

#[cfg(feature = "quic-transport")]
fn authenticated_peer_allows_quic_pin(
    signing_key_was_trusted: bool,
    trust_was_confirmed: bool,
    pairing_was_proven: bool,
    paired_viewer_was_confirmed: bool,
) -> bool {
    signing_key_was_trusted
        || trust_was_confirmed
        || pairing_was_proven
        || paired_viewer_was_confirmed
}

#[cfg(not(any(target_os = "linux", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref AUDIO_HOST: Host = cpal::default_host();
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
lazy_static::lazy_static! {
    static ref ENIGO: Arc<Mutex<enigo::Enigo>> = Arc::new(Mutex::new(enigo::Enigo::new()));
}

#[cfg(not(target_os = "ios"))]
lazy_static::lazy_static! {
    static ref CLIPBOARD_STATE: Arc<Mutex<ClipboardCoordinator>> = Arc::new(Mutex::new(ClipboardCoordinator::default()));
}

const PUBLIC_SERVER: &str = "public";

#[derive(Default)]
struct HandshakeInput {
    peer: Option<(String, Vec<u8>)>,
    passphrase: Option<HandshakePassphrase>,
    can_reopen: bool,
    require_authenticated_repair: bool,
    repair_identity_approved: bool,
    reopen_requested: bool,
}

struct HandshakePassphrase(String);

impl Drop for HandshakePassphrase {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        hbb_common::sodiumoxide::utils::memzero(&mut bytes);
    }
}

impl HandshakeInput {
    fn bind_peer(&mut self, id: &str, signing_key: &[u8]) -> ResultType<()> {
        if let Some((expected_id, expected_key)) = &self.peer {
            if expected_id != id || expected_key != signing_key {
                bail!("Handshake failed: peer identity changed during authentication; verify the remote device before retrying");
            }
        } else {
            self.peer = Some((id.to_owned(), signing_key.to_vec()));
        }
        Ok(())
    }

    fn needs_fresh_socket(&self, started: Instant) -> bool {
        self.can_reopen && started.elapsed() >= Duration::from_millis(CONNECT_TIMEOUT / 2)
    }
}

#[derive(Debug)]
struct ReopenAfterApproval;
impl std::fmt::Display for ReopenAfterApproval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Restarting authentication after user approval")
    }
}
impl std::error::Error for ReopenAfterApproval {}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_key_state(key: enigo::Key) -> bool {
    use enigo::KeyboardControllable;
    #[cfg(target_os = "macos")]
    if key == enigo::Key::NumLock {
        return true;
    }
    ENIGO.lock().unwrap().get_key_state(key)
}

impl Client {
    const CLIENT_CLIPBOARD_NAME: &'static str = "client-clipboard";

    /// Start a new connection.
    pub async fn start(
        peer: &str,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: impl Interface,
    ) -> ResultType<(
        (
            Stream,
            bool,
            Option<Vec<u8>>,
            Option<KcpStream>,
            &'static str,
        ),
        (i32, String),
    )> {
        crate::common::PeerSecurityRepository::recover_pending()
            .context("failed to recover peer-security mutation")?;
        debug_assert!(peer == interface.get_id());
        interface.update_direct(None);
        interface.update_received(false);
        let peer_config_id = interface.get_id();
        let input = Arc::new(tokio::sync::Mutex::new(HandshakeInput {
            can_reopen: true,
            ..Default::default()
        }));
        match Self::retry_after_cleared_rendezvous_pairing(&peer_config_id, || {
            let input = input.clone();
            let interface = interface.clone();
            async move {
                let result =
                    Self::_start(peer, key, token, conn_type, interface, input.clone()).await;
                let mut input = input.lock().await;
                // Racing rendezvous routes may report a different final error
                // after one route requested a fresh handshake for user input.
                if result.is_err() && input.reopen_requested {
                    input.reopen_requested = false;
                    return Err(ReopenAfterApproval.into());
                }
                #[cfg(feature = "quic-transport")]
                if let Err(error) = &result {
                    if !input.require_authenticated_repair
                        && error
                            .downcast_ref::<crate::quic_transport::QuicIdentityRepairRequired>()
                            .is_some()
                    {
                        input.require_authenticated_repair = true;
                        return Err(ReopenAfterApproval.into());
                    }
                }
                result
            }
        })
        .await
        {
            Err(err) => {
                let err_str = err.to_string();
                if err_str.starts_with("Failed") {
                    bail!(err_str + ": Please try later");
                } else {
                    return Err(err);
                }
            }
            Ok(x) => {
                if peer_online::is_direct_peer(peer) {
                    peer_online::record_direct_peer_reachable(peer);
                }
                // Set x.2 to true only in the connect() function to indicate that direct_failures needs to be updated; everywhere else it should be set to false.
                if x.2 {
                    let direct_failures = interface.get_lch().read().unwrap().direct_failures;
                    let direct = x.0 .1;
                    if !interface.is_force_relay() && (direct_failures == 0) != direct {
                        let n = if direct { 0 } else { 1 };
                        log::info!("direct_failures updated to {}", n);
                        interface.get_lch().write().unwrap().set_direct_failure(n);
                    }
                }
                Ok((x.0, x.1))
            }
        }
    }

    async fn retry_after_cleared_rendezvous_pairing<T, Op, Fut>(
        peer_config_id: &str,
        mut op: Op,
    ) -> ResultType<T>
    where
        Op: FnMut() -> Fut,
        Fut: std::future::Future<Output = ResultType<T>>,
    {
        let had_confirmed_pairing =
            crate::common::has_confirmed_rendezvous_paired_viewer(peer_config_id);
        let mut retried_remembered_pairing = false;
        let mut retried_rejected_passphrase = false;
        for _ in 0..5 {
            match op().await {
                Ok(result) => return Ok(result),
                Err(error) if error.downcast_ref::<ReopenAfterApproval>().is_some() => continue,
                Err(error)
                    if !retried_rejected_passphrase
                        && error.to_string() == "Handshake failed: pairing passphrase rejected" =>
                {
                    retried_rejected_passphrase = true;
                    log::info!(
                        "Pairing proof rejected; requesting the pairing passphrase again once"
                    );
                }
                Err(err) => {
                    let pairing_was_cleared = had_confirmed_pairing
                        && !crate::common::has_confirmed_rendezvous_paired_viewer(peer_config_id);
                    if !pairing_was_cleared || retried_remembered_pairing {
                        return Err(err);
                    }
                    retried_remembered_pairing = true;
                    log::info!(
                        "Remembered rendezvous pairing for {peer_config_id} was refused; restarting connection with pairing passphrase"
                    );
                }
            }
        }
        bail!("Handshake failed: authentication retry limit reached")
    }

    fn resolve_explicit_rendezvous_server(
        other_server: &str,
    ) -> ResultType<(String, Vec<String>, bool)> {
        if !Config::allow_id_relay_server() {
            bail!("ID/Relay server routes are disabled");
        }
        if other_server.trim().is_empty() {
            bail!("No ID/Relay server route specified");
        }
        if other_server == PUBLIC_SERVER {
            let mut servers = Config::get_bootstrap_rendezvous_servers()
                .into_iter()
                .filter(|server| !server.trim().is_empty());
            let rendezvous_server = servers
                .next()
                .and_then(|server| {
                    hbb_common::socket_client::check_port_non_empty(&server, RENDEZVOUS_PORT)
                })
                .ok_or_else(|| anyhow!("No bootstrap rendezvous server configured"))?;
            return Ok((rendezvous_server, servers.collect(), true));
        }
        let rendezvous_server =
            hbb_common::socket_client::check_port_non_empty(other_server, RENDEZVOUS_PORT)
                .ok_or_else(|| anyhow!("No ID/Relay server route specified"))?;
        Ok((rendezvous_server, Vec::new(), true))
    }

    /// Start a new connection.
    async fn _start(
        peer: &str,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: impl Interface,
        input: Arc<tokio::sync::Mutex<HandshakeInput>>,
    ) -> ResultType<(
        (
            Stream,
            bool,
            Option<Vec<u8>>,
            Option<KcpStream>,
            &'static str,
        ),
        (i32, String),
        bool,
    )> {
        if config::is_incoming_only() {
            bail!("Incoming only mode");
        }
        // to-do: remember the port for each peer, so that we can retry easier
        if hbb_common::is_ip_str(peer) {
            let peer_config_id = interface.get_id();
            let connect_addr = check_port(peer, RELAY_PORT + 1);
            let (conn, pk) = Self::connect_secure_direct_with_pairing_retry(
                peer,
                &peer_config_id,
                &connect_addr,
                interface.clone(),
            )
            .await?;
            let transport = if conn.is_quic() { "QUIC/UDP" } else { "TCP" };
            return Ok((
                (conn, true, Some(pk), None, transport),
                (0, "".to_owned()),
                false,
            ));
        }
        // Allow connect to {domain}:{port}
        if hbb_common::is_domain_port_str(peer) {
            let peer_config_id = interface.get_id();
            let (conn, pk) = Self::connect_secure_direct_with_pairing_retry(
                peer,
                &peer_config_id,
                peer,
                interface.clone(),
            )
            .await?;
            let transport = if conn.is_quic() { "QUIC/UDP" } else { "TCP" };
            return Ok((
                (conn, true, Some(pk), None, transport),
                (0, "".to_owned()),
                false,
            ));
        }

        let other_server = interface.get_lch().read().unwrap().other_server.clone();
        let (peer, key, token) = if let Some((a, _, c)) = other_server.as_ref() {
            (a.as_ref(), c.as_ref(), "")
        } else {
            (peer, key, token)
        };
        let (rendezvous_server, servers, contained) =
            if let Some((_, server, _)) = other_server.as_ref() {
                Self::resolve_explicit_rendezvous_server(server)?
            } else {
                crate::get_rendezvous_server(1_000).await
            };
        if rendezvous_server.is_empty() {
            bail!("No rendezvous server configured");
        }

        if crate::get_ipv6_punch_enabled() {
            crate::test_ipv6().await;
        }

        let (stop_udp_tx, stop_udp_rx) = oneshot::channel::<()>();
        let udp =
        // no need to care about multiple rendezvous servers case, since it is acutally not used any more.
        // Shared state for UDP NAT test result
        if crate::get_udp_punch_enabled() && !interface.is_force_relay() {
            if let Ok((socket, addr)) = new_direct_udp_for(&rendezvous_server).await {
                let udp_port = Arc::new(Mutex::new(0));
                let up_cloned = udp_port.clone();
                let socket_cloned = socket.clone();
                let func = async move {
                    allow_err!(test_udp_uat(socket_cloned, addr, up_cloned, stop_udp_rx).await);
                };
                tokio::spawn(func);
                (Some(socket), Some(udp_port))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let fut = Self::_start_inner(
            peer.to_owned(),
            key.to_owned(),
            token.to_owned(),
            conn_type,
            interface.clone(),
            udp.clone(),
            Some(stop_udp_tx),
            rendezvous_server.clone(),
            servers.clone(),
            contained,
            input.clone(),
        );
        if udp.0.is_none() {
            return fut.await;
        }
        let mut connect_futures = Vec::new();
        connect_futures.push(fut.boxed());
        let fut = Self::_start_inner(
            peer.to_owned(),
            key.to_owned(),
            token.to_owned(),
            conn_type,
            interface,
            (None, None),
            None,
            rendezvous_server,
            servers,
            contained,
            input,
        );
        connect_futures.push(fut.boxed());
        match select_ok(connect_futures).await {
            Ok(conn) => Ok((conn.0 .0, conn.0 .1, conn.0 .2)),
            Err(e) => Err(e),
        }
    }

    async fn _start_inner(
        peer: String,
        key: String,
        token: String,
        conn_type: ConnType,
        interface: impl Interface,
        mut udp: (Option<Arc<UdpSocket>>, Option<Arc<Mutex<u16>>>),
        stop_udp_tx: Option<oneshot::Sender<()>>,
        mut rendezvous_server: String,
        servers: Vec<String>,
        contained: bool,
        input: Arc<tokio::sync::Mutex<HandshakeInput>>,
    ) -> ResultType<(
        (
            Stream,
            bool,
            Option<Vec<u8>>,
            Option<KcpStream>,
            &'static str,
        ),
        (i32, String),
        bool,
    )> {
        let mut start = Instant::now();
        let mut socket = connect_tcp(&*rendezvous_server, CONNECT_TIMEOUT).await;
        debug_assert!(!servers.contains(&rendezvous_server));
        let rtt = start.elapsed();
        log::debug!("TCP connection establishment time used: {:?}", rtt);
        if socket.is_err() && !servers.is_empty() {
            log::info!("try the other servers: {:?}", servers);
            for server in servers {
                let server = check_port(server, RENDEZVOUS_PORT);
                socket = connect_tcp(&*server, CONNECT_TIMEOUT).await;
                if socket.is_ok() {
                    rendezvous_server = server;
                    break;
                }
            }
            crate::refresh_rendezvous_server();
        } else if !contained {
            crate::refresh_rendezvous_server();
        }
        log::info!("rendezvous server: {}", rendezvous_server);
        let mut socket = socket?;
        let my_addr = socket.local_addr();
        let mut signed_id_pk = Vec::new();
        let mut relay_server = "".to_owned();
        let mut peer_addr = Config::get_any_listen_addr(true);
        let mut peer_nat_type = NatType::UNKNOWN_NAT;
        let my_nat_type = crate::get_nat_type(100).await;
        let mut is_local = false;
        let mut feedback = 0;
        use hbb_common::protobuf::Enum;
        let nat_type = if interface.is_force_relay() {
            NatType::SYMMETRIC
        } else {
            NatType::from_i32(my_nat_type).unwrap_or(NatType::UNKNOWN_NAT)
        };

        if !key.is_empty() && !token.is_empty() {
            // mainly for the security of token
            secure_tcp(&mut socket, &key)
                .await
                .map_err(|e| anyhow!("Failed to secure tcp: {}", e))?;
        } else if let Some(udp) = udp.1.as_ref() {
            let tm = Instant::now();
            loop {
                let port = *udp.lock().unwrap();
                if port > 0 {
                    break;
                }
                // await for 0.5 RTT
                if tm.elapsed() > rtt / 2 {
                    break;
                }
                hbb_common::sleep(0.001).await;
            }
        }
        // Stop UDP NAT test task if still running
        stop_udp_tx.map(|tx| tx.send(()));
        let mut msg_out = RendezvousMessage::new();
        let mut ipv6 = if crate::get_ipv6_punch_enabled() {
            if let Some((socket, addr)) = crate::get_ipv6_socket().await {
                (Some(socket), Some(addr))
            } else {
                (None, None)
            }
        } else {
            (None, None)
        };
        let udp_nat_port = udp.1.map(|x| *x.lock().unwrap()).unwrap_or(0);
        let punch_type = if udp_nat_port > 0 { "UDP" } else { "TCP" };
        msg_out.set_punch_hole_request(PunchHoleRequest {
            id: peer.to_owned(),
            token: token.to_owned(),
            nat_type: nat_type.into(),
            licence_key: key.to_owned(),
            conn_type: conn_type.into(),
            version: crate::VERSION.to_owned(),
            udp_port: udp_nat_port as _,
            force_relay: interface.is_force_relay(),
            socket_addr_v6: ipv6.1.unwrap_or_default(),
            ..Default::default()
        });
        for i in 1..=3 {
            log::info!(
                "#{} {} punch attempt with {}, id: {}",
                i,
                punch_type,
                my_addr,
                peer
            );
            socket.send(&msg_out).await?;
            // below timeout should not bigger than hbbs's connection timeout.
            if let Some(msg_in) =
                crate::get_next_nonkeyexchange_msg(&mut socket, Some(i * 3000)).await
            {
                match msg_in.union {
                    Some(rendezvous_message::Union::PunchHoleResponse(ph)) => {
                        if ph.socket_addr.is_empty() {
                            if !ph.other_failure.is_empty() {
                                bail!(ph.other_failure);
                            }
                            match ph.failure.enum_value() {
                                Ok(punch_hole_response::Failure::ID_NOT_EXIST) => {
                                    bail!("ID does not exist");
                                }
                                Ok(punch_hole_response::Failure::OFFLINE) => {
                                    bail!("Remote desktop is offline");
                                }
                                Ok(punch_hole_response::Failure::LICENSE_MISMATCH) => {
                                    bail!("Key mismatch");
                                }
                                Ok(punch_hole_response::Failure::LICENSE_OVERUSE) => {
                                    bail!("Key overuse");
                                }
                                _ => bail!("other punch hole failure"),
                            }
                        } else {
                            peer_nat_type = ph.nat_type();
                            is_local = ph.is_local();
                            signed_id_pk = ph.pk.into();
                            relay_server = crate::common::resolve_trusted_relay_server(
                                &rendezvous_server,
                                &ph.relay_server,
                            );
                            peer_addr = AddrMangle::decode(&ph.socket_addr);
                            if !crate::common::is_safe_rendezvous_peer_hint(peer_addr, is_local) {
                                log::warn!(
                                    "Ignoring unsafe rendezvous-provided {} peer address {}",
                                    if is_local { "local" } else { "direct" },
                                    peer_addr
                                );
                                peer_addr.set_port(0);
                            }
                            feedback = ph.feedback;
                            let s = udp.0.take();
                            if ph.is_udp && peer_addr.port() > 0 && s.is_some() {
                                if let Some(s) = s {
                                    allow_err!(s.connect(peer_addr).await);
                                    udp.0 = Some(s);
                                }
                            }
                            let s = ipv6.0.take();
                            if !ph.socket_addr_v6.is_empty() && s.is_some() {
                                let addr = AddrMangle::decode(&ph.socket_addr_v6);
                                if crate::common::is_safe_rendezvous_peer_hint(addr, is_local) {
                                    if let Some(s) = s {
                                        allow_err!(s.connect(addr).await);
                                        ipv6.0 = Some(s);
                                    }
                                } else if addr.port() > 0 {
                                    log::warn!(
                                        "Ignoring unsafe rendezvous-provided IPv6 peer address {}",
                                        addr
                                    );
                                }
                            }
                            log::info!("{} Hole Punched {} = {}", punch_type, peer, peer_addr);
                            break;
                        }
                    }
                    Some(rendezvous_message::Union::RelayResponse(rr)) => {
                        log::info!(
                            "relay requested from peer, time used: {:?}, relay_server: {}",
                            start.elapsed(),
                            rr.relay_server
                        );
                        start = Instant::now();
                        let mut connect_futures = Vec::new();
                        if let Some(s) = ipv6.0 {
                            let addr = AddrMangle::decode(&rr.socket_addr_v6);
                            if crate::common::is_safe_rendezvous_peer_hint(addr, false) {
                                if s.connect(addr).await.is_ok() {
                                    connect_futures
                                        .push(udp_nat_connect(s, "IPv6", CONNECT_TIMEOUT).boxed());
                                }
                            } else if addr.port() > 0 {
                                log::warn!(
                                    "Ignoring unsafe rendezvous-provided IPv6 relay address {}",
                                    addr
                                );
                            }
                        }
                        signed_id_pk = rr.pk().into();
                        let trusted_relay_server = crate::common::resolve_trusted_relay_server(
                            &rendezvous_server,
                            &rr.relay_server,
                        );
                        let fut = Self::create_relay(
                            &peer,
                            rr.uuid,
                            trusted_relay_server,
                            &key,
                            conn_type,
                            my_addr.is_ipv4(),
                        );
                        connect_futures.push(
                            async move {
                                let conn = fut.await?;
                                Ok((conn, None, if use_ws() { "WebSocket" } else { "Relay" }))
                            }
                            .boxed(),
                        );
                        // Run all connection attempts concurrently, return the first successful one
                        let (conn, kcp, typ) = match select_ok(connect_futures).await {
                            Ok(conn) => (Ok(conn.0 .0), conn.0 .1, conn.0 .2),

                            Err(e) => (Err(e), None, ""),
                        };
                        let mut conn = conn?;
                        feedback = rr.feedback;
                        log::info!("{:?} used to establish {typ} connection", start.elapsed());
                        let pk = Self::secure_connection_with_input(
                            &peer,
                            &peer,
                            &interface.get_id(),
                            signed_id_pk,
                            &key,
                            &interface,
                            &mut conn,
                            &mut *input.lock().await,
                        )
                        .await?;
                        return Ok((
                            (conn, typ == "IPv6", pk, kcp, typ),
                            (feedback, rendezvous_server),
                            false,
                        ));
                    }
                    _ => {
                        log::error!("Unexpected protobuf msg received: {:?}", msg_in);
                    }
                }
            }
        }
        drop(socket);
        if peer_addr.port() == 0 {
            bail!("Failed to connect via rendezvous server");
        }
        let time_used = start.elapsed().as_millis() as u64;
        log::info!(
            "{} ms used to {} punch hole, relay_server: {}, {}",
            time_used,
            punch_type,
            relay_server,
            if is_local {
                "is_local: true".to_owned()
            } else {
                format!("nat_type: {:?}", peer_nat_type)
            }
        );
        Ok((
            Self::connect(
                my_addr,
                peer_addr,
                &peer,
                signed_id_pk,
                &relay_server,
                &rendezvous_server,
                time_used,
                peer_nat_type,
                my_nat_type,
                is_local,
                &key,
                &token,
                conn_type,
                interface,
                udp.0,
                ipv6.0,
                punch_type,
                input,
            )
            .await?,
            (feedback, rendezvous_server),
            true,
        ))
    }

    /// Connect to the peer.
    async fn connect(
        local_addr: SocketAddr,
        peer: SocketAddr,
        peer_id: &str,
        signed_id_pk: Vec<u8>,
        relay_server: &str,
        rendezvous_server: &str,
        punch_time_used: u64,
        peer_nat_type: NatType,
        my_nat_type: i32,
        is_local: bool,
        key: &str,
        token: &str,
        conn_type: ConnType,
        interface: impl Interface,
        udp_socket_nat: Option<Arc<UdpSocket>>,
        udp_socket_v6: Option<Arc<UdpSocket>>,
        punch_type: &str,
        input: Arc<tokio::sync::Mutex<HandshakeInput>>,
    ) -> ResultType<(
        Stream,
        bool,
        Option<Vec<u8>>,
        Option<KcpStream>,
        &'static str,
    )> {
        let direct_failures = interface.get_lch().read().unwrap().direct_failures;
        let mut connect_timeout = 0;
        const MIN: u64 = 1000;
        if is_local || peer_nat_type == NatType::SYMMETRIC {
            connect_timeout = MIN;
        } else {
            if relay_server.is_empty() {
                connect_timeout = CONNECT_TIMEOUT;
            } else {
                if peer_nat_type == NatType::ASYMMETRIC {
                    let mut my_nat_type = my_nat_type;
                    if my_nat_type == NatType::UNKNOWN_NAT as i32 {
                        my_nat_type = crate::get_nat_type(100).await;
                    }
                    if my_nat_type == NatType::ASYMMETRIC as i32 {
                        connect_timeout = CONNECT_TIMEOUT;
                        if direct_failures > 0 {
                            connect_timeout = punch_time_used * 6;
                        }
                    } else if my_nat_type == NatType::SYMMETRIC as i32 {
                        connect_timeout = MIN;
                    }
                }
                if connect_timeout == 0 {
                    let n = if direct_failures > 0 { 3 } else { 6 };
                    connect_timeout = punch_time_used * (n as u64);
                }
            }
            if connect_timeout < MIN {
                connect_timeout = MIN;
            }
        }
        log::info!("peer address: {}, timeout: {}", peer, connect_timeout);
        let start = std::time::Instant::now();
        let peer_config_id = interface.get_id();

        #[cfg(feature = "quic-transport")]
        let quic_only = hbb_common::transport::configuration::NetworkTransportConfig::load()?.mode
            == hbb_common::transport::configuration::RemoteTransportMode::QuicOnly;
        #[cfg(feature = "quic-transport")]
        let had_quic_trust = crate::quic_transport::has_paired_peer(&peer_config_id)?;
        #[cfg(feature = "quic-transport")]
        if quic_only && interface.is_force_relay() {
            bail!("QUIC only mode cannot use the configured TCP relay path");
        }
        #[cfg(feature = "quic-transport")]
        let quic_candidate = if !interface.is_force_relay()
            && crate::common::is_safe_rendezvous_peer_hint(peer, is_local)
        {
            let peer_config_id = peer_config_id.clone();
            let peer_address = peer.to_string();
            let repair = input.lock().await.require_authenticated_repair;
            Some(
                async move {
                    if repair {
                        crate::quic_transport::connect_pairing_candidate(
                            &peer_config_id,
                            &peer_address,
                        )
                        .await
                        .map(Some)
                    } else {
                        crate::quic_transport::connect_pretrusted(&peer_config_id, &peer_address)
                            .await
                    }
                }
                .boxed(),
            )
        } else {
            None
        };

        let mut connect_futures = Vec::new();
        if crate::common::is_safe_rendezvous_peer_hint(peer, is_local) {
            let fut = connect_tcp_local(peer, Some(local_addr), connect_timeout);
            connect_futures.push(
                async move {
                    let conn = fut.await?;
                    Ok((conn, None, "TCP"))
                }
                .boxed(),
            );
        } else {
            log::warn!(
                "Skipping direct TCP attempt for missing or unsafe rendezvous peer hint {}",
                peer
            );
        }
        if is_local {
            log::info!(
                "Local/routed peer detected; TCP and available UDP/KCP candidates remain eligible"
            );
        }
        if let Some(udp_socket_nat) = udp_socket_nat {
            connect_futures.push(udp_nat_connect(udp_socket_nat, "UDP", connect_timeout).boxed());
        }
        if let Some(udp_socket_v6) = udp_socket_v6 {
            connect_futures.push(udp_nat_connect(udp_socket_v6, "IPv6", connect_timeout).boxed());
        }
        let legacy_candidate = async move {
            if connect_futures.is_empty() {
                Err(anyhow!("No trusted direct path available"))
            } else {
                select_ok(connect_futures)
                    .await
                    .map(|candidate| candidate.0)
            }
        };
        #[cfg(feature = "quic-transport")]
        let (mut conn, mut kcp, mut typ) = {
            let into_legacy =
                |result: ResultType<(Stream, Option<KcpStream>, &'static str)>| match result {
                    Ok((stream, kcp, typ)) => (Ok(stream), kcp, typ),
                    Err(error) => (Err(error), None, ""),
                };
            if let Some(mut quic_candidate) = quic_candidate {
                if quic_only {
                    match quic_candidate.await? {
                        Some(stream) => (Ok(stream), None, "QUIC/UDP"),
                        None => bail!("QUIC only mode requires a confirmed peer identity"),
                    }
                } else {
                    let deadline = Instant::now() + AUTO_QUIC_RACE_TIMEOUT;
                    tokio::pin!(legacy_candidate);
                    tokio::select! {
                        quic = &mut quic_candidate => match quic? {
                            Some(stream) => (Ok(stream), None, "QUIC/UDP"),
                            None => into_legacy(legacy_candidate.await),
                        },
                        legacy = &mut legacy_candidate => match legacy {
                            Ok(legacy) => {
                                match tokio::time::timeout_at(deadline, &mut quic_candidate).await {
                                    Ok(Ok(Some(stream))) => (Ok(stream), None, "QUIC/UDP"),
                                    Ok(Ok(None)) => into_legacy(Ok(legacy)),
                                    Ok(Err(error)) => return Err(error),
                                    Err(_) => {
                                        log::info!(
                                            "QUIC candidate did not complete within {}ms; using the ready legacy direct path",
                                            AUTO_QUIC_RACE_TIMEOUT.as_millis()
                                        );
                                        into_legacy(Ok(legacy))
                                    }
                                }
                            }
                            Err(legacy_error) => match quic_candidate.await? {
                                Some(stream) => (Ok(stream), None, "QUIC/UDP"),
                                None => into_legacy(Err(legacy_error)),
                            },
                        },
                    }
                }
            } else if quic_only {
                bail!("QUIC only mode has no safe direct endpoint candidate");
            } else {
                into_legacy(legacy_candidate.await)
            }
        };
        #[cfg(not(feature = "quic-transport"))]
        let (mut conn, mut kcp, mut typ) = match legacy_candidate.await {
            Ok((stream, kcp, typ)) => (Ok(stream), kcp, typ),
            Err(error) => (Err(error), None, ""),
        };

        let mut direct = !conn.is_err();
        if interface.is_force_relay() || conn.is_err() {
            if !relay_server.is_empty() {
                conn = Self::request_relay(
                    peer_id,
                    relay_server.to_owned(),
                    rendezvous_server,
                    !signed_id_pk.is_empty(),
                    key,
                    token,
                    conn_type,
                )
                .await;
                if let Err(e) = conn {
                    // this direct is mainly used by on_establish_connection_error, so we update it here before bail
                    interface.update_direct(Some(false));
                    bail!("Failed to connect via relay server: {}", e);
                }
                typ = "Relay";
                direct = false;
                kcp = None;
            } else {
                bail!("Failed to make direct connection to remote desktop");
            }
        }
        let mut conn = conn?;
        log::info!(
            "{:?} used to establish {typ} connection with {} punch",
            start.elapsed(),
            punch_type
        );
        let mut input = input.lock().await;
        let pk = if conn.is_quic() {
            #[cfg(feature = "quic-transport")]
            {
                let quic_pk = Self::secure_direct_connection_with_input(
                    peer_id,
                    &peer_config_id,
                    &mut conn,
                    interface.clone(),
                    &mut input,
                )
                .await?;
                Self::validate_rendezvous_peer_identity(peer_id, &signed_id_pk, key, &quic_pk)?;
                Some(quic_pk)
            }
            #[cfg(not(feature = "quic-transport"))]
            unreachable!()
        } else {
            match Self::secure_connection_with_input(
                peer_id,
                peer_id,
                &peer_config_id,
                signed_id_pk,
                key,
                &interface,
                &mut conn,
                &mut input,
            )
            .await
            {
                Ok(pk) => pk,
                Err(e) => {
                    // this direct is mainly used by on_establish_connection_error, so we update it here before bail
                    interface.update_direct(Some(direct));
                    bail!(e);
                }
            }
        };
        #[cfg(feature = "quic-transport")]
        if direct && !conn.is_quic() && !had_quic_trust {
            let promotion = tokio::time::timeout(
                AUTO_QUIC_RACE_TIMEOUT,
                crate::quic_transport::connect_pretrusted(&peer_config_id, &peer.to_string()),
            )
            .await;
            match promotion {
                Ok(Ok(Some(mut quic))) => {
                let quic_pk = Self::secure_direct_connection_with_input(
                    peer_id,
                    &peer_config_id,
                    &mut quic,
                    interface.clone(),
                    &mut input,
                )
                .await?;
                if pk.as_deref() != Some(quic_pk.as_slice()) {
                    bail!(
                        "Handshake failed: QUIC upgrade identity does not match the paired rendezvous identity"
                    );
                }
                let bootstrap_transport = typ;
                conn = quic;
                kcp = None;
                typ = "QUIC/UDP";
                log::info!(
                    "Promoted the confirmed rendezvous direct connection from {bootstrap_transport} to QUIC without a user reconnect"
                );
                }
                Ok(Ok(None)) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => log::info!(
                    "QUIC promotion did not complete within {}ms; keeping the authenticated {typ} session",
                    AUTO_QUIC_RACE_TIMEOUT.as_millis()
                ),
            }
        }
        log::debug!("{} punch secure_connection ok", punch_type);
        Ok((conn, direct, pk, kcp, typ))
    }

    #[cfg(feature = "quic-transport")]
    fn validate_rendezvous_peer_identity(
        peer_id: &str,
        signed_id_pk: &[u8],
        key: &str,
        direct_sign_pk: &[u8],
    ) -> ResultType<()> {
        let key = if key.is_empty() {
            Config::get_bootstrap_key()
        } else {
            key.to_owned()
        };
        let rs_pk = get_rs_pk(&key).ok_or_else(|| {
            anyhow!("Handshake failed: no valid rendezvous signing key is configured")
        })?;
        if signed_id_pk.is_empty() {
            bail!("Handshake failed: missing public key from rendezvous server");
        }
        let (signed_peer_id, signed_peer_pk) = decode_id_pk(signed_id_pk, &rs_pk).map_err(|e| {
            anyhow!("Handshake failed: invalid public key from rendezvous server: {e}")
        })?;
        if signed_peer_id != peer_id || signed_peer_pk.as_slice() != direct_sign_pk {
            bail!("Handshake failed: QUIC peer identity does not match rendezvous identity");
        }
        Ok(())
    }

    /// Establish secure connection with the server.
    #[cfg(test)]
    async fn secure_connection(
        peer: &str,
        peer_id: &str,
        peer_config_id: &str,
        signed_id_pk: Vec<u8>,
        key: &str,
        interface: &impl Interface,
        conn: &mut Stream,
    ) -> ResultType<Option<Vec<u8>>> {
        Self::secure_connection_with_input(
            peer,
            peer_id,
            peer_config_id,
            signed_id_pk,
            key,
            interface,
            conn,
            &mut HandshakeInput::default(),
        )
        .await
    }

    async fn secure_connection_with_input(
        peer: &str,
        peer_id: &str,
        peer_config_id: &str,
        signed_id_pk: Vec<u8>,
        key: &str,
        interface: &impl Interface,
        conn: &mut Stream,
        input: &mut HandshakeInput,
    ) -> ResultType<Option<Vec<u8>>> {
        if input.reopen_requested {
            return Err(ReopenAfterApproval.into());
        }
        let started = Instant::now();
        let key = if key.is_empty() {
            Config::get_bootstrap_key()
        } else {
            key.to_owned()
        };
        let rs_pk = get_rs_pk(&key).ok_or_else(|| {
            anyhow!("Handshake failed: no valid rendezvous signing key is configured")
        })?;
        if signed_id_pk.is_empty() {
            bail!("Handshake failed: missing public key from rendezvous server");
        }
        let (id, pk) = decode_id_pk(&signed_id_pk, &rs_pk).map_err(|e| {
            anyhow!("Handshake failed: invalid public key from rendezvous server: {e}")
        })?;
        if id != peer_id {
            bail!("Handshake failed: peer id mismatch from rendezvous server");
        }
        let sign_pk = sign::PublicKey(pk);
        let option_pk = Some(pk.to_vec());
        match timeout(READ_TIMEOUT, conn.next()).await? {
            Some(res) => {
                let bytes = res?;
                let msg_in = Message::parse_from_bytes(&bytes)
                    .map_err(|e| anyhow!("Handshake failed: invalid message format: {e}"))?;
                let Some(message::Union::SignedId(si)) = msg_in.union else {
                    bail!("Handshake failed: invalid message type");
                };
                let mut secure_id = decode_secure_signed_id(&si.id, &sign_pk)
                    .map_err(|e| anyhow!("Handshake failed: invalid signed peer key: {e}"))?;
                #[cfg(feature = "quic-transport")]
                crate::common::attach_secure_quic_identity(&mut secure_id, &pk, &si.quic_identity)?;
                #[cfg(feature = "quic-transport")]
                if conn.is_quic() {
                    let certificate =
                        secure_id.quic_certificate_der.as_deref().ok_or_else(|| {
                            anyhow!(
                                "Handshake failed: QUIC peer omitted its signed TLS certificate"
                            )
                        })?;
                    crate::common::validate_quic_peer_binding(conn, &pk, certificate)?;
                }
                if secure_id.id != peer_id {
                    bail!("Handshake failed: peer id mismatch");
                }
                input.bind_peer(peer_id, &pk)?;
                let signing_key_status = crate::common::trusted_peer_signing_key_status(
                    peer_id,
                    peer_config_id,
                    option_pk.as_deref().unwrap_or_default(),
                )?;
                let signing_key_was_trusted = matches!(
                    &signing_key_status,
                    crate::common::TrustedPeerSigningKeyStatus::Trusted
                );
                let mut pending_trust = pending_peer_trust_from_status(
                    signing_key_status,
                    option_pk.as_deref().unwrap_or_default(),
                );
                let mut trust_was_confirmed = false;
                if let Some(pending) = pending_trust.as_ref() {
                    if !secure_id.pairing_required {
                        if pending.replace_existing_pin {
                            bail!(
                                "Handshake failed: trusted peer key changed or is invalid; rendezvous pairing passphrase is required to repair trust. No pairing challenge was offered; configure the rendezvous pairing passphrase on the remote device and reconnect"
                            );
                        }
                        if !crate::common::allow_unverified_peer_trust() {
                            bail!(
                                "Handshake failed: first secure contact requires a trusted peer key or rendezvous pairing passphrase. Enable 'Allow unverified peer trust' to allow legacy first-contact trust"
                            );
                        }
                        interface
                            .confirm_peer_trust(
                                peer,
                                peer_id,
                                &pending.fingerprint,
                                &pending.trust_phrase,
                                false,
                                &pending.context(),
                            )
                            .await?;
                        crate::common::pin_trusted_peer_signing_key(peer_id, peer_config_id, &pk)?;
                        trust_was_confirmed = true;
                        pending_trust = None;
                        if input.needs_fresh_socket(started) {
                            input.reopen_requested = true;
                            return Err(ReopenAfterApproval.into());
                        }
                    }
                }
                // Replacing a pinned key is never silent: the user sees the old
                // and the new fingerprint, whatever else the host proved.
                if !input.repair_identity_approved
                    && secure_id.pairing_required
                    && pending_trust
                        .as_ref()
                        .is_some_and(|pending| pending.replace_existing_pin)
                {
                    if let Some(pending) = pending_trust.as_ref() {
                        interface
                            .confirm_peer_trust(
                                peer,
                                peer_id,
                                &pending.fingerprint,
                                &pending.trust_phrase,
                                false,
                                &pending.context(),
                            )
                            .await?;
                        input.repair_identity_approved = true;
                        if input.needs_fresh_socket(started) {
                            input.reopen_requested = true;
                            return Err(ReopenAfterApproval.into());
                        }
                    }
                }
                let pin_replacement = input
                    .repair_identity_approved
                    .then(crate::common::PinReplacementApproval::confirmed_by_user);
                let directional =
                    crate::common::viewer_selects_directional_secretbox(secure_id.secure_channel);
                let (asymmetric_value, symmetric_value, key) =
                    crate::common::create_symmetric_key_msg_with_mode(
                        secure_id.box_pk,
                        directional,
                    );
                let remember_paired_viewers =
                    Config::get_bool_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
                let use_paired_viewer = secure_id.pairing_required
                    && secure_id.supports_paired_viewer_identity
                    && remember_paired_viewers
                    && pending_trust.is_none()
                    && crate::common::has_confirmed_rendezvous_paired_viewer(peer_config_id);
                let initiator_signed_id = if secure_id.pairing_required
                    && secure_id.supports_paired_viewer_identity
                    && remember_paired_viewers
                {
                    Some(crate::common::create_direct_public_key_initiator_id(
                        &Config::get_id(),
                        &asymmetric_value,
                    )?)
                } else {
                    None
                };
                #[cfg(feature = "quic-transport")]
                let quic_identity = if secure_id.quic_certificate_der.is_some() {
                    crate::common::create_direct_quic_identity(
                        &Config::get_id(),
                        &asymmetric_value,
                    )?
                } else {
                    Bytes::new()
                };
                let mut pairing_was_proven = false;
                let mut host_ack_key: Option<[u8; 32]> = None;
                let pairing_proof = if let Some(pairing_salt) = secure_id.pairing_salt {
                    let mut our_pk_b = [0u8; box_::PUBLICKEYBYTES];
                    our_pk_b.copy_from_slice(&asymmetric_value);
                    if use_paired_viewer {
                        None
                    } else {
                        // A host that used to prove itself and no longer does is
                        // refused before the user is asked for the passphrase.
                        Self::refuse_host_proof_downgrade(
                            peer_config_id,
                            secure_id.supports_host_proof,
                        )?;
                        let passphrase = match input.passphrase.take() {
                            Some(passphrase) => passphrase,
                            None => HandshakePassphrase(
                                interface
                                    .request_pairing_passphrase(peer, peer_id, false)
                                    .await?,
                            ),
                        };
                        if input.needs_fresh_socket(started) {
                            input.passphrase = Some(passphrase);
                            input.reopen_requested = true;
                            return Err(ReopenAfterApproval.into());
                        }
                        pairing_was_proven = true;
                        let (proof, ack_key) =
                            crate::common::compute_direct_pairing_proof_and_ack_key(
                                &passphrase.0,
                                &pairing_salt,
                                peer_id,
                                &pk,
                                &secure_id.box_pk,
                                &our_pk_b,
                            )?;
                        host_ack_key = Some(ack_key);
                        Some(proof)
                    }
                } else {
                    None
                };
                let wrapped_symmetric_value = wrap_direct_public_key_symmetric_value_with_identity(
                    &symmetric_value,
                    pairing_proof,
                    initiator_signed_id.as_ref().map(|value| value.as_ref()),
                )?;
                // Said inside the message the acknowledgement MAC is bound to.
                let handshake_caps = if host_ack_key.is_some() {
                    crate::common::HANDSHAKE_CAP_VERIFIES_HOST_ACK
                } else {
                    0
                };
                #[cfg(feature = "quic-transport")]
                let sent_quic_identity = quic_identity.clone();
                #[cfg(not(feature = "quic-transport"))]
                let sent_quic_identity = Bytes::new();
                let sent_asymmetric_value = asymmetric_value.clone();
                let sent_symmetric_value = wrapped_symmetric_value.clone();
                let mut msg_out = Message::new();
                msg_out.set_public_key(PublicKey {
                    asymmetric_value,
                    symmetric_value: wrapped_symmetric_value,
                    #[cfg(feature = "quic-transport")]
                    quic_identity,
                    handshake_caps,
                    ..Default::default()
                });
                timeout(CONNECT_TIMEOUT, conn.send(&msg_out)).await??;
                conn.set_key_with_mode(
                    key,
                    crate::common::session_nonce_mode(
                        directional,
                        hbb_common::tcp::SessionRole::Viewer,
                    ),
                );
                if secure_id.pairing_required {
                    match timeout(READ_TIMEOUT, conn.next()).await? {
                        Some(res) => {
                            let bytes = res?;
                            let msg_in = Message::parse_from_bytes(&bytes).map_err(|e| {
                                anyhow!("Handshake failed: invalid pairing acknowledgement: {e}")
                            })?;
                            let ack_mac = match msg_in.union {
                                Some(message::Union::SignedId(ack))
                                    if is_direct_handshake_ack_ok(&ack.id) =>
                                {
                                    ack.host_ack_mac.to_vec()
                                }
                                Some(message::Union::MessageBox(msgbox))
                                    if msgbox.msgtype == "error" =>
                                {
                                    Self::clear_refused_rendezvous_paired_viewer(
                                        peer_config_id,
                                        use_paired_viewer,
                                    );
                                    bail!("{}", msgbox.text);
                                }
                                _ => {
                                    Self::clear_refused_rendezvous_paired_viewer(
                                        peer_config_id,
                                        use_paired_viewer,
                                    );
                                    bail!("Handshake failed: invalid pairing acknowledgement");
                                }
                            };
                            // Before anything below pins, remembers or trusts.
                            Self::check_host_ack(
                                peer_config_id,
                                secure_id.supports_host_proof,
                                host_ack_key,
                                &crate::common::HostAckBinding {
                                    host_signed_id: &si.id,
                                    host_quic_identity: &si.quic_identity,
                                    viewer_asymmetric_value: &sent_asymmetric_value,
                                    viewer_symmetric_value: &sent_symmetric_value,
                                    viewer_quic_identity: &sent_quic_identity,
                                    handshake_caps,
                                },
                                &ack_mac,
                            )?;
                        }
                        None => {
                            Self::clear_refused_rendezvous_paired_viewer(
                                peer_config_id,
                                use_paired_viewer,
                            );
                            bail!("Handshake failed: pairing acknowledgement missing");
                        }
                    }
                }
                if pending_trust.take().is_some() {
                    crate::common::trust_peer_signing_key_after_pairing(
                        peer_id,
                        peer_config_id,
                        &pk,
                        pin_replacement.as_ref(),
                    )?;
                    trust_was_confirmed = true;
                }
                if pairing_was_proven && initiator_signed_id.is_some() {
                    crate::common::set_confirmed_rendezvous_paired_viewer(peer_config_id, true);
                    #[cfg(feature = "quic-transport")]
                    if secure_id.quic_certificate_der.is_some() {
                        crate::common::set_confirmed_direct_paired_viewer(peer_config_id, true);
                    }
                }
                #[cfg(feature = "quic-transport")]
                if authenticated_peer_allows_quic_pin(
                    signing_key_was_trusted,
                    trust_was_confirmed,
                    pairing_was_proven,
                    crate::common::has_confirmed_rendezvous_paired_viewer(peer_config_id)
                        || crate::common::has_confirmed_direct_paired_viewer(peer_config_id),
                ) {
                    if let Some(certificate) = secure_id.quic_certificate_der.as_deref() {
                        crate::common::set_confirmed_direct_paired_viewer(peer_config_id, true);
                        crate::quic_transport::remember_authenticated_peer(
                            peer_id,
                            pk,
                            certificate,
                        )?;
                        if peer_config_id != peer_id {
                            crate::quic_transport::remember_authenticated_peer(
                                peer_config_id,
                                pk,
                                certificate,
                            )?;
                        }
                    }
                }
            }
            None => {
                bail!("Reset by the peer");
            }
        };
        Ok(option_pk)
    }

    #[cfg(test)]
    async fn secure_direct_connection(
        peer: &str,
        peer_config_id: &str,
        conn: &mut Stream,
        interface: impl Interface,
    ) -> ResultType<Vec<u8>> {
        Self::secure_direct_connection_with_input(
            peer,
            peer_config_id,
            conn,
            interface,
            &mut HandshakeInput::default(),
        )
        .await
    }

    async fn secure_direct_connection_with_input(
        peer: &str,
        peer_config_id: &str,
        conn: &mut Stream,
        interface: impl Interface,
        input: &mut HandshakeInput,
    ) -> ResultType<Vec<u8>> {
        if input.reopen_requested {
            return Err(ReopenAfterApproval.into());
        }
        let started = Instant::now();
        match timeout(READ_TIMEOUT, conn.next()).await? {
            Some(res) => {
                let bytes = res?;
                let msg_in = Message::parse_from_bytes(&bytes)
                    .map_err(|e| anyhow!("Handshake failed: invalid message format: {e}"))?;
                let Some(message::Union::SignedId(si)) = msg_in.union else {
                    bail!("Handshake failed: invalid message type");
                };
                let mut direct_id = decode_direct_id_pk(&si.id)
                    .map_err(|e| anyhow!("Handshake failed: invalid direct peer key: {e}"))?;
                #[cfg(feature = "quic-transport")]
                crate::common::attach_direct_quic_identity(&mut direct_id, &si.quic_identity)?;
                #[cfg(feature = "quic-transport")]
                if conn.is_quic() {
                    let certificate =
                        direct_id.quic_certificate_der.as_deref().ok_or_else(|| {
                            anyhow!(
                                "Handshake failed: QUIC peer omitted its signed TLS certificate"
                            )
                        })?;
                    crate::common::validate_quic_peer_binding(
                        conn,
                        &direct_id.sign_pk,
                        certificate,
                    )?;
                }
                let peer_id = direct_id.id;
                let sign_pk = direct_id.sign_pk;
                input.bind_peer(&peer_id, &sign_pk)?;
                let their_pk_b = direct_id.box_pk;
                if peer_id.is_empty() {
                    bail!("Handshake failed: empty peer id");
                }
                let signing_key_status = crate::common::trusted_peer_signing_key_status(
                    &peer_id,
                    peer_config_id,
                    &sign_pk,
                )?;
                let signing_key_was_trusted = matches!(
                    &signing_key_status,
                    crate::common::TrustedPeerSigningKeyStatus::Trusted
                );
                if input.require_authenticated_repair
                    && !signing_key_was_trusted
                    && !direct_id.pairing_required
                {
                    bail!("Handshake failed: server identity changed and no pairing passphrase is configured on the server; configure Local pairing passphrase on the remote device and reconnect. The remote-access password is separate");
                }
                let mut pending_trust =
                    pending_peer_trust_from_status(signing_key_status, &sign_pk);
                let mut trust_was_confirmed = false;
                // Replacing a pinned key is never silent: the user sees the old
                // and the new fingerprint, whatever else the host proved.
                if !input.repair_identity_approved
                    && pending_trust
                        .as_ref()
                        .is_some_and(|pending| pending.replace_existing_pin)
                    && direct_id.pairing_required
                {
                    if let Some(pending) = pending_trust.as_ref() {
                        interface
                            .confirm_peer_trust(
                                peer,
                                &peer_id,
                                &pending.fingerprint,
                                &pending.trust_phrase,
                                true,
                                &pending.context(),
                            )
                            .await?;
                        input.repair_identity_approved = true;
                    }
                }
                let pin_replacement = input
                    .repair_identity_approved
                    .then(crate::common::PinReplacementApproval::confirmed_by_user);
                if let Some(pending) = pending_trust.as_ref() {
                    if !direct_id.pairing_required {
                        if pending.replace_existing_pin {
                            bail!(
                                "Handshake failed: trusted peer key changed or is invalid; local or rendezvous pairing passphrase is required to repair trust. No pairing challenge was offered; configure Local pairing passphrase on the remote device and reconnect. The remote-access password is separate"
                            );
                        }
                        if !crate::common::allow_unverified_peer_trust() {
                            bail!(
                                "Handshake failed: first direct secure contact requires a trusted peer key or local/rendezvous pairing passphrase. Enable 'Allow unverified peer trust' to allow legacy first-contact trust"
                            );
                        }
                        interface
                            .confirm_peer_trust(
                                peer,
                                &peer_id,
                                &pending.fingerprint,
                                &pending.trust_phrase,
                                true,
                                &pending.context(),
                            )
                            .await?;
                        crate::common::pin_trusted_peer_signing_key(
                            &peer_id,
                            peer_config_id,
                            &sign_pk,
                        )?;
                        trust_was_confirmed = true;
                        pending_trust = None;
                        if input.needs_fresh_socket(started) {
                            input.reopen_requested = true;
                            return Err(ReopenAfterApproval.into());
                        }
                    }
                }
                let directional =
                    crate::common::viewer_selects_directional_secretbox(direct_id.secure_channel);
                let (asymmetric_value, symmetric_value, key) =
                    crate::common::create_symmetric_key_msg_with_mode(their_pk_b, directional);
                let remember_paired_viewers =
                    Config::get_bool_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
                let use_paired_viewer = direct_id.pairing_required
                    && direct_id.supports_paired_viewer_identity
                    && remember_paired_viewers
                    && pending_trust.is_none()
                    && crate::common::has_confirmed_direct_paired_viewer(peer_config_id);
                let initiator_signed_id = if direct_id.pairing_required
                    && direct_id.supports_paired_viewer_identity
                    && remember_paired_viewers
                {
                    Some(crate::common::create_direct_public_key_initiator_id(
                        &Config::get_id(),
                        &asymmetric_value,
                    )?)
                } else {
                    None
                };
                #[cfg(feature = "quic-transport")]
                let quic_identity = if direct_id.quic_certificate_der.is_some() {
                    crate::common::create_direct_quic_identity(
                        &Config::get_id(),
                        &asymmetric_value,
                    )?
                } else {
                    Bytes::new()
                };
                let mut pairing_was_proven = false;
                let mut host_ack_key: Option<[u8; 32]> = None;
                let pairing_proof = if let Some(pairing_salt) = direct_id.pairing_salt {
                    let mut our_pk_b = [0u8; box_::PUBLICKEYBYTES];
                    our_pk_b.copy_from_slice(&asymmetric_value);
                    if use_paired_viewer {
                        None
                    } else {
                        Self::refuse_host_proof_downgrade(
                            peer_config_id,
                            direct_id.supports_host_proof,
                        )?;
                        let passphrase = match input.passphrase.take() {
                            Some(passphrase) => passphrase,
                            None => HandshakePassphrase(
                                interface
                                    .request_pairing_passphrase(peer, &peer_id, true)
                                    .await?,
                            ),
                        };
                        if input.needs_fresh_socket(started) {
                            input.passphrase = Some(passphrase);
                            input.reopen_requested = true;
                            return Err(ReopenAfterApproval.into());
                        }
                        pairing_was_proven = true;
                        let (proof, ack_key) =
                            crate::common::compute_direct_pairing_proof_and_ack_key(
                                &passphrase.0,
                                &pairing_salt,
                                &peer_id,
                                &sign_pk,
                                &their_pk_b,
                                &our_pk_b,
                            )?;
                        host_ack_key = Some(ack_key);
                        Some(proof)
                    }
                } else {
                    None
                };
                let wrapped_symmetric_value = wrap_direct_public_key_symmetric_value_with_identity(
                    &symmetric_value,
                    pairing_proof,
                    initiator_signed_id.as_ref().map(|value| value.as_ref()),
                )?;
                let handshake_caps = if host_ack_key.is_some() {
                    crate::common::HANDSHAKE_CAP_VERIFIES_HOST_ACK
                } else {
                    0
                };
                #[cfg(feature = "quic-transport")]
                let sent_quic_identity = quic_identity.clone();
                #[cfg(not(feature = "quic-transport"))]
                let sent_quic_identity = Bytes::new();
                let sent_asymmetric_value = asymmetric_value.clone();
                let sent_symmetric_value = wrapped_symmetric_value.clone();
                let mut msg_out = Message::new();
                msg_out.set_public_key(PublicKey {
                    asymmetric_value,
                    symmetric_value: wrapped_symmetric_value,
                    #[cfg(feature = "quic-transport")]
                    quic_identity,
                    handshake_caps,
                    ..Default::default()
                });
                timeout(CONNECT_TIMEOUT, conn.send(&msg_out)).await??;
                conn.set_key_with_mode(
                    key,
                    crate::common::session_nonce_mode(
                        directional,
                        hbb_common::tcp::SessionRole::Viewer,
                    ),
                );
                if direct_id.pairing_required {
                    match timeout(READ_TIMEOUT, conn.next()).await? {
                        Some(res) => {
                            let bytes = res?;
                            let msg_in = Message::parse_from_bytes(&bytes).map_err(|e| {
                                anyhow!(
                                    "Handshake failed: invalid direct handshake acknowledgement: {e}"
                                )
                            })?;
                            let ack_mac = match msg_in.union {
                                Some(message::Union::SignedId(ack))
                                    if is_direct_handshake_ack_ok(&ack.id) =>
                                {
                                    ack.host_ack_mac.to_vec()
                                }
                                Some(message::Union::MessageBox(msgbox))
                                    if msgbox.msgtype == "error" =>
                                {
                                    Self::clear_refused_direct_paired_viewer(
                                        peer_config_id,
                                        use_paired_viewer,
                                    );
                                    bail!("{}", msgbox.text);
                                }
                                _ => {
                                    Self::clear_refused_direct_paired_viewer(
                                        peer_config_id,
                                        use_paired_viewer,
                                    );
                                    bail!("Handshake failed: invalid direct handshake acknowledgement");
                                }
                            };
                            Self::check_host_ack(
                                peer_config_id,
                                direct_id.supports_host_proof,
                                host_ack_key,
                                &crate::common::HostAckBinding {
                                    host_signed_id: &si.id,
                                    host_quic_identity: &si.quic_identity,
                                    viewer_asymmetric_value: &sent_asymmetric_value,
                                    viewer_symmetric_value: &sent_symmetric_value,
                                    viewer_quic_identity: &sent_quic_identity,
                                    handshake_caps,
                                },
                                &ack_mac,
                            )?;
                        }
                        None => {
                            Self::clear_refused_direct_paired_viewer(
                                peer_config_id,
                                use_paired_viewer,
                            );
                            bail!("Handshake failed: missing direct handshake acknowledgement");
                        }
                    }
                }
                if pending_trust.take().is_some() {
                    crate::common::trust_peer_signing_key_after_pairing(
                        &peer_id,
                        peer_config_id,
                        &sign_pk,
                        pin_replacement.as_ref(),
                    )?;
                    trust_was_confirmed = true;
                }
                if pairing_was_proven && initiator_signed_id.is_some() {
                    crate::common::set_confirmed_direct_paired_viewer(peer_config_id, true);
                }
                #[cfg(feature = "quic-transport")]
                if authenticated_peer_allows_quic_pin(
                    signing_key_was_trusted,
                    trust_was_confirmed,
                    pairing_was_proven,
                    crate::common::has_confirmed_direct_paired_viewer(peer_config_id),
                ) {
                    if let Some(certificate) = direct_id.quic_certificate_der.as_deref() {
                        crate::quic_transport::remember_authenticated_peer(
                            &peer_id,
                            sign_pk,
                            certificate,
                        )?;
                        if peer_config_id != peer_id {
                            crate::quic_transport::remember_authenticated_peer(
                                peer_config_id,
                                sign_pk,
                                certificate,
                            )?;
                        }
                    }
                }
                log::info!("Established direct secure connection to {peer} as {peer_id}");
                Ok(sign_pk.to_vec())
            }
            None => {
                bail!("Reset by the peer");
            }
        }
    }

    /// A host that acknowledged a pairing proof with a valid MAC before, and
    /// does not announce that it still can, is refused before the passphrase
    /// is requested.
    fn refuse_host_proof_downgrade(peer_config_id: &str, host_announced: bool) -> ResultType<()> {
        if !host_announced
            && hbb_common::config::pairing_host_auth() != hbb_common::config::PairingHostAuth::Off
            && crate::common::has_host_proof_seen(peer_config_id)
        {
            bail!(
                "Handshake failed: this device proved its pairing knowledge before and no longer does; reset trust for it to connect again"
            );
        }
        Ok(())
    }

    /// Checks the host's acknowledgement of the pairing proof just sent.
    /// `ack_key` is None when no proof was sent (remembered viewer identity).
    fn check_host_ack(
        peer_config_id: &str,
        host_announced: bool,
        ack_key: Option<[u8; 32]>,
        binding: &crate::common::HostAckBinding<'_>,
        mac: &[u8],
    ) -> ResultType<()> {
        let Some(ack_key) = ack_key else {
            return Ok(());
        };
        let mac_present = !mac.is_empty();
        let mac_valid = mac_present && crate::common::verify_host_ack_mac(&ack_key, binding, mac);
        match crate::common::evaluate_host_proof(
            hbb_common::config::pairing_host_auth(),
            host_announced,
            crate::common::has_host_proof_seen(peer_config_id),
            mac_present,
            mac_valid,
        ) {
            crate::common::HostProofDecision::Verified => {
                crate::common::set_host_proof_seen(peer_config_id, true);
                Ok(())
            }
            crate::common::HostProofDecision::AcceptedUnverified(reason) => {
                log::warn!("Pairing accepted without host proof for {peer_config_id}: {reason}");
                Ok(())
            }
            crate::common::HostProofDecision::Rejected(reason) => bail!("{reason}"),
        }
    }

    fn clear_refused_direct_paired_viewer(peer_config_id: &str, used_paired_viewer: bool) {
        if used_paired_viewer {
            log::info!(
                "Clearing remembered direct pairing for {peer_config_id}; host requested pairing again"
            );
            crate::common::set_confirmed_direct_paired_viewer(peer_config_id, false);
        }
    }

    fn clear_refused_rendezvous_paired_viewer(peer_config_id: &str, used_paired_viewer: bool) {
        if used_paired_viewer {
            log::info!(
                "Clearing remembered rendezvous pairing for {peer_config_id}; host requested pairing again"
            );
            crate::common::set_confirmed_rendezvous_paired_viewer(peer_config_id, false);
        }
    }

    async fn connect_secure_direct_with_pairing_retry(
        peer: &str,
        peer_config_id: &str,
        connect_addr: &str,
        interface: impl Interface,
    ) -> ResultType<(Stream, Vec<u8>)> {
        let had_confirmed_pairing =
            crate::common::has_confirmed_direct_paired_viewer(peer_config_id);
        #[cfg(feature = "quic-transport")]
        let had_quic_trust = crate::quic_transport::has_paired_peer(peer_config_id)?;
        let mut input = HandshakeInput {
            can_reopen: true,
            ..Default::default()
        };
        let mut retried_rejected_passphrase = false;
        let mut retried_remembered_pairing = false;
        let mut attempts = 0;
        let (conn, pk) = loop {
            input.reopen_requested = false;
            attempts += 1;
            if attempts > 5 {
                bail!("Handshake failed: authentication retry limit reached");
            }
            #[cfg(feature = "quic-transport")]
            let mut conn = if input.require_authenticated_repair {
                crate::quic_transport::connect_pairing_candidate(peer_config_id, connect_addr)
                    .await?
            } else {
                match Self::connect_direct_transport(peer_config_id, connect_addr).await {
                    Ok(conn) => conn,
                    Err(error)
                        if error
                            .downcast_ref::<crate::quic_transport::QuicIdentityRepairRequired>()
                            .is_some() =>
                    {
                        log::info!("Saved QUIC identity requires authenticated recovery; retaining existing trust until verification");
                        input.require_authenticated_repair = true;
                        crate::quic_transport::connect_pairing_candidate(
                            peer_config_id,
                            connect_addr,
                        )
                        .await?
                    }
                    Err(error) => return Err(error),
                }
            };
            #[cfg(not(feature = "quic-transport"))]
            let mut conn = Self::connect_direct_transport(peer_config_id, connect_addr).await?;
            let result = Self::secure_direct_connection_with_input(
                peer,
                peer_config_id,
                &mut conn,
                interface.clone(),
                &mut input,
            )
            .await;
            match result {
                Ok(pk) => break (conn, pk),
                Err(error) if error.downcast_ref::<ReopenAfterApproval>().is_some() => continue,
                Err(error)
                    if !retried_rejected_passphrase
                        && error.to_string() == "Handshake failed: pairing passphrase rejected" =>
                {
                    retried_rejected_passphrase = true;
                    log::info!(
                        "Pairing proof rejected; requesting the pairing passphrase again once"
                    );
                }
                Err(err) => {
                    if retried_rejected_passphrase
                        && err.to_string() == "Handshake failed: pairing passphrase rejected"
                    {
                        bail!("Handshake failed: pairing passphrase rejected after retry");
                    }
                    let pairing_was_cleared = had_confirmed_pairing
                        && !crate::common::has_confirmed_direct_paired_viewer(peer_config_id);
                    if !pairing_was_cleared || retried_remembered_pairing {
                        return Err(err);
                    }
                    retried_remembered_pairing = true;
                    log::info!(
                        "Remembered direct pairing for {peer_config_id} was refused; retrying with local pairing passphrase"
                    );
                }
            }
        };
        #[cfg(feature = "quic-transport")]
        {
            if had_quic_trust && !conn.is_quic() {
                return Ok((conn, pk));
            }
            Self::promote_confirmed_direct_to_quic(
                peer,
                peer_config_id,
                connect_addr,
                conn,
                pk,
                interface,
                &mut input,
            )
            .await
        }
        #[cfg(not(feature = "quic-transport"))]
        Ok((conn, pk))
    }

    async fn connect_direct_transport(
        peer_config_id: &str,
        connect_addr: &str,
    ) -> ResultType<Stream> {
        #[cfg(feature = "quic-transport")]
        {
            let mode = hbb_common::transport::configuration::NetworkTransportConfig::load()?.mode;
            if mode == hbb_common::transport::configuration::RemoteTransportMode::Tcp {
                return connect_tcp_local(connect_addr, None, CONNECT_TIMEOUT).await;
            }
            let mut quic = Box::pin(crate::quic_transport::connect_pretrusted(
                peer_config_id,
                connect_addr,
            ));
            if mode == hbb_common::transport::configuration::RemoteTransportMode::QuicOnly {
                return quic
                    .await?
                    .ok_or_else(|| anyhow!("QUIC only mode requires a confirmed peer identity"));
            }
            let mut tcp = Box::pin(connect_tcp_local(connect_addr, None, CONNECT_TIMEOUT));
            let deadline = Instant::now() + AUTO_QUIC_RACE_TIMEOUT;
            return tokio::select! {
                quic_result = &mut quic => match quic_result? {
                    Some(stream) => Ok(stream),
                    None => tcp.await,
                },
                tcp_result = &mut tcp => match tcp_result {
                    Ok(stream) => match tokio::time::timeout_at(deadline, &mut quic).await {
                        Ok(Ok(Some(quic))) => Ok(quic),
                        Ok(Ok(None)) => Ok(stream),
                        Ok(Err(error)) => Err(error),
                        Err(_) => {
                            log::info!(
                                "QUIC candidate did not complete within {}ms; using the ready TCP direct path",
                                AUTO_QUIC_RACE_TIMEOUT.as_millis()
                            );
                            Ok(stream)
                        }
                    },
                    Err(tcp_error) => match quic.await? {
                        Some(stream) => Ok(stream),
                        None => Err(tcp_error),
                    },
                },
            };
        }
        #[cfg(not(feature = "quic-transport"))]
        connect_tcp_local(connect_addr, None, CONNECT_TIMEOUT).await
    }

    #[cfg(feature = "quic-transport")]
    async fn promote_confirmed_direct_to_quic(
        peer: &str,
        peer_config_id: &str,
        connect_addr: &str,
        conn: Stream,
        pk: Vec<u8>,
        interface: impl Interface,
        input: &mut HandshakeInput,
    ) -> ResultType<(Stream, Vec<u8>)> {
        if conn.is_quic() {
            return Ok((conn, pk));
        }
        for _ in 0..3 {
            input.reopen_requested = false;
            let promotion = tokio::time::timeout(
                AUTO_QUIC_RACE_TIMEOUT,
                crate::quic_transport::connect_pretrusted(peer_config_id, connect_addr),
            )
            .await;
            let mut quic = match promotion {
                Ok(Ok(Some(stream))) => stream,
                Ok(Ok(None)) => return Ok((conn, pk)),
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    log::info!(
                        "QUIC promotion did not complete within {}ms; keeping the authenticated TCP session",
                        AUTO_QUIC_RACE_TIMEOUT.as_millis()
                    );
                    return Ok((conn, pk));
                }
            };
            let quic_pk = match Self::secure_direct_connection_with_input(
                peer,
                peer_config_id,
                &mut quic,
                interface.clone(),
                input,
            )
            .await
            {
                Ok(pk) => pk,
                Err(error) if error.downcast_ref::<ReopenAfterApproval>().is_some() => continue,
                Err(error) => return Err(error),
            };
            if quic_pk != pk {
                bail!("Handshake failed: QUIC upgrade identity does not match the paired TCP identity");
            }
            log::info!("Promoted the confirmed direct connection to QUIC without a user reconnect");
            return Ok((quic, quic_pk));
        }
        bail!("Handshake failed: QUIC upgrade authentication retry limit reached")
    }

    /// Request a relay connection to the server.
    async fn request_relay(
        peer: &str,
        relay_server: String,
        rendezvous_server: &str,
        secure: bool,
        key: &str,
        token: &str,
        conn_type: ConnType,
    ) -> ResultType<Stream> {
        let mut succeed = false;
        let mut uuid = "".to_owned();
        let mut ipv4 = true;

        for i in 1..=3 {
            // use different socket due to current hbbs implementation requiring different nat address for each attempt
            let mut socket = connect_tcp(rendezvous_server, CONNECT_TIMEOUT)
                .await
                .with_context(|| "Failed to connect to rendezvous server")?;

            if !key.is_empty() && !token.is_empty() {
                // mainly for the security of token
                secure_tcp(&mut socket, key).await?;
            }

            ipv4 = socket.local_addr().is_ipv4();
            let mut msg_out = RendezvousMessage::new();
            uuid = Uuid::new_v4().to_string();
            log::info!(
                "#{} request relay attempt, id: {}, uuid: {}, relay_server: {}, secure: {}",
                i,
                peer,
                uuid,
                relay_server,
                secure,
            );
            msg_out.set_request_relay(RequestRelay {
                id: peer.to_owned(),
                token: token.to_owned(),
                uuid: uuid.clone(),
                relay_server: relay_server.clone(),
                secure,
                ..Default::default()
            });
            socket.send(&msg_out).await?;

            if let Some(msg_in) =
                crate::get_next_nonkeyexchange_msg(&mut socket, Some(CONNECT_TIMEOUT)).await
            {
                if let Some(rendezvous_message::Union::RelayResponse(rs)) = msg_in.union {
                    if !rs.refuse_reason.is_empty() {
                        bail!(rs.refuse_reason);
                    }
                    succeed = true;
                    break;
                }
            }
        }
        if !succeed {
            bail!("Timeout");
        }
        Self::create_relay(peer, uuid, relay_server, key, conn_type, ipv4).await
    }

    /// Create a relay connection to the server.
    async fn create_relay(
        peer: &str,
        uuid: String,
        relay_server: String,
        key: &str,
        conn_type: ConnType,
        ipv4: bool,
    ) -> ResultType<Stream> {
        let mut conn = connect_tcp(
            ipv4_to_ipv6(check_port(relay_server, RELAY_PORT), ipv4),
            CONNECT_TIMEOUT,
        )
        .await
        .with_context(|| "Failed to connect to relay server")?;
        let mut msg_out = RendezvousMessage::new();
        msg_out.set_request_relay(RequestRelay {
            licence_key: key.to_owned(),
            id: peer.to_owned(),
            uuid,
            conn_type: conn_type.into(),
            ..Default::default()
        });
        conn.send(&msg_out).await?;
        Ok(conn)
    }

    #[cfg(all(feature = "flutter", not(target_os = "ios")))]
    pub fn register_clipboard_channel(peer_id: &str, round: u32, text: bool, file: bool) {
        CLIPBOARD_STATE.lock().unwrap().channels.register(
            peer_id,
            round,
            ClipboardChannelPolicy { text, file },
        );
    }

    #[cfg(all(feature = "flutter", not(target_os = "ios")))]
    pub fn update_clipboard_channel(peer_id: &str, round: u32, text: bool, file: bool) {
        CLIPBOARD_STATE.lock().unwrap().channels.update(
            peer_id,
            round,
            ClipboardChannelPolicy { text, file },
        );
    }

    #[cfg(all(feature = "flutter", not(target_os = "ios")))]
    pub fn unregister_clipboard_channel(peer_id: &str, round: u32) {
        CLIPBOARD_STATE
            .lock()
            .unwrap()
            .channels
            .unregister(peer_id, round);
    }

    #[cfg(all(feature = "flutter", not(target_os = "ios")))]
    pub fn clipboard_local_recipients(is_file: bool) -> HashSet<(String, u32)> {
        let kind = if is_file {
            ClipboardPayloadKind::File
        } else {
            ClipboardPayloadKind::Text
        };
        CLIPBOARD_STATE
            .lock()
            .unwrap()
            .channels
            .recipients(kind, ClipboardSnapshotOrigin::Local)
            .into_iter()
            .map(|id| id.into_tuple())
            .collect()
    }

    #[cfg(all(feature = "flutter", not(target_os = "ios")))]
    pub fn clipboard_required(is_file: bool) -> bool {
        let kind = if is_file {
            ClipboardPayloadKind::File
        } else {
            ClipboardPayloadKind::Text
        };
        CLIPBOARD_STATE.lock().unwrap().channels.requires(kind)
    }

    #[cfg(not(target_os = "ios"))]
    fn try_stop_clipboard() {
        {
            let mut state = CLIPBOARD_STATE.lock().unwrap();
            #[cfg(feature = "flutter")]
            if state.channels.has_active() {
                return;
            }
            state.stop_watcher();
            #[cfg(not(target_os = "android"))]
            clipboard_listener::unsubscribe(Self::CLIENT_CLIPBOARD_NAME);
        }
        #[cfg(all(feature = "unix-file-copy-paste", target_os = "linux"))]
        clipboard::platform::unix::fuse::uninit_fuse_context(true);
    }

    // `try_start_clipboard` is called by all session when connection is established. (When handling peer info).
    // This function only create one thread with a loop, the loop is shared by all sessions.
    // After all sessions are end, the loop exists.
    //
    // If clipboard update is detected, the text will be sent to all sessions by `send_clipboard_msg`.
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    fn try_start_clipboard(
        _client_clip_ctx: Option<ClientClipboardContext>,
    ) -> Option<UnboundedReceiver<()>> {
        let mut clipboard_lock = CLIPBOARD_STATE.lock().unwrap();
        if clipboard_lock.watcher_running() {
            return None;
        }

        let (tx_cb_result, rx_cb_result) = mpsc::channel();
        if let Err(e) =
            clipboard_listener::subscribe(Self::CLIENT_CLIPBOARD_NAME.to_owned(), tx_cb_result)
        {
            log::error!("Failed to subscribe clipboard listener: {}", e);
            return None;
        }

        let generation = clipboard_lock.begin_watcher()?;
        let (tx_started, rx_started) = unbounded_channel();

        log::info!("Start client clipboard loop");
        std::thread::spawn(move || {
            let mut handler = ClientClipboardHandler {
                ctx: None,
                #[cfg(not(feature = "flutter"))]
                client_clip_ctx: _client_clip_ctx,
            };

            tx_started.send(()).ok();
            loop {
                if !CLIPBOARD_STATE
                    .lock()
                    .unwrap()
                    .is_current_watcher(generation)
                {
                    break;
                }
                match rx_cb_result.recv_timeout(Duration::from_millis(CLIPBOARD_INTERVAL)) {
                    Ok(CallbackResult::Next) => {
                        handler.check_clipboard();
                    }
                    Ok(CallbackResult::Stop) => {
                        log::debug!("Clipboard listener stopped");
                        break;
                    }
                    Ok(CallbackResult::StopWithError(err)) => {
                        log::error!("Clipboard listener stopped with error: {}", err);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => {
                        log::error!("Clipboard listener disconnected");
                        break;
                    }
                }
            }
            log::info!("Stop client clipboard loop");
            CLIPBOARD_STATE.lock().unwrap().finish_watcher(generation);
        });

        Some(rx_started)
    }

    #[cfg(target_os = "android")]
    fn try_start_clipboard(_p: Option<()>) -> Option<UnboundedReceiver<()>> {
        let mut clipboard_lock = CLIPBOARD_STATE.lock().unwrap();
        if clipboard_lock.watcher_running() {
            return None;
        }
        let generation = clipboard_lock.begin_watcher()?;

        log::info!("Start client clipboard loop");
        std::thread::spawn(move || {
            loop {
                if !CLIPBOARD_STATE
                    .lock()
                    .unwrap()
                    .is_current_watcher(generation)
                {
                    break;
                }
                if !CLIPBOARD_STATE
                    .lock()
                    .unwrap()
                    .channels
                    .requires(ClipboardPayloadKind::Text)
                {
                    std::thread::sleep(Duration::from_millis(CLIPBOARD_INTERVAL));
                    continue;
                }

                if let Some(msg) = crate::clipboard::get_clipboards_msg(true) {
                    crate::flutter::send_clipboard_msg(msg, false);
                }

                std::thread::sleep(Duration::from_millis(CLIPBOARD_INTERVAL));
            }
            log::info!("Stop client clipboard loop");
            CLIPBOARD_STATE.lock().unwrap().finish_watcher(generation);
        });

        None
    }
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
struct ClientClipboardHandler {
    ctx: Option<crate::clipboard::ClipboardContext>,
    #[cfg(not(feature = "flutter"))]
    client_clip_ctx: Option<ClientClipboardContext>,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl ClientClipboardHandler {
    fn is_text_required(&self) -> bool {
        #[cfg(feature = "flutter")]
        {
            CLIPBOARD_STATE
                .lock()
                .unwrap()
                .channels
                .requires(ClipboardPayloadKind::Text)
        }
        #[cfg(not(feature = "flutter"))]
        {
            self.client_clip_ctx
                .as_ref()
                .map(|ctx| ctx.cfg.is_text_clipboard_required())
                .unwrap_or(false)
        }
    }

    #[cfg(feature = "unix-file-copy-paste")]
    fn is_file_required(&self) -> bool {
        #[cfg(feature = "flutter")]
        {
            CLIPBOARD_STATE
                .lock()
                .unwrap()
                .channels
                .requires(ClipboardPayloadKind::File)
        }
        #[cfg(not(feature = "flutter"))]
        {
            self.client_clip_ctx
                .as_ref()
                .map(|ctx| ctx.cfg.is_file_clipboard_required())
                .unwrap_or(false)
        }
    }

    fn check_clipboard(&mut self) {
        if CLIPBOARD_STATE.lock().unwrap().watcher_running() {
            #[cfg(feature = "unix-file-copy-paste")]
            if self.is_file_required() {
                if let Some(urls) =
                    check_clipboard_files(&mut self.ctx, ClipboardSide::Client, false)
                {
                    if !urls.is_empty() {
                        #[cfg(target_os = "macos")]
                        if crate::clipboard::is_file_url_set_by_rustdesk(&urls) {
                            return;
                        }
                        match clipboard::platform::unix::serv_files::sync_files(&urls) {
                            Ok(()) => {
                                let msg = crate::clipboard_file::clip_2_msg(
                                    unix_file_clip::get_format_list(),
                                );
                                self.send_msg(msg, true);
                            }
                            Err(e) => {
                                log::error!("Failed to sync clipboard files: {}", e);
                            }
                        }
                        return;
                    }
                }
            }

            if self.is_text_required() {
                if let Some(msg) = check_clipboard(&mut self.ctx, ClipboardSide::Client, false) {
                    self.send_msg(msg, false);
                }
            }
            self.send_debug_messages();
        }
    }

    #[inline]
    #[cfg(feature = "flutter")]
    fn send_msg(&self, msg: Message, _is_file: bool) {
        crate::flutter::send_clipboard_msg(msg, _is_file);
    }

    #[inline]
    #[cfg(feature = "flutter")]
    fn send_debug_msg(&self, msg: Message) {
        crate::flutter::send_debug_msg(msg);
    }

    #[cfg(not(feature = "flutter"))]
    fn send_msg(&self, msg: Message, _is_file: bool) {
        if let Some(ctx) = &self.client_clip_ctx {
            #[cfg(feature = "unix-file-copy-paste")]
            if _is_file {
                if ctx.is_file_supported {
                    let _ = ctx.tx.send(Data::Message(msg));
                }
                return;
            }

            let pi = ctx.cfg.lc.read().unwrap().peer_info.clone();
            if let Some(pi) = pi.as_ref() {
                if let Some(message::Union::MultiClipboards(multi_clipboards)) = &msg.union {
                    if let Some(msg_out) = crate::clipboard::get_msg_if_not_support_multi_clip(
                        &pi.version,
                        &pi.platform,
                        multi_clipboards,
                    ) {
                        let _ = ctx.tx.send(Data::Message(msg_out));
                        return;
                    }
                }
            }
            let _ = ctx.tx.send(Data::Message(msg));
        }
    }

    #[cfg(not(feature = "flutter"))]
    fn send_debug_msg(&self, msg: Message) {
        if let Some(ctx) = &self.client_clip_ctx {
            let _ = ctx.tx.send(Data::Message(msg));
        }
    }

    fn send_debug_messages(&self) {
        for msg in crate::clipboard::take_clipboard_debug_messages() {
            self.send_debug_msg(msg);
        }
    }
}

/// Audio handler for the [`Client`].
#[derive(Default)]
pub struct AudioHandler {
    audio_decoder: Option<(AudioDecoder, Vec<f32>)>,
    #[cfg(target_os = "linux")]
    simple: Option<psimple::Simple>,
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    audio_buffer: AudioBuffer,
    sample_rate: (u32, u32),
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    audio_stream: Option<Box<dyn StreamTrait>>,
    channels: u16,
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    device_channel: u16,
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    ready: Arc<std::sync::atomic::AtomicBool>,
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    resampler: Option<scrap::pcm::StreamingResampler>,
}

#[cfg(not(any(target_os = "linux", target_os = "ios")))]
struct AudioBuffer(
    pub Arc<std::sync::Mutex<ringbuf::HeapRb<f32>>>,
    usize,
    [usize; 30],
    AudioShrinkGate,
);

/// When an audio buffer last decided whether it may drop data. Each buffer decides on its own,
/// at most every 12 seconds; the first call only starts the clock. The time used to be one
/// `static` for the whole process, so a session that had just decided kept every other session
/// from deciding.
#[cfg(any(test, not(any(target_os = "linux", target_os = "ios"))))]
#[derive(Debug, Default)]
struct AudioShrinkGate {
    last_ms: i64,
}

#[cfg(any(test, not(any(target_os = "linux", target_os = "ios"))))]
impl AudioShrinkGate {
    const INTERVAL_MS: i64 = 12_000;

    fn due(&mut self, now_ms: i64) -> bool {
        if self.last_ms == 0 {
            self.last_ms = now_ms;
            return false;
        }
        if now_ms < self.last_ms.saturating_add(Self::INTERVAL_MS) {
            return false;
        }
        self.last_ms = now_ms;
        true
    }
}

#[cfg(not(any(target_os = "linux", target_os = "ios")))]
impl Default for AudioBuffer {
    fn default() -> Self {
        Self(
            Arc::new(std::sync::Mutex::new(
                ringbuf::HeapRb::<f32>::new(48000 * 2 * AUDIO_BUFFER_MS / 1000), // 48000hz, 2 channel
            )),
            48000 * 2,
            [0; 30],
            AudioShrinkGate::default(),
        )
    }
}

#[cfg(not(any(target_os = "linux", target_os = "ios")))]
impl AudioBuffer {
    pub fn resize(&mut self, sample_rate: usize, channels: usize) {
        let capacity = sample_rate * channels * AUDIO_BUFFER_MS / 1000;
        let old_capacity = self.0.lock().unwrap().capacity();
        if capacity != old_capacity {
            *self.0.lock().unwrap() = ringbuf::HeapRb::<f32>::new(capacity);
            self.1 = sample_rate * channels;
            log::info!("Audio buffer resized from {old_capacity} to {capacity}");
        }
    }

    fn try_shrink(&mut self, having: usize) {
        extern crate chrono;
        use chrono::prelude::*;

        let mut i = (having * 10) / self.1;
        if i > 29 {
            i = 29;
        }
        self.2[i] += 1;

        if !self.3.due(Local::now().timestamp_millis()) {
            return;
        }

        // the safer water mark to drop
        let mut zero = 0;
        // the water mark taking most of time
        let mut max = 0;
        for i in 0..30 {
            if self.2[i] == 0 && zero == i {
                zero += 1;
            }

            if self.2[i] > self.2[max] {
                self.2[max] = 0;
                max = i;
            } else {
                self.2[i] = 0;
            }
        }
        zero = zero * 2 / 3;

        // how many data can be dropped:
        // 1. will not drop if buffered data is less than 600ms
        // 2. choose based on min(zero, max)
        const N: usize = 4;
        self.2[max] = 0;
        if max < 6 {
            return;
        } else if max > zero * N {
            max = zero * N;
        }

        let mut lock = self.0.lock().unwrap();
        let cap = lock.capacity();
        let having = lock.occupied_len();
        let skip = (cap * max / (30 * N) + 1) & (!1);
        if (having > skip * 3) && (skip > 0) {
            lock.skip(skip);
            log::info!("skip {skip}, based {max} {zero}");
        }
    }

    /// append pcm to audio buffer, if buffered data
    /// exceeds AUDIO_BUFFER_MS,  only AUDIO_BUFFER_MS
    /// will be kept.
    fn append_pcm2(&self, buffer: &[f32]) -> usize {
        let mut lock = self.0.lock().unwrap();
        let cap = lock.capacity();
        if buffer.len() > cap {
            lock.push_slice_overwrite(buffer);
            return cap;
        }

        let having = lock.occupied_len() + buffer.len();
        if having > cap {
            lock.skip(having - cap);
        }
        lock.push_slice_overwrite(buffer);
        lock.occupied_len()
    }

    /// append pcm to audio buffer, trying to drop data
    /// when data is too much (per 12 seconds) based
    /// statistics.
    pub fn append_pcm(&mut self, buffer: &[f32]) {
        let having = self.append_pcm2(buffer);
        self.try_shrink(having);
    }
}

/// Largest channel count accepted from a peer's audio format: peers send 1 or
/// 2, and the decoder is created for at most stereo.
const MAX_AUDIO_FORMAT_CHANNELS: u32 = 2;

fn validated_audio_channels(format: &AudioFormat) -> Option<u16> {
    (1..=MAX_AUDIO_FORMAT_CHANNELS)
        .contains(&format.channels)
        .then_some(format.channels as u16)
}

/// Interleaved samples (about 20 ms) queued before playback resumes after
/// the device ran dry.
#[cfg(any(test, not(any(target_os = "linux", target_os = "ios"))))]
fn playback_prebuffer_samples(sample_rate: u32, channels: u16) -> usize {
    const PLAYBACK_PREBUFFER_MS: usize = 20;
    sample_rate as usize * PLAYBACK_PREBUFFER_MS / 1000 * usize::from(channels.max(1))
}

/// Jitter gate for the playback callback: after an underrun it waits until
/// enough audio is queued before resuming instead of stalling the callback.
#[cfg(any(test, not(any(target_os = "linux", target_os = "ios"))))]
struct PlaybackGate {
    prebuffer: usize,
    primed: bool,
}

#[cfg(any(test, not(any(target_os = "linux", target_os = "ios"))))]
impl PlaybackGate {
    fn new(prebuffer: usize) -> Self {
        Self {
            prebuffer,
            primed: false,
        }
    }

    /// Number of queued samples to play for a callback requesting `requested`.
    fn samples_to_play(&mut self, queued: usize, requested: usize) -> usize {
        if !self.primed {
            if queued < self.prebuffer.max(requested) {
                return 0;
            }
            self.primed = true;
        }
        if queued < requested {
            self.primed = false;
        }
        queued.min(requested)
    }
}

/// PulseAudio playback target length: about 60 ms of f32 audio frames.
#[cfg(any(test, target_os = "linux"))]
fn pulse_target_length_bytes(sample_rate: u32, channels: u32) -> u32 {
    const TARGET_MS: u64 = 60;
    let frames = u64::from(sample_rate) * TARGET_MS / 1000;
    let bytes = frames * u64::from(channels.max(1)) * std::mem::size_of::<f32>() as u64;
    u32::try_from(bytes).unwrap_or(u32::MAX)
}

impl AudioHandler {
    #[cfg(target_os = "linux")]
    fn start_audio(&mut self, format0: AudioFormat) -> ResultType<()> {
        use psimple::Simple;
        use pulse::def::BufferAttr;
        use pulse::sample::{Format, Spec};
        use pulse::stream::Direction;

        let spec = Spec {
            format: Format::F32le,
            channels: format0.channels as _,
            rate: format0.sample_rate as _,
        };
        if !spec.is_valid() {
            bail!("Invalid audio format");
        }
        // The server default target length is about two seconds and blocking
        // writes would let latency grow up to it; keep it short instead.
        let buffer_attr = BufferAttr {
            maxlength: u32::MAX,
            tlength: pulse_target_length_bytes(format0.sample_rate, format0.channels),
            prebuf: u32::MAX,
            minreq: u32::MAX,
            fragsize: u32::MAX,
        };

        self.simple = Some(Simple::new(
            None,                   // Use the default server
            &crate::get_app_name(), // Our application’s name
            Direction::Playback,    // We want a playback stream
            None,                   // Use the default device
            "playback",             // Description of our stream
            &spec,                  // Our sample format
            None,                   // Use default channel map
            Some(&buffer_attr),     // Bounded playback latency
        )?);
        self.sample_rate = (format0.sample_rate, format0.sample_rate);
        Ok(())
    }

    /// Start the audio playback.
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    fn start_audio(&mut self, format0: AudioFormat) -> ResultType<()> {
        let device = AUDIO_HOST
            .default_output_device()
            .with_context(|| "Failed to get default output device")?;
        log::info!(
            "Using default output device: \"{}\"",
            device.name().unwrap_or("".to_owned())
        );
        let config = device.default_output_config().map_err(|e| anyhow!(e))?;
        let sample_format = config.sample_format();
        log::info!("Default output format: {:?}", config);
        log::info!("Remote input format: {:?}", format0);
        #[allow(unused_mut)]
        let mut config: StreamConfig = config.into();
        #[cfg(not(target_os = "ios"))]
        {
            // this makes ios audio output not work
            config.buffer_size = cpal::BufferSize::Fixed(64);
        }

        self.sample_rate = (format0.sample_rate, config.sample_rate.0);
        self.resampler = (format0.sample_rate != config.sample_rate.0).then(|| {
            scrap::pcm::StreamingResampler::new(
                format0.sample_rate,
                config.sample_rate.0,
                format0.channels as _,
            )
        });
        let mut build_output_stream = |config: StreamConfig| match sample_format {
            cpal::SampleFormat::I8 => self.build_output_stream::<i8>(&config, &device),
            cpal::SampleFormat::I16 => self.build_output_stream::<i16>(&config, &device),
            cpal::SampleFormat::I32 => self.build_output_stream::<i32>(&config, &device),
            cpal::SampleFormat::I64 => self.build_output_stream::<i64>(&config, &device),
            cpal::SampleFormat::U8 => self.build_output_stream::<u8>(&config, &device),
            cpal::SampleFormat::U16 => self.build_output_stream::<u16>(&config, &device),
            cpal::SampleFormat::U32 => self.build_output_stream::<u32>(&config, &device),
            cpal::SampleFormat::U64 => self.build_output_stream::<u64>(&config, &device),
            cpal::SampleFormat::F32 => self.build_output_stream::<f32>(&config, &device),
            cpal::SampleFormat::F64 => self.build_output_stream::<f64>(&config, &device),
            f => bail!("unsupported audio format: {:?}", f),
        };
        if config.channels > format0.channels as _ {
            let no_rechannel_config = StreamConfig {
                channels: format0.channels as _,
                ..config.clone()
            };
            if let Err(_) = build_output_stream(no_rechannel_config) {
                build_output_stream(config)?;
            }
        } else {
            build_output_stream(config)?;
        }

        Ok(())
    }

    #[cfg(target_os = "ios")]
    fn start_audio(&mut self, _format0: AudioFormat) -> ResultType<()> {
        Ok(())
    }

    /// Handle audio format and create an audio decoder.
    pub fn handle_format(&mut self, f: AudioFormat) {
        // The channel count comes from the peer and sizes the decode buffer.
        let Some(channels) = validated_audio_channels(&f) else {
            log::warn!("ignored audio format with {} channels", f.channels);
            return;
        };
        match AudioDecoder::new(f.sample_rate, if channels > 1 { Stereo } else { Mono }) {
            Ok(d) => {
                let buffer = vec![0.; f.sample_rate as usize * usize::from(channels)];
                self.audio_decoder = Some((d, buffer));
                self.channels = channels;
                allow_err!(self.start_audio(f));
            }
            Err(err) => {
                log::error!("Failed to create audio decoder: {}", err);
            }
        }
    }

    /// Handle audio frame and play it.
    #[inline]
    pub fn handle_frame(&mut self, frame: AudioFrame) {
        #[cfg(not(any(target_os = "linux", target_os = "ios")))]
        if self.audio_stream.is_none()
            || !self.ready.load(std::sync::atomic::Ordering::Relaxed)
        {
            return;
        }
        #[cfg(target_os = "linux")]
        if self.simple.is_none() {
            log::debug!("PulseAudio simple binding does not exists");
            return;
        }
        self.audio_decoder.as_mut().map(|(d, buffer)| {
            if let Ok(n) = d.decode_float(&frame.data, buffer, false) {
                let channels = self.channels;
                let n = n * (channels as usize);
                #[cfg(not(any(target_os = "linux", target_os = "ios")))]
                {
                    let sample_rate = self.sample_rate.1;
                    let mut buffer = match self.resampler.as_mut() {
                        Some(resampler) => {
                            let mut resampled = Vec::with_capacity(n + n / 4);
                            resampler.process(&buffer[0..n], &mut resampled);
                            resampled
                        }
                        None => buffer[0..n].to_owned(),
                    };
                    if self.channels != self.device_channel {
                        buffer = crate::audio_rechannel(
                            buffer,
                            sample_rate,
                            sample_rate,
                            self.channels,
                            self.device_channel,
                        );
                    }
                    self.audio_buffer.append_pcm(&buffer);
                }
                #[cfg(target_os = "linux")]
                {
                    let data_u8 =
                        unsafe { std::slice::from_raw_parts::<u8>(buffer.as_ptr() as _, n * 4) };
                    self.simple.as_mut().map(|x| x.write(data_u8));
                }
            }
        });
    }

    /// Build audio output stream for current device.
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    fn build_output_stream<T: cpal::Sample + cpal::SizedSample + cpal::FromSample<f32>>(
        &mut self,
        config: &StreamConfig,
        device: &Device,
    ) -> ResultType<()> {
        self.device_channel = config.channels;
        let err_fn = move |err| {
            // too many errors, will improve later
            log::trace!("an error occurred on stream: {}", err);
        };
        self.audio_buffer
            .resize(config.sample_rate.0 as _, config.channels as _);
        let audio_buffer = self.audio_buffer.0.clone();
        let ready = self.ready.clone();
        let timeout = None;
        let mut gate = PlaybackGate::new(playback_prebuffer_samples(
            config.sample_rate.0,
            config.channels,
        ));
        let mut elems: Vec<f32> = Vec::new();
        let stream = device.build_output_stream(
            config,
            move |data: &mut [T], _info: &cpal::OutputCallbackInfo| {
                ready.store(true, std::sync::atomic::Ordering::Relaxed);
                // Never block the realtime callback waiting for network audio:
                // play what is queued and re-prime after running dry.
                let mut lock = audio_buffer.lock().unwrap();
                let n = gate.samples_to_play(lock.occupied_len(), data.len());
                if elems.len() < n {
                    elems.resize(n, 0.0);
                }
                if n > 0 {
                    lock.pop_slice(&mut elems[..n]);
                }
                drop(lock);

                let mut input = elems[..n].iter();
                for sample in data.iter_mut() {
                    *sample = match input.next() {
                        Some(x) => T::from_sample(*x),
                        _ => T::from_sample(0.),
                    };
                }
            },
            err_fn,
            timeout,
        )?;
        stream.play()?;
        self.audio_stream = Some(Box::new(stream));
        Ok(())
    }
}

/// Video handler for the [`Client`].
pub struct VideoHandler {
    decoder: Decoder,
    resource_mode: ResourceMode,
    decoder_dimensions: Option<(usize, usize)>,
    pub rgb: ImageRgb,
    pub texture: ImageTexture,
    recorder: Arc<Mutex<Option<Recorder>>>,
    record: bool,
    _display: usize, // useful for debug
    recovery: decoder_recovery::DecoderRecovery,
    decoder_fallback: usize,
    decoder_preference: scrap::codec::DecoderPreference,
    decode_wait_counter: usize,
    first_frame: bool,
    stream_id: u64,
    last_frame_id: u64,
    /// The renderer did not take this display's textures (`texture_fallback`): decode
    /// through RAM for as long as this handler lives.
    texture_render_failed: bool,
}

impl VideoHandler {
    #[cfg(feature = "flutter")]
    pub fn get_adapter_luid() -> Option<i64> {
        crate::flutter::get_adapter_luid()
    }

    #[cfg(not(feature = "flutter"))]
    pub fn get_adapter_luid() -> Option<i64> {
        None
    }

    /// Create a new video handler.
    pub fn new(
        format: CodecFormat,
        _display: usize,
        decoder_dimensions: Option<(usize, usize)>,
    ) -> Self {
        Self::new_with_preference(
            format,
            _display,
            decoder_dimensions,
            scrap::codec::DecoderPreference::Auto,
        )
    }

    fn new_with_preference(
        format: CodecFormat,
        _display: usize,
        decoder_dimensions: Option<(usize, usize)>,
        decoder_preference: scrap::codec::DecoderPreference,
    ) -> Self {
        Self::new_with_preference_and_resource_mode(
            format,
            _display,
            decoder_dimensions,
            decoder_preference,
            ResourceMode::Normal,
        )
    }

    fn new_with_preference_and_resource_mode(
        format: CodecFormat,
        _display: usize,
        decoder_dimensions: Option<(usize, usize)>,
        decoder_preference: scrap::codec::DecoderPreference,
        resource_mode: ResourceMode,
    ) -> Self {
        let luid = Self::get_adapter_luid();
        log::info!(
            "new video handler for display #{_display}, format: {format:?}, luid: {luid:?}, resource_mode: {resource_mode:?}"
        );
        let rgba_format =
            if cfg!(feature = "flutter") && (cfg!(windows) || cfg!(target_os = "linux")) {
                ImageFormat::ABGR
            } else {
                ImageFormat::ARGB
            };
        VideoHandler {
            decoder: Decoder::new_with_resource_mode(
                format,
                luid,
                decoder_dimensions,
                _display,
                0,
                decoder_preference,
                resource_mode,
            ),
            resource_mode,
            decoder_preference,
            decoder_dimensions,
            rgb: ImageRgb::new(rgba_format, crate::get_dst_align_rgba()),
            texture: Default::default(),
            recorder: Default::default(),
            record: false,
            _display,
            recovery: Default::default(),
            decoder_fallback: 0,
            decode_wait_counter: 0,
            first_frame: true,
            stream_id: 0,
            last_frame_id: 0,
            texture_render_failed: false,
        }
    }

    /// Android: asks the hardware decoder for a frame that was not ready when the last
    /// packet was handed in.
    #[cfg(all(target_os = "android", feature = "mediacodec"))]
    fn drain_pending_output(&mut self, pixelbuffer: &mut bool) -> ResultType<DecodeOutcome> {
        self.decoder
            .drain_media_codec(&mut self.rgb, &mut self.texture, pixelbuffer)
    }

    /// From now on this display is decoded through RAM: the decoder is created again
    /// without the adapter that texture decoding needs.
    fn give_up_texture_decoding(&mut self) {
        self.texture_render_failed = true;
        self.reset(None, None);
    }

    pub fn decoder_backend(&self) -> &'static str {
        self.decoder.backend()
    }

    fn set_resource_mode(&mut self, resource_mode: ResourceMode) {
        if self.resource_mode != resource_mode {
            self.resource_mode = resource_mode;
        }
    }

    fn recover_decoder_if_due(&mut self, now: std::time::Instant) -> Option<usize> {
        if self.recovery.take_refresh_request() {
            // The backend was replaced in place; only a reference frame is
            // needed, so attempt 0 keeps the current decoder.
            return Some(0);
        }
        let attempt = self.recovery.take_due(now)?;
        if attempt > 1 {
            self.decoder_fallback = self.decoder_fallback.saturating_add(1);
        }
        self.reset(None, None);
        Some(attempt)
    }

    /// Handle a new video frame.
    #[inline]
    pub fn handle_frame(
        &mut self,
        vf: VideoFrame,
        pixelbuffer: &mut bool,
        chroma: &mut Option<Chroma>,
    ) -> ResultType<DecodeOutcome> {
        let format = CodecFormat::from(&vf);
        let stream_id = vf.stream_id;
        let frame_id = vf.frame_id;
        let capture_time_ms = vf.capture_time_ms;
        if !decoder_recovery::frame_is_current(
            self.stream_id,
            self.last_frame_id,
            stream_id,
            frame_id,
        ) {
            return Ok(DecodeOutcome::OutputPending);
        }
        let stream_changed = stream_id != 0 && self.stream_id != 0 && stream_id != self.stream_id;
        if format != self.decoder.format() || stream_changed {
            self.reset(Some(format), None);
        }
        self.stream_id = stream_id;
        self.last_frame_id = frame_id;
        let has_keyframe =
            scrap::codec::video_frame_payload_stats(&vf).is_some_and(|(_, _, keyframe)| keyframe);
        if !self.recovery.accepts_frame(frame_id != 0, has_keyframe) {
            return Ok(DecodeOutcome::OutputPending);
        }
        match &vf.union {
            Some(frame) => {
                let res = self.decoder.handle_video_frame(
                    frame,
                    frame_id,
                    capture_time_ms,
                    &mut self.rgb,
                    &mut self.texture,
                    pixelbuffer,
                    chroma,
                );
                match &res {
                    Ok(DecodeOutcome::FrameReady {
                        frame_id: decoded_frame_id,
                    }) => {
                        let decoded_frame_id = decoded_frame_id.unwrap_or(frame_id);
                        if self.first_frame {
                            log::info!(
                                "diag first video frame decoded: display={}, stream_id={}, frame_id={}, capture_ms={}, format={:?}, pixelbuffer={}, chroma={:?}, rgb={}x{}, texture={}x{}, decoder_valid={}",
                                self._display,
                                stream_id,
                                decoded_frame_id,
                                capture_time_ms,
                                self.decoder.format(),
                                *pixelbuffer,
                                chroma,
                                self.rgb.w,
                                self.rgb.h,
                                self.texture.w,
                                self.texture.h,
                                self.decoder.valid()
                            );
                        }
                        self.recovery.succeeded();
                        self.decode_wait_counter = 0;
                        self.first_frame = false;
                    }
                    Ok(DecodeOutcome::NeedsKeyframe) => {
                        log::warn!(
                            "video decoder backend switched mid-stream; requesting a keyframe: display={}, format={:?}, backend={}",
                            self._display,
                            self.decoder.format(),
                            self.decoder.backend()
                        );
                        self.recovery.backend_switched(std::time::Instant::now());
                    }
                    Ok(DecodeOutcome::OutputPending | DecodeOutcome::InputBackpressure) => {
                        self.recovery.pending(std::time::Instant::now());
                        self.decode_wait_counter = self.decode_wait_counter.saturating_add(1);
                        if self.first_frame
                            && (self.decode_wait_counter == 1
                                || self.decode_wait_counter == 10
                                || self.decode_wait_counter % 30 == 0)
                        {
                            log::warn!(
                                "diag video decoder is waiting for output: display={}, stream_id={}, frame_id={}, format={:?}, backend={}, decoder_valid={}, attempt={}, state={:?}",
                                self._display,
                                stream_id,
                                frame_id,
                                self.decoder.format(),
                                self.decoder.backend(),
                                self.decoder.valid(),
                                self.decode_wait_counter,
                                res.as_ref().ok()
                            );
                        }
                    }
                    Err(error) => {
                        if self.first_frame {
                            log::error!(
                                "diag first video frame decode failed: display={}, format={:?}, pixelbuffer={}, chroma={:?}, decoder_valid={}, err={error:?}",
                                self._display,
                                self.decoder.format(),
                                *pixelbuffer,
                                chroma,
                                self.decoder.valid()
                            );
                        }
                        self.recovery.failed(std::time::Instant::now());
                    }
                }
                if self.record {
                    self.recorder.lock().unwrap().as_mut().map(|r| {
                        let (w, h) = if *pixelbuffer {
                            (self.rgb.w, self.rgb.h)
                        } else {
                            (self.texture.w, self.texture.h)
                        };
                        r.write_frame(frame, w, h).ok();
                    });
                }
                res
            }
            _ => Ok(DecodeOutcome::OutputPending),
        }
    }

    /// Reset the decoder, change format if it is Some
    pub fn reset(
        &mut self,
        format: Option<CodecFormat>,
        decoder_dimensions: Option<(usize, usize)>,
    ) {
        log::info!(
            "reset video handler for display #{}, format: {format:?}",
            self._display
        );
        #[cfg(target_os = "macos")]
        self.rgb.set_align(crate::get_dst_align_rgba());
        let luid = if self.texture_render_failed {
            None
        } else {
            Self::get_adapter_luid()
        };
        let format = format.unwrap_or(self.decoder.format());
        if format != self.decoder.format() {
            self.recovery = Default::default();
            self.decoder_fallback = 0;
        }
        if decoder_dimensions.is_some() {
            self.decoder_dimensions = decoder_dimensions;
        }
        self.decoder.release();
        self.decoder = Decoder::new_with_resource_mode(
            format,
            luid,
            self.decoder_dimensions,
            self._display,
            self.decoder_fallback,
            self.decoder_preference,
            self.resource_mode,
        );
        self.decode_wait_counter = 0;
        self.first_frame = true;
        // Retain the input watermark across local resets: queued old frames
        // must not replace the new stream or reseed a freshly reset decoder.
    }

    /// Start or stop screen record.
    pub fn record_screen(&mut self, start: bool, id: String, display_idx: usize, camera: bool) {
        self.record = false;
        if start {
            self.recorder = Recorder::new(RecorderContext {
                server: false,
                id,
                dir: crate::ui_interface::video_save_directory(false),
                display_idx,
                camera,
                tx: None,
            })
            .map_or(Default::default(), |r| Arc::new(Mutex::new(Some(r))));
        } else {
            self.recorder = Default::default();
        }

        self.record = start;
    }
}

// The source of sent password
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum PasswordSource {
    PersonalAb(Vec<u8>),
    SharedAb(String),
    Undefined,
}

impl Default for PasswordSource {
    fn default() -> Self {
        PasswordSource::Undefined
    }
}

impl PasswordSource {
    // Whether the password is personal ab password
    pub fn is_personal_ab(&self, password: &[u8]) -> bool {
        if password.is_empty() {
            return false;
        }
        match self {
            PasswordSource::PersonalAb(p) => p == password,
            _ => false,
        }
    }

    // Whether the password is shared ab password
    pub fn is_shared_ab(&self, password: &[u8], hash: &Hash) -> bool {
        if password.is_empty() {
            return false;
        }
        match self {
            PasswordSource::SharedAb(p) => Self::equal(p, password, hash),
            _ => false,
        }
    }

    //  Whether the password equals to the connected password
    fn equal(password: &str, connected_password: &[u8], hash: &Hash) -> bool {
        let mut hasher = Sha256::new();
        hasher.update(password);
        hasher.update(&hash.salt);
        let res = hasher.finalize();
        connected_password[..] == res[..]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ConnToken {
    password: Vec<u8>,
    password_source: PasswordSource,
    session_id: u64,
}

/// Login config handler for [`Client`].
#[derive(Default)]
pub struct LoginConfigHandler {
    id: String,
    pub conn_type: ConnType,
    pub is_terminal_admin: bool,
    hash: Hash,
    password: Vec<u8>, // remember password for reconnect
    pub remember: bool,
    config: PeerConfig,
    pub port_forward: (String, i32),
    pub version: i64,
    features: Option<Features>,
    pub session_id: u64, // used for local <-> server communication
    pub supported_encoding: SupportedEncoding,
    pub restarting_remote_device: bool,
    pub force_relay: bool,
    pub direct: Option<bool>,
    pub received: bool,
    switch_uuid: Option<String>,
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    switch_back_allowed: bool,
    pub save_ab_password_to_recent: bool, // true: connected with ab password
    pub other_server: Option<(String, String, String)>,
    pub custom_fps: Arc<Mutex<Option<usize>>>,
    pub last_auto_fps: Option<usize>,
    pub adapter_luid: Option<i64>,
    pub selected_windows_session_id: Option<u32>,
    pub peer_info: Option<PeerInfo>,
    password_source: PasswordSource, // where the sent password comes from
    shared_password: Option<String>, // Store the shared password
    pub enable_trusted_devices: bool,
    pub record_state: bool,
    pub record_permission: bool,
}

impl Deref for LoginConfigHandler {
    type Target = PeerConfig;

    fn deref(&self) -> &Self::Target {
        &self.config
    }
}

impl LoginConfigHandler {
    /// Resolve the persisted policy for this peer.
    ///
    /// Viewer policy has two layers: a per-peer override and the live GUI
    /// option projection. The latter is intentionally read through
    /// `ui_interface::get_option`, because the GUI process can update its
    /// projection without refreshing this peer's cached `PeerConfig`.
    pub fn resource_mode(&self, remote: bool) -> ResourceMode {
        use hbb_common::resource_policy::{OPTION_REMOTE_RESOURCE_MODE, OPTION_VIEWER_RESOURCE_MODE};

        let key = if remote {
            OPTION_REMOTE_RESOURCE_MODE
        } else {
            OPTION_VIEWER_RESOURCE_MODE
        };
        let peer_value = self.get_option(key);
        if remote || !peer_value.is_empty() {
            ResourceMode::from_config(&peer_value)
        } else {
            ResourceMode::from_config(&crate::ui_interface::get_option(key))
        }
    }

    pub fn requested_host_resource_mode(&self) -> ResourceMode {
        self.resource_mode(true)
    }

    pub fn capture_backend_from_value(value: &str) -> CaptureBackend {
        match value.to_ascii_lowercase().as_str() {
            "dxgi" => CaptureBackend::CaptureBackendDxgi,
            "wgc" => CaptureBackend::CaptureBackendWgc,
            "winmag" => CaptureBackend::CaptureBackendWinMag,
            "gdi" => CaptureBackend::CaptureBackendGdi,
            "auto" | "" => CaptureBackend::CaptureBackendAuto,
            _ => CaptureBackend::CaptureBackendAuto,
        }
    }

    /// Initialize the login config handler.
    ///
    /// # Arguments
    ///
    /// * `id` - id of peer
    /// * `conn_type` - Connection type enum.
    pub fn initialize(
        &mut self,
        id: String,
        conn_type: ConnType,
        switch_uuid: Option<String>,
        mut force_relay: bool,
        adapter_luid: Option<i64>,
        shared_password: Option<String>,
        conn_token: Option<String>,
    ) {
        let mut id = id;
        self.other_server = None;
        if id.contains("@") {
            let mut v = id.split("@");
            let raw_id: &str = v.next().unwrap_or_default();
            let mut server_key = v.next().unwrap_or_default().split('?');
            let server = server_key.next().unwrap_or_default();
            let args = server_key.next().unwrap_or_default();
            let key = if server == PUBLIC_SERVER {
                Config::get_bootstrap_key()
            } else {
                let mut args_map: HashMap<String, &str> = HashMap::new();
                for arg in args.split('&') {
                    if let Some(kv) = arg.find('=') {
                        let k = arg[0..kv].to_lowercase();
                        let v = &arg[kv + 1..];
                        args_map.insert(k, v);
                    }
                }
                let key = args_map.remove("key").unwrap_or_default();
                key.to_owned()
            };

            // here we can check <id>/r@server
            let real_id = crate::ui_interface::handle_relay_id(raw_id).to_string();
            if real_id != raw_id {
                force_relay = true;
            }
            self.other_server = Some((real_id.clone(), server.to_owned(), key));
            id = format!("{real_id}@{server}");
        } else {
            let real_id = crate::ui_interface::handle_relay_id(&id);
            if real_id != id {
                force_relay = true;
                id = real_id.to_owned();
            }
        }

        self.id = id;
        self.conn_type = conn_type;
        let config = self.load_config();
        self.remember = !config.password.is_empty();
        self.config = config;

        let conn_token = conn_token
            .map(|x| serde_json::from_str::<ConnToken>(&x).ok())
            .flatten();
        let mut sid = 0;
        if let Some(token) = conn_token {
            sid = token.session_id;
            self.password = token.password; // use as last password
            self.password_source = token.password_source;
        }
        if sid == 0 {
            sid = rand::random();
            if sid == 0 {
                // you won the lottery
                sid = 1;
            }
        }
        self.session_id = sid;
        self.supported_encoding = Default::default();
        self.restarting_remote_device = false;
        self.force_relay =
            config::option2bool("force-always-relay", &self.get_option("force-always-relay"))
                || force_relay
                || use_ws()
                || Config::is_proxy();
        if let Some((real_id, server, key)) = &self.other_server {
            let other_server_key = self.get_option("other-server-key");
            if !other_server_key.is_empty() && key.is_empty() {
                self.other_server = Some((real_id.to_owned(), server.to_owned(), other_server_key));
            }
        }

        self.direct = None;
        self.received = false;
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        {
            self.switch_back_allowed = false;
        }
        self.switch_uuid = switch_uuid;
        self.adapter_luid = adapter_luid;
        self.selected_windows_session_id = None;
        self.shared_password = shared_password;
        self.record_state = false;
        self.record_permission = true;

        // `std::env::remove_var("IS_TERMINAL_ADMIN");` is called in `session_add_sync()` - `flutter_ffi.rs`.
        let is_terminal_admin = conn_type == ConnType::TERMINAL
            && std::env::var("IS_TERMINAL_ADMIN").map_or(false, |v| v == "Y");
        self.is_terminal_admin = is_terminal_admin;
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn allow_switch_back_once(&mut self) {
        self.switch_back_allowed = true;
    }

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    pub fn consume_switch_back_permission(&mut self) -> bool {
        if self.switch_back_allowed {
            self.switch_back_allowed = false;
            true
        } else {
            false
        }
    }

    /// Check if the client should auto login.
    /// Return password if the client should auto login, otherwise return empty string.
    pub fn should_auto_login(&self) -> String {
        let l = self.lock_after_session_end.v;
        let a = !self.get_option("auto-login").is_empty();
        let p = self.get_option("os-password");
        if !p.is_empty() && l && a {
            p
        } else {
            "".to_owned()
        }
    }

    /// Load [`PeerConfig`].
    pub fn load_config(&self) -> PeerConfig {
        debug_assert!(self.id.len() > 0);
        PeerConfig::load(&self.id)
    }

    /// Save a [`PeerConfig`] into the handler.
    ///
    /// # Arguments
    ///
    /// * `config` - [`PeerConfig`] to save.
    pub fn save_config(&mut self, config: PeerConfig) {
        config.store(&self.id);
        self.config = config;
    }

    /// Set an option for handler's [`PeerConfig`].
    ///
    /// # Arguments
    ///
    /// * `k` - key of option
    /// * `v` - value of option
    pub fn set_option(&mut self, k: String, v: String) {
        let mut config = self.load_config();
        if v == self.get_option(&k) {
            return;
        }
        config.options.insert(k, v);
        self.save_config(config);
    }

    //to-do: too many dup code below.

    /// Save view style to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The view style to be saved.
    pub fn save_view_style(&mut self, value: String) {
        let mut config = self.load_config();
        config.view_style = value;
        self.save_config(config);
    }

    /// Save keyboard mode to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The view style to be saved.
    pub fn save_keyboard_mode(&mut self, value: String) {
        let mut config = self.load_config();
        config.keyboard_mode = value;
        self.save_config(config);
    }

    /// Save reverse mouse wheel ("", "Y") to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The reverse mouse wheel ("", "Y").
    pub fn save_reverse_mouse_wheel(&mut self, value: String) {
        let mut config = self.load_config();
        config.reverse_mouse_wheel = value;
        self.save_config(config);
    }

    /// Save "displays_as_individual_windows" ("", "Y") to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The "displays_as_individual_windows" value ("", "Y").
    pub fn save_displays_as_individual_windows(&mut self, value: String) {
        let mut config = self.load_config();
        config.displays_as_individual_windows = value;
        self.save_config(config);
    }

    /// Save "use_all_my_displays_for_the_remote_session" ("", "Y") to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The "use_all_my_displays_for_the_remote_session" value ("", "Y").
    pub fn save_use_all_my_displays_for_the_remote_session(&mut self, value: String) {
        let mut config = self.load_config();
        config.use_all_my_displays_for_the_remote_session = value;
        self.save_config(config);
    }

    /// Save scroll style to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The scroll style to be saved.
    pub fn save_scroll_style(&mut self, value: String) {
        let mut config = self.load_config();
        config.scroll_style = value;
        self.save_config(config);
    }

    /// Save edge scroll edge thickness to the current config.
    ///
    /// # Arguments
    ///
    /// * `value` - The edge thickness to be saved.
    pub fn save_edge_scroll_edge_thickness(&mut self, value: i32) {
        let mut config = self.load_config();
        config.edge_scroll_edge_thickness = value;
        self.save_config(config);
    }

    /// Set a ui config of flutter for handler's [`PeerConfig`].
    ///
    /// # Arguments
    ///
    /// * `k` - key of option
    /// * `v` - value of option
    pub fn save_ui_flutter(&mut self, k: String, v: String) {
        let mut config = self.load_config();
        if v.is_empty() {
            config.ui_flutter.remove(&k);
        } else {
            config.ui_flutter.insert(k, v);
        }
        self.save_config(config);
    }

    pub fn set_direct_failure(&mut self, value: i32) {
        let mut config = self.load_config();
        config.direct_failures = value;
        self.save_config(config);
    }

    /// Get a ui config of flutter for handler's [`PeerConfig`].
    /// Return String if the option is found, otherwise return "".
    ///
    /// # Arguments
    ///
    /// * `k` - key of option
    pub fn get_ui_flutter(&self, k: &str) -> String {
        if let Some(v) = self.config.ui_flutter.get(k) {
            v.clone()
        } else {
            "".to_owned()
        }
    }

    /// Toggle an option in the handler.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the option to toggle.
    ///
    // It's Ok to check the option empty in this function.
    // `toggle_option()` is only called in a session.
    // Custom client advanced settings will not effect this function.
    pub fn toggle_option(&mut self, name: String) -> Option<Message> {
        let mut option = OptionMessage::default();
        let mut config = self.load_config();
        if let Some(direction) = name.strip_prefix(CLIPBOARD_DIRECTION_TOGGLE_PREFIX) {
            {
                let direction =
                    crate::clipboard_policy::ClipboardDirectionPolicy::from_option_value(direction);
                config.options.insert(
                    keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION.to_owned(),
                    direction.as_option_value().to_owned(),
                );
                let disable_clipboard =
                    !direction.allows_local_to_remote() && !direction.allows_remote_to_local();
                let disable_changed = config.disable_clipboard.v != disable_clipboard;
                config.disable_clipboard.v = disable_clipboard;
                if disable_changed {
                    option.disable_clipboard = (if disable_clipboard {
                        BoolOption::Yes
                    } else {
                        BoolOption::No
                    })
                    .into();
                } else {
                    self.save_config(config);
                    return None;
                }
            }
        } else if name == "show-remote-cursor" {
            config.show_remote_cursor.v = !config.show_remote_cursor.v;
            option.show_remote_cursor = (if config.show_remote_cursor.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "follow-remote-cursor" {
            config.follow_remote_cursor.v = !config.follow_remote_cursor.v;
            option.follow_remote_cursor = (if config.follow_remote_cursor.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "follow-remote-window" {
            config.follow_remote_window.v = !config.follow_remote_window.v;
            option.follow_remote_window = (if config.follow_remote_window.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "disable-audio" {
            config.disable_audio.v = !config.disable_audio.v;
            // Switching the session's sound on does not bring it back in a Text profile that
            // runs without it.
            let profile_mutes =
                self.supported_encoding.text_mode && self.text_profile_wants_no_sound();
            option.disable_audio = bool_option(config.disable_audio.v || profile_mutes);
        } else if name == "disable-clipboard" {
            config.disable_clipboard.v = !config.disable_clipboard.v;
            option.disable_clipboard = (if config.disable_clipboard.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "lock-after-session-end" {
            config.lock_after_session_end.v = !config.lock_after_session_end.v;
            option.lock_after_session_end = (if config.lock_after_session_end.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == keys::OPTION_TERMINAL_PERSISTENT {
            config.terminal_persistent.v = !config.terminal_persistent.v;
            option.terminal_persistent = (if config.terminal_persistent.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "privacy-mode" {
            // try toggle privacy mode
            option.privacy_mode = (if config.privacy_mode.v {
                BoolOption::No
            } else {
                BoolOption::Yes
            })
            .into();
        } else if name == "enable-file-copy-paste" {
            config.enable_file_copy_paste.v = !config.enable_file_copy_paste.v;
            option.enable_file_transfer = (if config.enable_file_copy_paste.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
        } else if name == "block-input" {
            option.block_input = BoolOption::Yes.into();
        } else if name == "unblock-input" {
            option.block_input = BoolOption::No.into();
        } else if name == "show-quality-monitor" {
            config.show_quality_monitor.v = !config.show_quality_monitor.v;
        } else if name == "view-only" {
            config.view_only.v = !config.view_only.v;
            let f = |b: bool| {
                if b {
                    BoolOption::Yes.into()
                } else {
                    BoolOption::No.into()
                }
            };
            if config.view_only.v {
                option.disable_keyboard = f(true);
                option.disable_clipboard = f(true);
                option.show_remote_cursor = f(true);
                option.enable_file_transfer = f(false);
                option.lock_after_session_end = f(false);
            } else {
                option.disable_keyboard = f(false);
                option.disable_clipboard = f(self.get_toggle_option("disable-clipboard"));
                option.show_remote_cursor = f(self.get_toggle_option("show-remote-cursor"));
                option.enable_file_transfer = f(self.config.enable_file_copy_paste.v);
                option.lock_after_session_end = f(self.config.lock_after_session_end.v);
                if config.show_my_cursor.v {
                    config.show_my_cursor.v = false;
                    option.show_my_cursor = BoolOption::No.into();
                }
            }
        } else if name == "show-my-cursor" {
            config.show_my_cursor.v = !config.show_my_cursor.v;
            option.show_my_cursor = if config.show_my_cursor.v {
                BoolOption::Yes
            } else {
                BoolOption::No
            }
            .into();
        } else {
            let is_set = self
                .options
                .get(&name)
                .map(|o| !o.is_empty())
                .unwrap_or(false);
            if is_set {
                self.config.options.remove(&name);
            } else {
                self.config.options.insert(name, "Y".to_owned());
            }
            self.config.store(&self.id);
            return None;
        }

        #[cfg(feature = "unix-file-copy-paste")]
        if option.enable_file_transfer.enum_value() == Ok(BoolOption::No) {
            crate::clipboard::try_empty_clipboard_files(crate::clipboard::ClipboardSide::Client, 0);
        }

        if !name.contains("block-input") {
            self.save_config(config);
        }
        let mut misc = Misc::new();
        misc.set_option(option);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        Some(msg_out)
    }

    /// Get [`PeerConfig`] of the current [`LoginConfigHandler`].
    ///
    /// # Arguments
    pub fn get_config(&mut self) -> &mut PeerConfig {
        &mut self.config
    }

    /// Get [`OptionMessage`] of the current [`LoginConfigHandler`].
    /// Return `None` if there's no option, for example, when the session is only for file transfer.
    ///
    /// # Arguments
    ///
    /// * `ignore_default` - If `true`, ignore the default value of the option.
    fn get_option_message(&self, ignore_default: bool) -> Option<OptionMessage> {
        if self.conn_type.eq(&ConnType::PORT_FORWARD)
            || self.conn_type.eq(&ConnType::RDP)
            || self.conn_type.eq(&ConnType::FILE_TRANSFER)
        {
            return None;
        }
        let mut msg = OptionMessage::new();
        if self.conn_type.eq(&ConnType::TERMINAL) {
            if self.get_toggle_option(keys::OPTION_TERMINAL_PERSISTENT) {
                msg.terminal_persistent = BoolOption::Yes.into();
                return Some(msg);
            } else {
                return None;
            }
        }
        let q = self.image_quality.clone();
        let allow_more = !crate::using_public_server() || self.direct == Some(true);
        if let Some(profile) =
            Self::image_quality_option_for_config(&self.config, &q, ignore_default, allow_more)
        {
            msg.image_quality = profile.image_quality;
            msg.custom_image_quality = profile.custom_image_quality;
            msg.custom_fps = profile.custom_fps;
            if q == "custom" {
                let custom_fps = profile
                    .custom_fps
                    .checked_abs()
                    .unwrap_or(DEFAULT_CUSTOM_FPS) as usize;
                log::info!(
                    "custom_fps initial option send: mode={}, fps={}, wire={}",
                    if profile.custom_fps < 0 {
                        "fixed"
                    } else {
                        "adaptive"
                    },
                    custom_fps,
                    profile.custom_fps
                );
                *self.custom_fps.lock().unwrap() = Some(custom_fps);
            }
        }
        let capture_backend = self.get_option(keys::OPTION_CAPTURE_BACKEND);
        msg.capture_backend = Self::capture_backend_from_value(&capture_backend).into();
        if !capture_backend.is_empty() {
            log::info!(
                "capture_backend initial option send: id={}, value={}",
                self.id,
                capture_backend
            );
        }
        let video_profile = VideoProfile::from_config(&self.get_option(keys::OPTION_VIDEO_PROFILE));
        msg.video_profile = video_profile.wire_value().into();
        if video_profile == VideoProfile::Movie {
            let target_fps = self
                .get_option(keys::OPTION_CUSTOM_FPS)
                .parse::<i32>()
                .ok()
                .and_then(i32::checked_abs)
                .unwrap_or(MOVIE_DEFAULT_TARGET_FPS as i32)
                .clamp(MIN_CUSTOM_FPS, MAX_CUSTOM_FPS);
            msg.custom_fps = target_fps;
            *self.custom_fps.lock().unwrap() = Some(target_fps as usize);
        } else if video_profile == VideoProfile::Text {
            let (grayscale, bitrate_kbps) = self.text_options();
            msg.custom_fps = TEXT_MAX_FPS as i32;
            *self.custom_fps.lock().unwrap() = Some(TEXT_MAX_FPS as usize);
            msg.text_grayscale = bool_option(grayscale);
            msg.text_bitrate_kbps = bitrate_kbps;
            // The profile without sound. A host without the profile gets its sound back with
            // the Standard profile (`standard_for_host_without_text_profile`).
            if self.text_profile_wants_no_sound() {
                msg.disable_audio = BoolOption::Yes.into();
            }
        }
        log::info!(
            "video profile initial option send: id={}, requested={}, target_fps={}",
            self.id,
            video_profile.config_value(),
            msg.custom_fps.checked_abs().unwrap_or_default()
        );
        self.requested_host_resource_mode().write_option(&mut msg);
        let view_only = self.get_toggle_option("view-only");
        if view_only {
            msg.disable_keyboard = BoolOption::Yes.into();
        }
        if view_only || self.get_toggle_option("show-remote-cursor") {
            msg.show_remote_cursor = BoolOption::Yes.into();
        }
        if view_only && self.get_toggle_option("show-my-cursor") {
            msg.show_my_cursor = BoolOption::Yes.into();
        }
        // A phone or tablet opens its keyboard when the user selects a text field on the
        // remote device (the app's option, off by default): ask the host where the focus is.
        #[cfg(any(target_os = "android", target_os = "ios"))]
        if !view_only
            && self.conn_type.eq(&ConnType::DEFAULT_CONN)
            && LocalConfig::get_option(keys::OPTION_SHOW_KEYBOARD_FOR_TEXT_FIELD) == "Y"
        {
            msg.follow_text_input_focus = BoolOption::Yes.into();
        }
        if self.get_toggle_option("follow-remote-cursor") {
            msg.follow_remote_cursor = BoolOption::Yes.into();
        }
        if self.get_toggle_option("follow-remote-window") {
            msg.follow_remote_window = BoolOption::Yes.into();
        }
        if !view_only && self.get_toggle_option("lock-after-session-end") {
            msg.lock_after_session_end = BoolOption::Yes.into();
        }
        if self.get_toggle_option("disable-audio") {
            msg.disable_audio = BoolOption::Yes.into();
        }
        if !view_only && self.get_toggle_option(keys::OPTION_ENABLE_FILE_COPY_PASTE) {
            msg.enable_file_transfer = BoolOption::Yes.into();
        }
        if view_only || self.get_toggle_option("disable-clipboard") {
            msg.disable_clipboard = BoolOption::Yes.into();
        }
        let supported_decoding = self.get_supported_decoding();
        log::info!(
            "diag viewer supported_decoding on login: id={}, texture_render={}, adapter_luid={:?}, h264={}, h265={}, vp9={}, av1={}, video_feedback={}, prefer={:?}",
            self.id,
            use_texture_render(),
            self.adapter_luid,
            supported_decoding.ability_h264,
            supported_decoding.ability_h265,
            supported_decoding.ability_vp9,
            supported_decoding.ability_av1,
            supported_decoding.video_feedback,
            supported_decoding.prefer.enum_value_or(PreferCodec::Auto)
        );
        msg.supported_decoding = MessageField::some(supported_decoding);
        Some(msg)
    }

    pub fn get_supported_decoding(&self) -> SupportedDecoding {
        self.get_supported_decoding_for_resource_mode(self.resource_mode(false))
    }

    pub fn get_supported_decoding_for_resource_mode(
        &self,
        resource_mode: ResourceMode,
    ) -> SupportedDecoding {
        if resource_mode.hardware_allowed() {
            get_hwcodec_config();
        }
        let mut decoding = Decoder::supported_decodings_with_resource_mode(
            Some(&self.id),
            use_texture_render(),
            self.adapter_luid,
            resource_mode,
        );
        decoding.video_feedback = true;
        decoding
    }

    /// Parse the image quality option.
    /// Return [`ImageQuality`] if the option is valid, otherwise return `None`.
    ///
    /// # Arguments
    ///
    /// * `q` - The image quality option.
    /// * `ignore_default` - Ignore the default value.
    fn get_image_quality_enum(q: &str, ignore_default: bool) -> Option<ImageQuality> {
        if q == "low" {
            Some(ImageQuality::Low)
        } else if q == "best" {
            Some(ImageQuality::Best)
        } else if q == "balanced" {
            if ignore_default {
                None
            } else {
                Some(ImageQuality::Balanced)
            }
        } else {
            None
        }
    }

    fn image_quality_option_for_config(
        config: &PeerConfig,
        value: &str,
        ignore_default: bool,
        allow_more: bool,
    ) -> Option<OptionMessage> {
        if let Some(q) = Self::get_image_quality_enum(value, ignore_default) {
            return Some(OptionMessage {
                image_quality: q.into(),
                custom_fps: if ignore_default {
                    0
                } else {
                    DEFAULT_CUSTOM_FPS
                },
                ..Default::default()
            });
        }
        if value != "custom" {
            return None;
        }

        let mut quality = config
            .custom_image_quality
            .first()
            .copied()
            .unwrap_or(DEFAULT_CUSTOM_IMAGE_QUALITY)
            .clamp(MIN_CUSTOM_IMAGE_QUALITY, MAX_CUSTOM_IMAGE_QUALITY);
        if !allow_more && quality > 100 {
            quality = DEFAULT_CUSTOM_IMAGE_QUALITY;
        }

        let mut custom_fps = config
            .options
            .get(keys::OPTION_CUSTOM_FPS)
            .and_then(|value| value.parse::<i32>().ok())
            .and_then(i32::checked_abs)
            .unwrap_or(DEFAULT_CUSTOM_FPS)
            .clamp(MIN_CUSTOM_FPS, MAX_CUSTOM_FPS);
        if !allow_more && custom_fps > DEFAULT_CUSTOM_FPS {
            custom_fps = DEFAULT_CUSTOM_FPS;
        }
        let fixed_fps = config
            .options
            .get(keys::OPTION_CUSTOM_FPS_MODE)
            .is_some_and(|mode| mode == "fixed");

        Some(OptionMessage {
            custom_image_quality: quality << 8,
            custom_fps: if fixed_fps { -custom_fps } else { custom_fps },
            ..Default::default()
        })
    }

    fn message_with_option(option: OptionMessage) -> Message {
        let mut misc = Misc::new();
        misc.set_option(option);
        let mut msg = Message::new();
        msg.set_misc(misc);
        msg
    }

    /// Get the status of a toggle option.
    ///
    /// # Arguments
    ///
    /// * `name` - The name of the toggle option.
    ///
    // It's Ok to check the option empty in this function.
    // `get_toggle_option()` is only called in a session.
    // Custom client advanced settings will not effect this function.
    pub fn get_toggle_option(&self, name: &str) -> bool {
        if name == "show-remote-cursor" {
            self.config.show_remote_cursor.v
        } else if name == "lock-after-session-end" {
            self.config.lock_after_session_end.v
        } else if name == keys::OPTION_TERMINAL_PERSISTENT {
            self.config.terminal_persistent.v
        } else if name == "privacy-mode" {
            self.config.privacy_mode.v
        } else if name == keys::OPTION_ENABLE_FILE_COPY_PASTE {
            self.config.enable_file_copy_paste.v
        } else if name == "disable-audio" {
            self.config.disable_audio.v
        } else if name == "disable-clipboard" {
            self.config.disable_clipboard.v
        } else if name == "show-quality-monitor" {
            self.config.show_quality_monitor.v
        } else if name == "view-only" {
            self.config.view_only.v
        } else if name == "show-my-cursor" {
            self.config.show_my_cursor.v
        } else if name == "follow-remote-cursor" {
            self.config.follow_remote_cursor.v
        } else if name == "follow-remote-window" {
            self.config.follow_remote_window.v
        } else {
            !self.get_option(name).is_empty()
        }
    }

    pub fn is_privacy_mode_supported(&self) -> bool {
        if let Some(features) = &self.features {
            features.privacy_mode
        } else {
            false
        }
    }

    /// Create a [`Message`] for refreshing video.
    pub fn refresh() -> Message {
        let mut misc = Misc::new();
        misc.set_refresh_video(true);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    /// Create a [`Message`] for refreshing video.
    pub fn refresh_display(display: usize) -> Message {
        let mut misc = Misc::new();
        misc.set_refresh_video_display(display as _);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    /// Create a [`Message`] for saving custom image quality.
    ///
    /// # Arguments
    ///
    /// * `image_quality` - The custom bitrate percentage.
    pub fn save_custom_image_quality(&mut self, image_quality: i32) -> Option<Message> {
        let image_quality = image_quality.clamp(MIN_CUSTOM_IMAGE_QUALITY, MAX_CUSTOM_IMAGE_QUALITY);
        let mut config = self.load_config();
        config.custom_image_quality = vec![image_quality as _];
        self.save_config(config);
        if self.image_quality != "custom" {
            return None;
        }

        let allow_more = !crate::using_public_server() || self.direct == Some(true);
        Self::image_quality_option_for_config(&self.config, "custom", false, allow_more)
            .map(Self::message_with_option)
    }

    /// Save the given image quality to the config.
    /// Return a [`Message`] that contains image quality, or `None` if the image quality is not valid.
    /// # Arguments
    ///
    /// * `value` - The image quality.
    pub fn save_image_quality(&mut self, value: String) -> Option<Message> {
        let mut config = self.load_config();
        let allow_more = !crate::using_public_server() || self.direct == Some(true);
        let option = Self::image_quality_option_for_config(&config, &value, false, allow_more)?;
        config.image_quality = value;
        self.save_config(config);
        let active_fps = option
            .custom_fps
            .checked_abs()
            .unwrap_or(DEFAULT_CUSTOM_FPS) as usize;
        *self.custom_fps.lock().unwrap() = Some(active_fps);
        self.last_auto_fps = None;
        Some(Self::message_with_option(option))
    }

    pub fn save_trackpad_speed(&mut self, speed: i32) {
        let mut config = self.load_config();
        config.trackpad_speed = speed;
        self.save_config(config);
    }

    /// Create a [`Message`] for saving custom fps.
    ///
    /// # Arguments
    ///
    /// * `fps` - The given fps.
    pub fn set_custom_fps(&mut self, fps: i32) -> Option<Message> {
        let custom_fps = fps
            .checked_abs()
            .unwrap_or(DEFAULT_CUSTOM_FPS)
            .clamp(MIN_CUSTOM_FPS, MAX_CUSTOM_FPS);
        let wire_custom_fps = if fps < 0 { -custom_fps } else { custom_fps };
        let mut config = self.load_config();
        let is_custom_profile = config.image_quality == "custom";
        let is_movie_profile = VideoProfile::from_config(
            config
                .options
                .get(keys::OPTION_VIDEO_PROFILE)
                .map(String::as_str)
                .unwrap_or_default(),
        ) == VideoProfile::Movie;
        config
            .options
            .insert(keys::OPTION_CUSTOM_FPS.to_owned(), custom_fps.to_string());
        config.options.insert(
            keys::OPTION_CUSTOM_FPS_MODE.to_owned(),
            if fps < 0 { "fixed" } else { "adaptive" }.to_owned(),
        );
        self.save_config(config);
        if !is_custom_profile && !is_movie_profile {
            return None;
        }

        log::info!(
            "custom_fps option send: mode={}, fps={}, wire={}",
            if fps < 0 { "fixed" } else { "adaptive" },
            custom_fps,
            wire_custom_fps
        );
        *self.custom_fps.lock().unwrap() = Some(custom_fps as _);
        self.last_auto_fps = None;
        Some(Self::message_with_option(OptionMessage {
            custom_fps: if is_movie_profile {
                custom_fps
            } else {
                wire_custom_fps
            },
            ..Default::default()
        }))
    }

    pub fn set_capture_backend(&mut self, value: String, save_config: bool) -> Message {
        let normalized = match value.to_ascii_lowercase().as_str() {
            "dxgi" => "dxgi",
            "wgc" => "wgc",
            "winmag" => "winmag",
            "gdi" => "gdi",
            _ => "auto",
        };
        let capture_backend = Self::capture_backend_from_value(normalized);
        let mut misc = Misc::new();
        misc.set_option(OptionMessage {
            capture_backend: capture_backend.into(),
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        if save_config {
            let mut config = self.load_config();
            if normalized == "auto" {
                config.options.remove(keys::OPTION_CAPTURE_BACKEND);
            } else {
                config.options.insert(
                    keys::OPTION_CAPTURE_BACKEND.to_owned(),
                    normalized.to_owned(),
                );
            }
            self.save_config(config);
        }
        log::info!(
            "capture_backend option send: id={}, value={}, wire={:?}",
            self.id,
            normalized,
            capture_backend
        );
        msg_out
    }

    pub fn set_video_profile(&mut self, value: String, save_config: bool) -> Message {
        let profile = VideoProfile::from_config(&value);
        let previous = VideoProfile::from_config(&self.get_option(keys::OPTION_VIDEO_PROFILE));
        let target_fps = self
            .get_option(keys::OPTION_CUSTOM_FPS)
            .parse::<i32>()
            .ok()
            .and_then(i32::checked_abs)
            .unwrap_or(MOVIE_DEFAULT_TARGET_FPS as i32)
            .clamp(MIN_CUSTOM_FPS, MAX_CUSTOM_FPS);
        let mut option = OptionMessage {
            video_profile: profile.wire_value().into(),
            ..Default::default()
        };
        match profile {
            VideoProfile::Movie => option.custom_fps = target_fps,
            VideoProfile::Text => {
                let (grayscale, bitrate_kbps) = self.text_options();
                option.custom_fps = TEXT_MAX_FPS as i32;
                option.text_grayscale = bool_option(grayscale);
                option.text_bitrate_kbps = bitrate_kbps;
                // The cap of the viewer's frame rate control too.
                *self.custom_fps.lock().unwrap() = Some(TEXT_MAX_FPS as usize);
            }
            // Leaving the Text profile: the host would otherwise keep its 10 frames a second.
            // Standard gets the frame rate it gets at login.
            VideoProfile::Standard if previous == VideoProfile::Text => {
                option.custom_fps = self.standard_custom_fps();
                *self.custom_fps.lock().unwrap() = Some(option.custom_fps.unsigned_abs() as usize);
            }
            VideoProfile::Standard => {}
        }
        // The Text profile can run without sound. Entering it switches the sound off, leaving
        // it returns the session's own setting.
        let no_sound_option = self.get_option(keys::OPTION_TEXT_DISABLE_AUDIO) == "Y";
        let muted_before = previous == VideoProfile::Text && no_sound_option;
        let muted_now = profile == VideoProfile::Text && no_sound_option;
        if muted_before != muted_now {
            option.disable_audio = bool_option(self.config.disable_audio.v || muted_now);
        }
        let mut misc = Misc::new();
        misc.set_option(option);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        if save_config {
            let mut config = self.load_config();
            config.options.insert(
                keys::OPTION_VIDEO_PROFILE.to_owned(),
                profile.config_value().to_owned(),
            );
            self.save_config(config);
        }
        log::info!(
            "video profile option send: id={}, requested={}, target_fps={}",
            self.id,
            profile.config_value(),
            match profile {
                VideoProfile::Movie => target_fps,
                VideoProfile::Text => TEXT_MAX_FPS as i32,
                VideoProfile::Standard => 0,
            }
        );
        msg_out
    }

    /// The Text profile was chosen for this peer, but its host does not have it (it was
    /// downgraded): it took the profile as Standard at login but kept its 10 frames a second.
    /// Returns Standard with its frame rate to send; the stored choice stays.
    pub fn standard_for_host_without_text_profile(&mut self) -> Option<Message> {
        let profile = VideoProfile::from_config(&self.get_option(keys::OPTION_VIDEO_PROFILE));
        if profile != VideoProfile::Text || self.supported_encoding.text_mode {
            return None;
        }
        log::info!(
            "video profile: id={}, the host has no Text profile, Standard is used",
            self.id
        );
        Some(self.set_video_profile(VideoProfile::Standard.config_value().to_owned(), false))
    }

    /// The Text profile is chosen for this peer with its sound switched off.
    fn text_profile_wants_no_sound(&self) -> bool {
        VideoProfile::from_config(&self.get_option(keys::OPTION_VIDEO_PROFILE))
            == VideoProfile::Text
            && self.get_option(keys::OPTION_TEXT_DISABLE_AUDIO) == "Y"
    }

    /// Whether the session runs without sound: the user's own setting, or the Text profile
    /// set to run without it on a host that has the profile.
    pub fn audio_disabled(&self) -> bool {
        self.config.disable_audio.v
            || (self.supported_encoding.text_mode && self.text_profile_wants_no_sound())
    }

    /// The Text profile's options from the peer config: grayscale, and the bitrate target.
    fn text_options(&self) -> (bool, u32) {
        let grayscale = self.get_option(keys::OPTION_TEXT_GRAYSCALE) == "Y";
        let bitrate_kbps = text_bitrate_kbps(
            self.get_option(keys::OPTION_TEXT_BITRATE_KBPS)
                .parse()
                .unwrap_or(0),
        );
        (grayscale, bitrate_kbps)
    }

    /// The custom frame rate the Standard profile sends at login (wire value, negative for a
    /// fixed rate).
    fn standard_custom_fps(&self) -> i32 {
        let allow_more = !crate::using_public_server() || self.direct == Some(true);
        Self::image_quality_option_for_config(&self.config, &self.image_quality, false, allow_more)
            .map(|option| option.custom_fps)
            .filter(|fps| *fps != 0)
            .unwrap_or(DEFAULT_CUSTOM_FPS)
    }

    /// Changes the Text profile's options and sends them; the host applies them while the
    /// session is in the profile.
    pub fn set_text_options(
        &mut self,
        grayscale: bool,
        bitrate_kbps: u32,
        disable_audio: bool,
        save_config: bool,
    ) -> Message {
        let bitrate_kbps = text_bitrate_kbps(bitrate_kbps);
        let (previous_grayscale, previous_bitrate) = self.text_options();
        let in_profile = VideoProfile::from_config(&self.get_option(keys::OPTION_VIDEO_PROFILE))
            == VideoProfile::Text;
        let sound_changed =
            (self.get_option(keys::OPTION_TEXT_DISABLE_AUDIO) == "Y") != disable_audio;
        if save_config {
            let mut config = self.load_config();
            config.options.insert(
                keys::OPTION_TEXT_GRAYSCALE.to_owned(),
                if grayscale { "Y" } else { "N" }.to_owned(),
            );
            config.options.insert(
                keys::OPTION_TEXT_BITRATE_KBPS.to_owned(),
                bitrate_kbps.to_string(),
            );
            config.options.insert(
                keys::OPTION_TEXT_DISABLE_AUDIO.to_owned(),
                if disable_audio { "Y" } else { "N" }.to_owned(),
            );
            self.save_config(config);
        }
        log::info!(
            "text profile options send: id={}, grayscale={}, bitrate_kbps={}, no_sound={}",
            self.id,
            grayscale,
            bitrate_kbps,
            disable_audio
        );
        // A sound-only edit must leave the current shared video settings in place.
        let mut option = OptionMessage::new();
        if grayscale != previous_grayscale {
            option.text_grayscale = bool_option(grayscale);
        }
        if bitrate_kbps != previous_bitrate {
            option.text_bitrate_kbps = bitrate_kbps;
        }
        // The sound follows the switch at once while the session is in the profile; outside
        // it the choice is only stored.
        if in_profile && sound_changed {
            option.disable_audio = bool_option(self.config.disable_audio.v || disable_audio);
        }
        Self::message_with_option(option)
    }

    pub fn get_option(&self, k: &str) -> String {
        if let Some(v) = self.config.options.get(k) {
            v.clone()
        } else {
            "".to_owned()
        }
    }

    /// Whether clipboard data pushed by the peer may be applied here. The
    /// viewer asks the host not to send it when the session is view-only or
    /// the clipboard is off, but a hostile host can ignore that request.
    pub(crate) fn remote_clipboard_apply_allowed(&self) -> bool {
        let direction_allows = self.clipboard_direction_policy().allows_remote_to_local();
        remote_clipboard_apply_allowed(self.disable_clipboard.v, self.view_only.v, direction_allows)
    }

    #[cfg(not(target_os = "ios"))]
    pub(crate) fn clipboard_direction_policy(&self) -> crate::clipboard::ClipboardDirectionPolicy {
        let value = self.get_option(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION);
        if value.is_empty() {
            return crate::clipboard::clipboard_direction_policy_for_side(
                crate::clipboard::ClipboardSide::Client,
            );
        }
        crate::clipboard::clipboard_direction_policy_from_option_value(&value)
    }

    #[cfg(target_os = "ios")]
    pub(crate) fn clipboard_direction_policy(
        &self,
    ) -> crate::clipboard_policy::ClipboardDirectionPolicy {
        crate::clipboard_policy::resolve_clipboard_direction(
            &self.get_option(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION),
            &LocalConfig::get_option(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION),
            &Config::get_option(keys::OPTION_ONE_WAY_CLIPBOARD_REDIRECTION),
        )
    }

    pub(crate) fn is_local_to_remote_clipboard_allowed(&self) -> bool {
        self.clipboard_direction_policy().allows_local_to_remote()
    }

    #[inline]
    pub fn get_custom_resolution(&self, display: i32) -> Option<(i32, i32)> {
        self.config
            .custom_resolutions
            .get(&display.to_string())
            .map(|r| (r.w, r.h))
    }

    #[inline]
    pub fn set_custom_resolution(&mut self, display: i32, wh: Option<(i32, i32)>) {
        let display = display.to_string();
        let mut config = self.load_config();
        match wh {
            Some((w, h)) => {
                config
                    .custom_resolutions
                    .insert(display, Resolution { w, h });
            }
            None => {
                config.custom_resolutions.remove(&display);
            }
        }
        self.save_config(config);
    }

    /// Get user name.
    /// Return the name of the given peer. If the peer has no name, return the name in the config.
    ///
    /// # Arguments
    ///
    /// * `pi` - peer info.
    pub fn get_username(&self, pi: &PeerInfo) -> String {
        return if pi.username.is_empty() {
            self.info.username.clone()
        } else {
            pi.username.clone()
        };
    }

    /// Handle peer info.
    ///
    /// # Arguments
    ///
    /// * `username` - The name of the peer.
    /// * `pi` - The peer info.
    pub fn handle_peer_info(&mut self, pi: &PeerInfo) {
        if !pi.version.is_empty() {
            self.version = hbb_common::get_version_number(&pi.version);
        }
        self.features = pi.features.clone().into_option();
        let serde = PeerInfoSerde {
            username: pi.username.clone(),
            hostname: pi.hostname.clone(),
            platform: pi.platform.clone(),
        };
        let mut config = self.load_config();
        config.info = serde;
        let password = self.password.clone();
        let password0 = config.password.clone();
        let remember = self.remember;
        let hash = self.hash.clone();
        if remember {
            // remember is true: use PeerConfig password or ui login
            // not sync shared password to recent
            if !password.is_empty()
                && password != password0
                && !self.password_source.is_shared_ab(&password, &hash)
            {
                config.password = password.clone();
                log::debug!("remember password of {}", self.id);
            }
        } else {
            if self.password_source.is_personal_ab(&password) {
                // sync personal ab password to recent automatically
                config.password = password.clone();
                log::debug!("save ab password of {} to recent", self.id);
            } else if !password0.is_empty() {
                config.password = Default::default();
                log::debug!("remove password of {}", self.id);
            }
        }
        if let Some((_, b, c)) = self.other_server.as_ref() {
            if b != PUBLIC_SERVER {
                config
                    .options
                    .insert("other-server-key".to_owned(), c.clone());
            }
        }
        if self.force_relay {
            config
                .options
                .insert("force-always-relay".to_owned(), "Y".to_owned());
        }
        #[cfg(feature = "flutter")]
        {
            // sync connected password to personal ab automatically if it is not shared password
            if !config.password.is_empty()
                && !self.password_source.is_shared_ab(&password, &hash)
                && !self.password_source.is_personal_ab(&password)
            {
                let hash = base64::encode(config.password.clone(), base64::Variant::Original);
                let evt: HashMap<&str, String> = HashMap::from([
                    ("name", "sync_peer_hash_password_to_personal_ab".to_string()),
                    ("id", self.id.clone()),
                    ("hash", hash),
                ]);
                let evt = serde_json::ser::to_string(&evt).unwrap_or("".to_owned());
                crate::flutter::push_global_event(crate::flutter::APP_TYPE_MAIN, evt);
            }
        }
        if config.keyboard_mode.is_empty() {
            if is_keyboard_mode_supported(
                &KeyboardMode::Map,
                get_version_number(&pi.version),
                &pi.platform,
            ) {
                config.keyboard_mode = KeyboardMode::Map.to_string();
            } else {
                config.keyboard_mode = KeyboardMode::Legacy.to_string();
            }
        } else {
            let keyboard_modes =
                crate::get_supported_keyboard_modes(get_version_number(&pi.version), &pi.platform);
            let current_mode = &KeyboardMode::from_str(&config.keyboard_mode).unwrap_or_default();
            if !keyboard_modes.contains(current_mode) {
                config.keyboard_mode = KeyboardMode::Legacy.to_string();
            }
        }
        // no matter if change, for update file time
        self.save_config(config);
        self.supported_encoding = pi.encoding.clone().unwrap_or_default();
        log::info!("peer info supported_encoding:{:?}", self.supported_encoding);
    }

    pub fn get_remote_dir(&self) -> String {
        serde_json::from_str::<HashMap<String, String>>(&self.get_option("remote_dir"))
            .unwrap_or_default()
            .remove(&self.info.username)
            .unwrap_or_default()
    }

    pub fn get_all_remote_dir(&self, path: String) -> String {
        let d = self.get_option("remote_dir");
        let user = self.info.username.clone();
        let mut x = serde_json::from_str::<HashMap<String, String>>(&d).unwrap_or_default();
        if path.is_empty() {
            x.remove(&user);
        } else {
            x.insert(user, path);
        }
        serde_json::to_string::<HashMap<String, String>>(&x).unwrap_or_default()
    }

    /// Create a [`Message`] for login.
    fn create_login_msg(
        &self,
        os_username: String,
        os_password: String,
        password: Vec<u8>,
    ) -> Message {
        #[cfg(any(target_os = "android", target_os = "ios"))]
        let my_id = Config::get_id_or(crate::DEVICE_ID.lock().unwrap().clone());
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let my_id = Config::get_id();
        let (my_id, pure_id) = if let Some((id, server, _)) = self.other_server.as_ref() {
            let server = if server == PUBLIC_SERVER {
                Config::get_rendezvous_server()
            } else {
                server.clone()
            };
            let my_id = if server.is_empty() {
                log::warn!("Omitting empty ID/Relay server from login identity");
                my_id
            } else {
                format!("{my_id}@{server}")
            };
            (my_id, id.clone())
        } else {
            (my_id, self.id.clone())
        };
        let mut avatar = get_builtin_option(keys::OPTION_AVATAR);
        if avatar.is_empty() {
            avatar =
                serde_json::from_str::<serde_json::Value>(&LocalConfig::get_option("user_info"))
                    .ok()
                    .and_then(|x| {
                        x.get("avatar")
                            .and_then(|x| x.as_str())
                            .map(|x| x.trim().to_owned())
                    })
                    .unwrap_or_default();
        }
        avatar = resolve_avatar_url(avatar);
        let mut display_name = get_builtin_option(keys::OPTION_DISPLAY_NAME);
        if display_name.is_empty() {
            display_name =
                serde_json::from_str::<serde_json::Value>(&LocalConfig::get_option("user_info"))
                    .map(|x| {
                        x.get("display_name")
                            .and_then(|x| x.as_str())
                            .map(|x| x.trim())
                            .filter(|x| !x.is_empty())
                            .or_else(|| x.get("name").and_then(|x| x.as_str()))
                            .map(|x| x.to_owned())
                            .unwrap_or_default()
                    })
                    .unwrap_or_default();
        }
        if display_name.is_empty() {
            display_name = crate::username();
        }
        let display_name = display_name
            .split_whitespace()
            .map(|word| {
                word.chars()
                    .enumerate()
                    .map(|(i, c)| {
                        if i == 0 {
                            c.to_uppercase().to_string()
                        } else {
                            c.to_string()
                        }
                    })
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join(" ");
        #[cfg(not(target_os = "android"))]
        let my_platform = hbb_common::whoami::platform().to_string();
        #[cfg(target_os = "android")]
        let my_platform = "Android".into();
        let hwid = if self.get_option("trust-this-device") == "Y" {
            crate::get_hwid()
        } else {
            Bytes::new()
        };
        let mut lr = LoginRequest {
            username: pure_id,
            password: password.into(),
            my_id,
            my_name: display_name,
            my_platform,
            option: self.get_option_message(true).into(),
            session_id: self.session_id,
            version: crate::VERSION.to_string(),
            os_login: Some(OSLogin {
                username: os_username,
                password: os_password,
                ..Default::default()
            })
            .into(),
            hwid,
            avatar,
            ..Default::default()
        };
        match self.conn_type {
            ConnType::FILE_TRANSFER => lr.set_file_transfer(FileTransfer {
                dir: self.get_remote_dir(),
                show_hidden: !self.get_option("remote_show_hidden").is_empty(),
                ..Default::default()
            }),
            ConnType::VIEW_CAMERA => lr.set_view_camera(Default::default()),
            ConnType::PORT_FORWARD | ConnType::RDP => lr.set_port_forward(PortForward {
                host: self.port_forward.0.clone(),
                port: self.port_forward.1,
                ..Default::default()
            }),
            ConnType::TERMINAL => {
                let mut terminal = Terminal::new();
                terminal.service_id = self.get_option(self.get_key_terminal_service_id());
                lr.set_terminal(terminal);
            }
            ConnType::DEFAULT_CONN => lr.device_name = crate::common::hostname(),
        }

        let mut msg_out = Message::new();
        msg_out.set_login_request(lr);
        msg_out
    }

    pub fn update_supported_decodings(&self) -> Message {
        self.update_supported_decodings_for_resource_mode(self.resource_mode(false), true)
    }

    pub fn update_supported_decodings_for_resource_mode(
        &self,
        resource_mode: ResourceMode,
        claim_video_settings: bool,
    ) -> Message {
        // Keep the same peer preference, chroma preference, render backend,
        // and adapter context used for login capability negotiation.
        let mut decoding = scrap::codec::Decoder::supported_decodings_with_resource_mode(
            Some(&self.id),
            use_texture_render(),
            self.adapter_luid,
            resource_mode,
        );
        decoding.video_feedback = true;
        log::info!(
            "diag viewer supported_decoding update: id={}, texture_render={}, adapter_luid={:?}, h264={}, h265={}, vp9={}, av1={}, video_feedback={}, prefer={:?}",
            self.id,
            use_texture_render(),
            self.adapter_luid,
            decoding.ability_h264,
            decoding.ability_h265,
            decoding.ability_vp9,
            decoding.ability_av1,
            decoding.video_feedback,
            decoding.prefer.enum_value_or(PreferCodec::Auto)
        );
        let mut misc = Misc::new();
        misc.set_option(OptionMessage {
            supported_decoding: hbb_common::protobuf::MessageField::some(decoding),
            claim_video_settings: bool_option(claim_video_settings),
            ..Default::default()
        });
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    pub fn restart_remote_device(&self) -> Message {
        let mut misc = Misc::new();
        misc.set_restart_remote_device(true);
        let mut msg_out = Message::new();
        msg_out.set_misc(misc);
        msg_out
    }

    pub fn get_conn_token(&self) -> Option<String> {
        if self.password.is_empty() {
            return None;
        }
        serde_json::to_string(&ConnToken {
            password: self.password.clone(),
            password_source: self.password_source.clone(),
            session_id: self.session_id,
        })
        .ok()
    }

    pub fn get_id(&self) -> &str {
        &self.id
    }

    pub fn get_key_terminal_service_id(&self) -> &'static str {
        if self.is_terminal_admin {
            "terminal-admin-service-id"
        } else {
            "terminal-service-id"
        }
    }
}

/// Media data.
pub enum MediaData {
    VideoQueue,
    AudioFrame(Box<AudioFrame>),
    AudioFormat(AudioFormat),
    Reset(Option<(usize, usize)>),
    RecordScreen(bool),
}

pub type MediaSender = mpsc::Sender<MediaData>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DisplayActivation {
    pub(crate) display: usize,
    pub(crate) generation: u64,
    pub(crate) view_count: usize,
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DisplayMediaIntent {
    pub(crate) logical_session_generation: u64,
    pub(crate) aggregate_generation: u64,
    pub(crate) displays: Vec<DisplayActivation>,
    // Compatibility work belongs to this snapshot, not a separately queued UI
    // command that could arrive after a timer has already selected the display.
    pub(crate) replacement_display: Option<usize>,
}

impl DisplayMediaIntent {
    pub(crate) fn activation(&self, display: usize) -> Option<DisplayActivation> {
        self.displays
            .binary_search_by_key(&display, |entry| entry.display)
            .ok()
            .map(|index| self.displays[index])
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderFrameContext {
    pub(crate) connection_generation: u32,
    pub(crate) screen_authority_generation: u64,
    pub(crate) display_activation_generation: u64,
    pub(crate) stream_id: u64,
    pub(crate) frame_id: u64,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RenderFrameOutcome {
    pub(crate) eligible_bindings: u16,
    pub(crate) submitted_bindings: u16,
    pub(crate) rejected_bindings: u16,
    /// Of the rejected ones: render targets that exist but could not take a GPU texture.
    pub(crate) texture_refused_bindings: u16,
}

impl RenderFrameOutcome {
    pub(crate) fn submitted() -> Self {
        Self {
            eligible_bindings: 1,
            submitted_bindings: 1,
            rejected_bindings: 0,
            texture_refused_bindings: 0,
        }
    }

    pub(crate) fn rejected() -> Self {
        Self {
            eligible_bindings: 1,
            submitted_bindings: 0,
            rejected_bindings: 1,
            texture_refused_bindings: 0,
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.eligible_bindings = self
            .eligible_bindings
            .saturating_add(other.eligible_bindings);
        self.submitted_bindings = self
            .submitted_bindings
            .saturating_add(other.submitted_bindings);
        self.rejected_bindings = self
            .rejected_bindings
            .saturating_add(other.rejected_bindings);
        self.texture_refused_bindings = self
            .texture_refused_bindings
            .saturating_add(other.texture_refused_bindings);
    }

    /// A render target that exists could not take the GPU texture it was offered.
    #[cfg_attr(not(feature = "vram"), allow(dead_code))]
    pub(crate) fn texture_refused(mut self) -> Self {
        self.texture_refused_bindings = self.texture_refused_bindings.saturating_add(1);
        self
    }

    pub(crate) fn any_submitted(self) -> bool {
        self.submitted_bindings > 0
    }
}

#[derive(Debug, Default)]
pub(crate) struct VideoFeedbackTracker {
    stream_id: u64,
    display: i32,
    received_frame_id: u64,
    decoded_frame_id: u64,
    render_submitted_frame_id: u64,
    queue_depth_frames: u32,
    decode_time_us: u32,
    render_submit_time_us: u32,
    dropped_frames: u64,
    display_refresh_millihz: u32,
    last_sent: Option<std::time::Instant>,
    last_sent_decoded_frame_id: u64,
    last_sent_render_submitted_frame_id: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct VideoFeedbackSnapshot {
    pub(crate) received_frame_id: u64,
    pub(crate) decoded_frame_id: u64,
    pub(crate) render_submitted_frame_id: u64,
    pub(crate) queue_depth_frames: u32,
    pub(crate) decode_time_us: u32,
    pub(crate) render_submit_time_us: u32,
    pub(crate) dropped_frames: u64,
    pub(crate) display_refresh_millihz: u32,
}

impl VideoFeedbackTracker {
    pub(crate) fn snapshot(&self) -> VideoFeedbackSnapshot {
        VideoFeedbackSnapshot {
            received_frame_id: self.received_frame_id,
            decoded_frame_id: self.decoded_frame_id,
            render_submitted_frame_id: self.render_submitted_frame_id,
            queue_depth_frames: self.queue_depth_frames,
            decode_time_us: self.decode_time_us,
            render_submit_time_us: self.render_submit_time_us,
            dropped_frames: self.dropped_frames,
            display_refresh_millihz: self.display_refresh_millihz,
        }
    }

    pub(crate) fn record_received(&mut self, vf: &VideoFrame) -> bool {
        if vf.stream_id == 0 || vf.frame_id == 0 {
            return false;
        }
        let new_stream = self.stream_id != vf.stream_id || self.display != vf.display;
        if new_stream {
            *self = Self {
                stream_id: vf.stream_id,
                display: vf.display,
                ..Default::default()
            };
        }
        self.received_frame_id = self.received_frame_id.max(vf.frame_id);
        new_stream
    }

    pub(crate) fn record_queue_depth(&mut self, queue_depth_frames: usize) {
        self.queue_depth_frames = queue_depth_frames.min(u32::MAX as usize) as u32;
    }

    pub(crate) fn record_drop(&mut self) {
        self.record_drops(1);
    }

    pub(crate) fn record_drops(&mut self, count: usize) {
        self.dropped_frames = self
            .dropped_frames
            .saturating_add(u64::try_from(count).unwrap_or(u64::MAX));
    }

    fn movie_queue_reference_refresh(
        &self,
        display: usize,
        dropped_frames: usize,
    ) -> Option<VideoReferenceRefresh> {
        let display = i32::try_from(display).ok()?;
        if display != self.display
            || self.stream_id == 0
            || self.received_frame_id == 0
            || dropped_frames == 0
        {
            return None;
        }
        Some(VideoReferenceRefresh {
            display,
            stream_id: self.stream_id,
            received_frame_id: self.received_frame_id,
            dropped_frames: u64::try_from(dropped_frames).unwrap_or(u64::MAX),
            strict_recovery: true,
            ..Default::default()
        })
    }

    pub(crate) fn record_display_refresh(&mut self, display_refresh_millihz: u32) {
        self.display_refresh_millihz = display_refresh_millihz;
    }

    fn duration_us(duration: std::time::Duration) -> u32 {
        duration.as_micros().min(u32::MAX as u128) as u32
    }

    pub(crate) fn record_decoded(
        &mut self,
        stream_id: u64,
        frame_id: u64,
        decode_time: std::time::Duration,
    ) {
        if self.stream_id == stream_id && frame_id != 0 {
            self.decoded_frame_id = self.decoded_frame_id.max(frame_id);
            self.decode_time_us = Self::duration_us(decode_time);
        }
    }

    pub(crate) fn record_render_submitted(
        &mut self,
        stream_id: u64,
        frame_id: u64,
        render_submit_time: std::time::Duration,
        queue_depth_frames: usize,
    ) {
        if self.stream_id == stream_id && frame_id != 0 {
            self.render_submitted_frame_id = self.render_submitted_frame_id.max(frame_id);
            self.render_submit_time_us = Self::duration_us(render_submit_time);
            self.record_queue_depth(queue_depth_frames);
        }
    }

    pub(crate) fn take_due_at(
        &mut self,
        now: std::time::Instant,
        force: bool,
    ) -> Option<VideoFeedback> {
        if self.stream_id == 0 || self.received_frame_id == 0 {
            return None;
        }
        let first_decode = self.decoded_frame_id != 0 && self.last_sent_decoded_frame_id == 0;
        let first_render_submit =
            self.render_submitted_frame_id != 0 && self.last_sent_render_submitted_frame_id == 0;
        let interval_elapsed = self
            .last_sent
            .map(|last| now.saturating_duration_since(last) >= VIDEO_FEEDBACK_INTERVAL)
            .unwrap_or(true);
        if !force && !first_decode && !first_render_submit && !interval_elapsed {
            return None;
        }
        self.last_sent = Some(now);
        self.last_sent_decoded_frame_id = self.decoded_frame_id;
        self.last_sent_render_submitted_frame_id = self.render_submitted_frame_id;
        Some(VideoFeedback {
            stream_id: self.stream_id,
            display: self.display,
            received_frame_id: self.received_frame_id,
            decoded_frame_id: self.decoded_frame_id,
            render_submitted_frame_id: self.render_submitted_frame_id,
            queue_depth_frames: self.queue_depth_frames,
            decode_time_us: self.decode_time_us,
            render_submit_time_us: self.render_submit_time_us,
            dropped_frames: self.dropped_frames,
            display_refresh_millihz: self.display_refresh_millihz,
            ..Default::default()
        })
    }

    pub(crate) fn take_due(&mut self, force: bool) -> Option<VideoFeedback> {
        self.take_due_at(std::time::Instant::now(), force)
    }

    /// Progress that the rate limit held back. Feedback goes out when a frame arrives, is
    /// decoded or is drawn, at most once in `VIDEO_FEEDBACK_INTERVAL`, and what the limit
    /// held back went out only with the next frame. On a quiet desktop the host sends a few
    /// frames close together and then none for a while: the last of them stayed unreported,
    /// the host took the decoded frame id that stood still for a stalled decoder and asked
    /// for a keyframe.
    pub(crate) fn take_trailing_at(&mut self, now: std::time::Instant) -> TrailingFeedback {
        let Some(last_sent) = self.last_sent else {
            return TrailingFeedback::Nothing;
        };
        if self.decoded_frame_id <= self.last_sent_decoded_frame_id
            && self.render_submitted_frame_id <= self.last_sent_render_submitted_frame_id
        {
            return TrailingFeedback::Nothing;
        }
        let due = last_sent + VIDEO_FEEDBACK_INTERVAL;
        if now < due {
            return TrailingFeedback::WaitFor(due - now);
        }
        self.take_due_at(now, false)
            .map_or(TrailingFeedback::Nothing, TrailingFeedback::Send)
    }
}

#[derive(Debug, PartialEq)]
pub(crate) enum TrailingFeedback {
    Nothing,
    WaitFor(std::time::Duration),
    Send(VideoFeedback),
}

fn send_video_feedback_message<T: InvokeUiSession>(session: &Session<T>, feedback: VideoFeedback) {
    let mut misc = Misc::new();
    misc.set_video_feedback(feedback);
    let mut message = Message::new();
    message.set_misc(misc);
    session.send(Data::Message(message));
}

pub(crate) fn send_video_feedback<T: InvokeUiSession>(
    session: &Session<T>,
    tracker: &Arc<Mutex<VideoFeedbackTracker>>,
    force: bool,
) {
    let feedback = tracker.lock().unwrap().take_due(force);
    if let Some(feedback) = feedback {
        send_video_feedback_message(session, feedback);
    }
}

/// Sends the feedback the rate limit held back once it may go; returns how long the
/// decoder thread may wait before it asks again.
fn send_trailing_video_feedback<T: InvokeUiSession>(
    session: &Session<T>,
    tracker: &Mutex<VideoFeedbackTracker>,
    now: std::time::Instant,
) -> Option<std::time::Duration> {
    let trailing = tracker.lock().unwrap().take_trailing_at(now);
    match trailing {
        TrailingFeedback::Nothing => None,
        TrailingFeedback::WaitFor(wait) => Some(wait),
        TrailingFeedback::Send(feedback) => {
            send_video_feedback_message(session, feedback);
            None
        }
    }
}

pub(crate) fn recover_movie_queue_drops<T: InvokeUiSession>(
    session: &Session<T>,
    tracker: &Arc<Mutex<VideoFeedbackTracker>>,
    last_refresh: &Mutex<Option<std::time::Instant>>,
    display: usize,
    dropped_frames: usize,
    reason: &'static str,
) -> bool {
    let request = {
        let mut tracker = tracker.lock().unwrap();
        tracker.record_drops(dropped_frames);
        tracker.movie_queue_reference_refresh(display, dropped_frames)
    };
    send_video_feedback(session, tracker, true);
    let Some(request) = request else {
        log::warn!(
            "Movie queue drop has no valid scoped recovery context: display={}, dropped={}, reason={}; falling back to full refresh",
            display,
            dropped_frames,
            reason
        );
        return false;
    };

    // Keep feedback ahead of the advisory request on the reliable control
    // channel so the host evaluates it against the current decode watermark.
    if movie_video_refresh_due(last_refresh, std::time::Instant::now()) {
        log::warn!(
            "Movie queue drop requested scoped reference refresh: display={}, stream_id={}, received={}, dropped={}, strict=true, reason={}",
            request.display,
            request.stream_id,
            request.received_frame_id,
            request.dropped_frames,
            reason
        );
        let mut misc = Misc::new();
        misc.set_video_reference_refresh(request);
        let mut message = Message::new();
        message.set_misc(misc);
        session.send(Data::Message(message));
    } else {
        log::debug!(
            "Movie queue scoped reference refresh coalesced: display={}, stream_id={}, received={}, dropped={}, reason={}",
            request.display,
            request.stream_id,
            request.received_frame_id,
            request.dropped_frames,
            reason
        );
    }
    true
}

/// Start video thread.
///
/// # Arguments
///
/// * `video_callback` - The callback for video frame. Being called when a video frame is ready.
pub fn start_video_thread<F, T>(
    session: Session<T>,
    display: usize,
    video_receiver: mpsc::Receiver<MediaData>,
    video_queue: Arc<VideoIngress<VideoFrame>>,
    fps: Arc<RwLock<Option<usize>>>,
    decoder_backend: Arc<RwLock<Option<&'static str>>>,
    renderer: Arc<RwLock<Option<&'static str>>>,
    frame_resolution: Arc<RwLock<Option<(usize, usize)>>>,
    chroma: Arc<RwLock<Option<Chroma>>>,
    video_feedback: Arc<Mutex<VideoFeedbackTracker>>,
    movie_mode: Arc<std::sync::atomic::AtomicBool>,
    newest_capture_time_ms: Arc<std::sync::atomic::AtomicU64>,
    movie_queue_refresh: Arc<Mutex<Option<std::time::Instant>>>,
    keyframe_wait: Arc<Mutex<KeyframeWait>>,
    video_callback: F,
) where
    F: 'static
        + FnMut(usize, u64, u64, &mut scrap::ImageRgb, *mut c_void, bool) -> RenderFrameOutcome
        + Send,
    T: InvokeUiSession,
{
    let mut video_callback = video_callback;
    let mut last_chroma = None;
    let is_view_camera = session.is_view_camera();

    std::thread::spawn(move || {
        #[cfg(windows)]
        sync_cpu_usage();
        if session.local_resource_mode().hardware_allowed() {
            get_hwcodec_config();
        }
        let mut video_handler: Option<VideoHandler> = None;
        let mut count = 0;
        let mut duration = std::time::Duration::ZERO;
        let mut skip_beginning = 0;
        let mut presentation = crate::resource_policy::ViewerPresentation::default();
        // Decode and presentation timing of this display; one line a minute goes to the log.
        let timing = std::cell::RefCell::new(video_timing::VideoTiming::default());
        // The presentation clock of the Movie profile where the platform has none, and how
        // far the frame it paced last was behind the newest arrived one.
        let mut movie_playout: Option<movie_playout::MoviePlayout> = None;
        let playout_behind = std::cell::Cell::new(None::<Duration>);
        // Texture frames the renderer does not take.
        let texture_watch = std::cell::RefCell::new(texture_fallback::TextureRenderWatch::default());
        // Decoded frames that no view drew.
        let undrawn = std::cell::RefCell::new(undrawn_frames::UndrawnFrames::default());
        // Android's hardware decoder may have a frame that was not ready when the last
        // packet was handed in: until this moment it is asked again while no packet arrives.
        #[cfg(all(target_os = "android", feature = "mediacodec"))]
        let mut decoder_drain_until: Option<std::time::Instant> = None;
        let log_timing = |report: Option<video_timing::VideoTimingReport>| {
            if let Some(report) = report {
                log::info!("viewer video timing: display={}, {}", display, report);
            }
        };
        let mut submit_presentation = |handler: &mut VideoHandler,
                                       frame: crate::resource_policy::PendingPresentation| {
            let render_submit_start = std::time::Instant::now();
            let render_outcome = video_callback(
                display, frame.stream_id, frame.frame_id, &mut handler.rgb,
                handler.texture.texture, frame.pixelbuffer,
            );
            if !frame.pixelbuffer
                && texture_watch.borrow_mut().offered(
                    render_outcome.submitted_bindings,
                    render_outcome.texture_refused_bindings,
                    std::time::Instant::now(),
                )
            {
                log::warn!(
                    "display {display}: the renderer took no GPU texture for {} s; decoding through RAM from now on",
                    texture_fallback::REFUSED_FOR.as_secs()
                );
                *texture_watch.borrow_mut() = Default::default();
                handler.give_up_texture_decoding();
                // The new decoder starts with a keyframe.
                let first_fallback = if movie_mode.load(std::sync::atomic::Ordering::Relaxed) {
                    MOVIE_KEYFRAME_FALLBACK_DELAY
                } else {
                    KEYFRAME_FALLBACK_DELAY
                };
                keyframe_wait
                    .lock()
                    .unwrap()
                    .begin(std::time::Instant::now(), first_fallback);
                session.refresh_video(display as _);
            }
            if let Some(report) = undrawn.borrow_mut().offered(
                frame.stream_id,
                render_outcome.any_submitted(),
                std::time::Instant::now(),
            ) {
                log::warn!(
                    "display {display}: no view drew the {} frames of stream {} decoded in the last {:.1} s (views for this display: {}, render targets missing or refused: {})",
                    report.frames,
                    report.stream_id,
                    report.undrawn_for.as_secs_f32(),
                    render_outcome.eligible_bindings,
                    render_outcome.rejected_bindings
                );
            }
            if render_outcome.any_submitted() {
                log_timing(
                    timing
                        .borrow_mut()
                        .record_presented(std::time::Instant::now()),
                );
                let mut feedback = video_feedback.lock().unwrap();
                feedback.record_render_submitted(
                    frame.stream_id, frame.frame_id, render_submit_start.elapsed(),
                    movie_playout::queue_depth_to_report(
                        video_queue.len(),
                        playout_behind.get(),
                    ),
                );
                #[cfg(all(target_os = "android", feature = "mediacodec"))]
                feedback.record_display_refresh(
                    scrap::mediacodec::output_surface_refresh_millihz(display),
                );
            }
            send_video_feedback(&session, &video_feedback, false);
        };
        loop {
            if session.video_suspended() {
                // The connection worker retires this decoder on the policy
                // transition. This guard also drains a race where a frame
                // was queued just before suspension became visible here.
                presentation.clear();
                video_handler.take();
                video_queue.clear();
                timing.borrow_mut().pause();
            }
            if let Some(handler) = video_handler.as_mut() {
                if !session.video_suspended() {
                    if let Some(attempt) =
                        handler.recover_decoder_if_due(std::time::Instant::now())
                    {
                        log::warn!(
                            "recover video decoder locally: display={}, format={:?}, attempt={}, fallback={}",
                            display,
                            handler.decoder.format(),
                            attempt,
                            handler.decoder_fallback
                        );
                        presentation.clear();
                        *decoder_backend.write().unwrap() = Some(handler.decoder_backend());
                        if !session.video_suspended() {
                            session.refresh_video(display as _);
                        }
                    }
                }
            }
            // A wait for a keyframe never lasts for ever: while it does, a full refresh is
            // asked for again, with a growing pause. The request that started the wait may
            // have been lost on the way.
            if !session.video_suspended() {
                let fallbacks = {
                    let mut wait = keyframe_wait.lock().unwrap();
                    wait.fallback_due(std::time::Instant::now())
                        .then(|| wait.fallbacks())
                };
                if let Some(fallbacks) = fallbacks {
                    log::warn!(
                        "No keyframe arrived in time; requesting a full refresh: display={}, request={}",
                        display,
                        fallbacks
                    );
                    session.refresh_video(display as _);
                }
            }
            // A coalesced final frame must be submitted even if the host goes
            // idle. With no pending output or recovery, block without polling.
            let now = std::time::Instant::now();
            let local_mode = session.local_resource_mode();
            if !session.video_suspended() {
                if let (Some(handler), Some(frame)) = (
                    video_handler.as_mut(), presentation.take_due(local_mode, now),
                ) {
                    submit_presentation(handler, frame);
                }
            }
            // The progress the rate limit held back goes out without waiting for the next
            // frame, which on a quiet desktop can be seconds away.
            let feedback_wait =
                send_trailing_video_feedback(&session, &video_feedback, std::time::Instant::now());
            let recovery_wait = video_handler
                .as_ref()
                .and_then(|handler| handler.recovery.wait_duration(now));
            let keyframe_wait_left = keyframe_wait.lock().unwrap().fallback_wait(now);
            #[cfg(all(target_os = "android", feature = "mediacodec"))]
            let decoder_drain_wait = match decoder_drain_until {
                Some(until) if now < until => Some(MEDIACODEC_DRAIN_POLL),
                _ => {
                    decoder_drain_until = None;
                    None
                }
            };
            #[cfg(not(all(target_os = "android", feature = "mediacodec")))]
            let decoder_drain_wait: Option<Duration> = None;
            let wait = [
                recovery_wait, keyframe_wait_left, presentation.wait_duration(local_mode, now),
                decoder_drain_wait, feedback_wait,
            ].into_iter().flatten().min();
            let received = match wait {
                Some(wait) => video_receiver.recv_timeout(wait),
                None => video_receiver
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
            };
            #[cfg(all(target_os = "android", feature = "mediacodec"))]
            if matches!(received, Err(RecvTimeoutError::Timeout)) && decoder_drain_until.is_some() {
                // No packet came: look for the frame the decoder still owes.
                if let Some(handler) = video_handler.as_mut() {
                    let drain_start = std::time::Instant::now();
                    let mut pixelbuffer = true;
                    match handler.drain_pending_output(&mut pixelbuffer) {
                        Ok(DecodeOutcome::FrameReady { frame_id }) => {
                            let stream_id = handler.stream_id;
                            let frame_id = frame_id.unwrap_or(handler.last_frame_id);
                            video_feedback.lock().unwrap().record_decoded(
                                stream_id,
                                frame_id,
                                drain_start.elapsed(),
                            );
                            presentation.queue(crate::resource_policy::PendingPresentation {
                                stream_id, frame_id, pixelbuffer,
                            });
                            if let Some(frame) = presentation.take_due(
                                session.local_resource_mode(), std::time::Instant::now(),
                            ) {
                                submit_presentation(handler, frame);
                            }
                        }
                        Ok(_) => {}
                        Err(err) => {
                            log::warn!("display {display}: asking the decoder for a pending frame failed: {err}");
                            decoder_drain_until = None;
                        }
                    }
                }
            }
            if let Ok(data) = received {
                match data {
                    MediaData::VideoQueue => {
                        if session.video_suspended() {
                            video_queue.clear();
                            continue;
                        }
                        let movie = movie_mode.load(std::sync::atomic::Ordering::Relaxed);
                        let first_fallback = if movie {
                            MOVIE_KEYFRAME_FALLBACK_DELAY
                        } else {
                            KEYFRAME_FALLBACK_DELAY
                        };
                        // Every frame, keyframe or not, comes out of the queue in the order
                        // it arrived; the message only says that the queue has something.
                        let (vf, keyframe, arrived_at) = match data {
                            MediaData::VideoQueue => {
                                let mut stale_drops = 0usize;
                                let selected = loop {
                                    let Some(popped) = video_queue.pop() else {
                                        break None;
                                    };
                                    if !popped.keyframe
                                        && movie
                                        && movie_video_frame_obsolete(
                                            &popped.frame,
                                            newest_capture_time_ms
                                                .load(std::sync::atomic::Ordering::Relaxed),
                                        )
                                    {
                                        stale_drops = stale_drops.saturating_add(1);
                                        continue;
                                    }
                                    break Some(popped);
                                };
                                let selected_keyframe =
                                    selected.as_ref().is_some_and(|popped| popped.keyframe);
                                if stale_drops > 0 && !selected_keyframe {
                                    // The remaining deltas reference the dropped ones;
                                    // decode again only from the requested keyframe.
                                    keyframe_wait
                                        .lock()
                                        .unwrap()
                                        .begin(std::time::Instant::now(), first_fallback);
                                    if !recover_movie_queue_drops(
                                        &session,
                                        &video_feedback,
                                        &movie_queue_refresh,
                                        display,
                                        stale_drops,
                                        "stale-obsolete",
                                    ) {
                                        session.refresh_video(display as _);
                                    }
                                }
                                let Some(popped) = selected else {
                                    continue;
                                };
                                if !popped.keyframe {
                                    let mut wait = keyframe_wait.lock().unwrap();
                                    if popped.after_gap {
                                        // The frame before this one was removed from the
                                        // queue: the chain of references is broken here.
                                        wait.begin(std::time::Instant::now(), first_fallback);
                                    }
                                    if wait.waiting() {
                                        continue;
                                    }
                                }
                                (popped.frame, popped.keyframe, popped.arrived_at)
                            }
                            _ => {
                                // unreachable!();
                                continue;
                            }
                        };
                        if keyframe {
                            // Only a keyframe that will be decoded ends the wait. One of a
                            // stream that is no longer current is dropped by the handler.
                            let current = video_handler.as_ref().map_or(true, |handler| {
                                decoder_recovery::frame_is_current(
                                    handler.stream_id,
                                    handler.last_frame_id,
                                    vf.stream_id,
                                    vf.frame_id,
                                )
                            });
                            if current {
                                keyframe_wait.lock().unwrap().keyframe_accepted();
                            }
                        }
                        let display = vf.display as usize;
                        let stream_id = vf.stream_id;
                        let frame_id = vf.frame_id;
                        let capture_time_ms = vf.capture_time_ms;
                        let start = std::time::Instant::now();
                        let format = CodecFormat::from(&vf);
                        if video_handler.is_none() {
                            let decoder_dimensions = session
                                .lc
                                .read()
                                .unwrap()
                                .peer_info
                                .as_ref()
                                .and_then(|peer_info| peer_info.displays.get(display))
                                .and_then(|display| {
                                    (display.width > 0 && display.height > 0).then_some((
                                        display.width as usize,
                                        display.height as usize,
                                    ))
                                });
                            let decoder_preference = scrap::codec::DecoderPreference::from_option(
                                &session
                                    .lc
                                    .read()
                                    .unwrap()
                                    .get_option(config::keys::OPTION_CODEC_PREFERENCE),
                            );
                            let mut handler = VideoHandler::new_with_preference_and_resource_mode(
                                format,
                                display,
                                decoder_dimensions,
                                decoder_preference,
                                session.local_resource_mode(),
                            );
                            let record_state = session.lc.read().unwrap().record_state;
                            let record_permission = session.lc.read().unwrap().record_permission;
                            let id = session.lc.read().unwrap().id.clone();
                            if record_state && record_permission {
                                handler.record_screen(true, id, display, is_view_camera);
                            }
                            *decoder_backend.write().unwrap() = Some(handler.decoder_backend());
                            video_handler = Some(handler);
                        }
                        if let Some(handler) = video_handler.as_mut() {
                            let mut pixelbuffer = true;
                            let mut tmp_chroma = None;
                            let format_changed = handler.decoder.format() != format;
                            if format_changed {
                                presentation.clear();
                            }
                            let decode_result =
                                handler.handle_frame(vf, &mut pixelbuffer, &mut tmp_chroma);
                            #[cfg(all(target_os = "android", feature = "mediacodec"))]
                            {
                                decoder_drain_until =
                                    Some(std::time::Instant::now() + MEDIACODEC_DRAIN_WINDOW);
                            }
                            log_timing(
                                timing
                                    .borrow_mut()
                                    .record_decode(start.elapsed(), std::time::Instant::now()),
                            );
                            match decode_result {
                                Ok(DecodeOutcome::FrameReady {
                                    frame_id: decoded_frame_id,
                                }) => {
                                    let decoded_frame_id = decoded_frame_id.unwrap_or(frame_id);
                                    let decode_time = start.elapsed();
                                    // Movie on a viewer without a platform presentation
                                    // clock: hold the decoded frame until it is due. The
                                    // frames that arrive meanwhile wait in the queue.
                                    let mut held = Duration::ZERO;
                                    if movie_playout::pacing_enabled(
                                        movie,
                                        &LocalConfig::get_option(
                                            config::keys::OPTION_MOVIE_PLAYOUT_PACING,
                                        ),
                                    ) && session.local_resource_mode() == ResourceMode::Normal
                                    {
                                        let refresh_millihz =
                                            movie_playout::viewer_display_refresh_millihz();
                                        let clock = movie_playout.get_or_insert_with(|| {
                                            movie_playout::MoviePlayout::new(
                                                refresh_millihz,
                                                arrived_at,
                                            )
                                        });
                                        clock.set_refresh_millihz(refresh_millihz);
                                        let playout = clock.schedule(capture_time_ms, arrived_at);
                                        let behind = movie_playout::backlog(
                                            capture_time_ms,
                                            newest_capture_time_ms
                                                .load(std::sync::atomic::Ordering::Relaxed),
                                        );
                                        playout_behind.set(Some(behind));
                                        let hold = movie_playout::hold(
                                            playout.due,
                                            std::time::Instant::now(),
                                            behind,
                                        );
                                        timing.borrow_mut().record_playout(
                                            hold.wait,
                                            hold.catching_up,
                                            playout.reset,
                                        );
                                        if !hold.wait.is_zero() {
                                            std::thread::sleep(hold.wait);
                                            held = hold.wait;
                                        }
                                    } else {
                                        movie_playout = None;
                                        playout_behind.set(None);
                                    }
                                    video_feedback.lock().unwrap().record_decoded(
                                        stream_id,
                                        decoded_frame_id,
                                        decode_time,
                                    );
                                    *decoder_backend.write().unwrap() =
                                        Some(handler.decoder_backend());
                                    *renderer.write().unwrap() =
                                        Some(if pixelbuffer { "rgba" } else { "texture" });
                                    let resolution = if pixelbuffer {
                                        Some((handler.rgb.w, handler.rgb.h))
                                    } else if handler.texture.w > 0 && handler.texture.h > 0 {
                                        Some((handler.texture.w, handler.texture.h))
                                    } else {
                                        None
                                    };
                                    if let Some(resolution) = resolution {
                                        let mut current = frame_resolution.write().unwrap();
                                        if *current != Some(resolution) {
                                            *current = Some(resolution);
                                        }
                                    }
                                    // Decode and record every input frame to preserve
                                    // inter-frame references. Coalesce only local output.
                                    presentation.queue(crate::resource_policy::PendingPresentation {
                                        stream_id, frame_id: decoded_frame_id, pixelbuffer,
                                    });
                                    if let Some(frame) = presentation.take_due(
                                        session.local_resource_mode(), std::time::Instant::now(),
                                    ) {
                                        submit_presentation(handler, frame);
                                    }
                                    send_video_feedback(&session, &video_feedback, false);

                                    // chroma
                                    if tmp_chroma.is_some() && last_chroma != tmp_chroma {
                                        last_chroma = tmp_chroma;
                                        *chroma.write().unwrap() = tmp_chroma;
                                    }

                                    // fps calculation
                                    // The time the frame was held is not time the decoder
                                    // needed; this number is the rate the decoder can do.
                                    fps_calculate(
                                        &mut skip_beginning,
                                        &fps,
                                        format_changed,
                                        start.elapsed().saturating_sub(held),
                                        &mut count,
                                        &mut duration,
                                    );
                                }
                                Err(e) => {
                                    log::warn!("display {display} decode failed; scheduling local recovery: {e}");
                                }
                                Ok(DecodeOutcome::NeedsKeyframe) => {
                                    *decoder_backend.write().unwrap() =
                                        Some(handler.decoder_backend());
                                }
                                Ok(
                                    DecodeOutcome::OutputPending | DecodeOutcome::InputBackpressure,
                                ) => {}
                            }
                        }
                    }
                    MediaData::Reset(decoder_dimensions) => {
                        presentation.clear();
                        if let Some(handler) = video_handler.as_mut() {
                            handler.set_resource_mode(session.local_resource_mode());
                            handler.decoder_preference =
                                scrap::codec::DecoderPreference::from_option(
                                    &session
                                        .lc
                                        .read()
                                        .unwrap()
                                        .get_option(config::keys::OPTION_CODEC_PREFERENCE),
                                );
                            handler.decoder_fallback = 0;
                            handler.reset(None, decoder_dimensions);
                            *decoder_backend.write().unwrap() = Some(handler.decoder_backend());
                        }
                    }
                    MediaData::RecordScreen(start) => {
                        let id = session.lc.read().unwrap().id.clone();
                        if let Some(handler) = video_handler.as_mut() {
                            handler.record_screen(start, id, display, is_view_camera);
                        }
                    }
                    _ => {}
                }
            } else if matches!(received, Err(RecvTimeoutError::Disconnected)) {
                break;
            }
        }
        log::info!("Video decoder loop exits");
    });
}

/// Start an audio thread
/// Return a audio [`MediaSender`]
pub fn start_audio_thread() -> MediaSender {
    let (audio_sender, audio_receiver) = mpsc::channel::<MediaData>();
    std::thread::spawn(move || {
        let mut audio_handler = AudioHandler::default();
        let mut dropped_frames: u64 = 0;
        while let Ok(data) = audio_receiver.recv() {
            // A blocked or slow audio device must not queue unbounded latency.
            let mut batch = vec![data];
            batch.extend(audio_receiver.try_iter());
            let (batch, dropped) = trim_audio_backlog(batch, MAX_QUEUED_AUDIO_FRAMES);
            if dropped > 0 {
                dropped_frames += dropped as u64;
                log::debug!(
                    "dropped {} late audio frames ({} total)",
                    dropped,
                    dropped_frames
                );
            }
            for data in batch {
                match data {
                    MediaData::AudioFrame(af) => {
                        audio_handler.handle_frame(*af);
                    }
                    MediaData::AudioFormat(f) => {
                        log::debug!("recved audio format, sample rate={}", f.sample_rate);
                        audio_handler.handle_format(f);
                    }
                    _ => {}
                }
            }
        }
        log::info!("Audio decoder loop exits");
    });
    audio_sender
}

/// About 200 ms of 10 ms Opus frames may wait for the audio device.
const MAX_QUEUED_AUDIO_FRAMES: usize = 20;

/// Drops the oldest audio frames beyond `max_frames`, keeping every
/// non-frame message (such as format changes) in order.
fn trim_audio_backlog(batch: Vec<MediaData>, max_frames: usize) -> (Vec<MediaData>, usize) {
    let frames = batch
        .iter()
        .filter(|data| matches!(data, MediaData::AudioFrame(_)))
        .count();
    let mut excess = frames.saturating_sub(max_frames);
    let dropped = excess;
    let kept = batch
        .into_iter()
        .filter(|data| {
            if excess > 0 && matches!(data, MediaData::AudioFrame(_)) {
                excess -= 1;
                false
            } else {
                true
            }
        })
        .collect();
    (kept, dropped)
}

#[inline]
fn fps_calculate(
    skip_beginning: &mut usize,
    fps: &Arc<RwLock<Option<usize>>>,
    format_changed: bool,
    elapsed: std::time::Duration,
    count: &mut usize,
    duration: &mut std::time::Duration,
) {
    if format_changed {
        *count = 0;
        *duration = std::time::Duration::ZERO;
        *skip_beginning = 0;
    }
    // // The first frame will be very slow
    if *skip_beginning < 3 {
        *skip_beginning += 1;
        return;
    }
    *duration += elapsed;
    *count += 1;
    let ms = duration.as_millis();
    if *count % 10 == 0 && ms > 0 {
        *fps.write().unwrap() = Some((*count as usize) * 1000 / (ms as usize));
    }
    // Clear to get real-time fps
    if *count >= 30 {
        *count = 0;
        *duration = Duration::ZERO;
    }
}

fn get_hwcodec_config() {
    #[cfg(all(feature = "hwcodec", not(target_os = "android")))]
    {
        let ready = scrap::hwcodec::HwCodecConfig::is_ready();
        // The local probe is independent from the service result. It is
        // isolated and single-flight, so this remains safe on every caller.
        scrap::hwcodec::ensure_local_hwcodec_config();
        #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
        if !ready {
            crate::ipc::request_hwcodec_config(0, false);
        }
    }
}

#[cfg(windows)]
fn sync_cpu_usage() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let t = std::thread::spawn(do_sync_cpu_usage);
        t.join().ok();
    });
}

#[cfg(windows)]
#[tokio::main(flavor = "current_thread")]
async fn do_sync_cpu_usage() {
    use crate::ipc::{connect, Data};
    let start = std::time::Instant::now();
    match connect(50, "").await {
        Ok(mut conn) => {
            if conn.send(&&Data::SyncWinCpuUsage(None)).await.is_ok() {
                if let Ok(Some(data)) = conn.next_timeout(50).await {
                    match data {
                        Data::SyncWinCpuUsage(cpu_usage) => {
                            hbb_common::platform::windows::sync_cpu_usage(cpu_usage);
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }
    log::info!("{:?} used to sync cpu usage", start.elapsed());
}

/// Whether the frames of `display` are shown by a presentation clock, so that the playout
/// delay of the Movie profile really applies: Android's decoder with output to a surface, or
/// the pacing of the decoder thread on a desktop viewer (`movie_playout`). Elsewhere a frame
/// is shown as soon as it is decoded.
pub(crate) fn movie_playout_clock_active(_display: usize, _resource_mode: ResourceMode) -> bool {
    #[cfg(all(target_os = "android", feature = "mediacodec"))]
    {
        scrap::mediacodec::output_surface_refresh_millihz(_display) > 0
    }
    #[cfg(not(all(target_os = "android", feature = "mediacodec")))]
    {
        // The decoder thread paces the frames itself, under the same conditions as there.
        // The caller asks only in full Movie mode.
        _resource_mode == ResourceMode::Normal
            && movie_playout::pacing_enabled(
                true,
                &LocalConfig::get_option(config::keys::OPTION_MOVIE_PLAYOUT_PACING),
            )
    }
}

/// Handle latency test.
///
/// # Arguments
///
/// * `t` - The latency test message.
/// * `peer` - The peer.
pub async fn handle_test_delay(t: TestDelay, peer: &mut Stream) {
    if !t.from_client {
        let mut msg_out = Message::new();
        msg_out.set_test_delay(t);
        allow_err!(peer.send(&msg_out).await);
    }
}

/// Whether is track pad scrolling.
#[inline]
#[cfg(all(target_os = "macos", not(feature = "flutter")))]
fn check_scroll_on_mac(mask: i32, x: i32, y: i32) -> bool {
    // flutter version we set mask type bit to 4 when track pad scrolling.
    if mask & 7 == crate::input::MOUSE_TYPE_TRACKPAD {
        return true;
    }
    if mask & 3 != crate::input::MOUSE_TYPE_WHEEL {
        return false;
    }
    let btn = mask >> 3;
    if y == -1 {
        btn != 0xff88 && btn != -0x780000
    } else if y == 1 {
        btn != 0x78 && btn != 0x780000
    } else if x != 0 {
        // No mouse support horizontal scrolling.
        true
    } else {
        false
    }
}

/// Send mouse data.
///
/// # Arguments
///
/// * `mask` - Mouse event.
///     * mask = buttons << 3 | type
///     * type, 1: down, 2: up, 3: wheel, 4: trackpad
///     * buttons, 1: left, 2: right, 4: middle
/// * `x` - X coordinate.
/// * `y` - Y coordinate.
/// * `alt` - Whether the alt key is pressed.
/// * `ctrl` - Whether the ctrl key is pressed.
/// * `shift` - Whether the shift key is pressed.
/// * `command` - Whether the command key is pressed.
/// * `interface` - The interface for sending data.
#[inline]
pub fn send_mouse(
    mask: i32,
    x: i32,
    y: i32,
    alt: bool,
    ctrl: bool,
    shift: bool,
    command: bool,
    interface: &impl Interface,
) {
    let mut msg_out = Message::new();
    let mut mouse_event = MouseEvent {
        mask,
        x,
        y,
        ..Default::default()
    };
    if alt {
        mouse_event.modifiers.push(ControlKey::Alt.into());
    }
    if shift {
        mouse_event.modifiers.push(ControlKey::Shift.into());
    }
    if ctrl {
        mouse_event.modifiers.push(ControlKey::Control.into());
    }
    if command {
        mouse_event.modifiers.push(ControlKey::Meta.into());
    }
    #[cfg(all(target_os = "macos", not(feature = "flutter")))]
    if check_scroll_on_mac(mask, x, y) {
        let factor = 3;
        mouse_event.mask = crate::input::MOUSE_TYPE_TRACKPAD;
        mouse_event.x *= factor;
        mouse_event.y *= factor;
    }
    msg_out.set_mouse_event(mouse_event);
    interface.send(Data::Message(msg_out));
}

#[inline]
pub fn send_pointer_device_event(
    mut evt: PointerDeviceEvent,
    alt: bool,
    ctrl: bool,
    shift: bool,
    command: bool,
    interface: &impl Interface,
) {
    let mut msg_out = Message::new();
    if alt {
        evt.modifiers.push(ControlKey::Alt.into());
    }
    if shift {
        evt.modifiers.push(ControlKey::Shift.into());
    }
    if ctrl {
        evt.modifiers.push(ControlKey::Control.into());
    }
    if command {
        evt.modifiers.push(ControlKey::Meta.into());
    }
    msg_out.set_pointer_device_event(evt);
    interface.send(Data::Message(msg_out));
}

/// Activate OS by sending mouse movement.
///
/// # Arguments
///
/// * `interface` - The interface for sending data.
/// * `send_left_click` - Whether to send a left click event.
fn activate_os(interface: &impl Interface, send_left_click: bool) {
    let left_down = MOUSE_BUTTON_LEFT << 3 | MOUSE_TYPE_DOWN;
    let left_up = MOUSE_BUTTON_LEFT << 3 | MOUSE_TYPE_UP;
    if send_left_click {
        send_mouse(left_up, 0, 0, false, false, false, false, interface);
    }
    std::thread::sleep(Duration::from_millis(50));
    send_mouse(0, 0, 0, false, false, false, false, interface);
    std::thread::sleep(Duration::from_millis(50));
    send_mouse(0, 3, 3, false, false, false, false, interface);
    if send_left_click {
        std::thread::sleep(Duration::from_millis(50));
        send_mouse(left_down, 0, 0, false, false, false, false, interface);
        send_mouse(left_up, 0, 0, false, false, false, false, interface);
    }
    /*
    let mut key_event = KeyEvent::new();
    // do not use Esc, which has problem with Linux
    key_event.set_control_key(ControlKey::RightArrow);
    key_event.press = true;
    let mut msg_out = Message::new();
    msg_out.set_key_event(key_event.clone());
    interface.send(Data::Message(msg_out.clone()));
    */
}

fn send_show_sign_in_key(interface: &impl Interface) {
    let mut key_event = KeyEvent::new();
    key_event.mode = KeyboardMode::Legacy.into();
    key_event.press = true;
    key_event.set_control_key(ControlKey::Return);
    let mut msg_out = Message::new();
    msg_out.set_key_event(key_event);
    interface.send(Data::Message(msg_out));
}

/// Input the OS's password.
///
/// # Arguments
///
/// * `p` - The password.
/// * `activate` - Whether to activate OS.
/// * `interface` - The interface for sending data.
pub fn input_os_password(p: String, activate: bool, interface: impl Interface) {
    std::thread::spawn(move || {
        _input_os_password(p, activate, interface);
    });
}

pub fn show_sign_in(interface: impl Interface) {
    std::thread::spawn(move || {
        activate_os(&interface, false);
        std::thread::sleep(Duration::from_millis(150));
        send_show_sign_in_key(&interface);
    });
}

/// Input the OS's password.
///
/// # Arguments
///
/// * `p` - The password.
/// * `activate` - Whether to activate OS.
/// * `interface` - The interface for sending data.
fn _input_os_password(p: String, activate: bool, interface: impl Interface) {
    let input_password = !p.is_empty();
    if activate {
        // Click event is used to bring up the password input box.
        // Empty activation is sent while waiting for the first image; it must not
        // click because an unlocked desktop would receive an unexpected context menu.
        activate_os(&interface, input_password);
        std::thread::sleep(Duration::from_millis(1200));
    }
    if !input_password {
        return;
    }
    let mut key_event = KeyEvent::new();
    key_event.mode = KeyboardMode::Legacy.into();
    key_event.press = true;
    let mut msg_out = Message::new();
    key_event.set_seq(p);
    msg_out.set_key_event(key_event.clone());
    interface.send(Data::Message(msg_out.clone()));
    key_event.set_control_key(ControlKey::Return);
    msg_out.set_key_event(key_event);
    interface.send(Data::Message(msg_out));
}

#[derive(Copy, Clone)]
struct LoginErrorMsgBox {
    msgtype: &'static str,
    title: &'static str,
    text: &'static str,
    try_again: bool,
}

lazy_static::lazy_static! {
    static ref LOGIN_ERROR_MAP: Arc<HashMap<&'static str, LoginErrorMsgBox>> = {
        let map = HashMap::from([(LOGIN_SCREEN_WAYLAND, LoginErrorMsgBox{
            msgtype: "error",
            title: "Login Error",
            text: "Login screen using Wayland is not supported",
            try_again: true,
        }), (LOGIN_MSG_DESKTOP_SESSION_NOT_READY, LoginErrorMsgBox{
            msgtype: "session-login",
            title: "",
            text: "",
            try_again: true,
        }), (LOGIN_MSG_DESKTOP_XSESSION_FAILED, LoginErrorMsgBox{
            msgtype: "session-re-login",
            title: "",
            text: "",
            try_again: true,
        }), (LOGIN_MSG_DESKTOP_SESSION_ANOTHER_USER, LoginErrorMsgBox{
            msgtype: "info-nocancel",
            title: "another_user_login_title_tip",
            text: "another_user_login_text_tip",
            try_again: false,
        }), (LOGIN_MSG_DESKTOP_XORG_NOT_FOUND, LoginErrorMsgBox{
            msgtype: "info-nocancel",
            title: "xorg_not_found_title_tip",
            text: "xorg_not_found_text_tip",
            try_again: true,
        }), (LOGIN_MSG_DESKTOP_NO_DESKTOP, LoginErrorMsgBox{
            msgtype: "info-nocancel",
            title: "no_desktop_title_tip",
            text: "no_desktop_text_tip",
            try_again: true,
        }), (LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_EMPTY, LoginErrorMsgBox{
            msgtype: "session-login-password",
            title: "",
            text: "",
            try_again: true,
        }), (LOGIN_MSG_DESKTOP_SESSION_NOT_READY_PASSWORD_WRONG, LoginErrorMsgBox{
            msgtype: "session-login-re-password",
            title: "",
            text: "",
            try_again: true,
        }), (LOGIN_MSG_NO_PASSWORD_ACCESS, LoginErrorMsgBox{
            msgtype: "wait-remote-accept-nook",
            title: "Prompt",
            text: "Please wait for the remote side to accept your session request...",
            try_again: true,
        })]);
        Arc::new(map)
    };
}

/// Handle login error.
/// Return true if the password is wrong, return false if there's an actual error.
pub fn handle_login_error(
    lc: Arc<RwLock<LoginConfigHandler>>,
    err: &str,
    interface: &impl Interface,
) -> bool {
    if err == LOGIN_MSG_PASSWORD_EMPTY {
        lc.write().unwrap().password = Default::default();
        interface.msgbox("input-password", "Password Required", "", "");
        true
    } else if err == LOGIN_MSG_PASSWORD_WRONG {
        lc.write().unwrap().password = Default::default();
        interface.msgbox("re-input-password", err, "Do you want to enter again?", "");
        true
    } else if err == LOGIN_MSG_2FA_WRONG || err == REQUIRE_2FA {
        let enabled = lc.read().unwrap().get_option("trust-this-device") == "Y";
        if enabled {
            lc.write()
                .unwrap()
                .set_option("trust-this-device".to_string(), "".to_string());
        }
        interface.msgbox("input-2fa", err, "", "");
        true
    } else if LOGIN_ERROR_MAP.contains_key(err) {
        if let Some(msgbox_info) = LOGIN_ERROR_MAP.get(err) {
            interface.msgbox(msgbox_info.msgtype, msgbox_info.title, msgbox_info.text, "");
            msgbox_info.try_again
        } else {
            // unreachable!
            false
        }
    } else {
        interface.msgbox("error", "Login Error", err, "");
        false
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn consume_local_switch_sides_uuid(id: &str, uuid: &Uuid) -> bool {
    let Ok(mut conn) = crate::ipc::connect(1000, "").await else {
        return false;
    };
    let uuid = uuid.to_string();
    if conn
        .send(&crate::ipc::Data::SwitchSidesUuid(
            uuid.clone(),
            id.to_owned(),
            None,
        ))
        .await
        .is_err()
    {
        return false;
    }
    match conn.next_timeout(1000).await {
        Ok(Some(crate::ipc::Data::SwitchSidesUuid(returned_uuid, returned_id, Some(true)))) => {
            returned_uuid == uuid && returned_id == id
        }
        _ => false,
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn fetch_local_switch_sides_uuid(id: &str) -> Option<Uuid> {
    let mut conn = crate::ipc::connect(1000, "").await.ok()?;
    conn.send(&crate::ipc::Data::SwitchSidesUuid(
        String::new(),
        id.to_owned(),
        None,
    ))
    .await
    .ok()?;
    match conn.next_timeout(1000).await {
        Ok(Some(crate::ipc::Data::SwitchSidesUuid(token, returned_id, Some(true))))
            if returned_id == id =>
        {
            Uuid::from_str(&token).ok()
        }
        _ => None,
    }
}

/// Handle hash message sent by peer.
/// Hash will be used for login.
///
/// # Arguments
///
/// * `lc` - Login config.
/// * `hash` - Hash sent by peer.
/// * `interface` - [`Interface`] for sending data.
/// * `peer` - [`Stream`] for communicating with peer.
pub async fn handle_hash(
    lc: Arc<RwLock<LoginConfigHandler>>,
    password_preset: &str,
    hash: Hash,
    interface: &impl Interface,
    peer: &mut Stream,
) {
    lc.write().unwrap().hash = hash.clone();
    // Take care of password application order

    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        let switch_token = lc.write().unwrap().switch_uuid.take();
        if let Some(switch_token) = switch_token {
            let id = lc.read().unwrap().id.clone();
            // `pending` means: ask the local server for the token kept for this
            // id; a literal uuid (older launcher) is verified instead.
            let uuid = if switch_token == "pending" {
                fetch_local_switch_sides_uuid(&id).await
            } else {
                match uuid::Uuid::from_str(&switch_token) {
                    Ok(uuid) if consume_local_switch_sides_uuid(&id, &uuid).await => Some(uuid),
                    _ => None,
                }
            };
            match uuid {
                Some(uuid) => {
                    lc.write().unwrap().allow_switch_back_once();
                    send_switch_login_request(lc.clone(), peer, uuid).await;
                    lc.write().unwrap().password_source = Default::default();
                    return;
                }
                None => log::warn!("Ignored untrusted switch_uuid"),
            }
        }
    }
    // last password
    let mut password = lc.read().unwrap().password.clone();
    // preset password
    if password.is_empty() {
        if !password_preset.is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(password_preset);
            hasher.update(&hash.salt);
            let res = hasher.finalize();
            password = res[..].into();
            lc.write().unwrap().password_source = Default::default();
        }
    }
    // shared password
    // Currently it's used only when click shared ab peer card
    let shared_password = lc.write().unwrap().shared_password.take();
    if let Some(shared_password) = shared_password {
        if !shared_password.is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(shared_password.clone());
            hasher.update(&hash.salt);
            let res = hasher.finalize();
            password = res[..].into();
            lc.write().unwrap().password_source = PasswordSource::SharedAb(shared_password);
        }
    }
    // peer config password
    if password.is_empty() {
        password = lc.read().unwrap().config.password.clone();
        if !password.is_empty() {
            lc.write().unwrap().password_source = Default::default();
        }
    }
    // personal ab password
    if password.is_empty() {
        try_get_password_from_personal_ab(lc.clone(), &mut password);
    }

    if password.is_empty() {
        let p = crate::ui_interface::get_builtin_option(keys::OPTION_DEFAULT_CONNECT_PASSWORD);
        if !p.is_empty() {
            let mut hasher = Sha256::new();
            hasher.update(p.clone());
            hasher.update(&hash.salt);
            let res = hasher.finalize();
            password = res[..].into();
            lc.write().unwrap().password_source = PasswordSource::SharedAb(p); // reuse SharedAb here
        }
    }

    lc.write().unwrap().password = password.clone();

    let is_terminal_admin = lc.read().unwrap().is_terminal_admin;
    let is_terminal = lc.read().unwrap().conn_type.eq(&ConnType::TERMINAL);
    if is_terminal && is_terminal_admin {
        if password.is_empty() {
            interface.msgbox("terminal-admin-login-password", "", "", "");
        } else {
            interface.msgbox("terminal-admin-login", "", "", "");
        }
        lc.write().unwrap().hash = hash;
        return;
    }

    let password = if password.is_empty() {
        // login without password, the remote side can click accept
        interface.msgbox("input-password", "Password Required", "", "");
        Vec::new()
    } else {
        let mut hasher = Sha256::new();
        hasher.update(&password);
        hasher.update(&hash.challenge);
        hasher.finalize()[..].into()
    };

    let is_terminal = lc.read().unwrap().conn_type.eq(&ConnType::TERMINAL);
    let (os_username, os_password) = if is_terminal {
        ("".to_owned(), "".to_owned())
    } else {
        (
            lc.read().unwrap().get_option("os-username"),
            lc.read().unwrap().get_option("os-password"),
        )
    };

    send_login(lc.clone(), os_username, os_password, password, peer).await;
    lc.write().unwrap().hash = hash;
}

#[inline]
fn try_get_password_from_personal_ab(lc: Arc<RwLock<LoginConfigHandler>>, password: &mut Vec<u8>) {
    let access_token = LocalConfig::get_option("access_token");
    let ab = config::Ab::load();
    if !access_token.is_empty() && access_token == ab.access_token {
        let id = lc.read().unwrap().id.clone();
        if let Some(ab) = ab.ab_entries.iter().find(|a| a.personal()) {
            if let Some(p) = ab
                .peers
                .iter()
                .find_map(|p| if p.id == id { Some(p) } else { None })
            {
                if let Ok(hash_password) = base64::decode(p.hash.clone(), base64::Variant::Original)
                {
                    if !hash_password.is_empty() {
                        *password = hash_password.clone();
                        lc.write().unwrap().password_source =
                            PasswordSource::PersonalAb(hash_password);
                    }
                }
            }
        }
    }
}

/// Send login message to peer.
///
/// # Arguments
///
/// * `lc` - Login config.
/// * `os_username` - OS username.
/// * `os_password` - OS password.
/// * `password` - Password.
/// * `peer` - [`Stream`] for communicating with peer.
async fn send_login(
    lc: Arc<RwLock<LoginConfigHandler>>,
    os_username: String,
    os_password: String,
    password: Vec<u8>,
    peer: &mut Stream,
) {
    let msg_out = lc
        .read()
        .unwrap()
        .create_login_msg(os_username, os_password, password);
    allow_err!(peer.send(&msg_out).await);
}

/// Handle login request made from ui.
///
/// # Arguments
///
/// * `lc` - Login config.
/// * `os_username` - OS username.
/// * `os_password` - OS password.
/// * `password` - Password.
/// * `remember` - Whether to remember password.
/// * `peer` - [`Stream`] for communicating with peer.
pub async fn handle_login_from_ui(
    lc: Arc<RwLock<LoginConfigHandler>>,
    os_username: String,
    os_password: String,
    password: String,
    remember: bool,
    peer: &mut Stream,
) {
    let mut hash_password = if password.is_empty() {
        let mut password2 = lc.read().unwrap().password.clone();
        if password2.is_empty() {
            password2 = lc.read().unwrap().config.password.clone();
            if !password2.is_empty() {
                lc.write().unwrap().password_source = Default::default();
            }
        }
        password2
    } else {
        lc.write().unwrap().password_source = Default::default();
        let mut hasher = Sha256::new();
        hasher.update(password);
        hasher.update(&lc.read().unwrap().hash.salt);
        let res = hasher.finalize();
        lc.write().unwrap().remember = remember;
        res[..].into()
    };
    lc.write().unwrap().password = hash_password.clone();
    let mut hasher2 = Sha256::new();
    hasher2.update(&hash_password[..]);
    hasher2.update(&lc.read().unwrap().hash.challenge);
    hash_password = hasher2.finalize()[..].to_vec();

    send_login(lc.clone(), os_username, os_password, hash_password, peer).await;
}

async fn send_switch_login_request(
    lc: Arc<RwLock<LoginConfigHandler>>,
    peer: &mut Stream,
    uuid: Uuid,
) {
    let mut msg_out = Message::new();
    msg_out.set_switch_sides_response(SwitchSidesResponse {
        uuid: Bytes::from(uuid.as_bytes().to_vec()),
        lr: hbb_common::protobuf::MessageField::some(
            lc.read()
                .unwrap()
                .create_login_msg("".to_owned(), "".to_owned(), vec![])
                .login_request()
                .to_owned(),
        ),
        ..Default::default()
    });
    allow_err!(peer.send(&msg_out).await);
}

/// Interface for client to send data and commands.
#[async_trait]
pub trait Interface: Send + Sync + Clone + 'static + Sized {
    /// Send message data to remote peer.
    fn send(&self, data: Data);
    fn msgbox(&self, msgtype: &str, title: &str, text: &str, link: &str);
    /// A message box whose text the remote peer chose. Our own security and
    /// credential prompts are never raised on its say-so.
    fn msgbox_from_peer(&self, msgtype: &str, title: &str, text: &str, link: &str) {
        let msgtype = if is_core_only_msgbox_type(msgtype) {
            log::warn!("Downgraded core-only message box type from the peer: {msgtype}");
            "info"
        } else {
            msgtype
        };
        self.msgbox(msgtype, title, text, link);
    }
    fn handle_login_error(&self, err: &str) -> bool;
    fn handle_peer_info(&self, pi: PeerInfo);
    fn set_multiple_windows_session(&self, sessions: Vec<WindowsSession>);
    fn on_error(&self, err: &str) {
        self.msgbox("error", "Error", err, "");
    }
    async fn handle_hash(&self, pass: &str, hash: Hash, peer: &mut Stream);
    async fn handle_login_from_ui(
        &self,
        os_username: String,
        os_password: String,
        password: String,
        remember: bool,
        peer: &mut Stream,
    );
    async fn handle_test_delay(&self, t: TestDelay, peer: &mut Stream);
    async fn confirm_peer_trust(
        &self,
        _peer: &str,
        _peer_id: &str,
        _fingerprint: &str,
        _trust_phrase: &str,
        _direct: bool,
        _context: &PeerTrustContext,
    ) -> ResultType<()> {
        bail!("Handshake failed: peer trust approval is not supported by this client UI")
    }
    async fn request_pairing_passphrase(
        &self,
        _peer: &str,
        _peer_id: &str,
        _direct: bool,
    ) -> ResultType<String> {
        bail!("Handshake failed: pairing passphrase input is not supported by this client UI")
    }

    fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>>;

    fn get_id(&self) -> String {
        self.get_lch().read().unwrap().id.clone()
    }

    fn is_force_relay(&self) -> bool {
        self.get_lch().read().unwrap().force_relay
    }

    fn update_direct(&self, direct: Option<bool>) {
        self.get_lch().write().unwrap().direct = direct;
    }

    fn update_received(&self, received: bool) {
        self.get_lch().write().unwrap().received = received;
    }

    fn on_establish_connection_error(&self, err: String) {
        if err == "Handshake failed: peer trust was not approved" {
            log::info!("Peer trust prompt was rejected for {}", self.get_id());
            return;
        }
        let title = "Connection Error";
        let text = err.to_string();
        let lc = self.get_lch();
        let direct = lc.read().unwrap().direct;
        let received = lc.read().unwrap().received;

        let mut relay_hint = false;
        let mut relay_hint_type = "relay-hint";
        // force relay
        let errno = errno::errno().0;
        log::error!("Connection closed: {err}({errno})");
        if direct == Some(true)
            && ((cfg!(windows) && (errno == 10054 || err.contains("10054")))
                || (!cfg!(windows) && (errno == 104 || err.contains("104")))
                || (!err.contains("Failed") && err.contains("deadline")))
        // deadline: https://github.com/rustdesk/rustdesk-server-pro/discussions/325, most likely comes from secure tcp timeout
        {
            relay_hint = true;
            if !received {
                relay_hint_type = "relay-hint2"
            }
        }

        // relay-hint
        if cfg!(feature = "flutter") && relay_hint {
            self.msgbox(relay_hint_type, title, &text, "");
        } else {
            self.msgbox("error", title, &text, "");
        }
    }
}

/// Data used by the client interface.
#[derive(Clone)]
pub enum Data {
    Close,
    Login((String, String, String, bool)),
    Message(Message),
    SendFiles((i32, JobType, String, String, i32, bool, bool)),
    RemoveDirAll((i32, String, bool, bool)),
    ConfirmDeleteFiles((i32, i32)),
    SetNoConfirm(i32),
    RemoveDir((i32, String)),
    RemoveFile((i32, String, i32, bool)),
    CreateDir((i32, String, bool)),
    CancelJob(i32),
    RemovePortForward(i32),
    AddPortForward((i32, String, i32)),
    #[cfg(all(target_os = "windows", not(feature = "flutter")))]
    ToggleClipboardFile,
    NewRDP,
    SetConfirmOverrideFile((i32, i32, bool, bool, bool)),
    AddJob((i32, JobType, String, String, i32, bool, bool)),
    ResumeJob((i32, bool)),
    RecordScreen(bool),
    ElevateDirect,
    ElevateWithLogon(String, String),
    NewVoiceCall,
    CloseVoiceCall,
    ResourcePolicyChanged,
    ResetDecoder(Option<usize>),
    DisplayIntent(DisplayMediaIntent),
    RenameFile((i32, String, String, bool)),
    TakeScreenshot((i32, String)),
}

/// Keycode for key events.
#[derive(Clone, Debug)]
pub enum Key {
    ControlKey(ControlKey),
    Chr(u32),
    _Raw(u32),
}

lazy_static::lazy_static! {
    pub static ref KEY_MAP: HashMap<&'static str, Key> =
    [
        ("VK_A", Key::Chr('a' as _)),
        ("VK_B", Key::Chr('b' as _)),
        ("VK_C", Key::Chr('c' as _)),
        ("VK_D", Key::Chr('d' as _)),
        ("VK_E", Key::Chr('e' as _)),
        ("VK_F", Key::Chr('f' as _)),
        ("VK_G", Key::Chr('g' as _)),
        ("VK_H", Key::Chr('h' as _)),
        ("VK_I", Key::Chr('i' as _)),
        ("VK_J", Key::Chr('j' as _)),
        ("VK_K", Key::Chr('k' as _)),
        ("VK_L", Key::Chr('l' as _)),
        ("VK_M", Key::Chr('m' as _)),
        ("VK_N", Key::Chr('n' as _)),
        ("VK_O", Key::Chr('o' as _)),
        ("VK_P", Key::Chr('p' as _)),
        ("VK_Q", Key::Chr('q' as _)),
        ("VK_R", Key::Chr('r' as _)),
        ("VK_S", Key::Chr('s' as _)),
        ("VK_T", Key::Chr('t' as _)),
        ("VK_U", Key::Chr('u' as _)),
        ("VK_V", Key::Chr('v' as _)),
        ("VK_W", Key::Chr('w' as _)),
        ("VK_X", Key::Chr('x' as _)),
        ("VK_Y", Key::Chr('y' as _)),
        ("VK_Z", Key::Chr('z' as _)),
        ("VK_0", Key::Chr('0' as _)),
        ("VK_1", Key::Chr('1' as _)),
        ("VK_2", Key::Chr('2' as _)),
        ("VK_3", Key::Chr('3' as _)),
        ("VK_4", Key::Chr('4' as _)),
        ("VK_5", Key::Chr('5' as _)),
        ("VK_6", Key::Chr('6' as _)),
        ("VK_7", Key::Chr('7' as _)),
        ("VK_8", Key::Chr('8' as _)),
        ("VK_9", Key::Chr('9' as _)),
        ("VK_COMMA", Key::Chr(',' as _)),
        ("VK_SLASH", Key::Chr('/' as _)),
        ("VK_SEMICOLON", Key::Chr(';' as _)),
        ("VK_QUOTE", Key::Chr('\'' as _)),
        ("VK_LBRACKET", Key::Chr('[' as _)),
        ("VK_RBRACKET", Key::Chr(']' as _)),
        ("VK_BACKSLASH", Key::Chr('\\' as _)),
        ("VK_MINUS", Key::Chr('-' as _)),
        ("VK_PLUS", Key::Chr('=' as _)), // it is =, but sciter return VK_PLUS
        ("VK_DIVIDE", Key::ControlKey(ControlKey::Divide)), // numpad
        ("VK_MULTIPLY", Key::ControlKey(ControlKey::Multiply)), // numpad
        ("VK_SUBTRACT", Key::ControlKey(ControlKey::Subtract)), // numpad
        ("VK_ADD", Key::ControlKey(ControlKey::Add)), // numpad
        ("VK_DECIMAL", Key::ControlKey(ControlKey::Decimal)), // numpad
        ("VK_F1", Key::ControlKey(ControlKey::F1)),
        ("VK_F2", Key::ControlKey(ControlKey::F2)),
        ("VK_F3", Key::ControlKey(ControlKey::F3)),
        ("VK_F4", Key::ControlKey(ControlKey::F4)),
        ("VK_F5", Key::ControlKey(ControlKey::F5)),
        ("VK_F6", Key::ControlKey(ControlKey::F6)),
        ("VK_F7", Key::ControlKey(ControlKey::F7)),
        ("VK_F8", Key::ControlKey(ControlKey::F8)),
        ("VK_F9", Key::ControlKey(ControlKey::F9)),
        ("VK_F10", Key::ControlKey(ControlKey::F10)),
        ("VK_F11", Key::ControlKey(ControlKey::F11)),
        ("VK_F12", Key::ControlKey(ControlKey::F12)),
        ("VK_ENTER", Key::ControlKey(ControlKey::Return)),
        ("VK_CANCEL", Key::ControlKey(ControlKey::Cancel)),
        ("VK_BACK", Key::ControlKey(ControlKey::Backspace)),
        ("VK_TAB", Key::ControlKey(ControlKey::Tab)),
        ("VK_CLEAR", Key::ControlKey(ControlKey::Clear)),
        ("VK_RETURN", Key::ControlKey(ControlKey::Return)),
        ("VK_SHIFT", Key::ControlKey(ControlKey::Shift)),
        ("VK_CONTROL", Key::ControlKey(ControlKey::Control)),
        ("VK_MENU", Key::ControlKey(ControlKey::Alt)),
        ("VK_PAUSE", Key::ControlKey(ControlKey::Pause)),
        ("VK_CAPITAL", Key::ControlKey(ControlKey::CapsLock)),
        ("VK_KANA", Key::ControlKey(ControlKey::Kana)),
        ("VK_HANGUL", Key::ControlKey(ControlKey::Hangul)),
        ("VK_JUNJA", Key::ControlKey(ControlKey::Junja)),
        ("VK_FINAL", Key::ControlKey(ControlKey::Final)),
        ("VK_HANJA", Key::ControlKey(ControlKey::Hanja)),
        ("VK_KANJI", Key::ControlKey(ControlKey::Kanji)),
        ("VK_ESCAPE", Key::ControlKey(ControlKey::Escape)),
        ("VK_CONVERT", Key::ControlKey(ControlKey::Convert)),
        ("VK_SPACE", Key::ControlKey(ControlKey::Space)),
        ("VK_PRIOR", Key::ControlKey(ControlKey::PageUp)),
        ("VK_NEXT", Key::ControlKey(ControlKey::PageDown)),
        ("VK_END", Key::ControlKey(ControlKey::End)),
        ("VK_HOME", Key::ControlKey(ControlKey::Home)),
        ("VK_LEFT", Key::ControlKey(ControlKey::LeftArrow)),
        ("VK_UP", Key::ControlKey(ControlKey::UpArrow)),
        ("VK_RIGHT", Key::ControlKey(ControlKey::RightArrow)),
        ("VK_DOWN", Key::ControlKey(ControlKey::DownArrow)),
        ("VK_SELECT", Key::ControlKey(ControlKey::Select)),
        ("VK_PRINT", Key::ControlKey(ControlKey::Print)),
        ("VK_EXECUTE", Key::ControlKey(ControlKey::Execute)),
        ("VK_SNAPSHOT", Key::ControlKey(ControlKey::Snapshot)),
        ("VK_SCROLL", Key::ControlKey(ControlKey::Scroll)),
        ("VK_INSERT", Key::ControlKey(ControlKey::Insert)),
        ("VK_DELETE", Key::ControlKey(ControlKey::Delete)),
        ("VK_HELP", Key::ControlKey(ControlKey::Help)),
        ("VK_SLEEP", Key::ControlKey(ControlKey::Sleep)),
        ("VK_SEPARATOR", Key::ControlKey(ControlKey::Separator)),
        ("VK_NUMPAD0", Key::ControlKey(ControlKey::Numpad0)),
        ("VK_NUMPAD1", Key::ControlKey(ControlKey::Numpad1)),
        ("VK_NUMPAD2", Key::ControlKey(ControlKey::Numpad2)),
        ("VK_NUMPAD3", Key::ControlKey(ControlKey::Numpad3)),
        ("VK_NUMPAD4", Key::ControlKey(ControlKey::Numpad4)),
        ("VK_NUMPAD5", Key::ControlKey(ControlKey::Numpad5)),
        ("VK_NUMPAD6", Key::ControlKey(ControlKey::Numpad6)),
        ("VK_NUMPAD7", Key::ControlKey(ControlKey::Numpad7)),
        ("VK_NUMPAD8", Key::ControlKey(ControlKey::Numpad8)),
        ("VK_NUMPAD9", Key::ControlKey(ControlKey::Numpad9)),
        ("Apps", Key::ControlKey(ControlKey::Apps)),
        ("Meta", Key::ControlKey(ControlKey::Meta)),
        ("RAlt", Key::ControlKey(ControlKey::RAlt)),
        ("RWin", Key::ControlKey(ControlKey::RWin)),
        ("RControl", Key::ControlKey(ControlKey::RControl)),
        ("RShift", Key::ControlKey(ControlKey::RShift)),
        ("CTRL_ALT_DEL", Key::ControlKey(ControlKey::CtrlAltDel)),
        ("LOCK_SCREEN", Key::ControlKey(ControlKey::LockScreen)),
    ].iter().cloned().collect();
}

/// Check if the given message is an error and can be retried.
///
/// # Arguments
///
/// * `msgtype` - The message type.
/// * `title` - The title of the message.
/// * `text` - The text of the message.
#[inline]
pub fn check_if_retry(msgtype: &str, title: &str, text: &str, retry_for_relay: bool) -> bool {
    msgtype == "error"
        && title == "Connection Error"
        && ((text.contains("10054") || text.contains("104")) && retry_for_relay
            || (!text.to_lowercase().contains("offline")
                && !text.to_lowercase().contains("not exist")
                && (!text.to_lowercase().contains("handshake")
                    // https://github.com/snapview/tungstenite-rs/blob/e7e060a89a72cb08e31c25a6c7284dc1bd982e23/src/error.rs#L248
                    || text
                        .to_lowercase()
                        .contains("connection reset without closing handshake") && use_ws())
                && !text.to_lowercase().contains("failed")
                && !text.to_lowercase().contains("resolve")
                && !text.to_lowercase().contains("mismatch")
                && !text.to_lowercase().contains("manually")
                && !text.to_lowercase().contains("restricted")
                && !text.to_lowercase().contains("not allowed")))
}

pub async fn hc_connection(
    feedback: i32,
    rendezvous_server: String,
    token: &str,
) -> Option<tokio::sync::mpsc::UnboundedSender<()>> {
    if feedback == 0 || rendezvous_server.is_empty() || token.is_empty() {
        return None;
    }
    let (tx, rx) = unbounded_channel::<()>();
    let token = token.to_owned();
    tokio::spawn(async move {
        allow_err!(hc_connection_(rendezvous_server, rx, token).await);
    });
    Some(tx)
}

async fn hc_connection_(
    rendezvous_server: String,
    mut rx: UnboundedReceiver<()>,
    token: String,
) -> ResultType<()> {
    let mut timer = crate::rustdesk_interval(interval(crate::TIMER_OUT));
    let mut last_recv_msg = Instant::now();
    let mut keep_alive = crate::DEFAULT_KEEP_ALIVE;

    let host = check_port(&rendezvous_server, RENDEZVOUS_PORT);
    let mut conn = connect_tcp(host.clone(), CONNECT_TIMEOUT).await?;
    let key = crate::get_key(true).await;
    crate::secure_tcp(&mut conn, &key).await?;
    let mut msg_out = RendezvousMessage::new();
    msg_out.set_hc(HealthCheck {
        token,
        ..Default::default()
    });
    conn.send(&msg_out).await?;
    loop {
        tokio::select! {
            res = rx.recv() => {
                if res.is_none() {
                    log::debug!("HC connection is closed as controlling connection exits");
                    break;
                }
            }
            res = conn.next() => {
                last_recv_msg = Instant::now();
                let bytes = res.ok_or_else(|| anyhow!("Rendezvous connection is reset by the peer"))??;
                if bytes.is_empty() {
                    conn.send_bytes(bytes::Bytes::new()).await?;
                    continue; // heartbeat
                }
                let msg = RendezvousMessage::parse_from_bytes(&bytes)?;
                match msg.union {
                    Some(rendezvous_message::Union::RegisterPkResponse(rpr)) => {
                        if rpr.keep_alive > 0 {
                            keep_alive = rpr.keep_alive * 1000;
                            log::info!("keep_alive: {}ms", keep_alive);
                        }
                    }
                    _ => {}
                }
            }
            _  = timer.tick() => {
                // https://www.emqx.com/en/blog/mqtt-keep-alive
                if last_recv_msg.elapsed().as_millis() as u64 > keep_alive as u64 * 3 / 2 {
                    bail!("HC connection is timeout");
                }
            }
        }
    }
    Ok(())
}

pub mod peer_online {
    use hbb_common::{
        anyhow::{bail, Context},
        config::{Config, CONNECT_TIMEOUT, READ_TIMEOUT, RELAY_PORT},
        log,
        rendezvous_proto::*,
        sleep,
        socket_client::{connect_tcp, connect_tcp_local},
        tokio::task::JoinSet,
        ResultType, Stream,
    };
    use std::{
        collections::HashMap,
        sync::Mutex,
        time::{Duration, Instant},
    };

    const DIRECT_PROBE_TIMEOUT_MS: u64 = 1_000;
    const DIRECT_PROBE_CONCURRENCY: usize = 8;
    const DIRECT_STATUS_CACHE_TTL: Duration = Duration::from_secs(20);
    const DIRECT_STATUS_CACHE_RETENTION: Duration = Duration::from_secs(300);
    const MAX_DIRECT_STATUS_CACHE_ENTRIES: usize = 1_024;

    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub enum PeerOnlineState {
        Online,
        Offline,
        Unknown,
    }

    impl PeerOnlineState {
        pub fn as_str(self) -> &'static str {
            match self {
                Self::Online => "online",
                Self::Offline => "offline",
                Self::Unknown => "unknown",
            }
        }
    }

    #[derive(Clone, Copy)]
    struct CachedDirectStatus {
        online: bool,
        checked_at: Instant,
    }

    lazy_static::lazy_static! {
        static ref DIRECT_STATUS_CACHE: Mutex<HashMap<String, CachedDirectStatus>> =
            Mutex::new(HashMap::new());
        static ref ACTIVE_DIRECT_SESSIONS: Mutex<HashMap<String, usize>> =
            Mutex::new(HashMap::new());
    }

    pub(super) struct DirectPeerSessionGuard {
        peer: String,
    }

    impl Drop for DirectPeerSessionGuard {
        fn drop(&mut self) {
            let mut sessions = ACTIVE_DIRECT_SESSIONS.lock().unwrap();
            if let Some(count) = sessions.get_mut(&self.peer) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    sessions.remove(&self.peer);
                }
            }
        }
    }

    pub(super) fn is_direct_peer(peer: &str) -> bool {
        hbb_common::is_ip_str(peer) || hbb_common::is_domain_port_str(peer)
    }

    fn direct_connect_addr(peer: &str) -> Option<String> {
        if hbb_common::is_ip_str(peer) {
            Some(crate::check_port(peer, RELAY_PORT + 1))
        } else if hbb_common::is_domain_port_str(peer) {
            Some(peer.to_owned())
        } else {
            None
        }
    }

    fn cache_direct_status(peer: String, online: bool) {
        let now = Instant::now();
        let mut cache = DIRECT_STATUS_CACHE.lock().unwrap();
        cache.retain(|_, status| {
            now.saturating_duration_since(status.checked_at) <= DIRECT_STATUS_CACHE_RETENTION
        });
        if cache.len() >= MAX_DIRECT_STATUS_CACHE_ENTRIES && !cache.contains_key(&peer) {
            if let Some(oldest) = cache
                .iter()
                .min_by_key(|(_, status)| status.checked_at)
                .map(|(peer, _)| peer.clone())
            {
                cache.remove(&oldest);
            }
        }
        cache.insert(
            peer,
            CachedDirectStatus {
                online,
                checked_at: now,
            },
        );
    }

    fn cached_direct_status(peer: &str) -> Option<bool> {
        if has_active_direct_session(peer) {
            return Some(true);
        }
        let now = Instant::now();
        DIRECT_STATUS_CACHE
            .lock()
            .unwrap()
            .get(peer)
            .filter(|status| {
                now.saturating_duration_since(status.checked_at) <= DIRECT_STATUS_CACHE_TTL
            })
            .map(|status| status.online)
    }

    pub(super) fn record_direct_peer_reachable(peer: &str) {
        if is_direct_peer(peer) {
            cache_direct_status(peer.to_owned(), true);
        }
    }

    fn has_active_direct_session(peer: &str) -> bool {
        ACTIVE_DIRECT_SESSIONS
            .lock()
            .unwrap()
            .get(peer)
            .copied()
            .unwrap_or_default()
            > 0
    }

    pub(super) fn track_direct_peer_session(peer: &str) -> Option<DirectPeerSessionGuard> {
        if !is_direct_peer(peer) {
            return None;
        }
        {
            let mut sessions = ACTIVE_DIRECT_SESSIONS.lock().unwrap();
            *sessions.entry(peer.to_owned()).or_default() += 1;
        }
        record_direct_peer_reachable(peer);
        Some(DirectPeerSessionGuard {
            peer: peer.to_owned(),
        })
    }

    fn partition_peer_ids(ids: Vec<String>) -> (Vec<String>, Vec<String>) {
        ids.into_iter().partition(|peer| is_direct_peer(peer))
    }

    async fn probe_direct_peer(peer: &str) -> bool {
        let Some(connect_addr) = direct_connect_addr(peer) else {
            return false;
        };
        connect_tcp_local(connect_addr, None, DIRECT_PROBE_TIMEOUT_MS)
            .await
            .is_ok()
    }

    async fn query_direct_states(ids: Vec<String>) -> (Vec<String>, Vec<String>) {
        let mut onlines = Vec::new();
        let mut offlines = Vec::new();
        let mut uncached = Vec::new();
        let mut probes = JoinSet::new();

        for peer in ids {
            if let Some(online) = cached_direct_status(&peer) {
                if online {
                    onlines.push(peer);
                } else {
                    offlines.push(peer);
                }
                continue;
            }
            uncached.push(peer);
        }

        let mut pending = uncached.into_iter();
        for peer in pending.by_ref().take(DIRECT_PROBE_CONCURRENCY) {
            probes.spawn(async move {
                let online = probe_direct_peer(&peer).await;
                (peer, online)
            });
        }

        while let Some(result) = probes.join_next().await {
            match result {
                Ok((peer, online)) => {
                    let online = online || has_active_direct_session(&peer);
                    cache_direct_status(peer.clone(), online);
                    if online {
                        onlines.push(peer);
                    } else {
                        offlines.push(peer);
                    }
                }
                Err(error) => log::debug!("Direct peer status probe task failed: {error}"),
            }
            if let Some(peer) = pending.next() {
                probes.spawn(async move {
                    let online = probe_direct_peer(&peer).await;
                    (peer, online)
                });
            }
        }

        (onlines, offlines)
    }

    pub async fn query_peer_online_state(peer: String, force_refresh: bool) -> PeerOnlineState {
        if is_direct_peer(&peer) {
            if has_active_direct_session(&peer) {
                return PeerOnlineState::Online;
            }
            if !force_refresh {
                if let Some(online) = cached_direct_status(&peer) {
                    return if online {
                        PeerOnlineState::Online
                    } else {
                        PeerOnlineState::Offline
                    };
                }
            }
            let online = probe_direct_peer(&peer).await;
            cache_direct_status(peer, online);
            return if online {
                PeerOnlineState::Online
            } else {
                PeerOnlineState::Offline
            };
        }

        let ids = vec![peer.clone()];
        match query_online_states_(&ids, Duration::from_millis(3_000)).await {
            Ok((onlines, offlines)) => {
                if onlines.iter().any(|id| id == &peer) {
                    PeerOnlineState::Online
                } else if offlines.iter().any(|id| id == &peer) {
                    PeerOnlineState::Offline
                } else {
                    PeerOnlineState::Unknown
                }
            }
            Err(error) => {
                log::debug!("Failed to probe peer {peer} availability: {error}");
                PeerOnlineState::Unknown
            }
        }
    }

    pub async fn query_online_states<F: FnOnce(Vec<String>, Vec<String>)>(ids: Vec<String>, f: F) {
        let test = false;
        if test {
            sleep(1.5).await;
            let mut onlines = ids;
            let offlines = onlines.drain((onlines.len() / 2)..).collect();
            f(onlines, offlines)
        } else {
            let (direct_ids, rendezvous_ids) = partition_peer_ids(ids);
            let (mut onlines, mut offlines) = query_direct_states(direct_ids).await;
            let query_timeout = std::time::Duration::from_millis(3_000);
            if !rendezvous_ids.is_empty() {
                match query_online_states_(&rendezvous_ids, query_timeout).await {
                    Ok((mut rendezvous_onlines, mut rendezvous_offlines)) => {
                        onlines.append(&mut rendezvous_onlines);
                        offlines.append(&mut rendezvous_offlines);
                    }
                    Err(error) => {
                        log::debug!("Failed to query rendezvous peer states: {error}");
                    }
                }
            }
            f(onlines, offlines);
        }
    }

    async fn create_online_stream() -> ResultType<Stream> {
        let (rendezvous_server, _servers, _contained) =
            crate::get_rendezvous_server(READ_TIMEOUT).await;
        if rendezvous_server.is_empty() {
            bail!("No rendezvous server configured");
        }
        let tmp: Vec<&str> = rendezvous_server.split(":").collect();
        if tmp.len() != 2 {
            bail!("Invalid server address: {}", rendezvous_server);
        }
        let port: u16 = tmp[1].parse()?;
        if port == 0 {
            bail!("Invalid server address: {}", rendezvous_server);
        }
        let online_server = format!("{}:{}", tmp[0], port - 1);
        connect_tcp(online_server, CONNECT_TIMEOUT).await
    }

    async fn query_online_states_(
        ids: &[String],
        timeout: std::time::Duration,
    ) -> ResultType<(Vec<String>, Vec<String>)> {
        let mut msg_out = RendezvousMessage::new();
        let licence_key = crate::get_key(true).await;
        msg_out.set_online_request(OnlineRequest {
            id: Config::get_id(),
            peers: ids.to_vec(),
            licence_key,
            ..Default::default()
        });

        let mut socket = create_online_stream()
            .await
            .context("Failed to create peers online stream")?;
        // TODO: Use long connections to avoid socket creation
        // If we use a Arc<Mutex<Option<FramedStream>>> to hold and reuse the previous socket,
        // we may face the following error:
        // An established connection was aborted by the software in your host machine. (os error 10053)
        socket
            .send(&msg_out)
            .await
            .context("Failed to send peers online states query")?;
        // Retry for 2 times to get the online response
        for _ in 0..2 {
            if let Some(msg_in) =
                crate::get_next_nonkeyexchange_msg(&mut socket, Some(timeout.as_millis() as _))
                    .await
            {
                match msg_in.union {
                    Some(rendezvous_message::Union::OnlineResponse(online_response)) => {
                        return decode_online_states(ids, &online_response.states);
                    }
                    _ => {
                        // ignore
                    }
                }
            } else {
                // TODO: Make sure socket closed?
                bail!("Online stream receives None");
            }
        }

        bail!("Failed to query online states, no online response");
    }

    fn decode_online_states(
        ids: &[String],
        states: &[u8],
    ) -> ResultType<(Vec<String>, Vec<String>)> {
        let required_state_bytes = (ids.len() + 7) / 8;
        if states.len() < required_state_bytes {
            bail!(
                "Online response state bitmap is too short: expected at least {}, got {}",
                required_state_bytes,
                states.len()
            );
        }
        let mut onlines = Vec::new();
        let mut offlines = Vec::new();
        for (index, id) in ids.iter().enumerate() {
            // Server presence bits are encoded from the most significant bit.
            let bit_value = 0x01 << (7 - index % 8);
            if (states[index / 8] & bit_value) == bit_value {
                onlines.push(id.clone());
            } else {
                offlines.push(id.clone());
            }
        }
        Ok((onlines, offlines))
    }

    #[cfg(test)]
    mod tests {
        use hbb_common::tokio;

        #[test]
        fn test_direct_status_partitions_direct_and_rendezvous_peers() {
            let (direct, rendezvous) = super::partition_peer_ids(vec![
                "192.0.2.10".to_owned(),
                "example.invalid:32100".to_owned(),
                "123456789".to_owned(),
            ]);
            assert_eq!(direct, ["192.0.2.10", "example.invalid:32100"]);
            assert_eq!(rendezvous, ["123456789"]);
            assert_eq!(
                super::direct_connect_addr("192.0.2.10"),
                Some(format!("192.0.2.10:{}", hbb_common::config::RELAY_PORT + 1))
            );
            assert_eq!(
                super::direct_connect_addr("example.invalid:32100"),
                Some("example.invalid:32100".to_owned())
            );
            assert_eq!(super::direct_connect_addr("123456789"), None);
        }

        #[test]
        fn test_direct_status_rejects_short_bitmap() {
            let ids = (0..9).map(|value| value.to_string()).collect::<Vec<_>>();
            assert!(super::decode_online_states(&ids, &[0xff]).is_err());
        }

        #[test]
        fn test_direct_status_decodes_bitmap_in_peer_order() {
            let ids = ["one".to_owned(), "two".to_owned(), "three".to_owned()];
            let (onlines, offlines) =
                super::decode_online_states(&ids, &[0b1010_0000]).expect("valid bitmap");
            assert_eq!(onlines, ["one", "three"]);
            assert_eq!(offlines, ["two"]);
        }

        #[tokio::test]
        async fn test_direct_status_reports_listening_endpoint_online() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let endpoint = listener.local_addr().expect("listener address").to_string();
            let accept = tokio::spawn(async move {
                listener.accept().await.expect("accept probe");
            });

            assert!(super::probe_direct_peer(&endpoint).await);
            accept.await.expect("probe accept task");
        }

        #[tokio::test]
        async fn test_direct_status_reports_refused_endpoint_offline() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let endpoint = listener.local_addr().expect("listener address").to_string();
            drop(listener);

            assert!(!super::probe_direct_peer(&endpoint).await);
        }

        #[tokio::test]
        async fn test_forced_direct_probe_bypasses_cached_offline_state() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let endpoint = listener.local_addr().expect("listener address").to_string();
            super::cache_direct_status(endpoint.clone(), false);

            assert_eq!(
                super::query_peer_online_state(endpoint.clone(), false).await,
                super::PeerOnlineState::Offline
            );

            let accept = tokio::spawn(async move {
                listener.accept().await.expect("accept forced probe");
            });
            assert_eq!(
                super::query_peer_online_state(endpoint, true).await,
                super::PeerOnlineState::Online
            );
            accept.await.expect("forced probe accept task");
        }

        #[test]
        fn test_peer_online_state_wire_values_are_stable() {
            assert_eq!(super::PeerOnlineState::Online.as_str(), "online");
            assert_eq!(super::PeerOnlineState::Offline.as_str(), "offline");
            assert_eq!(super::PeerOnlineState::Unknown.as_str(), "unknown");
        }

        #[tokio::test]
        async fn test_direct_status_query_does_not_require_rendezvous() {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind listener");
            let endpoint = listener.local_addr().expect("listener address").to_string();
            let expected_endpoint = endpoint.clone();
            let accept = tokio::spawn(async move {
                listener.accept().await.expect("accept probe");
            });
            let mut result = None;

            super::query_online_states(vec![endpoint], |onlines, offlines| {
                result = Some((onlines, offlines));
            })
            .await;

            accept.await.expect("probe accept task");
            let (onlines, offlines) = result.expect("online-state callback");
            assert_eq!(onlines, [expected_endpoint]);
            assert!(offlines.is_empty());
        }

        #[test]
        fn test_direct_status_successful_session_updates_cache() {
            let peer = "192.0.2.20:32101";
            super::record_direct_peer_reachable(peer);
            assert_eq!(super::cached_direct_status(peer), Some(true));
        }

        #[test]
        fn test_direct_status_active_session_is_authoritative() {
            let peer = "192.0.2.21:32101";
            super::cache_direct_status(peer.to_owned(), false);
            let first = super::track_direct_peer_session(peer).expect("direct peer session");
            let second =
                super::track_direct_peer_session(peer).expect("second direct peer session");

            assert!(super::has_active_direct_session(peer));
            assert_eq!(super::cached_direct_status(peer), Some(true));
            drop(first);
            assert!(super::has_active_direct_session(peer));
            drop(second);
            assert!(!super::has_active_direct_session(peer));
        }

        #[tokio::test]
        async fn test_query_onlines() {
            super::query_online_states(
                vec![
                    "152183996".to_owned(),
                    "165782066".to_owned(),
                    "155323351".to_owned(),
                    "460952777".to_owned(),
                ],
                |onlines: Vec<String>, offlines: Vec<String>| {
                    println!("onlines: {:?}, offlines: {:?}", &onlines, &offlines);
                },
            )
            .await;
        }
    }
}

#[cfg(test)]
mod audio_playback_tests {
    use super::*;

    fn audio_frame(tag: u8) -> MediaData {
        MediaData::AudioFrame(Box::new(AudioFrame {
            data: vec![tag].into(),
            ..Default::default()
        }))
    }

    fn describe(batch: &[MediaData]) -> Vec<String> {
        batch
            .iter()
            .map(|data| match data {
                MediaData::AudioFrame(frame) => format!("frame{}", frame.data[0]),
                MediaData::AudioFormat(format) => format!("format{}", format.sample_rate),
                _ => "other".to_owned(),
            })
            .collect()
    }

    #[test]
    fn audio_format_channels_are_validated_before_allocation() {
        let format = |channels| AudioFormat {
            sample_rate: 48000,
            channels,
            ..Default::default()
        };
        for channels in [0, 3, 8, 9, 65536 + 2, u32::MAX] {
            assert_eq!(validated_audio_channels(&format(channels)), None);
            let mut handler = AudioHandler::default();
            handler.handle_format(format(channels));
            assert!(handler.audio_decoder.is_none(), "channels={channels}");
        }
        for channels in 1..=2 {
            assert_eq!(
                validated_audio_channels(&format(channels)),
                Some(channels as u16)
            );
        }
    }

    #[test]
    fn remote_clipboard_is_applied_only_when_nothing_forbids_it() {
        // (disable_clipboard, view_only, direction allows) -> applied
        for disable in [false, true] {
            for view_only in [false, true] {
                for direction in [false, true] {
                    assert_eq!(
                        remote_clipboard_apply_allowed(disable, view_only, direction),
                        !disable && !view_only && direction,
                        "{disable} {view_only} {direction}"
                    );
                }
            }
        }
        // The handler reads the same flags.
        let mut lc = LoginConfigHandler::default();
        assert!(lc.remote_clipboard_apply_allowed());
        lc.config.view_only.v = true;
        assert!(!lc.remote_clipboard_apply_allowed());
        lc.config.view_only.v = false;
        lc.config.disable_clipboard.v = true;
        assert!(!lc.remote_clipboard_apply_allowed());
    }

    #[test]
    fn the_text_profile_sends_its_options_and_falls_back_on_an_old_host() {
        fn option(msg: &Message) -> OptionMessage {
            msg.misc().option().clone()
        }
        let mut lc = LoginConfigHandler::default();
        let text = option(&lc.set_video_profile("text".to_owned(), false));
        assert_eq!(
            text.video_profile.enum_value(),
            Ok(option_message::VideoProfile::VideoProfileText)
        );
        assert_eq!(text.custom_fps, TEXT_MAX_FPS as i32);
        assert_eq!(text.text_bitrate_kbps, 1000);
        assert_eq!(text.text_grayscale.enum_value(), Ok(BoolOption::No));
        assert_eq!(*lc.custom_fps.lock().unwrap(), Some(TEXT_MAX_FPS as usize));

        // The choice is stored for this peer; a host that has the profile keeps it.
        lc.config
            .options
            .insert(keys::OPTION_VIDEO_PROFILE.to_owned(), "text".to_owned());
        lc.supported_encoding.text_mode = true;
        assert!(lc.standard_for_host_without_text_profile().is_none());

        // A host without it gets Standard and Standard's frame rate, not 10.
        lc.supported_encoding.text_mode = false;
        let standard = option(&lc.standard_for_host_without_text_profile().unwrap());
        assert_eq!(
            standard.video_profile.enum_value(),
            Ok(option_message::VideoProfile::VideoProfileStandard)
        );
        assert_eq!(standard.custom_fps, DEFAULT_CUSTOM_FPS);
        assert_eq!(
            *lc.custom_fps.lock().unwrap(),
            Some(DEFAULT_CUSTOM_FPS as usize)
        );
        assert_eq!(lc.get_option(keys::OPTION_VIDEO_PROFILE), "text");
    }

    #[test]
    fn the_text_profile_can_run_without_sound() {
        fn option(msg: &Message) -> OptionMessage {
            msg.misc().option().clone()
        }
        fn store(lc: &mut LoginConfigHandler, key: &str, value: &str) {
            lc.config.options.insert(key.to_owned(), value.to_owned());
        }
        let sound = |option: &OptionMessage| option.disable_audio.enum_value();
        let mut lc = LoginConfigHandler::default();
        lc.supported_encoding.text_mode = true;

        // The switch is off by default: entering the profile leaves the sound alone.
        let text = option(&lc.set_video_profile("text".to_owned(), false));
        assert_eq!(sound(&text), Ok(BoolOption::NotSet));
        store(&mut lc, keys::OPTION_VIDEO_PROFILE, "text");
        assert!(!lc.audio_disabled());

        // Switched off in the profile: the host is told at once, and frames are not played.
        let options = option(&lc.set_text_options(false, 1000, true, false));
        assert_eq!(sound(&options), Ok(BoolOption::Yes));
        assert_eq!(options.text_grayscale.enum_value(), Ok(BoolOption::NotSet));
        assert_eq!(options.text_bitrate_kbps, 0);
        store(&mut lc, keys::OPTION_TEXT_DISABLE_AUDIO, "Y");
        assert!(lc.audio_disabled());
        // Another option changes: nothing about the sound is sent again.
        let options = option(&lc.set_text_options(true, 1000, true, false));
        assert_eq!(sound(&options), Ok(BoolOption::NotSet));

        // Leaving the profile returns the session's sound, entering it takes it away.
        let standard = option(&lc.set_video_profile("standard".to_owned(), false));
        assert_eq!(sound(&standard), Ok(BoolOption::No));
        store(&mut lc, keys::OPTION_VIDEO_PROFILE, "standard");
        assert!(!lc.audio_disabled());
        let text = option(&lc.set_video_profile("text".to_owned(), false));
        assert_eq!(sound(&text), Ok(BoolOption::Yes));
        store(&mut lc, keys::OPTION_VIDEO_PROFILE, "text");

        // Sound that the user has switched off stays off when the profile is left.
        lc.config.disable_audio.v = true;
        let standard = option(&lc.set_video_profile("standard".to_owned(), false));
        assert_eq!(sound(&standard), Ok(BoolOption::Yes));
        lc.config.disable_audio.v = false;

        // Outside the profile the switch is only stored.
        store(&mut lc, keys::OPTION_VIDEO_PROFILE, "standard");
        let options = option(&lc.set_text_options(false, 1000, false, false));
        assert_eq!(sound(&options), Ok(BoolOption::NotSet));

        // A host without the profile runs Standard: its sound is played.
        store(&mut lc, keys::OPTION_VIDEO_PROFILE, "text");
        lc.supported_encoding.text_mode = false;
        assert!(!lc.audio_disabled());
        let standard = option(&lc.standard_for_host_without_text_profile().unwrap());
        assert_eq!(sound(&standard), Ok(BoolOption::No));
    }

    #[test]
    fn audio_backlog_keeps_formats_and_newest_frames() {
        let format = |rate| {
            MediaData::AudioFormat(AudioFormat {
                sample_rate: rate,
                channels: 2,
                ..Default::default()
            })
        };
        let batch = vec![
            audio_frame(1),
            format(24000),
            audio_frame(2),
            audio_frame(3),
            format(48000),
            audio_frame(4),
        ];
        let (kept, dropped) = trim_audio_backlog(batch, 2);
        assert_eq!(dropped, 2);
        assert_eq!(
            describe(&kept),
            ["format24000", "frame3", "format48000", "frame4"]
        );
    }

    #[test]
    fn audio_backlog_within_limit_is_unchanged() {
        let (kept, dropped) = trim_audio_backlog(vec![audio_frame(1), audio_frame(2)], 2);
        assert_eq!(dropped, 0);
        assert_eq!(describe(&kept), ["frame1", "frame2"]);
    }

    #[test]
    fn playback_gate_primes_plays_and_reprimes_after_underrun() {
        let mut gate = PlaybackGate::new(100);
        assert_eq!(gate.samples_to_play(40, 32), 0, "waits for prebuffer");
        assert_eq!(gate.samples_to_play(100, 32), 32);
        assert_eq!(gate.samples_to_play(68, 32), 32, "keeps playing once primed");
        assert_eq!(gate.samples_to_play(20, 32), 20, "plays the tail on underrun");
        assert_eq!(gate.samples_to_play(60, 32), 0, "re-primes after running dry");
        assert_eq!(gate.samples_to_play(100, 32), 32);
    }

    #[test]
    fn playback_prebuffer_is_20_ms_of_whole_frames() {
        assert_eq!(playback_prebuffer_samples(48000, 2), 1920);
        assert_eq!(playback_prebuffer_samples(44100, 6), 882 * 6);
        assert_eq!(playback_prebuffer_samples(16000, 0), 320);
    }

    #[test]
    fn playback_gate_prebuffers_at_least_one_callback() {
        let mut gate = PlaybackGate::new(10);
        assert_eq!(gate.samples_to_play(50, 64), 0);
        assert_eq!(gate.samples_to_play(64, 64), 64);
    }

    #[test]
    fn pulse_target_length_is_about_60_ms_of_whole_frames() {
        assert_eq!(pulse_target_length_bytes(48000, 2), 2880 * 2 * 4);
        assert_eq!(pulse_target_length_bytes(44100, 1), 2646 * 4);
        assert_eq!(pulse_target_length_bytes(24000, 0), 1440 * 4);
    }
}

#[cfg(test)]
mod video_feedback_tests {
    use super::*;

    #[test]
    fn minimize_gpu_login_advertises_software_capabilities_without_a_host_limit() {
        let handler = LoginConfigHandler::default();
        let decoding = handler.get_supported_decoding_for_resource_mode(ResourceMode::MinimizeGpu);
        assert_eq!(decoding.ability_vp8, 1);
        assert_eq!(decoding.ability_vp9, 1);
        assert_eq!(decoding.ability_av1 > 0, scrap::codec::software_decoder_capabilities()["av1"]);
        assert_eq!(handler.requested_host_resource_mode(), ResourceMode::Normal);
    }

    #[test]
    fn host_and_viewer_modes_remain_independent_in_all_nine_login_combinations() {
        use hbb_common::resource_policy::{OPTION_REMOTE_RESOURCE_MODE, OPTION_VIEWER_RESOURCE_MODE};
        let modes = [ResourceMode::Normal, ResourceMode::LowPower, ResourceMode::MinimizeGpu];
        for remote in modes {
            for local in modes {
                let mut handler = LoginConfigHandler::default();
                handler.direct = Some(true);
                handler.config.image_quality = "custom".to_owned();
                for (key, value) in [
                    (OPTION_VIEWER_RESOURCE_MODE, local.config_value()),
                    (OPTION_REMOTE_RESOURCE_MODE, remote.config_value()),
                    (keys::OPTION_CAPTURE_BACKEND, "dxgi"),
                    (keys::OPTION_CUSTOM_FPS, "60"),
                    (keys::OPTION_CUSTOM_FPS_MODE, "fixed"),
                ] {
                    handler.config.options.insert(key.to_owned(), value.to_owned());
                }
                let saved = handler.config.options.clone();
                let message = handler.get_option_message(false).expect("monitor login options");
                assert_eq!(ResourceMode::from_wire_update(message.resource_mode), Some(remote));
                assert_eq!(handler.resource_mode(false), local);
                assert_eq!(message.capture_backend.enum_value_or_default(), CaptureBackend::CaptureBackendDxgi);
                assert_eq!(message.custom_fps, -60);
                assert_eq!(handler.config.options, saved);
            }
        }
    }

    #[test]
    fn remote_request_does_not_restrict_local_decoder_capability() {
        let mut handler = LoginConfigHandler::default();
        handler.config.options.insert(
            hbb_common::resource_policy::OPTION_VIEWER_RESOURCE_MODE.to_owned(),
            "normal".to_owned(),
        );
        handler.config.options.insert(
            hbb_common::resource_policy::OPTION_REMOTE_RESOURCE_MODE.to_owned(),
            "minimize-gpu".to_owned(),
        );
        assert_eq!(handler.requested_host_resource_mode(), ResourceMode::MinimizeGpu);
        let decoding = handler.get_supported_decoding();
        assert_eq!(decoding.ability_vp9, 1);
    }

    #[test]
    fn video_handler_keeps_resource_mode_across_reset_and_recovery() {
        let now = std::time::Instant::now();
        let mut handler = VideoHandler::new_with_preference_and_resource_mode(
            CodecFormat::VP8,
            0,
            None,
            scrap::codec::DecoderPreference::Auto,
            ResourceMode::MinimizeGpu,
        );
        assert_eq!(handler.resource_mode, ResourceMode::MinimizeGpu);
        handler.reset(None, None);
        assert_eq!(handler.resource_mode, ResourceMode::MinimizeGpu);
        handler.recovery.failed(now);
        assert_eq!(handler.recover_decoder_if_due(now), Some(1));
        assert_eq!(handler.resource_mode, ResourceMode::MinimizeGpu);
    }

    #[test]
    fn video_handler_decode_error_only_recovers_its_own_display() {
        let mut a = VideoHandler::new(CodecFormat::VP9, 0, None);
        let b = VideoHandler::new(CodecFormat::VP9, 1, None);
        assert!(a.decoder.valid() && b.decoder.valid());
        let mut invalid = frame(7, 1, 0);
        invalid.set_vp9s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                data: vec![0xff].into(),
                key: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(a.handle_frame(invalid, &mut true, &mut None).is_err());
        let now = std::time::Instant::now();
        assert_eq!(a.recover_decoder_if_due(now), Some(1));
        assert!(a.decoder.valid());
        assert!(!a.recovery.accepts_frame(true, false));
        assert!(b.decoder.valid());
        assert_eq!(b.recovery.wait_duration(now), None);
    }

    #[test]
    fn video_handler_same_codec_reset_preserves_recovery_backoff_and_watermark() {
        let now = std::time::Instant::now();
        let mut handler = VideoHandler::new(CodecFormat::VP9, 0, None);
        handler.stream_id = 7;
        handler.last_frame_id = 10;
        handler.recovery.failed(now);
        assert_eq!(handler.recover_decoder_if_due(now), Some(1));
        let remaining = handler.recovery.wait_duration(now);
        handler.reset(Some(CodecFormat::VP9), None);
        assert_eq!(handler.recovery.wait_duration(now), remaining);
        assert_eq!(handler.recover_decoder_if_due(now), None);
        assert_eq!((handler.stream_id, handler.last_frame_id), (7, 10));
    }

    #[test]
    fn video_handler_codec_change_starts_with_fresh_decoder_selection() {
        let now = std::time::Instant::now();
        let mut handler = VideoHandler::new(CodecFormat::VP9, 0, None);
        handler.decoder_fallback = 3;
        handler.recovery.failed(now);
        handler.reset(Some(CodecFormat::VP8), None);
        assert!(handler.decoder.valid());
        assert_eq!(handler.decoder.format(), CodecFormat::VP8);
        assert_eq!(handler.decoder_fallback, 0);
        assert_eq!(handler.recovery.wait_duration(now), None);
    }

    #[test]
    fn video_handler_rejects_old_queued_stream_before_changing_decoder() {
        let mut handler = VideoHandler::new(CodecFormat::VP9, 0, None);
        handler.stream_id = 12;
        handler.last_frame_id = 3;
        let result = handler.handle_frame(frame(11, 50, 0), &mut true, &mut None);
        assert_eq!(result.unwrap(), DecodeOutcome::OutputPending);
        assert_eq!(handler.decoder.format(), CodecFormat::VP9);
        assert!(handler.decoder.valid());
        assert_eq!((handler.stream_id, handler.last_frame_id), (12, 3));
    }

    fn frame(stream_id: u64, frame_id: u64, display: i32) -> VideoFrame {
        VideoFrame {
            stream_id,
            frame_id,
            display,
            ..Default::default()
        }
    }

    #[test]
    fn movie_queue_age_uses_source_timeline_without_clock_sync() {
        let mut frame = frame(7, 1, 0);
        frame.capture_time_ms = 1_000;
        assert!(!movie_video_frame_obsolete(&frame, 1_100));
        assert!(movie_video_frame_obsolete(&frame, 1_101));
        frame.capture_time_ms = 0;
        assert!(!movie_video_frame_obsolete(&frame, 9_000));
    }

    #[test]
    fn movie_clock_reset_requires_forward_frame_progress() {
        let mut frame = frame(7, 11, 0);
        frame.capture_time_ms = 900;
        assert!(movie_source_clock_regressed(10, &frame, 1_100));

        frame.frame_id = 9;
        assert!(!movie_source_clock_regressed(10, &frame, 1_100));
    }

    #[test]
    fn feedback_counts_batched_movie_queue_drops() {
        let mut tracker = VideoFeedbackTracker::default();
        tracker.record_received(&frame(7, 1, 0));
        tracker.record_drops(3);
        assert_eq!(tracker.snapshot().dropped_frames, 3);
    }

    #[test]
    fn movie_queue_drop_builds_advisory_scoped_refresh() {
        let mut tracker = VideoFeedbackTracker::default();
        tracker.record_received(&frame(7, 42, 0));
        let request = tracker.movie_queue_reference_refresh(0, 3).unwrap();

        assert_eq!(request.display, 0);
        assert_eq!(request.stream_id, 7);
        assert_eq!(request.received_frame_id, 42);
        assert_eq!(request.dropped_frames, 3);
        assert!(request.strict_recovery);
    }

    #[test]
    fn movie_queue_drop_rejects_invalid_scoped_refresh_context() {
        let tracker = VideoFeedbackTracker::default();
        assert!(tracker.movie_queue_reference_refresh(0, 1).is_none());

        let mut tracker = VideoFeedbackTracker::default();
        tracker.record_received(&frame(7, 42, 0));
        assert!(tracker.movie_queue_reference_refresh(1, 1).is_none());
        assert!(tracker.movie_queue_reference_refresh(0, 0).is_none());
    }

    #[test]
    fn movie_queue_refresh_requests_are_coalesced() {
        let refresh = Mutex::new(None);
        let start = std::time::Instant::now();
        assert!(movie_video_refresh_due(&refresh, start));
        assert!(!movie_video_refresh_due(
            &refresh,
            start + MOVIE_VIDEO_REFRESH_COOLDOWN - std::time::Duration::from_millis(1)
        ));
        assert!(movie_video_refresh_due(
            &refresh,
            start + MOVIE_VIDEO_REFRESH_COOLDOWN
        ));
    }

    #[test]
    fn feedback_reports_receive_decode_and_render_submission_progress() {
        let start = std::time::Instant::now();
        let mut tracker = VideoFeedbackTracker::default();

        assert!(tracker.record_received(&frame(7, 1, 0)));
        let received = tracker.take_due_at(start, true).unwrap();
        assert_eq!(received.received_frame_id, 1);
        assert_eq!(received.decoded_frame_id, 0);
        assert_eq!(received.render_submitted_frame_id, 0);

        tracker.record_decoded(7, 1, std::time::Duration::from_micros(120));
        tracker.record_render_submitted(7, 1, std::time::Duration::from_micros(30), 2);
        let rendered = tracker
            .take_due_at(start + std::time::Duration::from_millis(1), false)
            .unwrap();
        assert_eq!(rendered.decoded_frame_id, 1);
        assert_eq!(rendered.render_submitted_frame_id, 1);
        assert_eq!(rendered.queue_depth_frames, 2);
        assert_eq!(rendered.decode_time_us, 120);
        assert_eq!(rendered.render_submit_time_us, 30);
        assert_eq!(
            tracker.snapshot(),
            VideoFeedbackSnapshot {
                received_frame_id: 1,
                decoded_frame_id: 1,
                render_submitted_frame_id: 1,
                queue_depth_frames: 2,
                decode_time_us: 120,
                render_submit_time_us: 30,
                dropped_frames: 0,
                display_refresh_millihz: 0,
            }
        );
    }

    #[test]
    fn feedback_coalesces_later_decode_progress_until_periodic_interval() {
        let start = std::time::Instant::now();
        let mut tracker = VideoFeedbackTracker::default();

        tracker.record_received(&frame(7, 1, 0));
        tracker.record_decoded(7, 1, std::time::Duration::from_micros(120));
        tracker.record_render_submitted(7, 1, std::time::Duration::from_micros(30), 0);
        assert!(tracker.take_due_at(start, true).is_some());

        tracker.record_received(&frame(7, 2, 0));
        assert!(tracker
            .take_due_at(start + std::time::Duration::from_millis(10), false)
            .is_none());
        tracker.record_decoded(7, 2, std::time::Duration::from_micros(125));
        tracker.record_render_submitted(7, 2, std::time::Duration::from_micros(35), 0);

        assert!(tracker
            .take_due_at(start + std::time::Duration::from_millis(11), false)
            .is_none());
        let progressed = tracker
            .take_due_at(start + VIDEO_FEEDBACK_INTERVAL, false)
            .expect("decode/render progress must be reported at the periodic interval");
        assert_eq!(progressed.received_frame_id, 2);
        assert_eq!(progressed.decoded_frame_id, 2);
        assert_eq!(progressed.render_submitted_frame_id, 2);
    }

    /// The decoder thread asks for the held-back progress without a frame arriving: it is
    /// told how long to wait, then gets the feedback once, then nothing.
    #[test]
    fn held_back_progress_is_sent_without_a_new_frame() {
        let start = std::time::Instant::now();
        let at = |ms: u64| start + std::time::Duration::from_millis(ms);
        let mut tracker = VideoFeedbackTracker::default();
        assert_eq!(tracker.take_trailing_at(at(0)), TrailingFeedback::Nothing);

        tracker.record_received(&frame(7, 1, 0));
        assert!(tracker.take_due_at(at(0), false).is_some());
        assert_eq!(tracker.take_trailing_at(at(5)), TrailingFeedback::Nothing);
        tracker.record_decoded(7, 1, std::time::Duration::from_millis(10));
        assert!(
            tracker.take_due_at(at(10), false).is_some(),
            "the first decode goes at once"
        );

        tracker.record_received(&frame(7, 2, 0));
        tracker.record_decoded(7, 2, std::time::Duration::from_millis(10));
        assert!(tracker.take_due_at(at(20), false).is_none());
        assert_eq!(
            tracker.take_trailing_at(at(20)),
            TrailingFeedback::WaitFor(std::time::Duration::from_millis(40))
        );
        let TrailingFeedback::Send(feedback) = tracker.take_trailing_at(at(60)) else {
            panic!("the held-back progress is due");
        };
        assert_eq!(feedback.decoded_frame_id, 2);
        assert_eq!(tracker.take_trailing_at(at(200)), TrailingFeedback::Nothing);
    }

    #[test]
    fn feedback_is_coalesced_and_reset_for_a_new_stream() {
        let start = std::time::Instant::now();
        let mut tracker = VideoFeedbackTracker::default();

        tracker.record_received(&frame(7, 1, 0));
        tracker.record_drop();
        assert!(tracker.take_due_at(start, true).is_some());
        tracker.record_received(&frame(7, 2, 0));
        assert!(tracker
            .take_due_at(start + std::time::Duration::from_millis(10), false)
            .is_none());
        assert_eq!(
            tracker
                .take_due_at(start + VIDEO_FEEDBACK_INTERVAL, false)
                .unwrap()
                .received_frame_id,
            2
        );

        assert!(tracker.record_received(&frame(8, 1, 0)));
        let reset = tracker
            .take_due_at(start + VIDEO_FEEDBACK_INTERVAL, true)
            .unwrap();
        assert_eq!(reset.stream_id, 8);
        assert_eq!(reset.received_frame_id, 1);
        assert_eq!(reset.dropped_frames, 0);
    }
}

#[cfg(test)]
mod quality_profile_tests {
    use super::*;

    fn custom_config(quality: i32, fps: i32, mode: &str) -> PeerConfig {
        let mut config = PeerConfig::default();
        config.image_quality = "custom".to_owned();
        config.custom_image_quality = vec![quality];
        config
            .options
            .insert(keys::OPTION_CUSTOM_FPS.to_owned(), fps.to_string());
        config
            .options
            .insert(keys::OPTION_CUSTOM_FPS_MODE.to_owned(), mode.to_owned());
        config
    }

    #[test]
    fn custom_profile_is_sent_as_one_complete_option() {
        let config = custom_config(125, 15, "fixed");

        let option =
            LoginConfigHandler::image_quality_option_for_config(&config, "custom", false, true)
                .unwrap();

        assert_eq!(option.image_quality.enum_value(), Ok(ImageQuality::NotSet));
        assert_eq!(option.custom_image_quality, 125 << 8);
        assert_eq!(option.custom_fps, -15);
    }

    #[test]
    fn preset_profile_carries_legacy_adaptive_fps_reset() {
        let config = custom_config(125, 15, "fixed");

        let option =
            LoginConfigHandler::image_quality_option_for_config(&config, "best", false, true)
                .unwrap();

        assert_eq!(option.image_quality.enum_value(), Ok(ImageQuality::Best));
        assert_eq!(option.custom_image_quality, 0);
        assert_eq!(option.custom_fps, DEFAULT_CUSTOM_FPS);
        assert_eq!(config.custom_image_quality, vec![125]);
        assert_eq!(
            config
                .options
                .get(keys::OPTION_CUSTOM_FPS_MODE)
                .map(String::as_str),
            Some("fixed")
        );
    }

    #[test]
    fn default_balanced_profile_can_stay_implicit_on_login() {
        let config = custom_config(125, 15, "fixed");

        assert!(LoginConfigHandler::image_quality_option_for_config(
            &config, "balanced", true, true,
        )
        .is_none());
    }

    #[test]
    fn restricted_path_clamps_custom_values_without_rewriting_saved_values() {
        let config = custom_config(200, 120, "adaptive");

        let option =
            LoginConfigHandler::image_quality_option_for_config(&config, "custom", false, false)
                .unwrap();

        assert_eq!(
            option.custom_image_quality,
            DEFAULT_CUSTOM_IMAGE_QUALITY << 8
        );
        assert_eq!(option.custom_fps, DEFAULT_CUSTOM_FPS);
        assert_eq!(config.custom_image_quality, vec![200]);
        assert_eq!(
            config
                .options
                .get(keys::OPTION_CUSTOM_FPS)
                .map(String::as_str),
            Some("120")
        );
    }
}

#[cfg(test)]
mod security_tests {
    use super::*;
    use hbb_common::{
        config::{keys, PairedViewer},
        get_time, tcp,
        tokio::net::{TcpListener, TcpStream},
    };
    use std::sync::Mutex;

    const SECURITY_TEST_CONNECT_TIMEOUT_MS: u64 = 15_000;
    const SECURITY_TEST_CONNECT_ATTEMPT_TIMEOUT_MS: u64 = 250;

    static TEST_CLIENT_SECURITY_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(feature = "quic-transport")]
    #[test]
    fn trusted_signing_key_allows_persisting_signed_quic_identity() {
        assert!(authenticated_peer_allows_quic_pin(
            true, false, false, false
        ));
        assert!(authenticated_peer_allows_quic_pin(
            false, true, false, false
        ));
        assert!(authenticated_peer_allows_quic_pin(
            false, false, true, false
        ));
        assert!(authenticated_peer_allows_quic_pin(
            false, false, false, true
        ));
        assert!(!authenticated_peer_allows_quic_pin(
            false, false, false, false
        ));
    }

    /// Serialises the tests that touch global client state. The fake hosts in
    /// these tests do not send the pairing acknowledgement, so they run with
    /// `pairing-host-auth=warn`; the tests of the acknowledgement itself set
    /// their own mode.
    struct SecurityTestGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved_host_auth: String,
    }

    impl Drop for SecurityTestGuard {
        fn drop(&mut self) {
            Config::set_option(
                keys::OPTION_PAIRING_HOST_AUTH.to_owned(),
                self.saved_host_auth.clone(),
            );
        }
    }

    fn lock_security_tests() -> SecurityTestGuard {
        let lock = TEST_CLIENT_SECURITY_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let saved_host_auth = Config::get_option(keys::OPTION_PAIRING_HOST_AUTH);
        Config::set_option(keys::OPTION_PAIRING_HOST_AUTH.to_owned(), "warn".to_owned());
        SecurityTestGuard {
            _lock: lock,
            saved_host_auth,
        }
    }

    #[test]
    fn authentication_retry_is_bound_to_peer_id_and_signing_key() {
        let mut input = HandshakeInput {
            can_reopen: true,
            ..Default::default()
        };
        input.bind_peer("host", &[1; 32]).unwrap();
        input.bind_peer("host", &[1; 32]).unwrap();
        assert!(input.bind_peer("other", &[1; 32]).is_err());
        assert!(input.bind_peer("host", &[2; 32]).is_err());
        assert!(!input.needs_fresh_socket(Instant::now()));
        assert!(input.needs_fresh_socket(Instant::now() - Duration::from_millis(CONNECT_TIMEOUT)));
    }

    #[tokio::test]
    async fn slow_pairing_input_reopens_without_reprompting_or_premature_trust() {
        let _guard = lock_security_tests();
        let peer_id = format!("slow-pairing-{}", Uuid::new_v4());
        let (sign_pk, sign_sk) = sign::gen_keypair();
        let mut interface = TestInterface::new(&peer_id, Some("local-secret"));
        interface.approval_delay = Duration::from_millis(CONNECT_TIMEOUT + 100);
        let mut input = HandshakeInput {
            can_reopen: true,
            ..Default::default()
        };
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            sign_pk.0,
            sign_sk.clone(),
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let error = Client::secure_direct_connection_with_input(
            &addr,
            &peer_id,
            &mut conn,
            interface.clone(),
            &mut input,
        )
        .await
        .unwrap_err();
        assert!(error.downcast_ref::<ReopenAfterApproval>().is_some());
        assert!(!crate::common::has_trusted_peer_signing_key(&peer_id, &sign_pk.0).unwrap());
        drop(conn);
        assert!(handle.await.unwrap().is_err());

        input.reopen_requested = false;
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            sign_pk.0,
            sign_sk,
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let pk = Client::secure_direct_connection_with_input(
            &addr,
            &peer_id,
            &mut conn,
            interface.clone(),
            &mut input,
        )
        .await
        .unwrap();
        assert_eq!(pk, sign_pk.0);
        assert_eq!(interface.pairing_requests.lock().unwrap().len(), 1);
        assert!(input.passphrase.is_none());
        assert!(crate::common::has_trusted_peer_signing_key(&peer_id, &sign_pk.0).unwrap());
        handle.await.unwrap().unwrap();
        PeerConfig::remove(&peer_id);
    }

    #[tokio::test]
    async fn slow_rendezvous_pairing_reopens_and_reuses_identity_bound_input() {
        let _guard = lock_security_tests();
        let peer_id = format!("slow-relay-pairing-{}", Uuid::new_v4());
        let (pk, sk) = sign::gen_keypair();
        let (rs_pk, rs_sk) = sign::gen_keypair();
        let mut interface = TestInterface::new(&peer_id, Some("relay-secret"));
        interface.approval_delay = Duration::from_millis(CONNECT_TIMEOUT + 100);
        let mut input = HandshakeInput {
            can_reopen: true,
            ..Default::default()
        };
        for attempt in 0..2 {
            let (addr, binding, handle) = spawn_secure_handshake_peer(
                peer_id.clone(),
                pk.0,
                sk.clone(),
                rs_sk.clone(),
                Some("relay-secret".to_owned()),
            )
            .await
            .unwrap();
            let mut conn = connect_security_test_tcp(&addr).await.unwrap();
            let result = Client::secure_connection_with_input(
                &peer_id,
                &peer_id,
                &peer_id,
                binding,
                &crate::common::encode64(rs_pk.0),
                &interface,
                &mut conn,
                &mut input,
            )
            .await;
            if attempt == 0 {
                assert!(result
                    .unwrap_err()
                    .downcast_ref::<ReopenAfterApproval>()
                    .is_some());
                assert!(input.reopen_requested);
                // A losing concurrent route must not consume cached input on
                // another expired socket before the whole connection retries.
                assert!(Client::secure_connection_with_input(
                    &peer_id,
                    &peer_id,
                    &peer_id,
                    vec![],
                    "",
                    &interface,
                    &mut conn,
                    &mut input
                )
                .await
                .unwrap_err()
                .downcast_ref::<ReopenAfterApproval>()
                .is_some());
                input.reopen_requested = false;
                drop(conn);
                assert!(handle.await.unwrap().is_err());
            } else {
                assert_eq!(result.unwrap().unwrap(), pk.0);
                handle.await.unwrap().unwrap();
            }
        }
        assert_eq!(interface.pairing_requests.lock().unwrap().len(), 1);
        PeerConfig::remove(&peer_id);
    }

    #[tokio::test]
    async fn rejected_pairing_does_not_replace_saved_signing_identity() {
        let _guard = lock_security_tests();
        let peer_id = format!("wrong-pairing-{}", Uuid::new_v4());
        let (old_pk, _) = sign::gen_keypair();
        let (new_pk, new_sk) = sign::gen_keypair();
        crate::common::pin_trusted_peer_signing_key(&peer_id, &peer_id, &old_pk.0).unwrap();
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            new_pk.0,
            new_sk,
            Some("correct-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let mut input = HandshakeInput {
            require_authenticated_repair: true,
            ..Default::default()
        };
        let error = Client::secure_direct_connection_with_input(
            &addr,
            &peer_id,
            &mut conn,
            TestInterface::new(&peer_id, Some("wrong-secret")),
            &mut input,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Handshake failed: pairing passphrase rejected"
        );
        assert!(crate::common::has_trusted_peer_signing_key(&peer_id, &old_pk.0).unwrap());
        assert!(handle.await.unwrap().is_err());
        PeerConfig::remove(&peer_id);
    }

    #[tokio::test]
    async fn identity_recovery_requires_both_configured_pairing_and_user_approval() {
        let _guard = lock_security_tests();
        let peer_id = format!("denied-pairing-{}", Uuid::new_v4());
        let (old_pk, _) = sign::gen_keypair();
        let (new_pk, new_sk) = sign::gen_keypair();
        crate::common::pin_trusted_peer_signing_key(&peer_id, &peer_id, &old_pk.0).unwrap();
        for secret in [None, Some("local-secret".to_owned())] {
            let pairing_configured = secret.is_some();
            let (addr, handle) =
                spawn_direct_handshake_peer(peer_id.clone(), new_pk.0, new_sk.clone(), secret)
                    .await
                    .unwrap();
            let mut conn = connect_security_test_tcp(&addr).await.unwrap();
            let interface = TestInterface::new(&peer_id, Some("local-secret"));
            *interface.trust_error.lock().unwrap() =
                Some("User rejected replacement identity".to_owned());
            let mut input = HandshakeInput {
                require_authenticated_repair: true,
                ..Default::default()
            };
            let error = Client::secure_direct_connection_with_input(
                &addr,
                &peer_id,
                &mut conn,
                interface.clone(),
                &mut input,
            )
            .await
            .unwrap_err()
            .to_string();
            if pairing_configured {
                assert_eq!(error, "User rejected replacement identity");
                assert_eq!(interface.confirm_calls.lock().unwrap().len(), 1);
            } else {
                assert!(error.contains("no pairing passphrase is configured on the server"));
                assert!(interface.confirm_calls.lock().unwrap().is_empty());
            }
            assert!(interface.pairing_requests.lock().unwrap().is_empty());
            assert!(crate::common::has_trusted_peer_signing_key(&peer_id, &old_pk.0).unwrap());
            drop(conn);
            assert!(handle.await.unwrap().is_err());
        }
        PeerConfig::remove(&peer_id);
    }

    #[cfg(feature = "quic-transport")]
    #[tokio::test]
    async fn signed_quic_pin_replacement_requires_approval_and_accepted_pairing() {
        let _guard = lock_security_tests();
        let peer_id = format!("quic-pairing-{}", Uuid::new_v4());
        let (old_pk, _) = sign::gen_keypair();
        let (new_pk, new_sk) = sign::gen_keypair();
        let old_certificate = vec![0x30; 384];
        let new_certificate = vec![0x31; 384];
        crate::common::pin_trusted_peer_signing_key(&peer_id, &peer_id, &old_pk.0).unwrap();
        crate::quic_transport::remember_paired_peer(&peer_id, old_pk.0, &old_certificate).unwrap();
        for passphrase in ["wrong-secret", "correct-secret"] {
            let (addr, handle) = spawn_direct_handshake_peer_with_certificate(
                peer_id.clone(),
                new_pk.0,
                new_sk.clone(),
                Some("correct-secret".to_owned()),
                Some(new_certificate.clone()),
            )
            .await
            .unwrap();
            let mut conn = connect_security_test_tcp(&addr).await.unwrap();
            let interface = TestInterface::new(&peer_id, Some(passphrase));
            let mut input = HandshakeInput {
                require_authenticated_repair: true,
                ..Default::default()
            };
            let result = Client::secure_direct_connection_with_input(
                &addr,
                &peer_id,
                &mut conn,
                interface.clone(),
                &mut input,
            )
            .await;
            assert_eq!(interface.confirm_calls.lock().unwrap().len(), 1);
            let records = crate::quic_transport::paired_peers().unwrap();
            let record = records
                .iter()
                .find(|record| record.peer_id == peer_id)
                .unwrap();
            if passphrase == "wrong-secret" {
                assert!(result.is_err());
                assert!(handle.await.unwrap().is_err());
                assert_eq!(record.identity_key, old_pk.0);
                assert_eq!(record.certificate_der, old_certificate);
            } else {
                assert_eq!(result.unwrap(), new_pk.0);
                handle.await.unwrap().unwrap();
                assert_eq!(record.identity_key, new_pk.0);
                assert_eq!(record.certificate_der, new_certificate);
            }
        }
        crate::quic_transport::forget_paired_peer_ids(&[peer_id.clone()]).unwrap();
        PeerConfig::remove(&peer_id);
    }

    #[tokio::test]
    async fn authentication_retry_limits_wrong_secrets_and_reopens_after_approval() {
        let _guard = lock_security_tests();
        let peer_id = format!("retry-pairing-{}", Uuid::new_v4());
        let mut calls = 0;
        let error = Client::retry_after_cleared_rendezvous_pairing(&peer_id, || {
            calls += 1;
            std::future::ready(Err::<(), _>(anyhow!(
                "Handshake failed: pairing passphrase rejected"
            )))
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("pairing passphrase rejected"));
        assert_eq!(calls, 2);
        let mut calls = 0;
        Client::retry_after_cleared_rendezvous_pairing(&peer_id, || {
            calls += 1;
            std::future::ready(if calls == 1 {
                Err(ReopenAfterApproval.into())
            } else {
                Ok(())
            })
        })
        .await
        .unwrap();
        assert_eq!(calls, 2);
    }

    async fn connect_security_test_tcp(addr: &str) -> ResultType<Stream> {
        let addr: SocketAddr = addr.parse().context("Invalid security test TCP address")?;
        let deadline = Instant::now() + Duration::from_millis(SECURITY_TEST_CONNECT_TIMEOUT_MS);
        loop {
            // These tests connect to in-process localhost listeners. Do not use
            // connect_tcp_local()/FramedStream::new() here: they can honor
            // persisted proxy or local-bind behavior that is irrelevant to
            // these loopback-only mock peers.
            let connect_result = tokio::time::timeout(
                Duration::from_millis(SECURITY_TEST_CONNECT_ATTEMPT_TIMEOUT_MS),
                TcpStream::connect(addr),
            )
            .await;
            match connect_result {
                Ok(Ok(conn)) => {
                    conn.set_nodelay(true).ok();
                    let local_addr = conn.local_addr()?;
                    return Ok(Stream::Tcp(tcp::FramedStream::from(conn, local_addr)));
                }
                Ok(Err(err)) if Instant::now() >= deadline => {
                    bail!(
                        "Failed to connect to security test peer {addr} within {SECURITY_TEST_CONNECT_TIMEOUT_MS} ms: {err}"
                    );
                }
                Err(err) if Instant::now() >= deadline => {
                    bail!(
                        "Timed out connecting to security test peer {addr} within {SECURITY_TEST_CONNECT_TIMEOUT_MS} ms: {err}"
                    );
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                Ok(Err(_)) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
    }

    #[derive(Clone, Default)]
    struct TestInterface {
        lch: Arc<RwLock<LoginConfigHandler>>,
        confirm_calls: Arc<Mutex<Vec<(String, String, String, bool)>>>,
        confirm_contexts: Arc<Mutex<Vec<PeerTrustContext>>>,
        pairing_requests: Arc<Mutex<Vec<(String, String, bool)>>>,
        msgboxes: Arc<Mutex<Vec<(String, String, String)>>>,
        pairing_passphrase: Arc<Mutex<Option<String>>>,
        trust_error: Arc<Mutex<Option<String>>>,
        approval_delay: Duration,
    }

    impl TestInterface {
        fn new(peer_config_id: &str, pairing_passphrase: Option<&str>) -> Self {
            let mut lch = LoginConfigHandler::default();
            lch.id = peer_config_id.to_owned();
            Self {
                lch: Arc::new(RwLock::new(lch)),
                pairing_passphrase: Arc::new(Mutex::new(
                    pairing_passphrase.map(|value| value.to_owned()),
                )),
                trust_error: Arc::new(Mutex::new(None)),
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl Interface for TestInterface {
        fn send(&self, _data: Data) {}

        fn msgbox(&self, msgtype: &str, title: &str, text: &str, _link: &str) {
            self.msgboxes.lock().unwrap().push((
                msgtype.to_owned(),
                title.to_owned(),
                text.to_owned(),
            ));
        }

        fn handle_login_error(&self, _err: &str) -> bool {
            false
        }

        fn handle_peer_info(&self, _pi: PeerInfo) {}

        fn set_multiple_windows_session(&self, _sessions: Vec<WindowsSession>) {}

        async fn handle_hash(&self, _pass: &str, _hash: Hash, _peer: &mut Stream) {}

        async fn handle_login_from_ui(
            &self,
            _os_username: String,
            _os_password: String,
            _password: String,
            _remember: bool,
            _peer: &mut Stream,
        ) {
        }

        async fn handle_test_delay(&self, _t: TestDelay, _peer: &mut Stream) {}

        async fn confirm_peer_trust(
            &self,
            peer: &str,
            peer_id: &str,
            fingerprint: &str,
            _trust_phrase: &str,
            direct: bool,
            context: &PeerTrustContext,
        ) -> ResultType<()> {
            self.confirm_contexts.lock().unwrap().push(context.clone());
            self.confirm_calls.lock().unwrap().push((
                peer.to_owned(),
                peer_id.to_owned(),
                fingerprint.to_owned(),
                direct,
            ));
            match self.trust_error.lock().unwrap().clone() {
                Some(err) => bail!(err),
                None => Ok(()),
            }
        }

        async fn request_pairing_passphrase(
            &self,
            peer: &str,
            peer_id: &str,
            direct: bool,
        ) -> ResultType<String> {
            self.pairing_requests.lock().unwrap().push((
                peer.to_owned(),
                peer_id.to_owned(),
                direct,
            ));
            if !self.approval_delay.is_zero() {
                tokio::time::sleep(self.approval_delay).await;
            }
            self.pairing_passphrase
                .lock()
                .unwrap()
                .clone()
                .ok_or_else(|| anyhow!("Handshake failed: pairing passphrase was not provided"))
        }

        fn get_lch(&self) -> Arc<RwLock<LoginConfigHandler>> {
            self.lch.clone()
        }
    }

    fn create_rendezvous_signed_peer_binding(
        peer_id: &str,
        sign_pk: &[u8; sign::PUBLICKEYBYTES],
        rendezvous_sk: &sign::SecretKey,
    ) -> Vec<u8> {
        sign::sign(
            &IdPk {
                id: peer_id.to_owned(),
                pk: Bytes::from(sign_pk.to_vec()),
                ..Default::default()
            }
            .write_to_bytes()
            .unwrap_or_default(),
            rendezvous_sk,
        )
        .to_vec()
    }

    async fn spawn_direct_handshake_peer(
        peer_id: String,
        sign_pk: [u8; sign::PUBLICKEYBYTES],
        sign_sk: sign::SecretKey,
        pairing_passphrase: Option<String>,
    ) -> ResultType<(String, tokio::task::JoinHandle<ResultType<()>>)> {
        spawn_direct_handshake_peer_with_certificate(
            peer_id,
            sign_pk,
            sign_sk,
            pairing_passphrase,
            None,
        )
        .await
    }

    async fn spawn_direct_handshake_peer_with_certificate(
        peer_id: String,
        sign_pk: [u8; sign::PUBLICKEYBYTES],
        sign_sk: sign::SecretKey,
        pairing_passphrase: Option<String>,
        certificate: Option<Vec<u8>>,
    ) -> ResultType<(String, tokio::task::JoinHandle<ResultType<()>>)> {
        spawn_direct_handshake_peer_with_channel(
            peer_id,
            sign_pk,
            sign_sk,
            pairing_passphrase,
            certificate,
            TestHostChannel::default(),
        )
        .await
    }

    /// How a mock host handles the session channel. The default models hosts
    /// without directional nonces (legacy constructors and `Encrypt::decode`).
    #[derive(Clone, Copy, Default)]
    struct TestHostChannel {
        /// Advertised `IdPk.secure_channel`; non-zero uses the current host code.
        secure_channel: u32,
        /// Exchange one encrypted frame each way after the handshake.
        exchange: bool,
        /// How the host treats the pairing acknowledgement MAC.
        host_proof: TestHostProof,
    }

    #[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
    enum TestHostProof {
        /// An older host: no announcement, no MAC.
        #[default]
        Absent,
        /// Announces the capability and sends a valid MAC.
        Proves,
        /// Announces the capability and sends a MAC under another key.
        WrongKey,
        /// Announces the capability and sends no MAC (a stripped reply).
        OmitsAfterAnnouncing,
    }

    impl TestHostProof {
        fn announces(self) -> bool {
            self != Self::Absent
        }

        fn mac(
            self,
            ack_key: [u8; 32],
            first_signed_id: &[u8],
            first_quic_identity: &[u8],
            public_key: &PublicKey,
        ) -> Bytes {
            let key = match self {
                Self::Proves => ack_key,
                Self::WrongKey => [0x5a; 32],
                Self::Absent | Self::OmitsAfterAnnouncing => return Bytes::new(),
            };
            Bytes::from(
                crate::common::compute_host_ack_mac(
                    &key,
                    &crate::common::HostAckBinding {
                        host_signed_id: first_signed_id,
                        host_quic_identity: first_quic_identity,
                        viewer_asymmetric_value: &public_key.asymmetric_value,
                        viewer_symmetric_value: &public_key.symmetric_value,
                        viewer_quic_identity: &public_key.quic_identity,
                        handshake_caps: public_key.handshake_caps,
                    },
                )
                .to_vec(),
            )
        }
    }

    impl TestHostChannel {
        fn decode_key(
            self,
            symmetric_value: &[u8],
            asymmetric_value: &[u8],
            box_sk: &box_::SecretKey,
        ) -> ResultType<(
            hbb_common::sodiumoxide::crypto::secretbox::Key,
            tcp::NonceMode,
        )> {
            let (key, directional) = if self.secure_channel == 0 {
                (
                    tcp::Encrypt::decode(symmetric_value, asymmetric_value, box_sk)?,
                    false,
                )
            } else {
                tcp::Encrypt::decode_session(symmetric_value, asymmetric_value, box_sk, true)?
            };
            Ok((
                key,
                crate::common::session_nonce_mode(directional, tcp::SessionRole::Host),
            ))
        }

        async fn finish(self, stream: &mut Stream) -> ResultType<()> {
            if !self.exchange {
                return Ok(());
            }
            stream.send_raw(b"host->viewer".to_vec()).await?;
            let bytes = timeout(CONNECT_TIMEOUT, stream.next())
                .await?
                .ok_or_else(|| anyhow!("viewer closed before its test frame"))??;
            if &bytes[..] != b"viewer->host" {
                bail!("unexpected viewer test frame");
            }
            Ok(())
        }
    }

    async fn spawn_direct_handshake_peer_with_channel(
        peer_id: String,
        sign_pk: [u8; sign::PUBLICKEYBYTES],
        sign_sk: sign::SecretKey,
        pairing_passphrase: Option<String>,
        _certificate: Option<Vec<u8>>,
        channel: TestHostChannel,
    ) -> ResultType<(String, tokio::task::JoinHandle<ResultType<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            socket.set_nodelay(true).ok();
            let local_addr = socket.local_addr()?;
            let mut stream = Stream::from(socket, local_addr);
            let (box_pk, box_sk) = box_::gen_keypair();
            let pairing_salt = pairing_passphrase
                .as_ref()
                .map(|_| crate::common::create_direct_pairing_salt());
            let signed_id = match pairing_salt {
                _ if channel.secure_channel != 0 || channel.host_proof.announces() => {
                    crate::common::create_host_signed_id_with_proof(
                        true,
                        &peer_id,
                        box_pk.0,
                        &sign_pk,
                        &sign_sk,
                        pairing_salt,
                        channel.secure_channel,
                        channel.host_proof.announces(),
                    )
                }
                Some(salt) => crate::common::create_direct_signed_id_with_pairing(
                    &peer_id, box_pk.0, &sign_pk, &sign_sk, salt,
                ),
                None => {
                    crate::common::create_direct_signed_id(&peer_id, box_pk.0, &sign_pk, &sign_sk)
                }
            };
            #[cfg(feature = "quic-transport")]
            let first_quic_identity: Bytes = _certificate
                .as_ref()
                .map(|certificate| {
                    crate::common::create_direct_signed_id_with_quic(
                        &peer_id,
                        box_pk.0,
                        &sign_pk,
                        &sign_sk,
                        certificate,
                    )
                })
                .transpose()?
                .unwrap_or_default();
            #[cfg(not(feature = "quic-transport"))]
            let first_quic_identity = Bytes::new();
            let first_signed_id = signed_id.clone();
            let mut msg_out = Message::new();
            msg_out.set_signed_id(SignedId {
                id: signed_id,
                #[cfg(feature = "quic-transport")]
                quic_identity: first_quic_identity.clone(),
                ..Default::default()
            });
            stream.send(&msg_out).await?;

            let bytes = timeout(CONNECT_TIMEOUT, stream.next())
                .await?
                .ok_or_else(|| anyhow!("Handshake failed: missing client response"))??;
            let msg_in = Message::parse_from_bytes(&bytes)?;
            let Some(message::Union::PublicKey(public_key)) = msg_in.union else {
                bail!("Handshake failed: invalid client response type");
            };
            let public_key_payload = crate::common::unwrap_direct_public_key_payload(
                &public_key.symmetric_value,
                pairing_salt.is_some(),
            )?;
            let (key, nonce_mode) = channel.decode_key(
                &public_key_payload.symmetric_value,
                &public_key.asymmetric_value,
                &box_sk,
            )?;
            stream.set_key_with_mode(key, nonce_mode);
            if let (Some(pairing_passphrase), Some(pairing_salt)) =
                (pairing_passphrase.as_ref(), pairing_salt)
            {
                let mut initiator_box_pk = [0u8; box_::PUBLICKEYBYTES];
                initiator_box_pk.copy_from_slice(&public_key.asymmetric_value);
                let mut ack = Message::new();
                let mut paired_initiator = None;
                let mut error_text = None;
                let mut ack_key = [0u8; 32];
                if let Some(pairing_proof) = public_key_payload.pairing_proof {
                    let (expected_proof, derived_ack_key) =
                        crate::common::compute_direct_pairing_proof_and_ack_key(
                            pairing_passphrase,
                            &pairing_salt,
                            &peer_id,
                            &sign_pk,
                            &box_pk.0,
                            &initiator_box_pk,
                        )?;
                    ack_key = derived_ack_key;
                    if pairing_proof == expected_proof {
                        if let Some(initiator) = public_key_payload.initiator.as_ref() {
                            crate::common::validate_direct_public_key_initiator(
                                initiator,
                                &public_key.asymmetric_value,
                            )?;
                            paired_initiator = Some(initiator.clone());
                        }
                    } else {
                        error_text =
                            Some("Handshake failed: pairing passphrase rejected".to_owned());
                    }
                } else {
                    let trusted = if let Some(initiator) = public_key_payload.initiator.as_ref() {
                        crate::common::validate_direct_public_key_initiator(
                            initiator,
                            &public_key.asymmetric_value,
                        )?;
                        Config::has_paired_viewer(
                            crate::common::DIRECT_PAIRING_SCOPE,
                            &initiator.id,
                            &initiator.sign_pk,
                        )
                    } else {
                        false
                    };
                    if !trusted {
                        error_text =
                            Some("Handshake failed: pairing passphrase required".to_owned());
                    }
                }
                if let Some(error_text) = error_text {
                    ack.set_message_box(MessageBox {
                        msgtype: "error".to_owned(),
                        title: "Connection Error".to_owned(),
                        text: error_text.clone(),
                        ..Default::default()
                    });
                    stream.send(&ack).await?;
                    bail!("{}", error_text);
                }
                if let Some(initiator) = paired_initiator {
                    Config::add_paired_viewer(PairedViewer {
                        sign_pk: Bytes::from(initiator.sign_pk.to_vec()),
                        time: get_time(),
                        id: initiator.id,
                        name: String::new(),
                        platform: String::new(),
                        scope: crate::common::DIRECT_PAIRING_SCOPE.to_owned(),
                    });
                }
                let host_ack_mac = if public_key.handshake_caps
                    & crate::common::HANDSHAKE_CAP_VERIFIES_HOST_ACK
                    != 0
                {
                    channel.host_proof.mac(
                        ack_key,
                        &first_signed_id,
                        &first_quic_identity,
                        &public_key,
                    )
                } else {
                    Bytes::new()
                };
                ack.set_signed_id(SignedId {
                    id: crate::common::direct_handshake_ack_ok(),
                    host_ack_mac,
                    ..Default::default()
                });
                stream.send(&ack).await?;
            }
            channel.finish(&mut stream).await
        });
        Ok((addr.to_string(), handle))
    }

    async fn spawn_direct_handshake_peer_refuse_paired_then_accept_pairing(
        peer_id: String,
        sign_pk: [u8; sign::PUBLICKEYBYTES],
        sign_sk: sign::SecretKey,
        pairing_passphrase: String,
    ) -> ResultType<(String, tokio::task::JoinHandle<ResultType<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let handle = tokio::spawn(async move {
            for _ in 0..2 {
                let (socket, _) = listener.accept().await?;
                socket.set_nodelay(true).ok();
                let local_addr = socket.local_addr()?;
                let mut stream = Stream::from(socket, local_addr);
                let (box_pk, box_sk) = box_::gen_keypair();
                let pairing_salt = crate::common::create_direct_pairing_salt();
                let signed_id = crate::common::create_direct_signed_id_with_pairing(
                    &peer_id,
                    box_pk.0,
                    &sign_pk,
                    &sign_sk,
                    pairing_salt,
                );
                let mut msg_out = Message::new();
                msg_out.set_signed_id(SignedId {
                    id: signed_id,
                    ..Default::default()
                });
                stream.send(&msg_out).await?;

                let bytes = stream
                    .next()
                    .await
                    .ok_or_else(|| anyhow!("Handshake failed: missing client response"))??;
                let msg_in = Message::parse_from_bytes(&bytes)?;
                let Some(message::Union::PublicKey(public_key)) = msg_in.union else {
                    bail!("Handshake failed: invalid client response type");
                };
                let public_key_payload = crate::common::unwrap_direct_public_key_payload(
                    &public_key.symmetric_value,
                    true,
                )?;
                let key = tcp::Encrypt::decode(
                    &public_key_payload.symmetric_value,
                    &public_key.asymmetric_value,
                    &box_sk,
                )?;
                stream.set_key(key);
                let Some(pairing_proof) = public_key_payload.pairing_proof else {
                    // Simulate host-side paired-viewer removal/refusal where the
                    // remembered-pairing attempt closes before the client reads an ack.
                    continue;
                };

                let mut initiator_box_pk = [0u8; box_::PUBLICKEYBYTES];
                initiator_box_pk.copy_from_slice(&public_key.asymmetric_value);
                let expected_proof = crate::common::compute_direct_pairing_proof(
                    &pairing_passphrase,
                    &pairing_salt,
                    &peer_id,
                    &sign_pk,
                    &box_pk.0,
                    &initiator_box_pk,
                )?;
                if pairing_proof != expected_proof {
                    bail!("Handshake failed: pairing passphrase rejected");
                }

                let mut ack = Message::new();
                ack.set_signed_id(SignedId {
                    id: crate::common::direct_handshake_ack_ok(),
                    ..Default::default()
                });
                stream.send(&ack).await?;
                return Ok(());
            }
            bail!("Handshake failed: retry with pairing proof was not received")
        });
        Ok((addr.to_string(), handle))
    }

    async fn spawn_secure_handshake_peer(
        peer_id: String,
        sign_pk: [u8; sign::PUBLICKEYBYTES],
        sign_sk: sign::SecretKey,
        rendezvous_sk: sign::SecretKey,
        pairing_passphrase: Option<String>,
    ) -> ResultType<(String, Vec<u8>, tokio::task::JoinHandle<ResultType<()>>)> {
        spawn_secure_handshake_peer_with_channel(
            peer_id,
            sign_pk,
            sign_sk,
            rendezvous_sk,
            pairing_passphrase,
            TestHostChannel::default(),
        )
        .await
    }

    async fn spawn_secure_handshake_peer_with_channel(
        peer_id: String,
        sign_pk: [u8; sign::PUBLICKEYBYTES],
        sign_sk: sign::SecretKey,
        rendezvous_sk: sign::SecretKey,
        pairing_passphrase: Option<String>,
        channel: TestHostChannel,
    ) -> ResultType<(String, Vec<u8>, tokio::task::JoinHandle<ResultType<()>>)> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let signed_id_pk =
            create_rendezvous_signed_peer_binding(&peer_id, &sign_pk, &rendezvous_sk);
        let handle = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            socket.set_nodelay(true).ok();
            let local_addr = socket.local_addr()?;
            let mut stream = Stream::from(socket, local_addr);
            let (box_pk, box_sk) = box_::gen_keypair();
            let pairing_salt = pairing_passphrase
                .as_ref()
                .map(|_| crate::common::create_direct_pairing_salt());
            let signed_id = match pairing_salt {
                _ if channel.secure_channel != 0 || channel.host_proof.announces() => {
                    crate::common::create_host_signed_id_with_proof(
                        false,
                        &peer_id,
                        box_pk.0,
                        &sign_pk,
                        &sign_sk,
                        pairing_salt,
                        channel.secure_channel,
                        channel.host_proof.announces(),
                    )
                }
                Some(salt) => crate::common::create_secure_signed_id_with_pairing(
                    &peer_id, box_pk.0, &sign_sk, salt,
                ),
                None => sign::sign(
                    &IdPk {
                        id: peer_id.clone(),
                        pk: Bytes::from(box_pk.0.to_vec()),
                        ..Default::default()
                    }
                    .write_to_bytes()
                    .unwrap_or_default(),
                    &sign_sk,
                )
                .into(),
            };
            let first_signed_id = signed_id.clone();
            let first_quic_identity = Bytes::new();
            let mut msg_out = Message::new();
            msg_out.set_signed_id(SignedId {
                id: signed_id,
                ..Default::default()
            });
            stream.send(&msg_out).await?;

            let bytes = timeout(CONNECT_TIMEOUT, stream.next())
                .await?
                .ok_or_else(|| anyhow!("Handshake failed: missing client response"))??;
            let msg_in = Message::parse_from_bytes(&bytes)?;
            let Some(message::Union::PublicKey(public_key)) = msg_in.union else {
                bail!("Handshake failed: invalid client response type");
            };
            let public_key_payload = crate::common::unwrap_direct_public_key_payload(
                &public_key.symmetric_value,
                pairing_salt.is_some(),
            )?;
            let (key, nonce_mode) = channel.decode_key(
                &public_key_payload.symmetric_value,
                &public_key.asymmetric_value,
                &box_sk,
            )?;
            stream.set_key_with_mode(key, nonce_mode);
            if let (Some(pairing_passphrase), Some(pairing_salt)) =
                (pairing_passphrase.as_ref(), pairing_salt)
            {
                let mut initiator_box_pk = [0u8; box_::PUBLICKEYBYTES];
                initiator_box_pk.copy_from_slice(&public_key.asymmetric_value);
                let mut ack = Message::new();
                let mut paired_initiator = None;
                let mut error_text = None;
                let mut ack_key = [0u8; 32];
                if let Some(pairing_proof) = public_key_payload.pairing_proof {
                    let (expected_proof, derived_ack_key) =
                        crate::common::compute_direct_pairing_proof_and_ack_key(
                            pairing_passphrase,
                            &pairing_salt,
                            &peer_id,
                            &sign_pk,
                            &box_pk.0,
                            &initiator_box_pk,
                        )?;
                    ack_key = derived_ack_key;
                    if pairing_proof == expected_proof {
                        if let Some(initiator) = public_key_payload.initiator.as_ref() {
                            crate::common::validate_direct_public_key_initiator(
                                initiator,
                                &public_key.asymmetric_value,
                            )?;
                            paired_initiator = Some(initiator.clone());
                        }
                    } else {
                        error_text = Some("Handshake failed: pairing passphrase rejected");
                    }
                } else {
                    let trusted = if let Some(initiator) = public_key_payload.initiator.as_ref() {
                        crate::common::validate_direct_public_key_initiator(
                            initiator,
                            &public_key.asymmetric_value,
                        )?;
                        Config::has_paired_viewer(
                            crate::common::RENDEZVOUS_PAIRING_SCOPE,
                            &initiator.id,
                            &initiator.sign_pk,
                        )
                    } else {
                        false
                    };
                    if !trusted {
                        error_text = Some("Handshake failed: pairing passphrase required");
                    }
                }
                if let Some(error_text) = error_text {
                    ack.set_message_box(MessageBox {
                        msgtype: "error".to_owned(),
                        title: "Connection Error".to_owned(),
                        text: error_text.to_owned(),
                        ..Default::default()
                    });
                    stream.send(&ack).await?;
                    bail!("{}", error_text);
                }
                if let Some(initiator) = paired_initiator {
                    Config::add_paired_viewer(PairedViewer {
                        sign_pk: Bytes::from(initiator.sign_pk.to_vec()),
                        time: get_time(),
                        id: initiator.id,
                        name: String::new(),
                        platform: String::new(),
                        scope: crate::common::RENDEZVOUS_PAIRING_SCOPE.to_owned(),
                    });
                }
                let host_ack_mac = if public_key.handshake_caps
                    & crate::common::HANDSHAKE_CAP_VERIFIES_HOST_ACK
                    != 0
                {
                    channel.host_proof.mac(
                        ack_key,
                        &first_signed_id,
                        &first_quic_identity,
                        &public_key,
                    )
                } else {
                    Bytes::new()
                };
                ack.set_signed_id(SignedId {
                    id: crate::common::direct_handshake_ack_ok(),
                    host_ack_mac,
                    ..Default::default()
                });
                stream.send(&ack).await?;
            }
            channel.finish(&mut stream).await
        });
        Ok((addr.to_string(), signed_id_pk, handle))
    }

    #[test]
    fn test_explicit_rendezvous_route_requires_id_relay_switch() {
        let _guard = lock_security_tests();

        struct RestoreRouteOptions {
            allow_id_relay_server: String,
        }

        impl Drop for RestoreRouteOptions {
            fn drop(&mut self) {
                Config::set_option(
                    keys::OPTION_ALLOW_ID_RELAY_SERVER.to_owned(),
                    self.allow_id_relay_server.clone(),
                );
            }
        }

        let _restore = RestoreRouteOptions {
            allow_id_relay_server: Config::get_option(keys::OPTION_ALLOW_ID_RELAY_SERVER),
        };

        Config::set_option(
            keys::OPTION_ALLOW_ID_RELAY_SERVER.to_owned(),
            "N".to_owned(),
        );
        let err = Client::resolve_explicit_rendezvous_server("hbbs.example.test")
            .unwrap_err()
            .to_string();
        assert!(err.contains("ID/Relay server routes are disabled"));

        Config::set_option(
            keys::OPTION_ALLOW_ID_RELAY_SERVER.to_owned(),
            "Y".to_owned(),
        );
        let err = Client::resolve_explicit_rendezvous_server("  ")
            .unwrap_err()
            .to_string();
        assert!(err.contains("No ID/Relay server route specified"));

        let (server, alternates, contained) =
            Client::resolve_explicit_rendezvous_server("hbbs.example.test").unwrap();
        assert_eq!(server, format!("hbbs.example.test:{RENDEZVOUS_PORT}"));
        assert!(alternates.is_empty());
        assert!(contained);
    }

    #[cfg(feature = "quic-transport")]
    #[test]
    fn test_quic_candidate_must_match_rendezvous_identity() {
        let (peer_sign_pk, _) = sign::gen_keypair();
        let (rendezvous_pk, rendezvous_sk) = sign::gen_keypair();
        let signed_binding =
            create_rendezvous_signed_peer_binding("peer-id", &peer_sign_pk.0, &rendezvous_sk);
        let rendezvous_key = crate::common::encode64(rendezvous_pk.0);

        Client::validate_rendezvous_peer_identity(
            "peer-id",
            &signed_binding,
            &rendezvous_key,
            &peer_sign_pk.0,
        )
        .unwrap();

        let (other_peer_pk, _) = sign::gen_keypair();
        assert!(Client::validate_rendezvous_peer_identity(
            "peer-id",
            &signed_binding,
            &rendezvous_key,
            &other_peer_pk.0,
        )
        .is_err());
        assert!(Client::validate_rendezvous_peer_identity(
            "other-peer",
            &signed_binding,
            &rendezvous_key,
            &peer_sign_pk.0,
        )
        .is_err());
    }

    fn negotiated_nonce_mode(conn: &Stream) -> Option<tcp::NonceMode> {
        match conn {
            Stream::Tcp(stream) => stream.2.as_ref().map(|encrypt| encrypt.3),
            _ => None,
        }
    }

    async fn exchange_as_viewer(conn: &mut Stream) -> ResultType<()> {
        let bytes = timeout(CONNECT_TIMEOUT, conn.next())
            .await?
            .ok_or_else(|| anyhow!("host closed before its test frame"))??;
        if &bytes[..] != b"host->viewer" {
            bail!("unexpected host test frame");
        }
        conn.send_raw(b"viewer->host".to_vec()).await
    }

    struct RestoreOptions(Vec<(&'static str, String)>);

    impl RestoreOptions {
        fn save(keys: &[&'static str]) -> Self {
            Self(
                keys.iter()
                    .map(|key| (*key, Config::get_option(key)))
                    .collect(),
            )
        }
    }

    impl Drop for RestoreOptions {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                Config::set_option(key.to_owned(), value);
            }
        }
    }

    /// Runs the real viewer handshake against a mock host and exchanges one
    /// encrypted frame each way; returns the viewer's nonce mode.
    async fn run_secure_channel_case(
        direct: bool,
        pairing: bool,
        secure_channel: u32,
    ) -> ResultType<Option<tcp::NonceMode>> {
        let peer_id = format!("channel-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("channel-config-{}", Uuid::new_v4());
        let passphrase = pairing.then(|| "channel-secret".to_owned());
        let interface = TestInterface::new(&peer_config_id, passphrase.as_deref());
        let (sign_pk, sign_sk) = sign::gen_keypair();
        let channel = TestHostChannel {
            secure_channel,
            exchange: true,
            ..Default::default()
        };
        let result = async {
            let (mut conn, handle) = if direct {
                let (addr, handle) = spawn_direct_handshake_peer_with_channel(
                    peer_id.clone(),
                    sign_pk.0,
                    sign_sk,
                    passphrase,
                    None,
                    channel,
                )
                .await?;
                let mut conn = connect_security_test_tcp(&addr).await?;
                Client::secure_direct_connection(&addr, &peer_config_id, &mut conn, interface)
                    .await?;
                (conn, handle)
            } else {
                let (rs_pk, rs_sk) = sign::gen_keypair();
                let (addr, signed_id_pk, handle) = spawn_secure_handshake_peer_with_channel(
                    peer_id.clone(),
                    sign_pk.0,
                    sign_sk,
                    rs_sk,
                    passphrase,
                    channel,
                )
                .await?;
                let mut conn = connect_security_test_tcp(&addr).await?;
                Client::secure_connection(
                    &peer_id,
                    &peer_id,
                    &peer_config_id,
                    signed_id_pk,
                    &crate::common::encode64(rs_pk.0),
                    &interface,
                    &mut conn,
                )
                .await?;
                (conn, handle)
            };
            let mode = negotiated_nonce_mode(&conn);
            exchange_as_viewer(&mut conn).await?;
            handle.await??;
            Ok(mode)
        }
        .await;
        PeerConfig::remove(&peer_config_id);
        result
    }

    #[tokio::test]
    async fn directional_nonces_are_used_only_when_both_sides_enable_them() {
        let _guard = lock_security_tests();
        let _restore = RestoreOptions::save(&[
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST,
            keys::OPTION_REMEMBER_PAIRED_VIEWERS,
            keys::OPTION_DISABLE_DIRECTIONAL_SECRETBOX,
        ]);
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "Y".to_owned(),
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "N".to_owned(),
        );
        for direct in [true, false] {
            for pairing in [false, true] {
                // (host advertisement, viewer kill switch, expected mode)
                for (secure_channel, viewer_disabled, directional) in [
                    (tcp::SECURE_CHANNEL_DIRECTIONAL, false, true),
                    (tcp::SECURE_CHANNEL_DIRECTIONAL, true, false),
                    (0, false, false),
                ] {
                    Config::set_option(
                        keys::OPTION_DISABLE_DIRECTIONAL_SECRETBOX.to_owned(),
                        if viewer_disabled { "Y" } else { "" }.to_owned(),
                    );
                    let case = format!(
                        "direct={direct} pairing={pairing} host={secure_channel} viewer_disabled={viewer_disabled}"
                    );
                    let mode = match run_secure_channel_case(direct, pairing, secure_channel).await
                    {
                        Ok(mode) => mode,
                        Err(error) => panic!("{case}: {error}"),
                    };
                    assert_eq!(
                        mode,
                        Some(crate::common::session_nonce_mode(
                            directional,
                            tcp::SessionRole::Viewer
                        )),
                        "{case}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn viewers_without_directional_nonces_keep_working_with_new_hosts() {
        let _guard = lock_security_tests();
        for direct in [true, false] {
            let (sign_pk, sign_sk) = sign::gen_keypair();
            let (_rs_pk, rs_sk) = sign::gen_keypair();
            let channel = TestHostChannel {
                secure_channel: tcp::SECURE_CHANNEL_DIRECTIONAL,
                exchange: true,
                ..Default::default()
            };
            let (addr, handle) = if direct {
                spawn_direct_handshake_peer_with_channel(
                    "new-host".to_owned(),
                    sign_pk.0,
                    sign_sk,
                    None,
                    None,
                    channel,
                )
                .await
                .unwrap()
            } else {
                let (addr, _, handle) = spawn_secure_handshake_peer_with_channel(
                    "new-host".to_owned(),
                    sign_pk.0,
                    sign_sk,
                    rs_sk,
                    None,
                    channel,
                )
                .await
                .unwrap();
                (addr, handle)
            };
            let mut conn = connect_security_test_tcp(&addr).await.unwrap();
            // What RustDesk and earlier RustAdmin viewers do: read the signed
            // id, seal a 32-byte key and use legacy nonces.
            let bytes = conn.next().await.unwrap().unwrap();
            let Some(message::Union::SignedId(si)) =
                Message::parse_from_bytes(&bytes).unwrap().union
            else {
                panic!("expected the host's signed id");
            };
            let box_pk = if direct {
                decode_direct_id_pk(&si.id).unwrap().box_pk
            } else {
                decode_secure_signed_id(&si.id, &sign_pk).unwrap().box_pk
            };
            let (asymmetric_value, symmetric_value, key) =
                crate::common::create_symmetric_key_msg(box_pk);
            let mut msg_out = Message::new();
            msg_out.set_public_key(PublicKey {
                asymmetric_value,
                symmetric_value,
                ..Default::default()
            });
            conn.send(&msg_out).await.unwrap();
            conn.set_key(key);
            exchange_as_viewer(&mut conn).await.unwrap();
            handle.await.unwrap().unwrap();
        }
    }

    #[test]
    fn directional_secretbox_kill_switch_stops_advertising_and_selecting() {
        let _guard = lock_security_tests();
        let _restore = RestoreOptions::save(&[keys::OPTION_DISABLE_DIRECTIONAL_SECRETBOX]);
        Config::set_option(
            keys::OPTION_DISABLE_DIRECTIONAL_SECRETBOX.to_owned(),
            String::new(),
        );
        assert_eq!(
            crate::common::host_secure_channel(),
            tcp::SECURE_CHANNEL_DIRECTIONAL
        );
        assert!(crate::common::viewer_selects_directional_secretbox(
            tcp::SECURE_CHANNEL_DIRECTIONAL
        ));
        assert!(!crate::common::viewer_selects_directional_secretbox(0));
        assert!(!crate::common::viewer_selects_directional_secretbox(2));
        Config::set_option(
            keys::OPTION_DISABLE_DIRECTIONAL_SECRETBOX.to_owned(),
            "Y".to_owned(),
        );
        assert_eq!(crate::common::host_secure_channel(), 0);
        assert!(!crate::common::viewer_selects_directional_secretbox(
            tcp::SECURE_CHANNEL_DIRECTIONAL
        ));
    }

    #[tokio::test]
    async fn test_secure_direct_connection_requires_pairing_or_pretrust() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let peer_id = format!("direct-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("direct-config-{}", Uuid::new_v4());
        let interface = TestInterface::new(&peer_config_id, None);
        let (sign_pk, sign_sk) = sign::gen_keypair();

        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        let (addr, handle) = spawn_direct_handshake_peer(peer_id.clone(), sign_pk.0, sign_sk, None)
            .await
            .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let err = Client::secure_direct_connection(&addr, &peer_config_id, &mut conn, interface)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains(
            "first direct secure contact requires a trusted peer key or local/rendezvous pairing passphrase"
        ));
        handle.abort();
        PeerConfig::remove(&peer_config_id);
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
    }

    #[tokio::test]
    async fn test_secure_direct_connection_with_pairing_repairs_changed_key() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let peer_id = format!("direct-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("direct-config-{}", Uuid::new_v4());
        let interface = TestInterface::new(&peer_config_id, Some("local-secret"));
        let (trusted_sign_pk, trusted_sign_sk) = sign::gen_keypair();

        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk,
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let pk =
            Client::secure_direct_connection(&addr, &peer_config_id, &mut conn, interface.clone())
                .await
                .unwrap();
        assert_eq!(pk, trusted_sign_pk.0.to_vec());
        assert!(
            crate::common::has_trusted_peer_signing_key(&peer_config_id, &trusted_sign_pk.0)
                .unwrap()
        );
        handle.await.unwrap().unwrap();

        let (changed_sign_pk, changed_sign_sk) = sign::gen_keypair();
        let (changed_addr, changed_handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            changed_sign_pk.0,
            changed_sign_sk,
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut changed_conn = connect_security_test_tcp(&changed_addr).await.unwrap();
        let pk = Client::secure_direct_connection(
            &changed_addr,
            &peer_config_id,
            &mut changed_conn,
            interface,
        )
        .await
        .unwrap();
        assert_eq!(pk, changed_sign_pk.0.to_vec());
        assert!(
            crate::common::has_trusted_peer_signing_key(&peer_config_id, &changed_sign_pk.0)
                .unwrap()
        );
        changed_handle.await.unwrap().unwrap();

        PeerConfig::remove(&peer_config_id);
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
    }

    #[tokio::test]
    async fn test_secure_direct_connection_rejects_changed_key_without_pairing() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let peer_id = format!("direct-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("direct-config-{}", Uuid::new_v4());
        let (trusted_sign_pk, _) = sign::gen_keypair();
        let (changed_sign_pk, changed_sign_sk) = sign::gen_keypair();

        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        crate::common::pin_trusted_peer_signing_key(&peer_id, &peer_config_id, &trusted_sign_pk.0)
            .unwrap();

        let interface = TestInterface::new(&peer_config_id, None);
        let (addr, handle) =
            spawn_direct_handshake_peer(peer_id, changed_sign_pk.0, changed_sign_sk, None)
                .await
                .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let err = Client::secure_direct_connection(&addr, &peer_config_id, &mut conn, interface)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("pairing passphrase is required to repair trust"));
        handle.abort();

        PeerConfig::remove(&peer_config_id);
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
    }

    #[tokio::test]
    async fn test_secure_direct_connection_reuses_paired_viewer() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let saved_remember = Config::get_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
        let peer_id = format!("direct-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("direct-config-{}", Uuid::new_v4());
        let (trusted_sign_pk, trusted_sign_sk) = sign::gen_keypair();

        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "Y".to_owned(),
        );

        let first_interface = TestInterface::new(&peer_config_id, Some("local-secret"));
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk.clone(),
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        Client::secure_direct_connection(
            &addr,
            &peer_config_id,
            &mut conn,
            first_interface.clone(),
        )
        .await
        .unwrap();
        handle.await.unwrap().unwrap();
        assert_eq!(first_interface.pairing_requests.lock().unwrap().len(), 1);
        assert!(crate::common::has_confirmed_direct_paired_viewer(
            &peer_config_id
        ));

        let second_interface = TestInterface::new(&peer_config_id, None);
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk,
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let pk = Client::secure_direct_connection(
            &addr,
            &peer_config_id,
            &mut conn,
            second_interface.clone(),
        )
        .await
        .unwrap();
        assert_eq!(pk, trusted_sign_pk.0.to_vec());
        assert!(second_interface.pairing_requests.lock().unwrap().is_empty());
        handle.await.unwrap().unwrap();

        PeerConfig::remove(&peer_config_id);
        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            saved_remember,
        );
    }

    #[tokio::test]
    async fn test_secure_direct_connection_requires_pairing_when_paired_viewer_memory_disabled() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let saved_remember = Config::get_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
        let peer_id = format!("direct-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("direct-config-{}", Uuid::new_v4());
        let (trusted_sign_pk, trusted_sign_sk) = sign::gen_keypair();

        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "Y".to_owned(),
        );

        let first_interface = TestInterface::new(&peer_config_id, Some("local-secret"));
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk.clone(),
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        Client::secure_direct_connection(
            &addr,
            &peer_config_id,
            &mut conn,
            first_interface.clone(),
        )
        .await
        .unwrap();
        handle.await.unwrap().unwrap();
        assert!(crate::common::has_confirmed_direct_paired_viewer(
            &peer_config_id
        ));

        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "N".to_owned(),
        );

        let second_interface = TestInterface::new(&peer_config_id, None);
        let (addr, handle) = spawn_direct_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk,
            Some("local-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let err = Client::secure_direct_connection(
            &addr,
            &peer_config_id,
            &mut conn,
            second_interface.clone(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("pairing passphrase was not provided"));
        assert_eq!(second_interface.pairing_requests.lock().unwrap().len(), 1);
        handle.abort();

        PeerConfig::remove(&peer_config_id);
        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            saved_remember,
        );
    }

    #[tokio::test]
    async fn test_secure_direct_connection_retries_after_removed_paired_viewer() {
        let _guard = lock_security_tests();
        struct RestoreTransportMode(String);
        impl Drop for RestoreTransportMode {
            fn drop(&mut self) {
                Config::set_option(keys::OPTION_REMOTE_TRANSPORT.to_owned(), self.0.clone());
            }
        }

        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let saved_remember = Config::get_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
        let _restore_transport =
            RestoreTransportMode(Config::get_option(keys::OPTION_REMOTE_TRANSPORT));
        let peer_id = format!("direct-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("direct-config-{}", Uuid::new_v4());
        let (trusted_sign_pk, trusted_sign_sk) = sign::gen_keypair();

        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "Y".to_owned(),
        );
        Config::set_option(keys::OPTION_REMOTE_TRANSPORT.to_owned(), "tcp".to_owned());
        crate::common::pin_trusted_peer_signing_key(&peer_id, &peer_config_id, &trusted_sign_pk.0)
            .unwrap();
        crate::common::set_confirmed_direct_paired_viewer(&peer_config_id, true);
        assert_eq!(
            crate::common::trusted_peer_signing_key_status(
                &peer_id,
                &peer_config_id,
                &trusted_sign_pk.0,
            )
            .unwrap(),
            crate::common::TrustedPeerSigningKeyStatus::Trusted
        );

        let interface = TestInterface::new(&peer_config_id, Some("local-secret"));
        let (addr, handle) = spawn_direct_handshake_peer_refuse_paired_then_accept_pairing(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk,
            "local-secret".to_owned(),
        )
        .await
        .unwrap();

        let (_conn, pk) = Client::connect_secure_direct_with_pairing_retry(
            &addr,
            &peer_config_id,
            &addr,
            interface.clone(),
        )
        .await
        .unwrap();
        assert_eq!(pk, trusted_sign_pk.0.to_vec());
        assert_eq!(interface.pairing_requests.lock().unwrap().len(), 1);
        assert!(crate::common::has_confirmed_direct_paired_viewer(
            &peer_config_id
        ));
        handle.await.unwrap().unwrap();

        PeerConfig::remove(&peer_config_id);
        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            saved_remember,
        );
    }

    #[tokio::test]
    async fn test_secure_connection_requires_pairing_or_pretrust() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let peer_id = format!("secure-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("secure-config-{}", Uuid::new_v4());
        let interface = TestInterface::new(&peer_config_id, None);
        let (sign_pk, sign_sk) = sign::gen_keypair();
        let (rs_pk, rs_sk) = sign::gen_keypair();

        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        let (addr, signed_id_pk, handle) =
            spawn_secure_handshake_peer(peer_id.clone(), sign_pk.0, sign_sk, rs_sk, None)
                .await
                .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let err = Client::secure_connection(
            &peer_id,
            &peer_id,
            &peer_config_id,
            signed_id_pk,
            &crate::common::encode64(rs_pk.0),
            &interface,
            &mut conn,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains(
            "first secure contact requires a trusted peer key or rendezvous pairing passphrase"
        ));
        handle.abort();

        PeerConfig::remove(&peer_config_id);
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
    }

    #[tokio::test]
    async fn test_secure_connection_with_pairing_repairs_changed_key() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let saved_remember = Config::get_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
        let peer_id = format!("secure-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("secure-config-{}", Uuid::new_v4());
        let interface = TestInterface::new(&peer_config_id, Some("server-secret"));
        let (trusted_sign_pk, trusted_sign_sk) = sign::gen_keypair();
        let (rs_pk, rs_sk) = sign::gen_keypair();

        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "Y".to_owned(),
        );
        let (addr, signed_id_pk, handle) = spawn_secure_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk,
            rs_sk.clone(),
            Some("server-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let pk = Client::secure_connection(
            &peer_id,
            &peer_id,
            &peer_config_id,
            signed_id_pk,
            &crate::common::encode64(rs_pk.0),
            &interface,
            &mut conn,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pk, trusted_sign_pk.0.to_vec());
        assert!(
            crate::common::has_trusted_peer_signing_key(&peer_config_id, &trusted_sign_pk.0)
                .unwrap()
        );
        handle.await.unwrap().unwrap();

        let (changed_sign_pk, changed_sign_sk) = sign::gen_keypair();
        let (changed_addr, changed_binding, changed_handle) = spawn_secure_handshake_peer(
            peer_id.clone(),
            changed_sign_pk.0,
            changed_sign_sk,
            rs_sk,
            Some("server-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut changed_conn = connect_security_test_tcp(&changed_addr).await.unwrap();
        let pk = Client::secure_connection(
            &peer_id,
            &peer_id,
            &peer_config_id,
            changed_binding,
            &crate::common::encode64(rs_pk.0),
            &interface,
            &mut changed_conn,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pk, changed_sign_pk.0.to_vec());
        assert!(
            crate::common::has_trusted_peer_signing_key(&peer_config_id, &changed_sign_pk.0)
                .unwrap()
        );
        changed_handle.await.unwrap().unwrap();

        PeerConfig::remove(&peer_config_id);
        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            saved_remember,
        );
    }

    /// One handshake against a mock host that handles the acknowledgement MAC
    /// as `proof` says, with the viewer's passphrase matching the host's.
    async fn host_proof_connect(
        direct: bool,
        proof: TestHostProof,
        peer_id: &str,
        peer_config_id: &str,
        host_sign_pk: [u8; sign::PUBLICKEYBYTES],
        host_sign_sk: sign::SecretKey,
    ) -> ResultType<Vec<u8>> {
        let interface = TestInterface::new(peer_config_id, Some("host-proof-secret"));
        host_proof_connect_with(
            &interface,
            direct,
            proof,
            peer_id,
            peer_config_id,
            host_sign_pk,
            host_sign_sk,
        )
        .await
    }

    async fn host_proof_connect_with(
        interface: &TestInterface,
        direct: bool,
        proof: TestHostProof,
        peer_id: &str,
        peer_config_id: &str,
        host_sign_pk: [u8; sign::PUBLICKEYBYTES],
        host_sign_sk: sign::SecretKey,
    ) -> ResultType<Vec<u8>> {
        let interface = interface.clone();
        let channel = TestHostChannel {
            host_proof: proof,
            ..Default::default()
        };
        if direct {
            let (addr, handle) = spawn_direct_handshake_peer_with_channel(
                peer_id.to_owned(),
                host_sign_pk,
                host_sign_sk,
                Some("host-proof-secret".to_owned()),
                None,
                channel,
            )
            .await?;
            let mut conn = connect_security_test_tcp(&addr).await?;
            let result =
                Client::secure_direct_connection(&addr, peer_config_id, &mut conn, interface).await;
            handle.abort();
            result
        } else {
            let (rs_pk, rs_sk) = sign::gen_keypair();
            let (addr, binding, handle) = spawn_secure_handshake_peer_with_channel(
                peer_id.to_owned(),
                host_sign_pk,
                host_sign_sk,
                rs_sk,
                Some("host-proof-secret".to_owned()),
                channel,
            )
            .await?;
            let mut conn = connect_security_test_tcp(&addr).await?;
            let result = Client::secure_connection(
                peer_id,
                peer_id,
                peer_config_id,
                binding,
                &crate::common::encode64(rs_pk.0),
                &interface,
                &mut conn,
            )
            .await
            .map(Option::unwrap_or_default);
            handle.abort();
            result
        }
    }

    struct HostProofTestOptions {
        unverified: String,
        remember: String,
        host_auth: String,
    }

    impl HostProofTestOptions {
        fn set(host_auth: &str) -> Self {
            let saved = Self {
                unverified: Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST),
                remember: Config::get_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS),
                host_auth: Config::get_option(keys::OPTION_PAIRING_HOST_AUTH),
            };
            Config::set_option(
                keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
                "N".to_owned(),
            );
            Config::set_option(
                keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
                "Y".to_owned(),
            );
            Config::set_option(
                keys::OPTION_PAIRING_HOST_AUTH.to_owned(),
                host_auth.to_owned(),
            );
            saved
        }
    }

    impl Drop for HostProofTestOptions {
        fn drop(&mut self) {
            Config::set_option(
                keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
                self.unverified.clone(),
            );
            Config::set_option(
                keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
                self.remember.clone(),
            );
            Config::set_option(
                keys::OPTION_PAIRING_HOST_AUTH.to_owned(),
                self.host_auth.clone(),
            );
            Config::clear_paired_viewers();
        }
    }

    #[tokio::test]
    async fn host_that_proves_its_pairing_knowledge_is_trusted_and_remembered() {
        let _guard = lock_security_tests();
        let _options = HostProofTestOptions::set("");
        for direct in [true, false] {
            let peer_id = format!("proof-peer-{}", Uuid::new_v4());
            let peer_config_id = format!("proof-config-{}", Uuid::new_v4());
            let (sign_pk, sign_sk) = sign::gen_keypair();
            let pk = host_proof_connect(
                direct,
                TestHostProof::Proves,
                &peer_id,
                &peer_config_id,
                sign_pk.0,
                sign_sk,
            )
            .await
            .unwrap_or_else(|e| panic!("direct={direct}: {e}"));
            assert_eq!(pk, sign_pk.0.to_vec());
            assert!(
                crate::common::has_trusted_peer_signing_key(&peer_config_id, &sign_pk.0).unwrap()
            );
            assert!(crate::common::has_host_proof_seen(&peer_config_id));
            PeerConfig::remove(&peer_config_id);
        }
    }

    #[tokio::test]
    async fn host_acknowledgement_under_another_key_is_rejected_before_trust() {
        let _guard = lock_security_tests();
        let _options = HostProofTestOptions::set("");
        for direct in [true, false] {
            for proof in [TestHostProof::WrongKey, TestHostProof::OmitsAfterAnnouncing] {
                let peer_id = format!("proof-peer-{}", Uuid::new_v4());
                let peer_config_id = format!("proof-config-{}", Uuid::new_v4());
                let (sign_pk, sign_sk) = sign::gen_keypair();
                let err = host_proof_connect(
                    direct,
                    proof,
                    &peer_id,
                    &peer_config_id,
                    sign_pk.0,
                    sign_sk,
                )
                .await
                .expect_err("a host without the pairing secret must not be trusted")
                .to_string();
                assert!(
                    err.contains("acknowledg"),
                    "direct={direct} {proof:?}: {err}"
                );
                assert!(
                    !crate::common::has_trusted_peer_signing_key(&peer_config_id, &sign_pk.0)
                        .unwrap(),
                    "direct={direct} {proof:?}: key was pinned"
                );
                assert!(!crate::common::has_host_proof_seen(&peer_config_id));
                PeerConfig::remove(&peer_config_id);
            }
        }
    }

    #[tokio::test]
    async fn older_hosts_are_accepted_in_warn_mode_and_refused_in_enforce_mode() {
        let _guard = lock_security_tests();
        for direct in [true, false] {
            {
                let _options = HostProofTestOptions::set("warn");
                let peer_id = format!("proof-peer-{}", Uuid::new_v4());
                let peer_config_id = format!("proof-config-{}", Uuid::new_v4());
                let (sign_pk, sign_sk) = sign::gen_keypair();
                host_proof_connect(
                    direct,
                    TestHostProof::Absent,
                    &peer_id,
                    &peer_config_id,
                    sign_pk.0,
                    sign_sk,
                )
                .await
                .unwrap_or_else(|e| panic!("warn, direct={direct}: {e}"));
                assert!(!crate::common::has_host_proof_seen(&peer_config_id));
                PeerConfig::remove(&peer_config_id);
            }
            {
                let _options = HostProofTestOptions::set("enforce");
                let peer_id = format!("proof-peer-{}", Uuid::new_v4());
                let peer_config_id = format!("proof-config-{}", Uuid::new_v4());
                let (sign_pk, sign_sk) = sign::gen_keypair();
                let err = host_proof_connect(
                    direct,
                    TestHostProof::Absent,
                    &peer_id,
                    &peer_config_id,
                    sign_pk.0,
                    sign_sk,
                )
                .await
                .expect_err("enforce mode refuses a host that cannot prove itself")
                .to_string();
                assert!(err.contains("cannot prove"), "direct={direct}: {err}");
                assert!(
                    !crate::common::has_trusted_peer_signing_key(&peer_config_id, &sign_pk.0)
                        .unwrap()
                );
                PeerConfig::remove(&peer_config_id);
            }
        }
    }

    #[tokio::test]
    async fn host_that_proved_itself_once_cannot_drop_the_proof_later() {
        let _guard = lock_security_tests();
        let _options = HostProofTestOptions::set("");
        for direct in [true, false] {
            let peer_id = format!("proof-peer-{}", Uuid::new_v4());
            let peer_config_id = format!("proof-config-{}", Uuid::new_v4());
            let (sign_pk, sign_sk) = sign::gen_keypair();
            host_proof_connect(
                direct,
                TestHostProof::Proves,
                &peer_id,
                &peer_config_id,
                sign_pk.0,
                sign_sk,
            )
            .await
            .unwrap_or_else(|e| panic!("direct={direct}: {e}"));
            // The key changed (a repair or an impostor) and the new host does not
            // prove anything: it is refused before the passphrase is requested.
            let (other_pk, other_sk) = sign::gen_keypair();
            let err = host_proof_connect(
                direct,
                TestHostProof::Absent,
                &peer_id,
                &peer_config_id,
                other_pk.0,
                other_sk,
            )
            .await
            .expect_err("a downgrade must be refused")
            .to_string();
            assert!(
                err.contains("proved its pairing knowledge"),
                "direct={direct}: {err}"
            );
            PeerConfig::remove(&peer_config_id);
        }
    }

    #[tokio::test]
    async fn replacing_a_pinned_key_shows_both_fingerprints_and_needs_approval() {
        let _guard = lock_security_tests();
        let _options = HostProofTestOptions::set("");
        for direct in [true, false] {
            let peer_id = format!("rotate-peer-{}", Uuid::new_v4());
            let peer_config_id = format!("rotate-config-{}", Uuid::new_v4());
            let interface = TestInterface::new(&peer_config_id, Some("host-proof-secret"));
            let (old_pk, old_sk) = sign::gen_keypair();
            host_proof_connect_with(
                &interface,
                direct,
                TestHostProof::Proves,
                &peer_id,
                &peer_config_id,
                old_pk.0,
                old_sk,
            )
            .await
            .unwrap_or_else(|e| panic!("first contact, direct={direct}: {e}"));
            // Pairing alone established the first pin: nothing to approve.
            assert!(interface.confirm_calls.lock().unwrap().is_empty());

            // The host shows up with another key and proves it knows the secret.
            let (new_pk, new_sk) = sign::gen_keypair();
            *interface.trust_error.lock().unwrap() = Some("declined".to_owned());
            let err = host_proof_connect_with(
                &interface,
                direct,
                TestHostProof::Proves,
                &peer_id,
                &peer_config_id,
                new_pk.0,
                new_sk.clone(),
            )
            .await
            .expect_err("a key change needs the user's approval")
            .to_string();
            assert!(err.contains("declined"), "direct={direct}: {err}");
            let contexts = interface.confirm_contexts.lock().unwrap().clone();
            assert_eq!(
                contexts,
                vec![PeerTrustContext::key_change(
                    &crate::common::pk_to_fingerprint(old_pk.0.to_vec())
                )],
                "direct={direct}"
            );
            assert!(
                crate::common::has_trusted_peer_signing_key(&peer_config_id, &old_pk.0).unwrap(),
                "declined: the old pin stays"
            );
            // The new key is still not the pinned one.
            assert!(
                crate::common::has_trusted_peer_signing_key(&peer_config_id, &new_pk.0).is_err()
            );

            // Approved: replaced, and only now.
            *interface.trust_error.lock().unwrap() = None;
            host_proof_connect_with(
                &interface,
                direct,
                TestHostProof::Proves,
                &peer_id,
                &peer_config_id,
                new_pk.0,
                new_sk,
            )
            .await
            .unwrap_or_else(|e| panic!("approved key change, direct={direct}: {e}"));
            assert!(
                crate::common::has_trusted_peer_signing_key(&peer_config_id, &new_pk.0).unwrap()
            );
            PeerConfig::remove(&peer_config_id);
        }
    }

    #[tokio::test]
    async fn test_secure_connection_reuses_paired_viewer() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let saved_remember = Config::get_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
        let peer_id = format!("secure-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("secure-config-{}", Uuid::new_v4());
        let (trusted_sign_pk, trusted_sign_sk) = sign::gen_keypair();
        let (rs_pk, rs_sk) = sign::gen_keypair();

        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "Y".to_owned(),
        );

        let first_interface = TestInterface::new(&peer_config_id, Some("server-secret"));
        let (addr, signed_id_pk, handle) = spawn_secure_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk.clone(),
            rs_sk.clone(),
            Some("server-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        Client::secure_connection(
            &peer_id,
            &peer_id,
            &peer_config_id,
            signed_id_pk,
            &crate::common::encode64(rs_pk.0),
            &first_interface,
            &mut conn,
        )
        .await
        .unwrap();
        handle.await.unwrap().unwrap();
        assert_eq!(first_interface.pairing_requests.lock().unwrap().len(), 1);
        assert!(crate::common::has_confirmed_rendezvous_paired_viewer(
            &peer_config_id
        ));

        let second_interface = TestInterface::new(&peer_config_id, None);
        let (addr, signed_id_pk, handle) = spawn_secure_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk,
            rs_sk,
            Some("server-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let pk = Client::secure_connection(
            &peer_id,
            &peer_id,
            &peer_config_id,
            signed_id_pk,
            &crate::common::encode64(rs_pk.0),
            &second_interface,
            &mut conn,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pk, trusted_sign_pk.0.to_vec());
        assert!(second_interface.pairing_requests.lock().unwrap().is_empty());
        handle.await.unwrap().unwrap();

        PeerConfig::remove(&peer_config_id);
        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            saved_remember,
        );
    }

    #[tokio::test]
    async fn test_secure_connection_clears_deleted_paired_viewer_and_requires_passphrase() {
        let _guard = lock_security_tests();
        let saved_allow = Config::get_option(keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST);
        let saved_remember = Config::get_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
        let peer_id = format!("secure-peer-{}", Uuid::new_v4());
        let peer_config_id = format!("secure-config-{}", Uuid::new_v4());
        let (trusted_sign_pk, trusted_sign_sk) = sign::gen_keypair();
        let (rs_pk, rs_sk) = sign::gen_keypair();

        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            "N".to_owned(),
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            "Y".to_owned(),
        );
        crate::common::pin_trusted_peer_signing_key(&peer_id, &peer_config_id, &trusted_sign_pk.0)
            .unwrap();
        crate::common::set_confirmed_rendezvous_paired_viewer(&peer_config_id, true);

        let refused_interface = TestInterface::new(&peer_config_id, None);
        let (addr, signed_id_pk, handle) = spawn_secure_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk.clone(),
            rs_sk.clone(),
            Some("server-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let err = Client::secure_connection(
            &peer_id,
            &peer_id,
            &peer_config_id,
            signed_id_pk,
            &crate::common::encode64(rs_pk.0),
            &refused_interface,
            &mut conn,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("pairing passphrase required"));
        assert!(refused_interface
            .pairing_requests
            .lock()
            .unwrap()
            .is_empty());
        assert!(!crate::common::has_confirmed_rendezvous_paired_viewer(
            &peer_config_id
        ));
        let _ = handle.await;

        let retry_interface = TestInterface::new(&peer_config_id, Some("server-secret"));
        let (addr, signed_id_pk, handle) = spawn_secure_handshake_peer(
            peer_id.clone(),
            trusted_sign_pk.0,
            trusted_sign_sk,
            rs_sk,
            Some("server-secret".to_owned()),
        )
        .await
        .unwrap();
        let mut conn = connect_security_test_tcp(&addr).await.unwrap();
        let pk = Client::secure_connection(
            &peer_id,
            &peer_id,
            &peer_config_id,
            signed_id_pk,
            &crate::common::encode64(rs_pk.0),
            &retry_interface,
            &mut conn,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(pk, trusted_sign_pk.0.to_vec());
        assert_eq!(retry_interface.pairing_requests.lock().unwrap().len(), 1);
        assert!(crate::common::has_confirmed_rendezvous_paired_viewer(
            &peer_config_id
        ));
        handle.await.unwrap().unwrap();

        PeerConfig::remove(&peer_config_id);
        Config::clear_paired_viewers();
        Config::set_option(
            keys::OPTION_ALLOW_UNVERIFIED_PEER_TRUST.to_owned(),
            saved_allow,
        );
        Config::set_option(
            keys::OPTION_REMEMBER_PAIRED_VIEWERS.to_owned(),
            saved_remember,
        );
    }

    #[tokio::test]
    async fn test_start_retries_once_after_rendezvous_pairing_was_cleared() {
        let _guard = lock_security_tests();
        let peer_config_id = format!("secure-config-{}", Uuid::new_v4());
        let attempts = Arc::new(Mutex::new(0usize));

        crate::common::set_confirmed_rendezvous_paired_viewer(&peer_config_id, true);
        let result = Client::retry_after_cleared_rendezvous_pairing(&peer_config_id, || {
            let attempts = attempts.clone();
            let peer_config_id = peer_config_id.clone();
            async move {
                let mut attempts = attempts.lock().unwrap();
                *attempts += 1;
                if *attempts == 1 {
                    crate::common::set_confirmed_rendezvous_paired_viewer(&peer_config_id, false);
                    bail!("Handshake failed: pairing passphrase required");
                }
                Ok("retried")
            }
        })
        .await
        .unwrap();

        assert_eq!(result, "retried");
        assert_eq!(*attempts.lock().unwrap(), 2);
        PeerConfig::remove(&peer_config_id);
    }
}

async fn test_udp_uat(
    udp_socket: Arc<UdpSocket>,
    server_addr: SocketAddr,
    udp_port: Arc<Mutex<u16>>,
    mut stop_udp_rx: oneshot::Receiver<()>,
) -> ResultType<()> {
    let (tx, mut rx) = oneshot::channel::<_>();
    tokio::spawn(async {
        if let Ok(v) = crate::test_nat_ipv4().await {
            tx.send(v).ok();
        }
    });

    let start = Instant::now();
    let mut msg_out = RendezvousMessage::new();
    let licence_key = crate::get_key(true).await;
    msg_out.set_test_nat_request(TestNatRequest {
        licence_key,
        ..Default::default()
    });
    // Adaptive retry strategy that works within TCP RTT constraints
    // Start with aggressive sending, then back off
    let mut retry_interval = Duration::from_millis(20); // Start fast
    const MAX_INTERVAL: Duration = Duration::from_millis(200);
    let mut packets_sent = 0;

    // Send initial burst to improve reliability
    let data = msg_out.write_to_bytes()?;
    for _ in 0..2 {
        if let Err(e) = udp_socket.send_to(&data, server_addr).await {
            log::warn!("Failed to send initial UDP NAT test packet: {}", e);
        } else {
            packets_sent += 1;
        }
    }
    let mut last_send_time = Instant::now();
    let mut buf = [0u8; 1500];

    loop {
        tokio::select! {
            Ok((addr, server)) = &mut rx => {
                *udp_port.lock().unwrap() = addr.port();
                log::debug!("UDP NAT test received response from {}: {}", addr, server);
                break;
            }
            _ = &mut stop_udp_rx => {
                log::debug!("UDP NAT test received stop signal after {} packets", packets_sent);
                break;
            }
            _ = hbb_common::sleep(retry_interval.as_secs_f32()) => {
                // Adaptive retry: send fewer packets as time goes on
                let elapsed = last_send_time.elapsed();

                if elapsed >= retry_interval {
                    // Send single packet (not double) to reduce network load
                    if let Err(e) = udp_socket.send_to(&data, server_addr).await {
                        log::warn!("Failed to send UDP NAT test retry packet: {}", e);
                    } else {
                        packets_sent += 1;
                    }

                    // Exponentially increase interval to reduce network pressure
                    retry_interval = std::cmp::min(
                        Duration::from_millis((retry_interval.as_millis() as f64 * 1.5) as u64),
                        MAX_INTERVAL
                    );
                    last_send_time = Instant::now();
                }
            }
            res = udp_socket.recv(&mut buf[..]) => {
                match res {
                    Ok(n) => {
                        match RendezvousMessage::parse_from_bytes(&buf[0..n]) {
                            Ok(msg_in) => {
                                if let Some(rendezvous_message::Union::TestNatResponse(response)) = msg_in.union {
                                    *udp_port.lock().unwrap() = response.port as u16;
                                    break;
                                }
                            }
                            Err(e) => {
                                log::warn!("Failed to parse UDP NAT test response: {}", e);
                            }
                        }
                    }
                    Err(e) => {
                        log::warn!("UDP NAT test socket error: {}", e);
                    }
                }
            }
        }
    }

    let final_port = *udp_port.lock().unwrap();
    log::debug!(
        "UDP NAT test to {:?} finished: time={:?}, port={}, packets_sent={}, success={}",
        server_addr,
        start.elapsed(),
        final_port,
        packets_sent,
        final_port > 0
    );
    Ok(())
}

#[inline]
async fn udp_nat_connect(
    socket: Arc<UdpSocket>,
    typ: &'static str,
    ms_timeout: u64,
) -> ResultType<(Stream, Option<KcpStream>, &'static str)> {
    crate::punch_udp(socket.clone(), false)
        .await
        .map_err(|err| {
            log::debug!("{err}");
            anyhow!(err)
        })?;
    let res = KcpStream::connect(socket, Duration::from_millis(ms_timeout))
        .await
        .map_err(|err| {
            log::debug!("Failed to connect KCP stream: {}", err);
            anyhow!(err)
        })?;
    Ok((res.1, Some(res.0), typ))
}

#[cfg(test)]
mod audio_buffer_tests {
    use super::*;

    /// Each session has its own audio buffer, and whether a buffer may drop data is decided at
    /// most every 12 seconds. The time of the last decision was kept in one `static` for the
    /// whole process: a session that had just decided kept every other session from deciding
    /// for the next 12 seconds.
    #[cfg(not(any(target_os = "linux", target_os = "ios")))]
    #[test]
    fn each_audio_buffer_decides_on_its_own_when_to_shrink() {
        let mut first = AudioBuffer::default();
        let mut second = AudioBuffer::default();
        second.try_shrink(0);
        first.try_shrink(0);
        std::thread::sleep(std::time::Duration::from_millis(12_500));
        first.try_shrink(0);
        second.try_shrink(0);
        // A buffer that decided has cleared its statistics.
        assert!(
            second.2.iter().all(|count| *count == 0),
            "the second buffer was kept from deciding: {:?}",
            second.2
        );
    }

    /// The clock of one buffer: the first call starts it, then one decision per 12 seconds.
    #[test]
    fn audio_shrink_gate_decides_once_per_interval() {
        let mut first = AudioShrinkGate::default();
        let mut second = AudioShrinkGate::default();
        assert!(!first.due(1_000));
        assert!(!second.due(1_000));
        assert!(!first.due(12_999));
        assert!(first.due(13_000));
        // The second buffer is not held back by the decision of the first.
        assert!(second.due(13_000));
        assert!(!first.due(24_999));
        assert!(first.due(25_000));
    }
}

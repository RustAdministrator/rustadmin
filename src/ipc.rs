use crate::{
    common::CheckTestNatType,
    privacy_mode::PrivacyModeState,
    ui_interface::{get_local_option, set_local_option},
};
#[path = "ipc/auth.rs"]
mod ipc_auth;
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[path = "ipc/fs.rs"]
mod ipc_fs;
#[cfg(all(target_os = "linux", feature = "drm"))]
pub(crate) mod drm;
use bytes::Bytes;
use parity_tokio_ipc::{
    Connection as Conn, ConnectionClient as ConnClient, Endpoint, Incoming, SecurityAttributes,
};
use serde_derive::{Deserialize, Serialize};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::cell::Cell;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::os::unix::fs::PermissionsExt;
#[cfg(all(
    feature = "hwcodec",
    not(any(target_os = "android", target_os = "ios"))
))]
use std::sync::{Mutex, OnceLock};
use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
};

#[cfg(all(feature = "flutter", feature = "plugin_framework"))]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::plugin::ipc::Plugin;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use clipboard::ClipboardFile;
use hbb_common::{
    allow_err, bail, bytes,
    bytes_codec::BytesCodec,
    config::{
        self,
        keys::{self, OPTION_ALLOW_WEBSOCKET},
        Config, Config2,
    },
    futures::StreamExt as _,
    futures_util::sink::SinkExt,
    log, password_security as password, timeout,
    tokio::{
        self,
        io::{AsyncRead, AsyncWrite},
    },
    tokio_util::codec::Framed,
    ResultType,
};

use crate::{common::is_server, privacy_mode, rendezvous_mediator::RendezvousMediator};
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use ipc_auth::active_uid;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ipc_auth::authorize_service_scoped_ipc_connection;
#[cfg(windows)]
pub(crate) use ipc_auth::authorize_windows_portable_service_ipc_connection;
#[cfg(windows)]
pub(crate) use ipc_auth::ensure_peer_executable_matches_current_by_pid_opt;
#[cfg(windows)]
pub(crate) use ipc_auth::log_rejected_windows_ipc_connection;
#[cfg(windows)]
use ipc_auth::{
    authorize_windows_main_ipc_connection, portable_service_listener_security_attributes,
    should_allow_everyone_create_on_windows,
};
#[cfg(target_os = "linux")]
pub(crate) use ipc_auth::{
    ensure_peer_executable_matches_current_by_fd, is_allowed_service_peer_uid,
    log_rejected_uinput_connection, peer_uid_from_fd,
};
#[cfg(target_os = "linux")]
use ipc_fs::terminal_count_candidate_uids;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use ipc_fs::{
    check_pid, ensure_secure_ipc_parent_dir, scrub_secure_ipc_parent_dir,
    should_scrub_parent_entries_after_check_pid, write_pid,
};

// IPC actions here.
pub const IPC_ACTION_CLOSE: &str = "close";
#[cfg(windows)]
const PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS: u64 = 3_000;
#[cfg(windows)]
pub(crate) const IPC_TOKEN_LEN: usize = 64;
#[cfg(windows)]
const IPC_TOKEN_RANDOM_BYTES: usize = IPC_TOKEN_LEN / 2;
#[cfg(windows)]
const _: () = assert!(IPC_TOKEN_LEN % 2 == 0);
pub static EXIT_RECV_CLOSE: AtomicBool = AtomicBool::new(true);

#[cfg(any(target_os = "linux", target_os = "macos"))]
thread_local! {
    static USE_USER_MAIN_IPC: Cell<bool> = Cell::new(false);
}

#[must_use = "bind this guard to a local variable to keep the IPC scope active"]
/// Thread-local guard for routing root main IPC to the active user on Linux/macOS.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct UserMainIpcScope {
    previous: bool,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl UserMainIpcScope {
    pub(crate) fn new() -> Self {
        let previous = USE_USER_MAIN_IPC.with(|use_user_main| {
            let previous = use_user_main.get();
            use_user_main.set(true);
            previous
        });
        Self { previous }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for UserMainIpcScope {
    fn drop(&mut self) {
        USE_USER_MAIN_IPC.with(|use_user_main| use_user_main.set(self.previous));
    }
}

#[inline]
pub async fn connect_service(ms_timeout: u64) -> ResultType<ConnectionTmpl<ConnClient>> {
    connect(ms_timeout, crate::POSTFIX_SERVICE).await
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum FS {
    ReadEmptyDirs {
        dir: String,
        include_hidden: bool,
    },
    ReadDir {
        dir: String,
        include_hidden: bool,
    },
    RemoveDir {
        path: String,
        id: i32,
        recursive: bool,
    },
    RemoveFile {
        path: String,
        id: i32,
        file_num: i32,
    },
    CreateDir {
        path: String,
        id: i32,
    },
    NewWrite {
        path: String,
        id: i32,
        file_num: i32,
        files: Vec<(String, u64)>,
        overwrite_detection: bool,
        total_size: u64,
        conn_id: i32,
    },
    CancelWrite {
        id: i32,
    },
    WriteBlock {
        id: i32,
        file_num: i32,
        data: Bytes,
        compressed: bool,
        /// `FileTransferBlock::blk_id`: the block's number within its file, zero when the
        /// sender does not number blocks. Absent in messages from an older build.
        #[serde(default)]
        blk_id: u32,
    },
    WriteDone {
        id: i32,
        file_num: i32,
    },
    WriteError {
        id: i32,
        file_num: i32,
        err: String,
    },
    WriteOffset {
        id: i32,
        file_num: i32,
        offset_blk: u32,
    },
    CheckDigest {
        id: i32,
        file_num: i32,
        file_size: u64,
        last_modified: u64,
        is_upload: bool,
        is_resume: bool,
    },
    SendConfirm(Vec<u8>),
    Rename {
        id: i32,
        path: String,
        new_name: String,
    },
    // CM-side file reading operations (Windows only)
    // These enable Connection Manager to read files and stream them back to Connection
    ReadFile {
        path: String,
        id: i32,
        file_num: i32,
        include_hidden: bool,
        conn_id: i32,
        overwrite_detection: bool,
    },
    CancelRead {
        id: i32,
        conn_id: i32,
    },
    SendConfirmForRead {
        id: i32,
        file_num: i32,
        skip: bool,
        offset_blk: u32,
        conn_id: i32,
    },
    ReadAllFiles {
        path: String,
        id: i32,
        include_hidden: bool,
        conn_id: i32,
    },
}

#[cfg(target_os = "windows")]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t")]
pub struct ClipboardNonFile {
    pub compress: bool,
    pub content: bytes::Bytes,
    pub content_len: usize,
    pub next_raw: bool,
    pub width: i32,
    pub height: i32,
    // message.proto: ClipboardFormat
    pub format: i32,
    pub special_name: String,
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataKeyboard {
    Sequence(String),
    KeyDown(enigo::Key),
    KeyUp(enigo::Key),
    KeyClick(enigo::Key),
    GetKeyState(enigo::Key),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataKeyboardResponse {
    GetKeyState(bool),
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataMouse {
    MoveTo(i32, i32),
    MoveRelative(i32, i32),
    Down(enigo::MouseButton),
    Up(enigo::MouseButton),
    Click(enigo::MouseButton),
    ScrollX(i32),
    ScrollY(i32),
    Refresh,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataControl {
    Resolution {
        minx: i32,
        maxx: i32,
        miny: i32,
        maxy: i32,
    },
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum DataPortableService {
    Ping,
    Pong,
    AuthToken(String),
    AuthResult(bool),
    ConnCount(Option<usize>),
    Mouse((Vec<u8>, i32, String, u32, bool, bool)),
    Pointer((Vec<u8>, i32)),
    Key(Vec<u8>),
    RequestStart,
    WillClose,
    CmShowElevation(bool),
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(tag = "t", content = "c")]
pub enum Data {
    Login {
        id: i32,
        is_file_transfer: bool,
        is_view_camera: bool,
        is_terminal: bool,
        peer_id: String,
        name: String,
        avatar: String,
        authorized: bool,
        port_forward: String,
        keyboard: bool,
        clipboard: bool,
        audio: bool,
        file: bool,
        file_transfer_enabled: bool,
        restart: bool,
        recording: bool,
        block_input: bool,
        from_switch: bool,
    },
    ChatMessage {
        text: String,
    },
    SwitchPermission {
        name: String,
        enabled: bool,
    },
    PermissionUpdate {
        name: String,
        enabled: bool,
    },
    PermissionRequest {
        request_id: u64,
        name: String,
        enabled: bool,
    },
    PermissionRequestResult {
        request_id: u64,
        name: String,
        enabled: bool,
        approved: bool,
    },
    SystemInfo(Option<String>),
    ClickTime(i64),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    MouseMoveTime(i64),
    Authorize,
    Close,
    #[cfg(windows)]
    SAS,
    UserSid(Option<u32>),
    OnlineStatus(Option<(i64, bool)>),
    Config((String, Option<String>)),
    Options(Option<HashMap<String, String>>),
    NatType(Option<i32>),
    ConfirmedKey(Option<(Vec<u8>, Vec<u8>)>),
    RawMessage(Vec<u8>),
    Socks(Option<config::Socks5Server>),
    FS(FS),
    Test,
    SyncConfig(Option<Box<(Config, Config2)>>),
    #[cfg(target_os = "windows")]
    ClipboardFile(ClipboardFile),
    ClipboardFileEnabled(bool),
    #[cfg(target_os = "windows")]
    ClipboardNonFile(Option<(String, Vec<ClipboardNonFile>)>),
    #[cfg(target_os = "windows")]
    ClipboardDebug(Vec<String>),
    PrivacyModeState((i32, PrivacyModeState, String)),
    TestRendezvousServer,
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Keyboard(DataKeyboard),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    KeyboardResponse(DataKeyboardResponse),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Mouse(DataMouse),
    Control(DataControl),
    Theme(String),
    Language(String),
    Empty,
    Disconnected,
    DataPortableService(DataPortableService),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesRequest(String),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesUuid(String, String, Option<bool>),
    #[cfg(feature = "flutter")]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    SwitchSidesBack,
    UrlLink(String),
    VoiceCallIncoming,
    StartVoiceCall,
    VoiceCallResponse(bool),
    CloseVoiceCall(String),
    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Plugin(Plugin),
    #[cfg(windows)]
    SyncWinCpuUsage(Option<f64>),
    FileTransferLog((String, String)),
    #[cfg(windows)]
    ControlledSessionCount(usize),
    CmErr(String),
    // CM-side file reading responses (Windows only)
    // These are sent from CM back to Connection when CM handles file reading
    /// Response to ReadFile: contains initial file list or error
    ReadJobInitResult {
        id: i32,
        file_num: i32,
        include_hidden: bool,
        conn_id: i32,
        /// Serialized protobuf bytes of FileDirectory, or error string
        result: Result<Vec<u8>, String>,
    },
    /// File data block read by CM.
    ///
    /// The actual data is sent separately via `send_raw()` after this message to avoid
    /// JSON encoding overhead for large binary data. This mirrors the `WriteBlock` pattern.
    ///
    /// **Protocol:**
    /// - Sender: `send(FileBlockFromCM{...})` then `send_raw(data)`
    /// - Receiver: `next()` returns `FileBlockFromCM`, then `next_raw()` returns data bytes
    ///
    /// **Note on empty data (e.g., empty files):**
    /// Empty data is supported. The IPC connection uses `BytesCodec` with `raw=false` (default),
    /// which prefixes each frame with a length header. So `send_raw(Bytes::new())` sends a
    /// 1-byte frame (length=0), and `next_raw()` correctly returns an empty `BytesMut`.
    /// See `../hbb_common/src/bytes_codec.rs` test `test_codec2` for verification.
    FileBlockFromCM {
        id: i32,
        file_num: i32,
        /// Data is sent separately via `send_raw()` to avoid JSON encoding overhead.
        /// This field is skipped during serialization; sender must call `send_raw()` after sending.
        /// Receiver must call `next_raw()` and populate this field manually.
        #[serde(skip)]
        data: bytes::Bytes,
        compressed: bool,
        conn_id: i32,
        /// `FileTransferBlock::blk_id`: the block's number within its file. Absent in
        /// messages from an older build, which reads as zero ("not numbered").
        #[serde(default)]
        blk_id: u32,
    },
    /// The service passed `count` blocks of `FileBlockFromCM` on to the stream (or discarded
    /// them); the connection manager may read that many more. See `cm_file_flow`.
    FileBlockAck {
        conn_id: i32,
        count: u32,
    },
    /// File read completed successfully
    FileReadDone {
        id: i32,
        file_num: i32,
        conn_id: i32,
    },
    /// File read failed with error
    FileReadError {
        id: i32,
        file_num: i32,
        err: String,
        conn_id: i32,
    },
    /// Digest info from CM for overwrite detection
    FileDigestFromCM {
        id: i32,
        file_num: i32,
        last_modified: u64,
        file_size: u64,
        is_resume: bool,
        conn_id: i32,
    },
    /// Response to ReadAllFiles: recursive directory listing
    AllFilesResult {
        id: i32,
        conn_id: i32,
        path: String,
        /// Serialized protobuf bytes of FileDirectory, or error string
        result: Result<Vec<u8>, String>,
    },
    CheckHwcodec,
    #[cfg(feature = "flutter")]
    VideoConnCount(Option<usize>),
    // Although the key is not necessary, it is used to avoid hardcoding the key.
    WaylandScreencastRestoreToken((String, String)),
    #[cfg(target_os = "linux")]
    GreeterHandover,
    #[cfg(target_os = "linux")]
    CmWindowClosed,
    HwCodecConfig(Option<String>),
    RemoveTrustedDevices(Vec<Bytes>),
    ClearTrustedDevices,
    RemovePairedViewers(Vec<Bytes>),
    ClearPairedViewers,
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    PrinterData(Vec<u8>),
    InstallOption(Option<(String, String)>),
    #[cfg(all(
        feature = "flutter",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    ControllingSessionCount(usize),
    #[cfg(target_os = "linux")]
    TerminalSessionCount(usize),
    #[cfg(target_os = "windows")]
    PortForwardSessionCount(Option<usize>),
    SocksWs(Option<Box<(Option<config::Socks5Server>, String)>>),
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    Whiteboard((String, crate::whiteboard::CustomEvent)),
    ShouldBlockRustAdminGuiForActiveSessions(Option<bool>),
    ControlPermissionsRemoteModify(Option<bool>),
    #[cfg(target_os = "windows")]
    FileTransferEnabledState(Option<bool>),
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn service_channel_accepts_data(data: &Data) -> bool {
    matches!(data, Data::SyncConfig(_))
}

#[tokio::main(flavor = "current_thread")]
pub async fn start(postfix: &str) -> ResultType<()> {
    let mut incoming = new_listener(postfix).await?;
    loop {
        if let Some(result) = incoming.next().await {
            match result {
                Ok(stream) => {
                    let mut stream = Connection::new(stream);
                    let postfix = postfix.to_owned();
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    if config::is_service_ipc_postfix(&postfix) {
                        if !authorize_service_scoped_ipc_connection(&stream, &postfix) {
                            continue;
                        }
                    }
                    #[cfg(windows)]
                    if postfix.is_empty() {
                        if !authorize_windows_main_ipc_connection(&stream, &postfix) {
                            continue;
                        }
                    }
                    tokio::spawn(async move {
                        loop {
                            match stream.next().await {
                                Err(err) => {
                                    log::trace!("ipc '{}' connection closed: {}", postfix, err);
                                    break;
                                }
                                Ok(Some(data)) => {
                                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                                    if postfix == crate::POSTFIX_SERVICE {
                                        if service_channel_accepts_data(&data) {
                                            handle(data, &mut stream).await;
                                        } else {
                                            log::warn!(
                                                "Rejected non-sync data on protected _service IPC channel: postfix={}, data_kind={:?}, peer_uid={:?}",
                                                postfix,
                                                std::mem::discriminant(&data),
                                                stream.peer_uid()
                                            );
                                            break;
                                        }
                                        continue;
                                    }
                                    handle(data, &mut stream).await;
                                }
                                Ok(None) => {
                                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                                    {
                                        if postfix == crate::POSTFIX_SERVICE {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                    });
                }
                Err(err) => {
                    log::error!("Couldn't get client: {:?}", err);
                }
            }
        }
    }
}

fn configured_ipc_endpoint(path: &str, postfix: &str) -> ResultType<Endpoint> {
    let mut endpoint = Endpoint::new(path.to_owned());
    let security_attrs = {
        #[cfg(windows)]
        {
            if postfix == "_portable_service" {
                portable_service_listener_security_attributes()
            } else if should_allow_everyone_create_on_windows(postfix) {
                SecurityAttributes::allow_everyone_create()
            } else {
                Ok(SecurityAttributes::empty())
            }
        }
        #[cfg(not(windows))]
        {
            SecurityAttributes::allow_everyone_create()
        }
    };
    match security_attrs {
        Ok(attr) => endpoint.set_security_attributes(attr),
        Err(err) => {
            log::error!("Failed to set ipc{} security: {}", postfix, err);
            #[cfg(windows)]
            if postfix == "_portable_service" {
                return Err(err.into());
            }
        }
    };
    Ok(endpoint)
}

fn finish_new_listener(path: &str, postfix: &str, incoming: Incoming) -> ResultType<Incoming> {
    if postfix == crate::POSTFIX_SERVICE {
        log::info!("Started protected ipc service server: postfix={}", postfix);
    } else {
        log::info!("Started ipc{} server at path: {}", postfix, path);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let socket_mode = if config::is_service_ipc_postfix(postfix) {
            0o666
        } else {
            0o600
        };
        if let Err(err) =
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(socket_mode))
        {
            log::error!(
                "Failed to set permissions on ipc{} socket at path {}: {}",
                postfix,
                path,
                err
            );
            std::fs::remove_file(path).ok();
            return Err(err.into());
        }
        write_pid(postfix);
    }
    Ok(incoming)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn is_addr_in_use(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::AddrInUse
        || err.raw_os_error() == Some(hbb_common::libc::EADDRINUSE)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
async fn retry_stale_ipc_listener_bind(
    path: &str,
    postfix: &str,
    err: &std::io::Error,
) -> ResultType<Option<Incoming>> {
    if !is_addr_in_use(err) {
        return Ok(None);
    }
    if check_pid(postfix).await {
        log::warn!(
            "ipc{} listener at path {} is already owned by another live RustAdmin process",
            postfix,
            path
        );
        return Ok(None);
    }

    log::warn!(
        "ipc{} bind found a stale socket at path {}; scrubbing and retrying once",
        postfix,
        path
    );
    scrub_secure_ipc_parent_dir(path, postfix)?;

    let mut endpoint = configured_ipc_endpoint(path, postfix)?;
    match endpoint.incoming() {
        Ok(incoming) => Ok(Some(incoming)),
        Err(retry_err) => {
            log::error!(
                "Failed to start ipc{} server after stale socket retry at path {}: {}",
                postfix,
                path,
                retry_err
            );
            Err(retry_err.into())
        }
    }
}

pub async fn new_listener(postfix: &str) -> ResultType<Incoming> {
    let path = Config::ipc_path(postfix);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let should_scrub_parent_entries = ensure_secure_ipc_parent_dir(&path, postfix)?;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let existing_listener_alive = check_pid(postfix).await;
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if should_scrub_parent_entries_after_check_pid(
        should_scrub_parent_entries,
        existing_listener_alive,
    ) {
        scrub_secure_ipc_parent_dir(&path, postfix)?;
    }
    let mut endpoint = configured_ipc_endpoint(&path, postfix)?;
    match endpoint.incoming() {
        Ok(incoming) => finish_new_listener(&path, postfix, incoming),
        Err(err) => {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(incoming) = retry_stale_ipc_listener_bind(&path, postfix, &err).await? {
                return finish_new_listener(&path, postfix, incoming);
            }
            log::error!(
                "Failed to start ipc{} server at path {}: {}",
                postfix,
                path,
                err
            );
            Err(err.into())
        }
    }
}

pub struct CheckIfRestart {
    stop_service: String,
    rendezvous_servers: Vec<String>,
    audio_input: String,
    voice_call_input: String,
    ws: String,
    disable_udp: String,
    allow_insecure_tls_fallback: String,
    allow_id_relay_server: String,
    relay_server: String,
    api_server: String,
    #[cfg(windows)]
    process_priority: String,
}

impl CheckIfRestart {
    pub fn new() -> CheckIfRestart {
        CheckIfRestart {
            stop_service: Config::get_option("stop-service"),
            rendezvous_servers: Config::get_rendezvous_servers(),
            audio_input: Config::get_option("audio-input"),
            voice_call_input: Config::get_option("voice-call-input"),
            ws: Config::get_option(OPTION_ALLOW_WEBSOCKET),
            disable_udp: Config::get_option(config::keys::OPTION_DISABLE_UDP),
            allow_insecure_tls_fallback: Config::get_option(
                config::keys::OPTION_ALLOW_INSECURE_TLS_FALLBACK,
            ),
            allow_id_relay_server: Config::get_option(config::keys::OPTION_ALLOW_ID_RELAY_SERVER),
            relay_server: Config::get_option(config::keys::OPTION_RELAY_SERVER),
            api_server: Config::get_option("api-server"),
            #[cfg(windows)]
            process_priority: Config::get_option(crate::platform::windows::OPTION_PROCESS_PRIORITY),
        }
    }
}
impl Drop for CheckIfRestart {
    fn drop(&mut self) {
        // If https proxy is used, we need to restart rendezvous mediator.
        // No need to check if https proxy is used, because this option does not change frequently
        // and restarting mediator is safe even https proxy is not used.
        let allow_insecure_tls_fallback_changed = self.allow_insecure_tls_fallback
            != Config::get_option(config::keys::OPTION_ALLOW_INSECURE_TLS_FALLBACK);
        if allow_insecure_tls_fallback_changed
            || self.stop_service != Config::get_option("stop-service")
            || self.rendezvous_servers != Config::get_rendezvous_servers()
            || self.ws != Config::get_option(OPTION_ALLOW_WEBSOCKET)
            || self.disable_udp != Config::get_option(config::keys::OPTION_DISABLE_UDP)
            || self.allow_id_relay_server
                != Config::get_option(config::keys::OPTION_ALLOW_ID_RELAY_SERVER)
            || self.relay_server != Config::get_option(config::keys::OPTION_RELAY_SERVER)
            || self.api_server != Config::get_option("api-server")
        {
            if allow_insecure_tls_fallback_changed {
                hbb_common::tls::reset_tls_cache();
            }
            RendezvousMediator::restart();
        }
        if self.audio_input != Config::get_option("audio-input") {
            crate::audio_service::restart();
        }
        if self.voice_call_input != Config::get_option("voice-call-input") {
            crate::audio_service::set_voice_call_input_device(
                Some(Config::get_option("voice-call-input")),
                true,
            )
        }
        #[cfg(windows)]
        if self.process_priority
            != Config::get_option(crate::platform::windows::OPTION_PROCESS_PRIORITY)
        {
            crate::platform::windows::apply_configured_process_priority("server");
        }
    }
}

async fn handle(data: Data, stream: &mut Connection) {
    match data {
        #[cfg(target_os = "linux")]
        Data::GreeterHandover => {
            if crate::is_server() && stream.peer_uid() == Some(0) {
                crate::server::notify_greeter_viewers().await;
                allow_err!(stream.send(&Data::GreeterHandover).await);
            }
        }
        Data::SystemInfo(_) => {
            let info = format!(
                "log_path: {}, config: {}, username: {}",
                Config::log_path().to_str().unwrap_or(""),
                Config::file().to_str().unwrap_or(""),
                crate::username(),
            );
            allow_err!(stream.send(&Data::SystemInfo(Some(info))).await);
        }
        Data::ClickTime(_) => {
            let t = crate::server::CLICK_TIME.load(Ordering::SeqCst);
            allow_err!(stream.send(&Data::ClickTime(t)).await);
        }
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::MouseMoveTime(_) => {
            let t = crate::server::MOUSE_MOVE_TIME.load(Ordering::SeqCst);
            allow_err!(stream.send(&Data::MouseMoveTime(t)).await);
        }
        Data::Close => {
            log::info!("Receive close message");
            if EXIT_RECV_CLOSE.load(Ordering::SeqCst) {
                #[cfg(not(target_os = "android"))]
                crate::server::input_service::fix_key_down_timeout_at_exit();
                if is_server() {
                    let _ = privacy_mode::turn_off_privacy(0, Some(PrivacyModeState::OffByPeer));
                }
                #[cfg(any(target_os = "macos", target_os = "linux"))]
                if crate::is_main() {
                    // below part is for main windows can be reopen during rustdesk installation and installing service from UI
                    // this make new ipc server (domain socket) can be created.
                    std::fs::remove_file(&Config::ipc_path("")).ok();
                    #[cfg(target_os = "linux")]
                    {
                        hbb_common::sleep((crate::platform::SERVICE_INTERVAL * 2) as f32 / 1000.0)
                            .await;
                        // https://github.com/rustdesk/rustdesk/discussions/9254
                        crate::run_me::<&str>(vec!["--no-server"]).ok();
                    }
                    #[cfg(target_os = "macos")]
                    {
                        // our launchagent interval is 1 second
                        hbb_common::sleep(1.5).await;
                        std::process::Command::new("open")
                            .arg("-n")
                            .arg(&format!("/Applications/{}.app", crate::get_app_name()))
                            .spawn()
                            .ok();
                        // This handler does not run on AppKit's main thread. Terminating NSApp
                        // from here can abort Flutter during the first-run service handoff.
                        hbb_common::sleep(0.3).await;
                        std::process::exit(0);
                    }
                    #[cfg(target_os = "linux")]
                    {
                        // leave above open a little time
                        hbb_common::sleep(0.3).await;
                        // in case below exit failed
                        crate::platform::quit_gui();
                    }
                }
                std::process::exit(-1); // to make sure --server luauchagent process can restart because SuccessfulExit used
            }
        }
        Data::OnlineStatus(_) => {
            let x = config::get_online_state();
            let confirmed = Config::get_key_confirmed();
            allow_err!(stream.send(&Data::OnlineStatus(Some((x, confirmed)))).await);
        }
        Data::ConfirmedKey(None) => {
            let out = if Config::get_key_confirmed() {
                Some(Config::get_key_pair())
            } else {
                None
            };
            allow_err!(stream.send(&Data::ConfirmedKey(out)).await);
        }
        Data::Socks(s) => match s {
            None => {
                allow_err!(stream.send(&Data::Socks(Config::get_socks())).await);
            }
            Some(data) => {
                let _nat = CheckTestNatType::new();
                if data.proxy.is_empty() {
                    Config::set_socks(None);
                } else {
                    Config::set_socks(Some(data));
                }
                RendezvousMediator::restart();
                log::info!("socks updated");
            }
        },
        Data::SocksWs(s) => match s {
            None => {
                allow_err!(
                    stream
                        .send(&Data::SocksWs(Some(Box::new((
                            Config::get_socks(),
                            Config::get_option(OPTION_ALLOW_WEBSOCKET)
                        )))))
                        .await
                );
            }
            _ => {}
        },
        #[cfg(feature = "flutter")]
        Data::VideoConnCount(None) => {
            let n = crate::server::AUTHED_CONNS
                .lock()
                .unwrap()
                .iter()
                .filter(|x| x.conn_type == crate::server::AuthConnType::Remote)
                .count();
            allow_err!(stream.send(&Data::VideoConnCount(Some(n))).await);
        }
        Data::Config((name, value)) => match value {
            None => {
                let value;
                if name == "id" {
                    value = Some(Config::get_id());
                } else if name == "temporary-password" {
                    value = Some(password::temporary_password());
                } else if name == "permanent-password-storage-and-salt" {
                    let (storage, salt) = Config::get_local_permanent_password_storage_and_salt();
                    value = Some(storage + "\n" + &salt);
                } else if name == "permanent-password-set" {
                    value = Some(if Config::has_permanent_password() {
                        "Y".to_owned()
                    } else {
                        "N".to_owned()
                    });
                } else if name == "permanent-password-is-preset" {
                    let hard = config::HARD_SETTINGS
                        .read()
                        .unwrap()
                        .get("password")
                        .cloned()
                        .unwrap_or_default();
                    let is_preset =
                        !hard.is_empty() && Config::matches_permanent_password_plain(&hard);
                    value = Some(if is_preset {
                        "Y".to_owned()
                    } else {
                        "N".to_owned()
                    });
                } else if name == "salt" {
                    value = Some(Config::get_salt());
                } else if name == "rendezvous_server" {
                    value = Some(format!(
                        "{},{}",
                        Config::get_rendezvous_server(),
                        Config::get_rendezvous_servers().join(",")
                    ));
                } else if name == "rendezvous_servers" {
                    value = Some(Config::get_rendezvous_servers().join(","));
                } else if name == "fingerprint" {
                    value = if Config::get_key_confirmed() {
                        Some(crate::common::pk_to_fingerprint(Config::get_key_pair().1))
                    } else {
                        None
                    };
                } else if name == "hide_cm" {
                    value = if crate::hbbs_http::sync::is_pro() || crate::common::is_custom_client()
                    {
                        Some(hbb_common::password_security::hide_cm().to_string())
                    } else {
                        None
                    };
                } else if name == "voice-call-input" {
                    value = crate::audio_service::get_voice_call_input_device();
                } else if name == "unlock-pin" {
                    value = Some(Config::get_unlock_pin());
                } else if name == "trusted-devices" {
                    value = Some(Config::get_trusted_devices_json());
                } else if name == "paired-viewers" {
                    value = Some(Config::get_paired_viewers_json());
                } else {
                    value = None;
                }
                allow_err!(stream.send(&Data::Config((name, value))).await);
            }
            Some(value) => {
                let mut updated = true;
                if name == "id" {
                    if adopt_ipc_id(&value).is_none() {
                        // An empty id would make the next start generate a new one.
                        log::warn!("Ignored an empty id from IPC");
                        updated = false;
                    } else {
                        Config::set_key_confirmed(false);
                        Config::set_id(&value);
                    }
                } else if name == "temporary-password" {
                    password::update_temporary_password();
                } else if name == "permanent-password" {
                    if Config::is_disable_change_permanent_password() {
                        log::warn!("Changing permanent password is disabled");
                        updated = false;
                    } else {
                        Config::set_permanent_password(&value);
                    }
                    // Explicitly ACK/NACK permanent-password writes. This allows UIs/FFI to
                    // distinguish "accepted by daemon" vs "IPC send succeeded" without
                    // reading back any secret.
                    let ack = if updated { "Y" } else { "N" }.to_owned();
                    allow_err!(stream.send(&Data::Config((name.clone(), Some(ack)))).await);
                } else if name == "salt" {
                    Config::set_salt(&value);
                } else if name == "voice-call-input" {
                    crate::audio_service::set_voice_call_input_device(Some(value), true);
                } else if name == "unlock-pin" {
                    Config::set_unlock_pin(&value);
                } else {
                    return;
                }
                if updated {
                    log::info!("{} updated", name);
                }
            }
        },
        Data::Options(value) => match value {
            None => {
                let v = Config::get_options();
                allow_err!(stream.send(&Data::Options(Some(v))).await);
            }
            Some(value) => {
                let _chk = CheckIfRestart::new();
                let _nat = CheckTestNatType::new();
                if let Some(v) = value.get("privacy-mode-impl-key") {
                    crate::privacy_mode::switch(v);
                }
                Config::set_options(value);
                allow_err!(stream.send(&Data::Options(None)).await);
            }
        },
        Data::NatType(_) => {
            let t = Config::get_nat_type();
            allow_err!(stream.send(&Data::NatType(Some(t))).await);
        }
        Data::SyncConfig(Some(configs)) => {
            let (config, config2) = *configs;
            let _chk = CheckIfRestart::new();
            Config::set(config);
            Config2::set(config2);
            allow_err!(stream.send(&Data::SyncConfig(None)).await);
        }
        Data::SyncConfig(None) => {
            // The service owns the shared device identity. Initialize and
            // persist it before a GUI process replaces its local config.
            Config::get_key_pair();
            allow_err!(
                stream
                    .send(&Data::SyncConfig(Some(
                        (Config::get(), Config2::get()).into()
                    )))
                    .await
            );
        }
        #[cfg(windows)]
        Data::SyncWinCpuUsage(None) => {
            allow_err!(
                stream
                    .send(&Data::SyncWinCpuUsage(
                        hbb_common::platform::windows::cpu_uage_one_minute()
                    ))
                    .await
            );
        }
        Data::TestRendezvousServer => {
            crate::test_rendezvous_server();
        }
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::SwitchSidesRequest(id) => {
            let uuid = uuid::Uuid::new_v4();
            crate::server::insert_switch_sides_uuid(id, uuid.clone());
            allow_err!(
                stream
                    .send(&Data::SwitchSidesRequest(uuid.to_string()))
                    .await
            );
        }
        #[cfg(feature = "flutter")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::SwitchSidesUuid(uuid, id, None) => {
            if uuid.is_empty() {
                // The spawned client asks for the token that was kept for `id`.
                let taken = crate::server::take_pending_switch_sides_uuid(&id);
                let reply = match taken {
                    Some(token) => Data::SwitchSidesUuid(token.to_string(), id, Some(true)),
                    None => Data::SwitchSidesUuid(String::new(), id, Some(false)),
                };
                allow_err!(stream.send(&reply).await);
            } else {
                let allowed = uuid
                    .parse::<uuid::Uuid>()
                    .map(|uuid| crate::server::remove_pending_switch_sides_uuid(&id, &uuid))
                    .unwrap_or(false);
                allow_err!(
                    stream
                        .send(&Data::SwitchSidesUuid(uuid, id, Some(allowed)))
                        .await
                );
            }
        }
        #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::Plugin(plugin) => crate::plugin::ipc::handle_plugin(plugin, stream).await,
        #[cfg(windows)]
        Data::ControlledSessionCount(_) => {
            allow_err!(
                stream
                    .send(&Data::ControlledSessionCount(
                        crate::Connection::alive_conns().len()
                    ))
                    .await
            );
        }
        #[cfg(all(
            feature = "flutter",
            not(any(target_os = "android", target_os = "ios"))
        ))]
        Data::ControllingSessionCount(count) => {
            crate::updater::update_controlling_session_count(count);
        }
        #[cfg(target_os = "linux")]
        Data::TerminalSessionCount(_) => {
            let count = crate::terminal_service::get_terminal_session_count(true);
            allow_err!(stream.send(&Data::TerminalSessionCount(count)).await);
        }
        #[cfg(feature = "hwcodec")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::CheckHwcodec => {
            scrap::hwcodec::recheck_hwcodec();
        }
        #[cfg(feature = "hwcodec")]
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        Data::HwCodecConfig(c) => {
            match c {
                None => {
                    let v = match scrap::hwcodec::HwCodecConfig::get_set_value() {
                        Some(v) => Some(serde_json::to_string(&v).unwrap_or_default()),
                        None => None,
                    };
                    allow_err!(stream.send(&Data::HwCodecConfig(v)).await);
                }
                Some(v) => {
                    // --server and portable
                    scrap::hwcodec::HwCodecConfig::set(v);
                }
            }
        }
        Data::WaylandScreencastRestoreToken((key, value)) => {
            let v = if value == "get" {
                let opt = get_local_option(key.clone());
                #[cfg(not(target_os = "linux"))]
                {
                    Some(opt)
                }
                #[cfg(target_os = "linux")]
                {
                    let v = if opt.is_empty() {
                        if scrap::wayland::pipewire::is_rdp_session_hold() {
                            "fake token".to_string()
                        } else {
                            "".to_owned()
                        }
                    } else {
                        opt
                    };
                    Some(v)
                }
            } else if value == "clear" {
                set_local_option(key.clone(), "".to_owned());
                #[cfg(target_os = "linux")]
                scrap::wayland::pipewire::close_session();
                Some("".to_owned())
            } else {
                None
            };
            if let Some(v) = v {
                allow_err!(
                    stream
                        .send(&Data::WaylandScreencastRestoreToken((key, v)))
                        .await
                );
            }
        }
        Data::RemoveTrustedDevices(v) => {
            Config::remove_trusted_devices(&v);
        }
        Data::ClearTrustedDevices => {
            Config::clear_trusted_devices();
        }
        Data::RemovePairedViewers(v) => {
            Config::remove_paired_viewers(&v);
        }
        Data::ClearPairedViewers => {
            Config::clear_paired_viewers();
        }
        Data::InstallOption(opt) => match opt {
            Some((_k, _v)) => {
                #[cfg(target_os = "windows")]
                if let Err(e) = crate::platform::windows::update_install_option(&_k, &_v) {
                    log::error!(
                        "Failed to update install option \"{}\" to \"{}\", error: {}",
                        &_k,
                        &_v,
                        e
                    );
                }
            }
            None => {
                // `None` is usually used to get values.
                // This branch is left blank for unification and further use.
            }
        },
        #[cfg(target_os = "windows")]
        Data::PortForwardSessionCount(c) => match c {
            None => {
                let count = crate::server::AUTHED_CONNS
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|c| c.conn_type == crate::server::AuthConnType::PortForward)
                    .count();
                allow_err!(
                    stream
                        .send(&Data::PortForwardSessionCount(Some(count)))
                        .await
                );
            }
            _ => {
                // Port forward session count is only a get value.
            }
        },
        Data::ControlPermissionsRemoteModify(_) => {
            use hbb_common::rendezvous_proto::control_permissions::Permission;
            let state =
                crate::server::get_control_permission_state(Permission::remote_modify, true);
            allow_err!(
                stream
                    .send(&Data::ControlPermissionsRemoteModify(state))
                    .await
            );
        }
        Data::ShouldBlockRustAdminGuiForActiveSessions(_) => {
            let state = crate::server::should_block_rustadmin_gui_for_active_sessions();
            allow_err!(
                stream
                    .send(&Data::ShouldBlockRustAdminGuiForActiveSessions(Some(state)))
                    .await
            );
        }
        #[cfg(target_os = "windows")]
        Data::FileTransferEnabledState(_) => {
            use hbb_common::rendezvous_proto::control_permissions::Permission;
            let state = crate::server::get_control_permission_state(Permission::file, false);
            let enabled = state.unwrap_or_else(|| {
                crate::server::Connection::is_permission_enabled_locally(
                    config::keys::OPTION_ENABLE_FILE_TRANSFER,
                )
            });
            allow_err!(
                stream
                    .send(&Data::FileTransferEnabledState(Some(enabled)))
                    .await
            );
        }
        _ => {}
    }
}

pub async fn connect(ms_timeout: u64, postfix: &str) -> ResultType<ConnectionTmpl<ConnClient>> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        let use_user_main_ipc = USE_USER_MAIN_IPC.with(|use_user_main| use_user_main.get());
        let euid = unsafe { hbb_common::libc::geteuid() };
        let is_root_main_ipc = euid == 0 && postfix.is_empty() && use_user_main_ipc;
        if is_root_main_ipc {
            let uid = user_main_ipc_server_uid()?;
            let path = Config::ipc_path_for_uid(uid, postfix);
            // The CLI talks to the user's server it picked: nobody else may stand in for it.
            return connect_with_path_checked(
                ms_timeout,
                &path,
                &[uid],
                ipc_owner_mode_from_option(),
            )
            .await;
        }
        if config::is_service_ipc_postfix(postfix) {
            let path = Config::ipc_path(postfix);
            return connect_with_path_checked(
                ms_timeout,
                &path,
                &trusted_service_listener_uids(euid),
                ipc_owner_mode_from_option(),
            )
            .await;
        }
    }
    let path = Config::ipc_path(postfix);
    connect_with_path(ms_timeout, &path).await
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub(crate) async fn request_greeter_handover() -> ResultType<()> {
    const DEADLINE_MS: u64 = 1500;
    timeout(DEADLINE_MS, async {
        let path = Config::ipc_path_for_uid(0, "");
        let mut connection =
            connect_with_path_checked(DEADLINE_MS, &path, &[0], IpcOwnerMode::Enforce).await?;
        connection.send(&Data::GreeterHandover).await?;
        if !matches!(connection.next().await?, Some(Data::GreeterHandover)) {
            bail!("Unexpected greeter handover IPC response");
        }
        Ok(())
    })
    .await?
}

/// How strictly the owner of a service-scoped listener is checked by clients.
/// `warn` (default) logs and connects, `enforce` refuses, `off` skips the check.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum IpcOwnerMode {
    Off,
    Warn,
    Enforce,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn parse_ipc_owner_mode(value: &str) -> IpcOwnerMode {
    match value.trim().to_ascii_lowercase().as_str() {
        "off" => IpcOwnerMode::Off,
        "enforce" => IpcOwnerMode::Enforce,
        // Empty and unknown values keep the default.
        _ => IpcOwnerMode::Warn,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ipc_owner_mode_from_option() -> IpcOwnerMode {
    parse_ipc_owner_mode(&Config::get_option("service-ipc-owner-check"))
}

/// The uids a service-scoped listener may run as for a client with this
/// effective uid: root (the real service) or the client itself (development
/// and non-installed runs).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn trusted_service_listener_uids(euid: u32) -> [u32; 2] {
    [0, euid]
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn is_trusted_listener_uid(listener: Option<u32>, allowed: &[u32]) -> bool {
    listener.is_some_and(|uid| allowed.contains(&uid))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ListenerDecision {
    Allow,
    AllowAndWarn,
    Reject,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn decide_listener(mode: IpcOwnerMode, trusted: bool) -> ListenerDecision {
    match (mode, trusted) {
        (IpcOwnerMode::Off, _) | (_, true) => ListenerDecision::Allow,
        (IpcOwnerMode::Warn, false) => ListenerDecision::AllowAndWarn,
        (IpcOwnerMode::Enforce, false) => ListenerDecision::Reject,
    }
}

/// Connects and then checks, through the socket credentials, that the process
/// that listens is one of `allowed`. A listener under another account can
/// answer a service-scoped path only if it got there first, and must not be
/// given the configuration the client would send or be believed about what it
/// sends back.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) async fn connect_with_path_checked(
    ms_timeout: u64,
    path: &str,
    allowed: &[u32],
    mode: IpcOwnerMode,
) -> ResultType<ConnectionTmpl<ConnClient>> {
    let conn = connect_with_path(ms_timeout, path).await?;
    if mode == IpcOwnerMode::Off {
        return Ok(conn);
    }
    let listener_uid = conn.peer_uid();
    let trusted = is_trusted_listener_uid(listener_uid, allowed);
    match decide_listener(mode, trusted) {
        ListenerDecision::Allow => Ok(conn),
        ListenerDecision::AllowAndWarn => {
            log::warn!(
                "IPC listener at {path} runs as uid {listener_uid:?}, expected one of {allowed:?} \
                 (service-ipc-owner-check=warn; set it to enforce to refuse)"
            );
            Ok(conn)
        }
        ListenerDecision::Reject => {
            bail!("Refused IPC listener at {path}: uid {listener_uid:?} is not one of {allowed:?}")
        }
    }
}

#[inline]
async fn connect_with_path(ms_timeout: u64, path: &str) -> ResultType<ConnectionTmpl<ConnClient>> {
    let client = timeout(ms_timeout, Endpoint::connect(path)).await??;
    Ok(ConnectionTmpl::new(client))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[inline]
fn select_server_uid_for_user_main_ipc(
    server_uids: &[u32],
    active_uid: Option<u32>,
    prefer_root: bool,
) -> ResultType<u32> {
    select_server_uid_for_user_main_ipc_with(
        server_uids,
        active_uid,
        prefer_root,
        user_main_ipc_owner_mode_allows_untrusted(),
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn select_server_uid_for_user_main_ipc_with(
    server_uids: &[u32],
    active_uid: Option<u32>,
    prefer_root: bool,
    allow_untrusted: bool,
) -> ResultType<u32> {
    let mut server_uids = server_uids.to_vec();
    server_uids.sort_unstable();
    server_uids.dedup();

    match server_uids.as_slice() {
        [] => {
            if let Some(uid) = active_uid {
                // If no `--server` processes are found but the active user is identifiable,
                // try the active user anyway because the main process may also listen on "" IPC.
                return Ok(uid);
            }
            bail!("No --server process found for user main IPC")
        }
        [uid] => {
            // Any local user can start this executable with `--server`; a root
            // command is only routed to root's server or the active user's.
            if *uid == 0 || Some(*uid) == active_uid {
                return Ok(*uid);
            }
            if allow_untrusted {
                log::warn!(
                    "Routing a root CLI command to the --server of uid {uid}, which is neither root nor the active user (service-ipc-owner-check=warn)"
                );
                return Ok(*uid);
            }
            bail!("Refused to route a root command to the --server of uid {uid}");
        }
        _ => {}
    }

    if prefer_root && server_uids.contains(&0) {
        return Ok(0);
    }
    if let Some(active_uid) = active_uid.filter(|uid| server_uids.contains(uid)) {
        return Ok(active_uid);
    }
    bail!("Multiple --server processes found for user main IPC");
}

/// Whether a `--server` of an unrelated account may still be a CLI target
/// (`warn`/`off`) or not (`enforce`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn user_main_ipc_owner_mode_allows_untrusted() -> bool {
    ipc_owner_mode_from_option() != IpcOwnerMode::Enforce
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn running_server_uids_for_current_exe() -> ResultType<Vec<u32>> {
    use hbb_common::sysinfo::{PidExt, ProcessExt, System, SystemExt};

    let current_exe = std::env::current_exe()?;
    let current_exe_path = std::fs::canonicalize(&current_exe)?;
    let current_pid = hbb_common::sysinfo::Pid::from_u32(std::process::id());
    let mut sys = System::new();
    sys.refresh_processes();
    let mut server_uids = Vec::new();
    for process in sys.processes().values() {
        if process.pid() == current_pid {
            continue;
        }
        if process.cmd().get(1).map_or(true, |arg| arg != "--server") {
            continue;
        }
        let Ok(process_path) = std::fs::canonicalize(process.exe()) else {
            continue;
        };
        if process_path != current_exe_path {
            continue;
        }
        let Some(uid) = process.user_id().map(|uid| **uid as u32) else {
            // Root CLI management commands need a stable matching `--server` target.
            // If this key process races during enumeration, failing the command is clearer
            // than silently skipping it; `--server` is not expected to exit frequently.
            bail!("Failed to read --server process uid");
        };
        server_uids.push(uid);
    }
    Ok(server_uids)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn user_main_ipc_server_uid() -> ResultType<u32> {
    let server_uids = running_server_uids_for_current_exe()?;
    #[cfg(target_os = "linux")]
    let prefer_root = crate::platform::linux::is_login_screen_wayland();
    #[cfg(target_os = "macos")]
    let prefer_root = false;
    select_server_uid_for_user_main_ipc(&server_uids, active_uid(), prefer_root)
}

#[cfg(windows)]
pub(crate) fn generate_one_time_ipc_token() -> ResultType<String> {
    use hbb_common::rand::{rngs::OsRng, RngCore as _};
    use std::fmt::Write as _;

    let mut random_bytes = [0u8; IPC_TOKEN_RANDOM_BYTES];
    let mut rng = OsRng;
    rng.try_fill_bytes(&mut random_bytes).map_err(|err| {
        hbb_common::anyhow::anyhow!(
            "failed to generate portable service ipc token from OsRng: {}",
            err
        )
    })?;

    let mut token = String::with_capacity(IPC_TOKEN_LEN);
    for byte in random_bytes {
        let _ = write!(token, "{:02x}", byte);
    }
    Ok(token)
}

#[cfg(windows)]
pub(crate) fn constant_time_ipc_token_eq(expected: &str, candidate: &str) -> bool {
    if expected.len() != IPC_TOKEN_LEN || candidate.len() != IPC_TOKEN_LEN {
        return false;
    }
    expected
        .as_bytes()
        .iter()
        .zip(candidate.as_bytes())
        .fold(0u8, |acc, (a, b)| acc | (a ^ b))
        == 0
}

#[cfg(windows)]
pub(crate) async fn portable_service_ipc_handshake_as_client<T>(
    stream: &mut ConnectionTmpl<T>,
    token: &str,
) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    stream
        .send(&Data::DataPortableService(DataPortableService::AuthToken(
            token.to_owned(),
        )))
        .await?;
    match stream
        .next_timeout(PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS)
        .await?
    {
        Some(Data::DataPortableService(DataPortableService::AuthResult(true))) => Ok(()),
        Some(Data::DataPortableService(DataPortableService::AuthResult(false))) => {
            bail!("portable service ipc handshake was rejected by server")
        }
        Some(_) | None => bail!("portable service ipc handshake returned an unexpected response"),
    }
}

#[cfg(windows)]
pub(crate) async fn portable_service_ipc_handshake_as_server<T, F>(
    stream: &mut ConnectionTmpl<T>,
    mut validate_token: F,
) -> ResultType<()>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
    F: FnMut(&str) -> bool,
{
    let authorized = match stream
        .next_timeout(PORTABLE_SERVICE_IPC_HANDSHAKE_TIMEOUT_MS)
        .await?
    {
        Some(Data::DataPortableService(DataPortableService::AuthToken(token))) => {
            validate_token(&token)
        }
        Some(_) | None => false,
    };
    stream
        .send(&Data::DataPortableService(DataPortableService::AuthResult(
            authorized,
        )))
        .await?;
    if !authorized {
        bail!("portable service ipc handshake failed")
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub async fn connect_for_uid(
    ms_timeout: u64,
    uid: u32,
    postfix: &str,
) -> ResultType<ConnectionTmpl<ConnClient>> {
    let path = Config::ipc_path_for_uid(uid, postfix);
    // The listener of that user's directory has to be that user (or root).
    connect_with_path_checked(ms_timeout, &path, &[uid, 0], ipc_owner_mode_from_option()).await
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub async fn start_pa() {
    use crate::audio_service::AUDIO_DATA_SIZE_U8;

    match new_listener("_pa").await {
        Ok(mut incoming) => {
            loop {
                if let Some(result) = incoming.next().await {
                    match result {
                        Ok(stream) => {
                            let mut stream = Connection::new(stream);
                            let mut device: String = "".to_owned();
                            if let Some(Ok(Some(Data::Config((_, Some(x)))))) =
                                stream.next_timeout2(1000).await
                            {
                                device = x;
                            }
                            if !device.is_empty() {
                                device = crate::platform::linux::get_pa_source_name(&device);
                            }
                            if device.is_empty() {
                                device = crate::platform::linux::get_pa_monitor();
                            }
                            if device.is_empty() {
                                continue;
                            }
                            let spec = pulse::sample::Spec {
                                format: pulse::sample::Format::F32le,
                                channels: 2,
                                rate: crate::platform::PA_SAMPLE_RATE,
                            };
                            log::info!("pa monitor: {:?}", device);
                            // systemctl --user status pulseaudio.service
                            let mut buf: Vec<u8> = vec![0; AUDIO_DATA_SIZE_U8];
                            match psimple::Simple::new(
                                None,                             // Use the default server
                                &crate::get_app_name(),           // Our application’s name
                                pulse::stream::Direction::Record, // We want a record stream
                                Some(&device),                    // Use the default device
                                "record",                         // Description of our stream
                                &spec,                            // Our sample format
                                None,                             // Use default channel map
                                None, // Use default buffering attributes
                            ) {
                                Ok(s) => loop {
                                    if let Ok(_) = s.read(&mut buf) {
                                        let out =
                                            if buf.iter().filter(|x| **x != 0).next().is_none() {
                                                vec![]
                                            } else {
                                                buf.clone()
                                            };
                                        if let Err(err) = stream.send_raw(out.into()).await {
                                            log::error!("Failed to send audio data:{}", err);
                                            break;
                                        }
                                    }
                                },
                                Err(err) => {
                                    log::error!("Could not create simple pulse: {}", err);
                                }
                            }
                        }
                        Err(err) => {
                            log::error!("Couldn't get pa client: {:?}", err);
                        }
                    }
                }
            }
        }
        Err(err) => {
            log::error!("Failed to start pa ipc server: {}", err);
        }
    }
}

pub struct ConnectionTmpl<T> {
    inner: Framed<T, BytesCodec>,
}

pub type Connection = ConnectionTmpl<Conn>;

impl<T> ConnectionTmpl<T>
where
    T: AsyncRead + AsyncWrite + std::marker::Unpin,
{
    pub fn new(conn: T) -> Self {
        Self {
            inner: Framed::new(conn, BytesCodec::new()),
        }
    }

    pub async fn send(&mut self, data: &Data) -> ResultType<()> {
        let v = serde_json::to_vec(data)?;
        self.inner.send(bytes::Bytes::from(v)).await?;
        Ok(())
    }

    async fn send_config(&mut self, name: &str, value: String) -> ResultType<()> {
        self.send(&Data::Config((name.to_owned(), Some(value))))
            .await
    }

    pub async fn next_timeout(&mut self, ms_timeout: u64) -> ResultType<Option<Data>> {
        Ok(timeout(ms_timeout, self.next()).await??)
    }

    pub async fn next_timeout2(&mut self, ms_timeout: u64) -> Option<ResultType<Option<Data>>> {
        if let Ok(x) = timeout(ms_timeout, self.next()).await {
            Some(x)
        } else {
            None
        }
    }

    pub async fn next(&mut self) -> ResultType<Option<Data>> {
        match self.inner.next().await {
            Some(res) => {
                let bytes = res?;
                if let Ok(s) = std::str::from_utf8(&bytes) {
                    if let Ok(data) = serde_json::from_str::<Data>(s) {
                        return Ok(Some(data));
                    }
                }
                return Ok(None);
            }
            _ => {
                bail!("reset by the peer");
            }
        }
    }

    pub async fn send_raw(&mut self, data: Bytes) -> ResultType<()> {
        self.inner.send(data).await?;
        Ok(())
    }

    pub async fn next_raw(&mut self) -> ResultType<bytes::BytesMut> {
        match self.inner.next().await {
            Some(Ok(res)) => Ok(res),
            _ => {
                bail!("reset by the peer");
            }
        }
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_config(name: &str) -> ResultType<Option<String>> {
    get_config_async(name, 1_000).await
}

async fn get_config_async(name: &str, ms_timeout: u64) -> ResultType<Option<String>> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::Config((name.to_owned(), None))).await?;
    if let Some(Data::Config((name2, value))) = c.next_timeout(ms_timeout).await? {
        if name == name2 {
            return Ok(value);
        }
    }
    return Ok(None);
}

pub async fn set_config_async(name: &str, value: String) -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send_config(name, value).await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_data(data: &Data) -> ResultType<()> {
    set_data_async(data).await
}

async fn set_data_async(data: &Data) -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send(data).await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_config(name: &str, value: String) -> ResultType<()> {
    set_config_async(name, value).await
}

pub fn update_temporary_password() -> ResultType<()> {
    set_config("temporary-password", "".to_owned())
}

fn apply_permanent_password_storage_and_salt_payload(payload: Option<&str>) -> ResultType<()> {
    let Some(payload) = payload else {
        return Ok(());
    };
    let Some((storage, salt)) = payload.split_once('\n') else {
        bail!("Invalid permanent-password-storage-and-salt payload");
    };

    if storage.is_empty() {
        Config::set_permanent_password_storage_for_sync("", "")?;
        return Ok(());
    }

    Config::set_permanent_password_storage_for_sync(storage, salt)?;
    Ok(())
}

pub fn sync_permanent_password_storage_from_daemon() -> ResultType<()> {
    let v = get_config("permanent-password-storage-and-salt")?;
    apply_permanent_password_storage_and_salt_payload(v.as_deref())
}

async fn sync_permanent_password_storage_from_daemon_async() -> ResultType<()> {
    let ms_timeout = 1_000;
    let v = get_config_async("permanent-password-storage-and-salt", ms_timeout).await?;
    apply_permanent_password_storage_and_salt_payload(v.as_deref())
}

pub fn is_permanent_password_set() -> bool {
    match get_config("permanent-password-set") {
        Ok(Some(v)) => {
            let v = v.trim();
            return v == "Y";
        }
        Ok(None) => {
            // No response/value (timeout).
        }
        Err(_) => {
            // Connection error.
        }
    }
    log::warn!("Failed to query permanent password state from daemon");
    false
}

pub fn is_permanent_password_preset() -> bool {
    if let Ok(Some(v)) = get_config("permanent-password-is-preset") {
        let v = v.trim();
        return v == "Y";
    }
    false
}

pub fn get_fingerprint() -> String {
    get_config("fingerprint")
        .unwrap_or_default()
        .unwrap_or_default()
}

pub fn set_permanent_password(v: String) -> ResultType<()> {
    if Config::is_disable_change_permanent_password() {
        bail!("Changing permanent password is disabled");
    }
    if set_permanent_password_with_ack(v)? {
        Ok(())
    } else {
        bail!("Changing permanent password was rejected by daemon");
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_permanent_password_with_ack(v: String) -> ResultType<bool> {
    set_permanent_password_with_ack_async(v).await
}

async fn set_permanent_password_with_ack_async(v: String) -> ResultType<bool> {
    // The daemon ACK/NACK is expected quickly since it applies the config in-process.
    let ms_timeout = 1_000;
    let mut c = connect(ms_timeout, "").await?;
    c.send_config("permanent-password", v).await?;
    if let Some(Data::Config((name2, Some(v)))) = c.next_timeout(ms_timeout).await? {
        if name2 == "permanent-password" {
            let v = v.trim();
            let ok = v == "Y";
            if ok {
                // Ensure the hashed permanent password storage is written to the user config file.
                // This sync must not affect the daemon ACK outcome.
                if let Err(err) = sync_permanent_password_storage_from_daemon_async().await {
                    log::warn!("Failed to sync permanent password storage from daemon: {err}");
                }
            }
            return Ok(ok);
        }
    }
    Ok(false)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn set_unlock_pin(v: String, translate: bool) -> ResultType<()> {
    let v = v.trim().to_owned();
    let min_len = 4;
    let max_len = crate::ui_interface::max_encrypt_len();
    let len = v.chars().count();
    if !v.is_empty() {
        if len < min_len {
            let err = if translate {
                crate::lang::translate(
                    "Requires at least {".to_string() + &format!("{min_len}") + "} characters",
                )
            } else {
                // Sometimes, translated can't show normally in command line
                format!("Requires at least {} characters", min_len)
            };
            bail!(err);
        }
        if len > max_len {
            bail!("No more than {max_len} characters");
        }
    }
    Config::set_unlock_pin(&v);
    set_config("unlock-pin", v)
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_unlock_pin() -> String {
    if let Ok(Some(v)) = get_config("unlock-pin") {
        Config::set_unlock_pin(&v);
        v
    } else {
        Config::get_unlock_pin()
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_trusted_devices() -> String {
    if let Ok(Some(v)) = get_config("trusted-devices") {
        v
    } else {
        Config::get_trusted_devices_json()
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn remove_trusted_devices(hwids: Vec<Bytes>) {
    Config::remove_trusted_devices(&hwids);
    allow_err!(set_data(&Data::RemoveTrustedDevices(hwids)));
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn clear_trusted_devices() {
    Config::clear_trusted_devices();
    allow_err!(set_data(&Data::ClearTrustedDevices));
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn get_paired_viewers() -> String {
    if let Ok(Some(v)) = get_config("paired-viewers") {
        v
    } else {
        Config::get_paired_viewers_json()
    }
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn remove_paired_viewers(sign_pks: Vec<Bytes>) {
    Config::remove_paired_viewers(&sign_pks);
    allow_err!(set_data(&Data::RemovePairedViewers(sign_pks)));
}

#[cfg(feature = "flutter")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn clear_paired_viewers() {
    Config::clear_paired_viewers();
    allow_err!(set_data(&Data::ClearPairedViewers));
}

/// The id an IPC peer may set or report: never an empty one.
fn adopt_ipc_id(id: &str) -> Option<&str> {
    let id = id.trim();
    (!id.is_empty()).then_some(id)
}

pub fn get_id() -> String {
    if let Ok(Some(v)) = get_config("id") {
        let Some(v) = adopt_ipc_id(&v).map(str::to_owned) else {
            return Config::get_id();
        };
        // update salt also, so that next time reinstallation not causing first-time auto-login failure
        if let Ok(Some(v2)) = get_config("salt") {
            Config::set_salt(&v2);
        }
        if v != Config::get_id() {
            Config::set_key_confirmed(false);
            Config::set_id(&v);
        }
        v
    } else {
        Config::get_id()
    }
}

pub async fn get_rendezvous_server(ms_timeout: u64) -> (String, Vec<String>) {
    if let Ok(Some(v)) = get_config_async("rendezvous_server", ms_timeout).await {
        let mut urls = v.split(",");
        let a = urls.next().unwrap_or_default().to_owned();
        let b: Vec<String> = urls.map(|x| x.to_owned()).collect();
        (a, b)
    } else {
        (
            Config::get_rendezvous_server(),
            Config::get_rendezvous_servers(),
        )
    }
}

async fn get_options_(ms_timeout: u64) -> ResultType<HashMap<String, String>> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::Options(None)).await?;
    if let Some(Data::Options(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_options(value.clone());
        Ok(value)
    } else {
        Ok(Config::get_options())
    }
}

pub async fn get_options_async() -> HashMap<String, String> {
    get_options_(1000).await.unwrap_or(Config::get_options())
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_options() -> HashMap<String, String> {
    get_options_async().await
}

pub async fn get_option_async(key: &str) -> String {
    if let Some(v) = get_options_async().await.get(key) {
        v.clone()
    } else {
        "".to_owned()
    }
}

pub fn set_option(key: &str, value: &str) {
    let mut options = get_options();
    if value.is_empty() {
        options.remove(key);
    } else {
        options.insert(key.to_owned(), value.to_owned());
    }
    set_options(options).ok();
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_options(value: HashMap<String, String>) -> ResultType<()> {
    let _nat = CheckTestNatType::new();
    if let Ok(mut c) = connect(1000, "").await {
        c.send(&Data::Options(Some(value.clone()))).await?;
        // do not put below before connect, because we need to check should_exit
        c.next_timeout(1000).await.ok();
    }
    Config::set_options(value);
    Ok(())
}

#[inline]
async fn get_nat_type_(ms_timeout: u64) -> ResultType<i32> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::NatType(None)).await?;
    if let Some(Data::NatType(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_nat_type(value);
        Ok(value)
    } else {
        Ok(Config::get_nat_type())
    }
}

pub async fn get_nat_type(ms_timeout: u64) -> i32 {
    get_nat_type_(ms_timeout)
        .await
        .unwrap_or(Config::get_nat_type())
}

pub async fn get_rendezvous_servers(ms_timeout: u64) -> Vec<String> {
    if let Ok(Some(v)) = get_config_async("rendezvous_servers", ms_timeout).await {
        return v.split(',').map(|x| x.to_owned()).collect();
    }
    return Config::get_rendezvous_servers();
}

#[inline]
async fn get_socks_(ms_timeout: u64) -> ResultType<Option<config::Socks5Server>> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::Socks(None)).await?;
    if let Some(Data::Socks(value)) = c.next_timeout(ms_timeout).await? {
        Config::set_socks(value.clone());
        Ok(value)
    } else {
        Ok(Config::get_socks())
    }
}

pub async fn get_socks_async(ms_timeout: u64) -> Option<config::Socks5Server> {
    get_socks_(ms_timeout).await.unwrap_or(Config::get_socks())
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_socks() -> Option<config::Socks5Server> {
    get_socks_async(1_000).await
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_socks(value: config::Socks5Server) -> ResultType<()> {
    let _nat = CheckTestNatType::new();
    Config::set_socks(if value.proxy.is_empty() {
        None
    } else {
        Some(value.clone())
    });
    connect(1_000, "")
        .await?
        .send(&Data::Socks(Some(value)))
        .await?;
    Ok(())
}

async fn get_socks_ws_(ms_timeout: u64) -> ResultType<(Option<config::Socks5Server>, String)> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::SocksWs(None)).await?;
    if let Some(Data::SocksWs(Some(value))) = c.next_timeout(ms_timeout).await? {
        Config::set_socks(value.0.clone());
        Config::set_option(OPTION_ALLOW_WEBSOCKET.to_string(), value.1.clone());
        Ok(*value)
    } else {
        Ok((
            Config::get_socks(),
            Config::get_option(OPTION_ALLOW_WEBSOCKET),
        ))
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_socks_ws() -> (Option<config::Socks5Server>, String) {
    get_socks_ws_(1_000).await.unwrap_or((
        Config::get_socks(),
        Config::get_option(OPTION_ALLOW_WEBSOCKET),
    ))
}

pub fn get_proxy_status() -> bool {
    Config::get_socks().is_some()
}
#[tokio::main(flavor = "current_thread")]
pub async fn test_rendezvous_server() -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send(&Data::TestRendezvousServer).await?;
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
pub async fn send_url_scheme(url: String) -> ResultType<()> {
    connect(1_000, "_url")
        .await?
        .send(&Data::UrlLink(url))
        .await?;
    Ok(())
}

// Emit `close` events to ipc.
pub fn close_all_instances() -> ResultType<bool> {
    match crate::ipc::send_url_scheme(IPC_ACTION_CLOSE.to_owned()) {
        Ok(_) => Ok(true),
        Err(err) => Err(err),
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn connect_to_user_session(usid: Option<u32>) -> ResultType<()> {
    let mut stream = crate::ipc::connect_service(1000).await?;
    timeout(1000, stream.send(&crate::ipc::Data::UserSid(usid))).await??;
    Ok(())
}

pub async fn notify_server_to_check_hwcodec() -> ResultType<()> {
    connect(1_000, "").await?.send(&&Data::CheckHwcodec).await?;
    Ok(())
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const HWCODEC_CONFIG_IPC_TIMEOUT_MS: u64 = 500;

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const HWCODEC_FETCH_MAX_ATTEMPTS: usize = 4;

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
const HWCODEC_FETCH_BACKOFF_SECONDS: [u64; 3] = [1, 3, 6];

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[derive(Debug, Default)]
struct HwCodecFetchSchedule {
    in_flight: bool,
    pending_force: bool,
    failures: usize,
    retry_at: Option<std::time::Instant>,
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
impl HwCodecFetchSchedule {
    fn admit(&mut self, now: std::time::Instant, force: bool) -> bool {
        if self.in_flight {
            self.pending_force |= force;
            return false;
        }
        if !force && self.retry_at.is_some_and(|retry_at| now < retry_at) {
            return false;
        }
        self.in_flight = true;
        true
    }

    fn finish(&mut self, now: std::time::Instant, success: bool) -> bool {
        if self.pending_force {
            // Keep this worker as the single flight while it immediately
            // performs the coalesced forced refresh.
            self.pending_force = false;
            self.failures = 0;
            self.retry_at = None;
            return true;
        }
        self.in_flight = false;
        if success {
            self.failures = 0;
            self.retry_at = None;
            return false;
        }
        self.failures = self.failures.saturating_add(1);
        let index = self
            .failures
            .saturating_sub(1)
            .min(HWCODEC_FETCH_BACKOFF_SECONDS.len() - 1);
        self.retry_at =
            Some(now + std::time::Duration::from_secs(HWCODEC_FETCH_BACKOFF_SECONDS[index]));
        false
    }

    fn abort(&mut self, now: std::time::Instant) {
        self.in_flight = false;
        self.pending_force = false;
        self.failures = self.failures.saturating_add(1);
        let index = self
            .failures
            .saturating_sub(1)
            .min(HWCODEC_FETCH_BACKOFF_SECONDS.len() - 1);
        self.retry_at =
            Some(now + std::time::Duration::from_secs(HWCODEC_FETCH_BACKOFF_SECONDS[index]));
    }
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
static HWCODEC_FETCH_SCHEDULE: OnceLock<Mutex<HwCodecFetchSchedule>> = OnceLock::new();

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn hwcodec_fetch_schedule() -> &'static Mutex<HwCodecFetchSchedule> {
    HWCODEC_FETCH_SCHEDULE.get_or_init(|| Mutex::new(HwCodecFetchSchedule::default()))
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn spawn_hwcodec_task<F, Fut>(make_task: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = ()> + 'static,
{
    let spawn_result = std::thread::Builder::new()
        .name("hwcodec-ipc".to_owned())
        .spawn(move || {
            match hbb_common::tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime.block_on(make_task()),
                Err(error) => {
                    log::error!("failed to create hwcodec IPC runtime: {error}");
                    hwcodec_fetch_schedule()
                        .lock()
                        .unwrap()
                        .abort(std::time::Instant::now());
                }
            }
        });
    if let Err(error) = spawn_result {
        log::error!("failed to spawn hwcodec IPC worker: {error}");
        hwcodec_fetch_schedule()
            .lock()
            .unwrap()
            .abort(std::time::Instant::now());
    }
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn request_hwcodec_config(wait_sec: u64, force: bool) {
    if !force {
        // A cache or service result can be ready for immediate use while the
        // current client still needs its own isolated verification.
        scrap::hwcodec::ensure_local_hwcodec_config();
        if scrap::hwcodec::HwCodecConfig::is_ready() {
            return;
        }
    }
    let admitted = hwcodec_fetch_schedule()
        .lock()
        .unwrap()
        .admit(std::time::Instant::now(), force);
    if admitted {
        spawn_hwcodec_task(move || run_hwcodec_config_fetch(wait_sec, force));
    }
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn run_hwcodec_config_fetch(wait_sec: u64, mut force: bool) {
    let mut attempt = 0;
    loop {
        if attempt == 0 {
            if wait_sec > 0 {
                hbb_common::tokio::time::sleep(std::time::Duration::from_secs(wait_sec)).await;
            }
            if force {
                if let Err(error) = notify_server_to_check_hwcodec().await {
                    log::warn!("failed to request the service hwcodec recheck: {error}");
                }
            }
        } else {
            let delay_index = (attempt - 1).min(HWCODEC_FETCH_BACKOFF_SECONDS.len() - 1);
            hbb_common::tokio::time::sleep(std::time::Duration::from_secs(
                HWCODEC_FETCH_BACKOFF_SECONDS[delay_index],
            ))
            .await;
        }

        let result = if force {
            recheck_hwcodec_config_from_server().await
        } else {
            get_hwcodec_config_from_server().await
        };
        match result {
            Ok(()) => {
                let rerun = hwcodec_fetch_schedule()
                    .lock()
                    .unwrap()
                    .finish(std::time::Instant::now(), true);
                if rerun {
                    force = true;
                    attempt = 0;
                    continue;
                }
                return;
            }
            Err(error) => {
                log::debug!(
                    "hwcodec service fetch attempt {}/{} failed: {error}",
                    attempt + 1,
                    HWCODEC_FETCH_MAX_ATTEMPTS
                );
            }
        }
        attempt += 1;
        if attempt < HWCODEC_FETCH_MAX_ATTEMPTS {
            continue;
        }

        let rerun = hwcodec_fetch_schedule()
            .lock()
            .unwrap()
            .finish(std::time::Instant::now(), false);
        if rerun {
            force = true;
            attempt = 0;
            continue;
        }
        return;
    }
}

#[cfg(target_os = "windows")]
pub async fn get_port_forward_session_count(ms_timeout: u64) -> ResultType<usize> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::PortForwardSessionCount(None)).await?;
    if let Some(Data::PortForwardSessionCount(Some(count))) = c.next_timeout(ms_timeout).await? {
        return Ok(count);
    }
    bail!("Failed to get port forward session count");
}

#[cfg(target_os = "windows")]
pub async fn get_controlled_session_count(ms_timeout: u64) -> ResultType<usize> {
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::ControlledSessionCount(0)).await?;
    if let Some(Data::ControlledSessionCount(count)) = c.next_timeout(ms_timeout).await? {
        return Ok(count);
    }
    bail!("Failed to get controlled session count");
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn get_hwcodec_config_from_server() -> ResultType<()> {
    get_hwcodec_config_from_server_impl(false).await
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub async fn recheck_hwcodec_config_from_server() -> ResultType<()> {
    get_hwcodec_config_from_server_impl(true).await
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
async fn get_hwcodec_config_from_server_impl(force: bool) -> ResultType<()> {
    if !force && scrap::hwcodec::HwCodecConfig::is_ready() {
        scrap::hwcodec::ensure_local_hwcodec_config();
        return Ok(());
    }
    let mut c = connect(HWCODEC_CONFIG_IPC_TIMEOUT_MS, "").await?;
    c.send(&Data::HwCodecConfig(None)).await?;
    if let Some(Data::HwCodecConfig(v)) = c.next_timeout(HWCODEC_CONFIG_IPC_TIMEOUT_MS).await? {
        match v {
            Some(v) => {
                if scrap::hwcodec::HwCodecConfig::set(v)
                    && scrap::hwcodec::HwCodecConfig::is_ready()
                {
                    scrap::hwcodec::ensure_local_hwcodec_config();
                    return Ok(());
                }
                scrap::hwcodec::ensure_local_hwcodec_config();
                if scrap::hwcodec::HwCodecConfig::is_ready() {
                    return Ok(());
                }
                bail!("service supplied an incompatible hwcodec probe result");
            }
            None => {
                bail!("hwcodec config is none");
            }
        }
    }
    bail!("failed to get hwcodec config");
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn client_get_hwcodec_config_thread(wait_sec: u64) {
    request_hwcodec_config(wait_sec, false);
}

#[cfg(feature = "hwcodec")]
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub fn client_recheck_hwcodec_config_thread(wait_sec: u64) {
    scrap::hwcodec::recheck_hwcodec();
    request_hwcodec_config(wait_sec, true);
}

#[cfg(feature = "hwcodec")]
#[tokio::main(flavor = "current_thread")]
pub async fn hwcodec_process() {
    let s = scrap::hwcodec::check_available_hwcodec();
    for _ in 0..5 {
        match crate::ipc::connect(1000, "").await {
            Ok(mut conn) => {
                match conn
                    .send(&crate::ipc::Data::HwCodecConfig(Some(s.clone())))
                    .await
                {
                    Ok(()) => {
                        log::info!("send ok");
                        break;
                    }
                    Err(e) => {
                        log::error!("send failed: {e:?}");
                    }
                }
            }
            Err(e) => {
                log::error!("connect failed: {e:?}");
            }
        }
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[tokio::main(flavor = "current_thread")]
pub async fn get_wayland_screencast_restore_token(key: String) -> ResultType<String> {
    let v = handle_wayland_screencast_restore_token(key, "get".to_owned()).await?;
    Ok(v.unwrap_or_default())
}

#[tokio::main(flavor = "current_thread")]
pub async fn clear_wayland_screencast_restore_token(key: String) -> ResultType<bool> {
    if let Some(v) = handle_wayland_screencast_restore_token(key, "clear".to_owned()).await? {
        return Ok(v.is_empty());
    }
    return Ok(false);
}

#[cfg(all(
    feature = "flutter",
    not(any(target_os = "android", target_os = "ios"))
))]
#[tokio::main(flavor = "current_thread")]
pub async fn update_controlling_session_count(count: usize) -> ResultType<()> {
    let mut c = connect(1000, "").await?;
    c.send(&Data::ControllingSessionCount(count)).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[tokio::main(flavor = "current_thread")]
pub async fn get_terminal_session_count() -> ResultType<usize> {
    let timeout_ms = 1_000;
    // Safety: geteuid has no preconditions and does not dereference pointers.
    let effective_uid = unsafe { hbb_common::libc::geteuid() as u32 };
    let candidate_uids = terminal_count_candidate_uids(effective_uid);
    let mut last_err: Option<hbb_common::anyhow::Error> = None;
    for candidate_uid in candidate_uids {
        let socket_path = Config::ipc_path_for_uid(candidate_uid, "");
        let connect_result = timeout(timeout_ms, Endpoint::connect(&socket_path))
            .await
            .map_err(|err| {
                hbb_common::anyhow::anyhow!(
                    "Timeout connecting to terminal ipc at {}: {}",
                    socket_path,
                    err
                )
            });
        let connection = match connect_result {
            Ok(Ok(connection)) => connection,
            Ok(Err(err)) => {
                last_err = Some(hbb_common::anyhow::anyhow!(
                    "Failed to connect to terminal ipc at {}: {}",
                    socket_path,
                    err
                ));
                continue;
            }
            Err(err) => {
                last_err = Some(err);
                continue;
            }
        };
        let mut ipc_conn = ConnectionTmpl::new(connection);
        if let Err(err) = ipc_conn.send(&Data::TerminalSessionCount(0)).await {
            last_err = Some(hbb_common::anyhow::anyhow!(
                "Failed to request terminal session count via ipc at {}: {}",
                socket_path,
                err
            ));
            continue;
        }
        match ipc_conn.next_timeout(timeout_ms).await {
            Ok(Some(Data::TerminalSessionCount(session_count))) => {
                return Ok(session_count);
            }
            Ok(None) => {
                last_err = Some(hbb_common::anyhow::anyhow!(
                    "Invalid response when requesting terminal session count via ipc at {}",
                    socket_path
                ));
            }
            Ok(other) => {
                last_err = Some(hbb_common::anyhow::anyhow!(
                    "Unexpected response when requesting terminal session count via ipc at {}: {:?}",
                    socket_path,
                    other.map(|v| std::mem::discriminant(&v))
                ));
            }
            Err(err) => {
                last_err = Some(hbb_common::anyhow::anyhow!(
                    "Failed to read terminal session count via ipc at {}: {}",
                    socket_path,
                    err
                ));
            }
        }
    }
    if let Some(err) = last_err {
        Err(err.into())
    } else {
        Ok(0)
    }
}

async fn handle_wayland_screencast_restore_token(
    key: String,
    value: String,
) -> ResultType<Option<String>> {
    let ms_timeout = 1_000;
    let mut c = connect(ms_timeout, "").await?;
    c.send(&Data::WaylandScreencastRestoreToken((key, value)))
        .await?;
    if let Some(Data::WaylandScreencastRestoreToken((_key, v))) = c.next_timeout(ms_timeout).await?
    {
        return Ok(Some(v));
    }
    return Ok(None);
}

#[tokio::main(flavor = "current_thread")]
pub async fn set_install_option(k: String, v: String) -> ResultType<()> {
    if let Ok(mut c) = connect(1000, "").await {
        c.send(&&Data::InstallOption(Some((k, v)))).await?;
        // do not put below before connect, because we need to check should_exit
        c.next_timeout(1000).await.ok();
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn verify_ffi_enum_data_size() {
        println!("{}", std::mem::size_of::<Data>());
        assert!(std::mem::size_of::<Data>() <= 120);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_service_channel_allows_only_sync_config() {
        assert!(service_channel_accepts_data(&Data::SyncConfig(None)));
        assert!(!service_channel_accepts_data(&Data::Empty));
        assert!(!service_channel_accepts_data(&Data::Config((
            "x".to_owned(),
            None
        ))));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_ipc_retry_only_classifies_addr_in_use() {
        let addr_in_use = std::io::Error::from_raw_os_error(hbb_common::libc::EADDRINUSE);
        assert!(is_addr_in_use(&addr_in_use));

        let not_found = std::io::Error::from_raw_os_error(hbb_common::libc::ENOENT);
        assert!(!is_addr_in_use(&not_found));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_ipc_path_differs_by_uid_for_non_service_postfix() {
        // Safety: geteuid has no preconditions and does not dereference pointers.
        let effective_uid = unsafe { hbb_common::libc::geteuid() as u32 };
        let other_uid = effective_uid.saturating_add(1);
        let postfix = "_cm";

        assert_eq!(
            Config::ipc_path(postfix),
            Config::ipc_path_for_uid(effective_uid, postfix)
        );
        assert_ne!(
            Config::ipc_path(postfix),
            Config::ipc_path_for_uid(other_uid, postfix)
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_fails_without_server_or_active_uid() {
        assert!(select_server_uid_for_user_main_ipc(&[], None, false).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_uses_active_uid_when_no_server_found() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[], Some(501), false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn an_empty_id_is_never_adopted_from_ipc() {
        assert_eq!(adopt_ipc_id(""), None);
        assert_eq!(adopt_ipc_id("   "), None);
        assert_eq!(adopt_ipc_id("123456789"), Some("123456789"));
        assert_eq!(adopt_ipc_id(" abc "), Some("abc"));
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn root_commands_are_routed_only_to_root_or_the_active_user_when_enforced() {
        let pick = |uids: &[u32], active: Option<u32>, allow: bool| {
            select_server_uid_for_user_main_ipc_with(uids, active, false, allow)
        };
        // Root's own server and the active user's are always fine.
        assert_eq!(pick(&[0], None, false).unwrap(), 0);
        assert_eq!(pick(&[501], Some(501), false).unwrap(), 501);
        // An unrelated account's `--server` is refused when enforced ...
        assert!(pick(&[1234], Some(501), false).is_err());
        assert!(pick(&[1234], None, false).is_err());
        // ... and still used (with a warning) in the default warn mode.
        assert_eq!(pick(&[1234], Some(501), true).unwrap(), 1234);
        // Several servers keep their old rules.
        assert_eq!(pick(&[0, 501], Some(501), false).unwrap(), 501);
        assert!(pick(&[501, 502], None, false).is_err());
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn listener_owner_rules() {
        let allowed = trusted_service_listener_uids(1000);
        assert_eq!(allowed, [0, 1000]);
        assert!(is_trusted_listener_uid(Some(0), &allowed));
        assert!(is_trusted_listener_uid(Some(1000), &allowed));
        assert!(!is_trusted_listener_uid(Some(1001), &allowed));
        // No credentials means no trust.
        assert!(!is_trusted_listener_uid(None, &allowed));

        assert_eq!(parse_ipc_owner_mode(""), IpcOwnerMode::Warn);
        assert_eq!(parse_ipc_owner_mode("whatever"), IpcOwnerMode::Warn);
        assert_eq!(parse_ipc_owner_mode(" Enforce "), IpcOwnerMode::Enforce);
        assert_eq!(parse_ipc_owner_mode("OFF"), IpcOwnerMode::Off);

        use IpcOwnerMode::*;
        use ListenerDecision::*;
        assert_eq!(decide_listener(Enforce, true), Allow);
        assert_eq!(decide_listener(Enforce, false), Reject);
        assert_eq!(decide_listener(Warn, false), AllowAndWarn);
        assert_eq!(decide_listener(Warn, true), Allow);
        assert_eq!(decide_listener(Off, false), Allow);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[tokio::test]
    async fn a_listener_under_another_uid_is_refused_when_enforced() {
        // The listener really is this process's uid; "another uid" is
        // simulated by what the client expects, which exercises the actual
        // socket credential read.
        let dir = std::env::temp_dir().join(format!("rustadmin-ipc-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("owner.sock");
        let _ = std::fs::remove_file(&path);
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let accept = std::thread::spawn(move || {
            // Keep the accepted connection open until the client is done.
            let _ = listener.accept();
            std::thread::sleep(std::time::Duration::from_millis(300));
        });
        let me = unsafe { hbb_common::libc::geteuid() };
        let path_str = path.to_string_lossy().to_string();
        let other = me.wrapping_add(1);

        let refused =
            connect_with_path_checked(1000, &path_str, &[other], IpcOwnerMode::Enforce).await;
        assert!(refused.is_err());
        accept.join().ok();

        // The owner it should be, and the other modes, connect.
        for (allowed, mode) in [
            (vec![me], IpcOwnerMode::Enforce),
            (vec![other], IpcOwnerMode::Warn),
            (vec![other], IpcOwnerMode::Off),
        ] {
            let _ = std::fs::remove_file(&path);
            let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
            let accept = std::thread::spawn(move || {
                let _ = listener.accept();
                std::thread::sleep(std::time::Duration::from_millis(300));
            });
            let result = connect_with_path_checked(1000, &path_str, &allowed, mode).await;
            assert!(result.is_ok(), "{allowed:?} {mode:?}");
            accept.join().ok();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_uses_single_server_uid() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[501], None, false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_prefers_active_uid_with_multiple_servers() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[0, 501], Some(501), false).unwrap(),
            501
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_prefers_root_on_wayland_login_screen() {
        assert_eq!(
            select_server_uid_for_user_main_ipc(&[0, 501], Some(501), true).unwrap(),
            0
        );
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn test_select_server_uid_fails_when_multiple_servers_are_ambiguous() {
        assert!(select_server_uid_for_user_main_ipc(&[501, 502], None, false).is_err());
    }

    #[cfg(all(
        feature = "hwcodec",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    #[test]
    fn hwcodec_fetch_schedule_deduplicates_and_backoffs() {
        let start = std::time::Instant::now();
        let mut schedule = HwCodecFetchSchedule::default();
        assert!(schedule.admit(start, false));
        assert!(!schedule.admit(start, false));
        assert!(!schedule.admit(start, true));
        assert!(schedule.pending_force);

        assert!(schedule.finish(start, false));
        assert!(schedule.in_flight);
        assert!(!schedule.pending_force);
        assert!(!schedule.admit(start, false));
        assert!(!schedule.finish(start, true));
        assert!(!schedule.in_flight);
        assert!(!schedule.pending_force);

        assert!(schedule.admit(start, false));
        assert!(!schedule.finish(start, false));
        assert!(!schedule.admit(start + std::time::Duration::from_millis(500), false));
        assert!(schedule.admit(start + std::time::Duration::from_millis(500), true));
        assert!(!schedule.finish(start + std::time::Duration::from_millis(500), true));
    }

    #[cfg(all(
        feature = "hwcodec",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    #[tokio::test(flavor = "current_thread")]
    async fn hwcodec_task_uses_current_thread_runtime_without_nested_runtime() {
        let (sender, receiver) = hbb_common::tokio::sync::oneshot::channel();
        spawn_hwcodec_task(move || async move {
            let _ = sender.send(());
        });
        assert!(matches!(
            hbb_common::tokio::time::timeout(std::time::Duration::from_secs(1), receiver).await,
            Ok(Ok(()))
        ));
    }

    #[cfg(all(
        feature = "hwcodec",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hwcodec_task_uses_multi_thread_runtime_without_nested_runtime() {
        let (sender, receiver) = hbb_common::tokio::sync::oneshot::channel();
        spawn_hwcodec_task(move || async move {
            let _ = sender.send(());
        });
        assert!(matches!(
            hbb_common::tokio::time::timeout(std::time::Duration::from_secs(1), receiver).await,
            Ok(Ok(()))
        ));
    }

    #[cfg(all(
        feature = "hwcodec",
        not(any(target_os = "android", target_os = "ios"))
    ))]
    #[test]
    fn hwcodec_task_creates_one_fallback_runtime_outside_tokio() {
        let (sender, receiver) = std::sync::mpsc::channel();
        spawn_hwcodec_task(move || async move {
            sender.send(()).ok();
        });
        assert!(receiver
            .recv_timeout(std::time::Duration::from_secs(1))
            .is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_terminal_count_candidates_fallback_to_root_for_root_process() {
        let non_root = terminal_count_candidate_uids(1000);
        assert_eq!(non_root, vec![1000]);

        let root = terminal_count_candidate_uids(0);
        assert_eq!(root.last().copied(), Some(0));
        assert!(root.len() <= 2);
        if root.len() == 2 {
            assert_ne!(root[0], root[1]);
        }
    }

    /// The service and the connection manager can be different builds for a moment during
    /// an update: a block message without the number must still be read.
    #[test]
    fn file_block_messages_from_an_older_build_read_as_not_numbered() {
        fn without_blk_id(json: &str) -> String {
            let mut value: serde_json::Value = serde_json::from_str(json).unwrap();
            let fields = value
                .as_object_mut()
                .and_then(|object| object.get_mut("c"))
                .and_then(|content| content.as_object_mut())
                .expect("an object with content");
            assert!(fields.remove("blk_id").is_some(), "the field is sent");
            value.to_string()
        }

        let block = FS::WriteBlock {
            id: 3,
            file_num: 1,
            data: Bytes::new(),
            compressed: true,
            blk_id: 9,
        };
        let json = serde_json::to_string(&block).unwrap();
        match serde_json::from_str::<FS>(&json).unwrap() {
            FS::WriteBlock { blk_id, .. } => assert_eq!(blk_id, 9),
            _ => panic!("unexpected message"),
        }
        match serde_json::from_str::<FS>(&without_blk_id(&json)).unwrap() {
            FS::WriteBlock {
                id,
                file_num,
                compressed,
                blk_id,
                ..
            } => assert_eq!((id, file_num, compressed, blk_id), (3, 1, true, 0)),
            _ => panic!("unexpected message"),
        }

        let block = Data::FileBlockFromCM {
            id: 4,
            file_num: 2,
            data: Bytes::new(),
            compressed: false,
            conn_id: 5,
            blk_id: 7,
        };
        let json = serde_json::to_string(&block).unwrap();
        match serde_json::from_str::<Data>(&json).unwrap() {
            Data::FileBlockFromCM { blk_id, .. } => assert_eq!(blk_id, 7),
            _ => panic!("unexpected message"),
        }
        match serde_json::from_str::<Data>(&without_blk_id(&json)).unwrap() {
            Data::FileBlockFromCM {
                id,
                file_num,
                conn_id,
                blk_id,
                ..
            } => assert_eq!((id, file_num, conn_id, blk_id), (4, 2, 5, 0)),
            _ => panic!("unexpected message"),
        }
    }
}

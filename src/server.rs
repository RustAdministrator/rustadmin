use std::{
    collections::{BTreeSet, HashMap},
    net::SocketAddr,
    sync::{Arc, Mutex, RwLock, Weak},
    time::Duration,
};

use bytes::Bytes;

pub use connection::*;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use hbb_common::config::Config2;
use hbb_common::tcp::{self, new_listener};
use hbb_common::{
    allow_err,
    anyhow::Context,
    bail,
    config::{keys, Config, PairedViewer, CONNECT_TIMEOUT, RELAY_PORT},
    get_time, log,
    message_proto::*,
    protobuf::{Enum, Message as _},
    rendezvous_proto::*,
    socket_client,
    sodiumoxide::crypto::{box_, sign},
    timeout, tokio, ResultType, Stream,
};
use scrap::camera;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use service::ServiceTmpl;
use service::{EmptyExtraFieldService, GenericService, Service, Subscriber};
use video_service::VideoSource;

use crate::ipc::Data;

pub mod audio_service;
#[cfg(target_os = "windows")]
pub mod terminal_helper;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod terminal_service;
cfg_if::cfg_if! {
if #[cfg(not(target_os = "ios"))] {
mod clipboard_service;
#[cfg(target_os = "android")]
pub use clipboard_service::is_clipboard_service_ok;
#[cfg(target_os = "linux")]
pub(crate) mod wayland;
#[cfg(target_os = "linux")]
mod greeter;
#[cfg(target_os = "linux")]
pub mod uinput;
#[cfg(target_os = "linux")]
pub mod rdp_input;
#[cfg(target_os = "linux")]
pub mod dbus;
#[cfg(not(target_os = "android"))]
pub mod input_service;
} else {
mod clipboard_service {
pub const NAME: &'static str = "";
}
}
}

#[cfg(any(target_os = "android", target_os = "ios"))]
pub mod input_service {
    pub const NAME_CURSOR: &'static str = "";
    pub const NAME_POS: &'static str = "";
    pub const NAME_WINDOW_FOCUS: &'static str = "";
}

#[cfg(any(windows, test))]
mod capture_slots;
#[cfg(any(all(windows, feature = "vram"), test))]
mod capture_textures;
mod connection;
pub mod display_service;
mod input_authorization;
#[cfg(any(target_os = "macos", all(test, any(windows, target_os = "linux"))))]
mod macos_modifiers;
mod login_failure_check;
mod pairing_guard;
mod permission_prompt;
mod prelogin_admission;
mod session_scope;
mod text_input_focus;
mod encoder_ladder;
#[cfg(windows)]
pub mod portable_service;
#[cfg(any(windows, test))]
mod portable_capture_recovery;
mod service;
#[cfg(any(windows, test))]
mod helper_retry;
#[cfg(windows)]
pub mod user_capture_helper;
mod video_qos;
mod video_queue;
pub mod video_service;

#[cfg(all(target_os = "windows", feature = "flutter"))]
pub mod printer_service;

pub type Childs = Arc<Mutex<Vec<std::process::Child>>>;
type ConnMap = HashMap<i32, ConnInner>;

#[cfg(any(target_os = "macos", target_os = "linux"))]
const CONFIG_SYNC_INTERVAL_SECS: f32 = 0.3;
#[cfg(any(target_os = "macos", target_os = "linux"))]
// 3s is enough for at least one initial sync attempt:
// 0.3s backoff + up to 1s connect timeout + up to 1s response timeout.
const CONFIG_SYNC_INITIAL_WAIT_SECS: u64 = 3;

lazy_static::lazy_static! {
    pub static ref CHILD_PROCESS: Childs = Default::default();
    // A client server used to provide local services(audio, video, clipboard, etc.)
    // for all initiative connections.
    //
    // [Note]
    // ugly
    // Now we use this [`CLIENT_SERVER`] to do following operations:
    // - record local audio, and send to remote
    pub static ref CLIENT_SERVER: ServerPtr = new();
}

pub struct Server {
    connections: ConnMap,
    services: HashMap<String, Box<dyn Service>>,
    suspended_monitor_video: HashMap<i32, BTreeSet<String>>,
    id_count: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CaptureDisplaysOperation {
    Include,
    ExcludeListed,
    Set,
}

impl CaptureDisplaysOperation {
    pub(super) fn request<'a>(
        add: &'a [usize],
        sub: &'a [usize],
        set: &'a [usize],
    ) -> (Self, &'a [usize]) {
        if !add.is_empty() {
            (Self::Include, add)
        } else if !sub.is_empty() {
            (Self::ExcludeListed, sub)
        } else {
            (Self::Set, set)
        }
    }

    pub(super) fn validated_request(
        add: &[usize],
        sub: &[usize],
        set: &[usize],
        available: usize,
    ) -> Option<(Self, Vec<usize>)> {
        let (operation, requested) = Self::request(add, sub, set);
        let mut valid = requested
            .iter()
            .copied()
            .filter(|display| *display < available)
            .collect::<Vec<_>>();
        // An invalid nonempty SET must not become an unsubscribe-all request.
        if !requested.is_empty() && valid.is_empty() {
            return None;
        }
        valid.sort_unstable();
        valid.dedup();
        Some((operation, valid))
    }

    fn subscription(self, listed: bool, subscribed: bool) -> bool {
        match self {
            Self::Include => subscribed || listed,
            Self::ExcludeListed => subscribed && !listed,
            Self::Set => listed,
        }
    }
}

pub type ServerPtr = Arc<RwLock<Server>>;
pub type ServerPtrWeak = Weak<RwLock<Server>>;

pub fn new() -> ServerPtr {
    let mut server = Server {
        connections: HashMap::new(),
        services: HashMap::new(),
        suspended_monitor_video: HashMap::new(),
        id_count: hbb_common::rand::random::<i32>() % 1000 + 1000, // ensure positive
    };
    server.add_service(Box::new(audio_service::new()));
    #[cfg(not(target_os = "ios"))]
    {
        server.add_service(Box::new(display_service::new()));
        server.add_service(Box::new(clipboard_service::new(
            clipboard_service::NAME.to_owned(),
        )));
        #[cfg(feature = "unix-file-copy-paste")]
        server.add_service(Box::new(clipboard_service::new(
            clipboard_service::FILE_NAME.to_owned(),
        )));
    }
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    {
        if !display_service::capture_cursor_embedded() {
            server.add_service(Box::new(input_service::new_cursor()));
            server.add_service(Box::new(input_service::new_pos()));
            #[cfg(target_os = "linux")]
            if scrap::is_x11() {
                // Window-focus tracking uses X11.
                server.add_service(Box::new(input_service::new_window_focus()));
            }
            #[cfg(not(target_os = "linux"))]
            server.add_service(Box::new(input_service::new_window_focus()));
        }
    }
    #[cfg(all(target_os = "windows", feature = "flutter"))]
    {
        match printer_service::init(&crate::get_app_name()) {
            Ok(()) => {
                log::info!("printer service initialized");
                server.add_service(Box::new(printer_service::new(
                    printer_service::NAME.to_owned(),
                )));
            }
            Err(e) => {
                log::error!("printer service init failed: {}", e);
            }
        }
    }
    // Terminal service is created per connection, not globally
    Arc::new(RwLock::new(server))
}

async fn accept_connection_(
    server: ServerPtr,
    socket: Stream,
    secure: bool,
    control_permissions: Option<ControlPermissions>,
) -> ResultType<()> {
    let local_addr = socket.local_addr();
    drop(socket);
    // even we drop socket, below still may fail if not use reuse_addr,
    // there is TIME_WAIT before socket really released, so sometimes we
    // see "Only one usage of each socket address is normally permitted" on windows sometimes,
    let listener = new_listener(local_addr, true).await?;
    log::info!("Server listening on: {}", &listener.local_addr()?);
    if let Ok((stream, addr)) = timeout(CONNECT_TIMEOUT, listener.accept()).await? {
        stream.set_nodelay(true).ok();
        let stream_addr = stream.local_addr()?;
        create_tcp_connection(
            server,
            Stream::from(stream, stream_addr),
            addr,
            secure,
            control_permissions,
        )
        .await?;
    }
    Ok(())
}

/// Applies `relay-secure-policy` to a session that was asked to run without
/// the key exchange. `Err` carries the reason a viewer can be shown.
pub(crate) fn relay_secure_policy_check(
    secure: bool,
    peer: &dyn std::fmt::Debug,
) -> Result<(), &'static str> {
    use crate::server_mode_policy::{relay_secure_policy, RelaySecureDecision};
    let decision = relay_secure_policy(
        secure,
        crate::common::has_effective_direct_access_pairing_passphrase(),
        Config::get_option(hbb_common::config::keys::OPTION_ALLOW_INSECURE_RELAY_SESSION) == "Y",
        hbb_common::config::relay_secure_policy_mode(),
    );
    match decision {
        RelaySecureDecision::Allow => Ok(()),
        RelaySecureDecision::Warn => {
            log::warn!(
                "Relay session from {:?} runs without encryption; set relay-secure-policy=enforce to refuse such sessions",
                peer
            );
            Ok(())
        }
        RelaySecureDecision::Refuse(reason) => {
            log::warn!(
                "Refusing unencrypted relay session from {:?}: {}",
                peer,
                reason
            );
            Err(reason)
        }
    }
}

pub async fn create_tcp_connection(
    server: ServerPtr,
    stream: Stream,
    addr: SocketAddr,
    secure: bool,
    control_permissions: Option<ControlPermissions>,
) -> ResultType<()> {
    if let Err(reason) = relay_secure_policy_check(secure, &addr) {
        bail!("{}", reason);
    }
    let handshake_mode = if secure {
        HandshakeMode::Rendezvous
    } else {
        HandshakeMode::Disabled
    };
    create_tcp_connection_with_mode(server, stream, addr, handshake_mode, control_permissions).await
}

pub async fn create_direct_tcp_connection(
    server: ServerPtr,
    stream: Stream,
    addr: SocketAddr,
    control_permissions: Option<ControlPermissions>,
) -> ResultType<()> {
    create_tcp_connection_with_mode(
        server,
        stream,
        addr,
        HandshakeMode::Direct,
        control_permissions,
    )
    .await
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum HandshakeMode {
    Disabled,
    Rendezvous,
    Direct,
}

async fn create_tcp_connection_with_mode(
    server: ServerPtr,
    stream: Stream,
    addr: SocketAddr,
    handshake_mode: HandshakeMode,
    control_permissions: Option<ControlPermissions>,
) -> ResultType<()> {
    let mut stream = stream;
    // Refuse before any key derivation: a peer outside the whitelist gets no
    // pairing work done on its behalf. The connection itself repeats the check
    // and tells the peer why.
    if !crate::common::ip_allowed_by_whitelist(&Config::get_option("whitelist"), addr.ip()) {
        bail!("Connection from {} is outside the configured whitelist", addr.ip());
    }
    // Held until the connection logs in (or ends).
    let prelogin_ticket = prelogin_admission::try_admit(addr.ip())
        .map_err(|reason| hbb_common::anyhow::anyhow!("Too many connections waiting to log in ({reason:?})"))?;
    let id = server.write().unwrap().get_new_id();
    let (sk, pk) = Config::get_key_pair();
    if handshake_mode != HandshakeMode::Disabled {
        if pk.len() != sign::PUBLICKEYBYTES || sk.len() != sign::SECRETKEYBYTES {
            bail!("Handshake failed: invalid local signing key length");
        }
        let mut local_sign_pk = [0u8; sign::PUBLICKEYBYTES];
        local_sign_pk.copy_from_slice(&pk);
        let mut sk_ = [0u8; sign::SECRETKEYBYTES];
        sk_[..].copy_from_slice(&sk);
        let sk = sign::SecretKey(sk_);
        let mut msg_out = Message::new();
        let (our_pk_b, our_sk_b) = box_::gen_keypair();
        let pairing_passphrase = match handshake_mode {
            HandshakeMode::Direct => {
                crate::common::get_effective_direct_access_pairing_passphrase()
            }
            HandshakeMode::Rendezvous => crate::common::get_peer_pairing_passphrase(),
            HandshakeMode::Disabled => String::new(),
        };
        let pairing_salt =
            if handshake_mode != HandshakeMode::Disabled && !pairing_passphrase.is_empty() {
                Some(crate::common::create_direct_pairing_salt())
            } else {
                None
            };
        // Announced inside the signed first message, so that a viewer can tell a
        // host that proves its pairing knowledge from one that was stripped of it.
        let host_proof = pairing_salt.is_some() && hbb_common::config::pairing_host_proof_enabled();
        // Read once so that what we advertise and what we accept match.
        let secure_channel = crate::common::host_secure_channel();
        let directional_offered = secure_channel == tcp::SECURE_CHANNEL_DIRECTIONAL;
        let signed_id = match handshake_mode {
            HandshakeMode::Disabled => Bytes::new(),
            HandshakeMode::Rendezvous | HandshakeMode::Direct => {
                crate::common::create_host_signed_id_with_proof(
                    handshake_mode == HandshakeMode::Direct,
                    &Config::get_id(),
                    our_pk_b.0,
                    &pk,
                    &sk,
                    pairing_salt,
                    secure_channel,
                    host_proof,
                )
            }
        };
        #[cfg(feature = "quic-transport")]
        let quic_identity = if handshake_mode != HandshakeMode::Disabled {
            let certificate = crate::quic_transport::local_quic_certificate_der()?;
            crate::common::create_direct_signed_id_with_quic(
                &Config::get_id(),
                our_pk_b.0,
                &pk,
                &sk,
                &certificate,
            )?
        } else {
            Bytes::new()
        };
        // Kept for the acknowledgement MAC, which binds both.
        let first_signed_id = signed_id.clone();
        #[cfg(feature = "quic-transport")]
        let first_quic_identity = quic_identity.clone();
        #[cfg(not(feature = "quic-transport"))]
        let first_quic_identity = Bytes::new();
        msg_out.set_signed_id(SignedId {
            id: signed_id,
            #[cfg(feature = "quic-transport")]
            quic_identity,
            ..Default::default()
        });
        timeout(CONNECT_TIMEOUT, stream.send(&msg_out)).await??;
        match timeout(CONNECT_TIMEOUT, stream.next()).await? {
            Some(res) => {
                let bytes = res?;
                let msg_in = Message::parse_from_bytes(&bytes)
                    .context("Handshake failed: invalid message format")?;
                let Some(message::Union::PublicKey(public_key)) = msg_in.union else {
                    bail!("Handshake failed: invalid message type");
                };
                if public_key.asymmetric_value.len() == box_::PUBLICKEYBYTES {
                    if handshake_mode == HandshakeMode::Direct || pairing_salt.is_some() {
                        let public_key_payload = crate::common::unwrap_direct_public_key_payload(
                            &public_key.symmetric_value,
                            pairing_salt.is_some(),
                        )?;
                        #[cfg(feature = "quic-transport")]
                        let quic_initiator = if public_key.quic_identity.is_empty() {
                            None
                        } else {
                            let identity =
                                crate::common::decode_direct_id_pk(&public_key.quic_identity)?;
                            crate::common::validate_direct_public_key_initiator(
                                &identity,
                                &public_key.asymmetric_value,
                            )?;
                            if identity.quic_certificate_der.is_none() {
                                bail!("Handshake failed: client QUIC identity has no certificate");
                            }
                            if stream.is_quic() {
                                crate::common::validate_quic_peer_binding(
                                    &stream,
                                    &identity.sign_pk,
                                    identity.quic_certificate_der.as_deref().unwrap_or_default(),
                                )?;
                            }
                            Some(identity)
                        };
                        #[cfg(feature = "quic-transport")]
                        if stream.is_quic() && quic_initiator.is_none() {
                            bail!(
                                "Handshake failed: QUIC client omitted its signed TLS certificate binding"
                            );
                        }
                        #[cfg(feature = "quic-transport")]
                        if let (Some(legacy), Some(quic)) = (
                            public_key_payload.initiator.as_ref(),
                            quic_initiator.as_ref(),
                        ) {
                            if legacy.id != quic.id || legacy.sign_pk != quic.sign_pk {
                                bail!(
                                    "Handshake failed: client QUIC identity does not match paired viewer identity"
                                );
                            }
                        }
                        let (key, directional) = tcp::Encrypt::decode_session(
                            &public_key_payload.symmetric_value,
                            &public_key.asymmetric_value,
                            &our_sk_b,
                            directional_offered,
                        )?;
                        let nonce_mode =
                            crate::common::session_nonce_mode(directional, tcp::SessionRole::Host);
                        log::info!("Peer session secretbox nonces: {nonce_mode:?}");
                        if let Some(pairing_salt) = pairing_salt {
                            let remember_paired_viewers =
                                Config::get_bool_option(keys::OPTION_REMEMBER_PAIRED_VIEWERS);
                            let mut their_pk_b = [0u8; box_::PUBLICKEYBYTES];
                            their_pk_b.copy_from_slice(&public_key.asymmetric_value);
                            stream.set_key_with_mode(key, nonce_mode);
                            let mut ack = Message::new();
                            let pairing_scope = match handshake_mode {
                                HandshakeMode::Direct => Some(crate::common::DIRECT_PAIRING_SCOPE),
                                HandshakeMode::Rendezvous => {
                                    Some(crate::common::RENDEZVOUS_PAIRING_SCOPE)
                                }
                                HandshakeMode::Disabled => None,
                            };
                            let mut paired_initiator = None;
                            let mut error_text = None;
                            // Set only by a pairing proof that was checked and matched.
                            let mut host_ack_key: Option<[u8; 32]> = None;
                            if let Some(pairing_proof) = public_key_payload.pairing_proof {
                                // Bounded per source and run off the connection task.
                                let (verdict, matched_key) = pairing_guard::check_pairing_proof(
                                    addr.ip(),
                                    pairing_guard::ProofInput {
                                        passphrase: pairing_passphrase.clone(),
                                        salt: pairing_salt,
                                        peer_id: Config::get_id(),
                                        responder_sign_pk: local_sign_pk,
                                        responder_box_pk: our_pk_b.0,
                                        initiator_box_pk: their_pk_b,
                                    },
                                    pairing_proof,
                                )
                                .await?;
                                host_ack_key = matched_key;
                                if verdict == pairing_guard::Verdict::Match {
                                    if remember_paired_viewers {
                                        if let Some(initiator) =
                                            public_key_payload.initiator.as_ref()
                                        {
                                            crate::common::validate_direct_public_key_initiator(
                                                initiator,
                                                &public_key.asymmetric_value,
                                            )?;
                                            if let Some(scope) = pairing_scope {
                                                paired_initiator = Some((scope, initiator.clone()));
                                            }
                                        }
                                    }
                                } else if matches!(verdict, pairing_guard::Verdict::Rejected(_)) {
                                    // Nothing was checked; say so, so that a
                                    // correct passphrase is not blamed.
                                    error_text = Some(
                                        "Handshake failed: too many pairing attempts, try again later"
                                            .to_owned(),
                                    );
                                } else {
                                    error_text = Some(
                                        "Handshake failed: pairing passphrase rejected".to_owned(),
                                    );
                                }
                            } else {
                                let trusted = if remember_paired_viewers {
                                    if let Some(initiator) = public_key_payload.initiator.as_ref() {
                                        crate::common::validate_direct_public_key_initiator(
                                            initiator,
                                            &public_key.asymmetric_value,
                                        )?;
                                        pairing_scope.is_some_and(|scope| {
                                            Config::has_paired_viewer(
                                                scope,
                                                &initiator.id,
                                                &initiator.sign_pk,
                                            )
                                        })
                                    } else {
                                        false
                                    }
                                } else {
                                    false
                                };
                                if !trusted {
                                    error_text = Some(
                                        "Handshake failed: pairing passphrase required".to_owned(),
                                    );
                                }
                            }
                            if let Some(error_text) = error_text {
                                ack.set_message_box(MessageBox {
                                    msgtype: "error".to_owned(),
                                    title: "Connection Error".to_owned(),
                                    text: error_text.clone(),
                                    ..Default::default()
                                });
                                timeout(CONNECT_TIMEOUT, stream.send(&ack)).await??;
                                bail!("{}", error_text);
                            }
                            #[cfg(feature = "quic-transport")]
                            if handshake_mode != HandshakeMode::Disabled {
                                if let Some(initiator) = quic_initiator.as_ref() {
                                    if let Some(certificate) =
                                        initiator.quic_certificate_der.as_deref()
                                    {
                                        crate::common::validate_direct_public_key_initiator(
                                            initiator,
                                            &public_key.asymmetric_value,
                                        )?;
                                        crate::quic_transport::remember_paired_peer(
                                            &initiator.id,
                                            initiator.sign_pk,
                                            certificate,
                                        )?;
                                    }
                                }
                            }
                            if let Some((scope, initiator)) = paired_initiator {
                                let viewer = PairedViewer {
                                    sign_pk: Bytes::from(initiator.sign_pk.to_vec()),
                                    time: get_time(),
                                    id: initiator.id,
                                    name: String::new(),
                                    platform: String::new(),
                                    scope: scope.to_owned(),
                                };
                                Config::add_paired_viewer(viewer.clone());
                                #[cfg(feature = "quic-transport")]
                                if quic_initiator.is_some() {
                                    let mut direct_viewer = viewer;
                                    direct_viewer.scope =
                                        crate::common::DIRECT_PAIRING_SCOPE.to_owned();
                                    Config::add_paired_viewer(direct_viewer);
                                }
                            }
                            // Only for a viewer that said it verifies it, and only
                            // after a proof that was actually checked.
                            let host_ack_mac = match host_ack_key {
                                Some(ack_key)
                                    if host_proof
                                        && public_key.handshake_caps
                                            & crate::common::HANDSHAKE_CAP_VERIFIES_HOST_ACK
                                            != 0 =>
                                {
                                    Bytes::from(
                                        crate::common::compute_host_ack_mac(
                                            &ack_key,
                                            &crate::common::HostAckBinding {
                                                host_signed_id: &first_signed_id,
                                                host_quic_identity: &first_quic_identity,
                                                viewer_asymmetric_value: &public_key
                                                    .asymmetric_value,
                                                viewer_symmetric_value: &public_key.symmetric_value,
                                                viewer_quic_identity: &public_key.quic_identity,
                                                handshake_caps: public_key.handshake_caps,
                                            },
                                        )
                                        .to_vec(),
                                    )
                                }
                                _ => Bytes::new(),
                            };
                            ack.set_signed_id(SignedId {
                                id: crate::common::direct_handshake_ack_ok(),
                                host_ack_mac,
                                ..Default::default()
                            });
                            timeout(CONNECT_TIMEOUT, stream.send(&ack)).await??;
                        } else {
                            stream.set_key_with_mode(key, nonce_mode);
                        }
                    } else {
                        let (key, directional) = tcp::Encrypt::decode_session(
                            &public_key.symmetric_value,
                            &public_key.asymmetric_value,
                            &our_sk_b,
                            directional_offered,
                        )?;
                        let nonce_mode =
                            crate::common::session_nonce_mode(directional, tcp::SessionRole::Host);
                        log::info!("Peer session secretbox nonces: {nonce_mode:?}");
                        stream.set_key_with_mode(key, nonce_mode);
                    }
                } else if public_key.asymmetric_value.is_empty() {
                    Config::set_key_confirmed(false);
                    bail!(
                        "Handshake failed: peer rejected secure session due to missing or stale key binding"
                    );
                } else {
                    bail!("Handshake failed: invalid public key length from peer");
                }
            }
            None => {
                bail!("Failed to receive public key");
            }
        }
    }

    #[cfg(target_os = "macos")]
    {
        use std::process::Command;
        if let Ok(task) = Command::new("/usr/bin/caffeinate")
            .arg("-u")
            .arg("-t 5")
            .spawn()
        {
            super::CHILD_PROCESS.lock().unwrap().push(task);
        }
        log::info!("wake up macos");
    }
    Connection::start(
        addr,
        stream,
        id,
        Arc::downgrade(&server),
        control_permissions,
        prelogin_ticket,
    )
    .await;
    Ok(())
}

pub async fn accept_connection(
    server: ServerPtr,
    socket: Stream,
    peer_addr: SocketAddr,
    secure: bool,
    control_permissions: Option<ControlPermissions>,
) {
    if let Err(err) = accept_connection_(server, socket, secure, control_permissions).await {
        log::warn!("Failed to accept connection from {}: {}", peer_addr, err);
    }
}

pub async fn create_relay_connection(
    server: ServerPtr,
    relay_server: String,
    uuid: String,
    peer_addr: SocketAddr,
    secure: bool,
    ipv4: bool,
    control_permissions: Option<ControlPermissions>,
) {
    if let Err(err) = create_relay_connection_(
        server,
        relay_server,
        uuid.clone(),
        peer_addr,
        secure,
        ipv4,
        control_permissions,
    )
    .await
    {
        log::error!(
            "Failed to create relay connection for {} with uuid {}: {}",
            peer_addr,
            uuid,
            err
        );
    }
}

async fn create_relay_connection_(
    server: ServerPtr,
    relay_server: String,
    uuid: String,
    peer_addr: SocketAddr,
    secure: bool,
    ipv4: bool,
    control_permissions: Option<ControlPermissions>,
) -> ResultType<()> {
    let mut stream = socket_client::connect_tcp(
        socket_client::ipv4_to_ipv6(crate::check_port(relay_server, RELAY_PORT), ipv4),
        CONNECT_TIMEOUT,
    )
    .await?;
    let mut msg_out = RendezvousMessage::new();
    let licence_key = crate::get_key(true).await;
    msg_out.set_request_relay(RequestRelay {
        licence_key,
        uuid,
        ..Default::default()
    });
    stream.send(&msg_out).await?;
    create_tcp_connection(server, stream, peer_addr, secure, control_permissions).await?;
    Ok(())
}

impl Server {
    fn is_video_service_name(name: &str) -> bool {
        name.starts_with(VideoSource::Monitor.service_name_prefix())
            || name.starts_with(VideoSource::Camera.service_name_prefix())
    }

    pub fn try_add_primary_camera_service(&mut self) {
        if !camera::primary_camera_exists() {
            return;
        }
        let primary_camera_name =
            video_service::get_service_name(VideoSource::Camera, camera::PRIMARY_CAMERA_IDX);
        if !self.contains(&primary_camera_name) {
            self.add_service(Box::new(video_service::new(
                VideoSource::Camera,
                camera::PRIMARY_CAMERA_IDX,
            )));
        }
    }

    pub fn try_add_monitor_service(&mut self, display_idx: usize) {
        let monitor_service_name =
            video_service::get_service_name(VideoSource::Monitor, display_idx);
        if !self.contains(&monitor_service_name) {
            self.add_service(Box::new(video_service::new(
                VideoSource::Monitor,
                display_idx,
            )));
        }
    }

    pub fn add_camera_connection(&mut self, conn: ConnInner) {
        if camera::primary_camera_exists() {
            let primary_camera_name =
                video_service::get_service_name(VideoSource::Camera, camera::PRIMARY_CAMERA_IDX);
            if let Some(s) = self.services.get(&primary_camera_name) {
                s.on_subscribe(conn.clone());
            }
        }
        self.connections.insert(conn.id(), conn);
    }

    pub fn add_monitor_connection(
        &mut self,
        conn: ConnInner,
        noperms: &Vec<&'static str>,
        display_idx: usize,
    ) {
        let monitor_service_name =
            video_service::get_service_name(VideoSource::Monitor, display_idx);
        let names = self.services.keys().cloned().collect::<Vec<_>>();
        for name in names {
            if Self::is_video_service_name(&name) && name != monitor_service_name {
                continue;
            }
            if !noperms.contains(&(&name as _)) {
                self.subscribe(&name, conn.clone(), true);
            }
        }
        #[cfg(target_os = "macos")]
        self.update_enable_retina();
        self.connections.insert(conn.id(), conn);
    }

    pub fn remove_connection(&mut self, conn: &ConnInner) {
        self.suspended_monitor_video.remove(&conn.id());
        for s in self.services.values() {
            s.on_unsubscribe(conn.id());
        }
        self.connections.remove(&conn.id());
        #[cfg(target_os = "macos")]
        self.update_enable_retina();
    }

    pub fn close_connections(&mut self) {
        let conn_inners: Vec<_> = self.connections.values_mut().collect();
        for c in conn_inners {
            let mut misc = Misc::new();
            misc.set_stop_service(true);
            let mut msg = Message::new();
            msg.set_misc(misc);
            c.send(Arc::new(msg));
        }
    }

    fn add_service(&mut self, service: Box<dyn Service>) {
        let name = service.name();
        log::info!("add service: {}", name);
        self.services.insert(name, service);
    }

    pub fn contains(&self, name: &str) -> bool {
        self.services.contains_key(name)
    }

    pub fn subscribe(&mut self, name: &str, conn: ConnInner, sub: bool) {
        if name.starts_with(VideoSource::Monitor.service_name_prefix()) {
            if let Some(desired) = self.suspended_monitor_video.get_mut(&conn.id()) {
                if self.services.contains_key(name) {
                    if sub {
                        desired.insert(name.to_owned());
                    } else {
                        desired.remove(name);
                    }
                }
                return;
            }
        }
        if let Some(s) = self.services.get(name) {
            if s.is_subed(conn.id()) == sub {
                log::info!(
                    "skip service subscription: name={}, conn_id={}, sub={}, already_matched=true",
                    name,
                    conn.id(),
                    sub
                );
                return;
            }
            log::info!(
                "service subscription: name={}, conn_id={}, sub={}",
                name,
                conn.id(),
                sub
            );
            if sub {
                s.on_subscribe(conn.clone());
            } else {
                s.on_unsubscribe(conn.id());
            }
            #[cfg(target_os = "macos")]
            self.update_enable_retina();
        }
    }

    /// Suspend only this viewer's monitor subscriptions, retaining its desired set.
    fn set_monitor_video_suspended(&mut self, conn: ConnInner, suspended: bool) {
        if suspended {
            if self.suspended_monitor_video.contains_key(&conn.id()) {
                return;
            }
            let desired = self.services.iter()
                .filter(|(name, service)| {
                    name.starts_with(VideoSource::Monitor.service_name_prefix())
                        && service.is_subed(conn.id())
                })
                .map(|(name, _)| name.clone())
                .collect::<BTreeSet<_>>();
            for name in &desired {
                if let Some(service) = self.services.get(name) {
                    service.on_unsubscribe(conn.id());
                }
            }
            self.suspended_monitor_video.insert(conn.id(), desired);
        } else if let Some(desired) = self.suspended_monitor_video.remove(&conn.id()) {
            for name in desired {
                self.subscribe(&name, conn.clone(), true);
                if let Some(service) = self.services.get(&name) {
                    service.set_option(
                        video_service::OPTION_REFERENCE_REFRESH,
                        service::SERVICE_OPTION_VALUE_TRUE,
                    );
                }
            }
        }
        #[cfg(target_os = "macos")]
        self.update_enable_retina();
    }

    fn desired_video_subscription(&self, name: &str, conn_id: i32) -> bool {
        if name.starts_with(VideoSource::Monitor.service_name_prefix()) {
            if let Some(desired) = self.suspended_monitor_video.get(&conn_id) {
                return desired.contains(name);
            }
        }
        self.services.get(name).is_some_and(|service| service.is_subed(conn_id))
    }

    pub fn get_new_id(&mut self) -> i32 {
        self.id_count += 1;
        self.id_count
    }

    /// Like `set_video_service_opt` for every monitor video service and no
    /// camera service.
    pub fn set_monitor_video_service_opt(&self, opt: &str, value: &str) {
        let prefix = VideoSource::Monitor.service_name_prefix();
        for (k, v) in self.services.iter() {
            if k.starts_with(prefix) {
                v.set_option(opt, value);
            }
        }
    }

    pub fn set_video_service_opt(
        &self,
        display: Option<(VideoSource, usize)>,
        opt: &str,
        value: &str,
    ) {
        for (k, v) in self.services.iter() {
            if let Some((source, display)) = display {
                if k != &video_service::get_service_name(source, display) {
                    continue;
                }
            }

            if Self::is_video_service_name(k) {
                v.set_option(opt, value);
            }
        }
    }

    fn get_subbed_displays_count(&self, conn_id: i32) -> usize {
        self.services
            .keys()
            .filter(|k| {
                Self::is_video_service_name(k)
                    && self.desired_video_subscription(k, conn_id)
            })
            .count()
    }

    fn capture_displays(
        &mut self,
        conn: ConnInner,
        source: VideoSource,
        displays: &[usize],
        operation: CaptureDisplaysOperation,
    ) {
        log::info!(
            "server capture_displays: conn_id={}, source={:?}, displays={:?}, operation={:?}",
            conn.id(),
            source,
            displays,
            operation
        );
        let displays = displays
            .iter()
            .map(|d| video_service::get_service_name(source, *d))
            .collect::<Vec<_>>();
        let mut keys = self.services.keys().cloned().collect::<Vec<_>>();
        keys.sort_unstable();
        for name in keys.iter() {
            if Self::is_video_service_name(&name) {
                let Some(service) = self.services.get(name) else {
                    continue;
                };
                let before = self.desired_video_subscription(name, conn.id());
                let after = operation.subscription(displays.contains(name), before);
                let stream_before = before
                    .then(|| service.get_option(video_service::OPTION_DIAGNOSTIC_STREAM_ID))
                    .flatten();
                self.subscribe(name, conn.clone(), after);
                if before && after {
                    let stream_after = self.services.get(name).and_then(|service| {
                        service.get_option(video_service::OPTION_DIAGNOSTIC_STREAM_ID)
                    });
                    log::info!(
                        "diag retained video subscription: conn_id={}, service={}, operation={:?}, stream_before={:?}, stream_after={:?}, subscription_unchanged=true",
                        conn.id(), name, operation, stream_before, stream_after,
                    );
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn update_enable_retina(&self) {
        let mut video_service_count = 0;
        for (name, service) in self.services.iter() {
            if Self::is_video_service_name(&name) && service.ok() {
                video_service_count += 1;
            }
        }
        *scrap::quartz::ENABLE_RETINA.lock().unwrap() = video_service_count < 2;
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for s in self.services.values() {
            s.join();
        }
        #[cfg(target_os = "linux")]
        wayland::clear();
    }
}

#[cfg(test)]
mod capture_displays_tests {
    use super::*;

    fn fixture() -> (Server, Vec<GenericService>) {
        let mut server = Server {
            connections: HashMap::new(),
            services: HashMap::new(),
            suspended_monitor_video: HashMap::new(),
            id_count: 0,
        };
        let services = (0..3)
            .map(|display| {
                let service = GenericService::new(
                    video_service::get_service_name(VideoSource::Monitor, display),
                    true,
                );
                service.set_option(
                    video_service::OPTION_DIAGNOSTIC_STREAM_ID,
                    &(100 + display).to_string(),
                );
                server.add_service(Box::new(service.clone()));
                service
            })
            .collect();
        (server, services)
    }

    fn apply(server: &mut Server, conn: i32, add: &[usize], sub: &[usize], set: &[usize]) {
        if let Some((operation, displays)) =
            CaptureDisplaysOperation::validated_request(add, sub, set, 3)
        {
            server.capture_displays(
                ConnInner::new(conn, None, None),
                VideoSource::Monitor,
                &displays,
                operation,
            );
        }
    }

    fn subscribed(services: &[GenericService], conn: i32) -> Vec<usize> {
        services
            .iter()
            .enumerate()
            .filter_map(|(display, service)| service.is_subed(conn).then_some(display))
            .collect()
    }

    #[test]
    fn resource_pause_retains_selection_and_keeps_other_subscribers_active() {
        let (mut server, services) = fixture();
        let viewer = ConnInner::new(1, None, None);
        apply(&mut server, 1, &[], &[], &[0, 1]);
        apply(&mut server, 2, &[], &[], &[1]);
        server.set_monitor_video_suspended(viewer.clone(), true);
        assert!(subscribed(&services, 1).is_empty());
        assert_eq!(subscribed(&services, 2), vec![1]);
        assert_eq!(server.get_subbed_displays_count(1), 2);

        apply(&mut server, 1, &[], &[], &[2]);
        assert!(subscribed(&services, 1).is_empty());
        assert_eq!(server.get_subbed_displays_count(1), 1);
        server.set_monitor_video_suspended(viewer.clone(), false);
        assert_eq!(subscribed(&services, 1), vec![2]);
        assert_eq!(subscribed(&services, 2), vec![1]);
        assert_eq!(services[2].get_option(video_service::OPTION_REFERENCE_REFRESH), Some("1".into()));

        server.set_monitor_video_suspended(viewer.clone(), true);
        apply(&mut server, 1, &[], &[], &[]);
        server.set_monitor_video_suspended(viewer.clone(), false);
        assert!(subscribed(&services, 1).is_empty());
        server.set_monitor_video_suspended(viewer.clone(), true);
        server.remove_connection(&viewer);
        assert!(!server.suspended_monitor_video.contains_key(&1));
    }

    #[test]
    fn resource_pause_before_initial_subscription_gates_only_monitor_video() {
        let (mut server, services) = fixture();
        let clipboard = GenericService::new("clipboard-test".to_owned(), false);
        server.add_service(Box::new(clipboard.clone()));
        let viewer = ConnInner::new(1, None, None);
        server.set_monitor_video_suspended(viewer.clone(), true);
        server.add_monitor_connection(viewer.clone(), &vec![], 0);
        assert!(subscribed(&services, 1).is_empty());
        assert!(clipboard.is_subed(1));
        assert_eq!(server.get_subbed_displays_count(1), 1);
        server.set_monitor_video_suspended(viewer, false);
        assert_eq!(subscribed(&services, 1), vec![0]);
        assert!(clipboard.is_subed(1));
    }

    #[test]
    fn capture_displays_wire_operation_truth_table_and_empty_set() {
        let (mut server, services) = fixture();
        apply(&mut server, 1, &[], &[], &[0]);
        apply(&mut server, 1, &[1], &[], &[]);
        assert_eq!(subscribed(&services, 1), vec![0, 1]);
        apply(&mut server, 1, &[], &[0], &[]);
        assert_eq!(subscribed(&services, 1), vec![1]);
        apply(&mut server, 1, &[], &[0], &[]);
        assert_eq!(subscribed(&services, 1), vec![1]);
        apply(&mut server, 1, &[], &[], &[0, 2]);
        assert_eq!(subscribed(&services, 1), vec![0, 2]);
        apply(&mut server, 1, &[], &[], &[]);
        assert!(subscribed(&services, 1).is_empty());
    }

    #[test]
    fn capture_displays_preserves_retained_service_and_other_connection() {
        let (mut server, services) = fixture();
        apply(&mut server, 1, &[], &[], &[0, 1, 2]);
        apply(&mut server, 2, &[], &[], &[1]);
        for service in &services {
            service.snapshot(|_| Ok(())).unwrap();
        }
        apply(&mut server, 1, &[], &[], &[0, 2]);
        assert_eq!(subscribed(&services, 1), vec![0, 2]);
        assert_eq!(subscribed(&services, 2), vec![1]);
        for (display, service) in services.iter().enumerate() {
            service
                .snapshot(|_| panic!("retained subscription requested a new snapshot"))
                .unwrap();
            assert_eq!(
                service.get_option(video_service::OPTION_DIAGNOSTIC_STREAM_ID),
                Some((100 + display).to_string())
            );
        }
        apply(&mut server, 1, &[], &[], &[2]);
        services[2]
            .snapshot(|_| panic!("shrink restarted retained subscription"))
            .unwrap();
        assert_eq!(subscribed(&services, 1), vec![2]);
    }

    #[test]
    fn capture_displays_invalid_requests_cannot_unsubscribe_or_fall_through() {
        let (mut server, services) = fixture();
        apply(&mut server, 1, &[], &[], &[1]);
        for (add, sub, set) in [
            (vec![], vec![], vec![usize::MAX]),
            (vec![9], vec![], vec![]),
            (vec![], vec![9], vec![]),
            (vec![9], vec![], vec![0]),
        ] {
            apply(&mut server, 1, &add, &sub, &set);
            assert_eq!(subscribed(&services, 1), vec![1]);
        }
        apply(&mut server, 1, &[], &[], &[0, 0, usize::MAX, 2]);
        assert_eq!(subscribed(&services, 1), vec![0, 2]);
    }
}

pub fn check_zombie() {
    std::thread::spawn(|| loop {
        let mut lock = CHILD_PROCESS.lock().unwrap();
        let mut i = 0;
        while i != lock.len() {
            let c = &mut (*lock)[i];
            if let Ok(Some(_)) = c.try_wait() {
                lock.remove(i);
            } else {
                i += 1;
            }
        }
        drop(lock);
        std::thread::sleep(Duration::from_millis(100));
    });
}

/// Start the host server that allows the remote peer to control the current machine.
///
/// # Arguments
///
/// * `is_server` - Whether the current client is definitely the server.
/// If true, the server will be started.
/// Otherwise, client will check if there's already a server and start one if not.
#[cfg(any(target_os = "android", target_os = "ios"))]
#[tokio::main]
pub async fn start_server(_is_server: bool) {
    crate::RendezvousMediator::start_all().await;
}

/// Start the host server that allows the remote peer to control the current machine.
///
/// # Arguments
///
/// * `is_server` - Whether the current client is definitely the server.
/// If true, the server will be started.
/// Otherwise, client will check if there's already a server and start one if not.
/// * `no_server` - If `is_server` is false, whether to start a server if not found.
#[cfg(not(any(target_os = "android", target_os = "ios")))]
#[tokio::main]
pub async fn start_server(is_server: bool, no_server: bool) {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[cfg(target_os = "linux")]
        {
            log::info!("DISPLAY={:?}", std::env::var("DISPLAY"));
            log::info!("XAUTHORITY={:?}", std::env::var("XAUTHORITY"));
        }
        #[cfg(windows)]
        hbb_common::platform::windows::start_cpu_performance_monitor();
    });

    if is_server {
        crate::common::set_server_running(true);
        std::thread::spawn(move || {
            if let Err(err) = crate::ipc::start("") {
                log::error!("Failed to start ipc: {}", err);
                if crate::is_server() {
                    log::error!("ipc is occupied by another process, try kill it");
                    std::thread::spawn(stop_main_window_process).join().ok();
                }
                std::process::exit(-1);
            }
        });
        input_service::fix_key_down_timeout_loop();
        #[cfg(target_os = "linux")]
        if input_service::wayland_use_uinput() {
            allow_err!(input_service::setup_uinput(0, 1920, 0, 1080).await);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        wait_initial_config_sync().await;
        #[cfg(target_os = "windows")]
        crate::platform::try_kill_broker();
        #[cfg(feature = "hwcodec")]
        if scrap::codec::host_resource_mode().hardware_allowed() {
            scrap::hwcodec::start_check_process();
        }
        crate::RendezvousMediator::start_all().await;
    } else {
        match crate::ipc::connect(1000, "").await {
            Ok(mut conn) => {
                if conn.send(&Data::SyncConfig(None)).await.is_ok() {
                    if let Ok(Some(data)) = conn.next_timeout(1000).await {
                        match data {
                            Data::SyncConfig(Some(configs)) => {
                                let (config, config2) = *configs;
                                if Config::set(config) {
                                    log::info!("config synced");
                                }
                                if Config2::set(config2) {
                                    log::info!("config2 synced");
                                }
                            }
                            _ => {}
                        }
                    }
                }
                #[cfg(feature = "hwcodec")]
                #[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
                crate::ipc::client_get_hwcodec_config_thread(0);
            }
            Err(err) => {
                log::info!("server not started: {err:?}, no_server: {no_server}");
                if no_server {
                    hbb_common::sleep(1.0).await;
                    std::thread::spawn(|| start_server(false, true));
                } else {
                    log::info!("try start server");
                    std::thread::spawn(|| start_server(true, false));
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
pub async fn start_ipc_url_server() {
    log::debug!("Start an ipc server for listening to url schemes");
    match crate::ipc::new_listener("_url").await {
        Ok(mut incoming) => {
            while let Some(Ok(conn)) = incoming.next().await {
                let mut conn = crate::ipc::Connection::new(conn);
                match conn.next_timeout(1000).await {
                    Ok(Some(data)) => match data {
                        #[cfg(feature = "flutter")]
                        Data::UrlLink(url) => {
                            let mut m = HashMap::new();
                            m.insert("name", "on_url_scheme_received");
                            m.insert("url", url.as_str());
                            let event = serde_json::to_string(&m).unwrap_or("".to_owned());
                            match crate::flutter::push_global_event(
                                crate::flutter::APP_TYPE_MAIN,
                                event,
                            ) {
                                None => log::warn!("No main window app found!"),
                                Some(..) => {}
                            }
                        }
                        _ => {
                            log::warn!("An unexpected data was sent to the ipc url server.")
                        }
                    },
                    Err(err) => {
                        log::error!("{}", err);
                    }
                    _ => {}
                }
            }
        }
        Err(err) => {
            log::error!("{}", err);
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn wait_initial_config_sync() {
    if crate::platform::is_root() {
        return;
    }

    // Non-server process should not block startup, but still keeps background sync/watch alive.
    if !crate::is_server() {
        tokio::spawn(async move {
            sync_and_watch_config_dir(None).await;
        });
        return;
    }

    let (sync_done_tx, mut sync_done_rx) = tokio::sync::oneshot::channel::<()>();
    tokio::spawn(async move {
        sync_and_watch_config_dir(Some(sync_done_tx)).await;
    });

    // Server process waits up to N seconds for initial root->local sync to reduce stale-start window.
    tokio::select! {
        _ = &mut sync_done_rx => {
        }
        _ = tokio::time::sleep(Duration::from_secs(CONFIG_SYNC_INITIAL_WAIT_SECS)) => {
            log::warn!(
                "timed out waiting {}s for initial config sync, continue startup and keep syncing in background",
                CONFIG_SYNC_INITIAL_WAIT_SECS
            );
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
async fn sync_and_watch_config_dir(sync_done_tx: Option<tokio::sync::oneshot::Sender<()>>) {
    let mut cfg0 = (Config::get(), Config2::get());
    let mut synced = false;
    let mut is_root_config_empty = false;
    let mut sync_done_tx = sync_done_tx;
    let tries = if crate::is_server() { 30 } else { 3 };
    log::debug!("#tries of ipc service connection: {}", tries);
    use hbb_common::sleep;
    for i in 1..=tries {
        sleep(i as f32 * CONFIG_SYNC_INTERVAL_SECS).await;
        match crate::ipc::connect_service(1000).await {
            Ok(mut conn) => {
                if !synced {
                    if conn.send(&Data::SyncConfig(None)).await.is_ok() {
                        if let Ok(Some(data)) = conn.next_timeout(1000).await {
                            match data {
                                Data::SyncConfig(Some(configs)) => {
                                    let (config, config2) = *configs;
                                    let _chk = crate::ipc::CheckIfRestart::new();
                                    #[cfg(target_os = "macos")]
                                    let _chk_pk = crate::CheckIfResendPk::new();
                                    if !config.is_empty() {
                                        if cfg0.0 != config {
                                            cfg0.0 = config.clone();
                                            Config::set(config);
                                            log::info!("sync config from root");
                                        }
                                        if cfg0.1 != config2 {
                                            cfg0.1 = config2.clone();
                                            Config2::set(config2);
                                            log::info!("sync config2 from root");
                                        }
                                    } else {
                                        // only on macos, because this issue was only reproduced on macos
                                        #[cfg(target_os = "macos")]
                                        {
                                            // root config is empty, mark for sync in watch loop
                                            // to prevent root from generating a new config on login screen
                                            is_root_config_empty = true;
                                        }
                                    }
                                    synced = true;
                                    // Notify startup waiter once initial sync phase finishes successfully.
                                    if let Some(tx) = sync_done_tx.take() {
                                        let _ = tx.send(());
                                    }
                                }
                                _ => {}
                            };
                        };
                    }
                }

                loop {
                    sleep(CONFIG_SYNC_INTERVAL_SECS).await;
                    let cfg = (Config::get(), Config2::get());
                    let should_sync = cfg != cfg0 || (is_root_config_empty && !cfg.0.is_empty());
                    if should_sync {
                        if is_root_config_empty {
                            log::info!("root config is empty, sync our config to root");
                        } else {
                            log::info!("config updated, sync to root");
                        }
                        match conn.send(&Data::SyncConfig(Some(cfg.clone().into()))).await {
                            Err(e) => {
                                log::error!("sync config to root failed: {}", e);
                                match crate::ipc::connect_service(1000).await {
                                    Ok(mut _conn) => {
                                        conn = _conn;
                                        log::info!("reconnected to ipc_service");
                                    }
                                    _ => {}
                                }
                            }
                            _ => {
                                cfg0 = cfg;
                                conn.next_timeout(1000).await.ok();
                                is_root_config_empty = false;
                            }
                        }
                    }
                }
            }
            Err(_) => {
                log::info!("#{} try: failed to connect to ipc_service", i);
            }
        }
    }
    // Notify startup waiter even when initial sync is skipped/failed, to avoid unnecessary waiting.
    if let Some(tx) = sync_done_tx.take() {
        let _ = tx.send(());
    }
    log::warn!("skipped config sync");
}

#[tokio::main(flavor = "current_thread")]
pub async fn stop_main_window_process() {
    // this may also kill another --server process,
    // but --server usually can be auto restarted by --service, so it is ok
    if let Ok(mut conn) = crate::ipc::connect(1000, "").await {
        conn.send(&crate::ipc::Data::Close).await.ok();
    }
    #[cfg(windows)]
    {
        // in case above failure, e.g. zombie process
        if let Err(e) = crate::platform::try_kill_rustdesk_main_window_process() {
            log::error!("kill failed: {}", e);
        }
    }
}

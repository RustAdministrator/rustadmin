use super::display_control::{DisplayControlCommand, DisplayIntentOutbox};
use super::startup_recovery::{StartupRecovery, StartupRecoveryAction};
#[cfg(not(any(target_os = "android", target_os = "ios")))]
use crate::clipboard::{update_clipboard_with_direction, ClipboardSide};
#[cfg(not(any(target_os = "ios")))]
use crate::{audio_service, clipboard::CLIPBOARD_INTERVAL, ConnInner, CLIENT_SERVER};
use crate::{
    client::{
        self, new_voice_call_request, Client, Data, DisplayActivation, DisplayMediaIntent,
        Interface, MediaData, MediaSender, QualityStatus, RenderFrameContext, RenderFrameOutcome,
        MILLI1, SEC30,
    },
    common::get_default_sound_input,
    input::{MOUSE_TYPE_MASK, MOUSE_TYPE_MOVE_RELATIVE},
    ui_session_interface::{InvokeUiSession, Session},
    video_profile::{
        EffectiveMovieMode, VideoProfile, MOVIE_DEFAULT_TARGET_FPS, MOVIE_PLAYOUT_DELAY_MS,
    },
};
#[cfg(feature = "unix-file-copy-paste")]
use crate::{clipboard::try_empty_clipboard_files, clipboard_file::unix_file_clip};
#[cfg(any(
    target_os = "windows",
    all(target_os = "macos", feature = "unix-file-copy-paste")
))]
use clipboard::ContextSend;
#[cfg(not(target_os = "ios"))]
use hbb_common::tokio::sync::mpsc::error::TryRecvError;
use hbb_common::{
    allow_err,
    config::{self, LocalConfig, PeerConfig, TransferSerde},
    fs::{
        self, can_enable_overwrite_detection, get_job, get_string, new_send_confirm,
        DigestCheckResult, RemoveJobMeta,
    },
    get_time, log,
    message_proto::{option_message::BoolOption, permission_info::Permission, *},
    resource_policy::ResourceMode,
    protobuf::Message as _,
    rendezvous_proto::ConnType,
    timeout,
    tokio::{
        self,
        sync::mpsc,
        time::{self, Duration, Instant},
    },
    Stream,
};
#[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
use hbb_common::{tokio::sync::Mutex as TokioMutex, ResultType};
use scrap::CodecFormat;
use std::{
    collections::{BTreeMap, HashMap},
    ffi::c_void,
    num::NonZeroI64,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, RwLock,
    },
};

const FPS_CONTROL_SUMMARY_LOG_INTERVAL: Duration = Duration::from_secs(30);
const CLIENT_ASYNC_OUTBOX_CAPACITY: usize = 256;
const CLIENT_VIDEO_FEEDBACK_LATEST_KEY_BASE: u64 = 1 << 32;
const CLIENT_CLOSE_SEND_TIMEOUT: Duration = Duration::from_secs(1);
const CLIENT_QUIC_CLOSE_ACK_TIMEOUT: Duration = Duration::from_millis(300);
const CLIENT_QUIC_CLOSE_FALLBACK_DRAIN: Duration = Duration::from_millis(50);
const MOVIE_VIDEO_QUEUE_MAX_FRAMES: usize = 8;
const CRITICAL_INPUT_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(2),
    Duration::from_millis(5),
    Duration::from_millis(10),
];

#[cfg(all(
    feature = "hwcodec",
    not(any(target_os = "android", target_os = "ios"))
))]
fn hwcodec_capability_generation() -> u64 {
    scrap::hwcodec::HwCodecConfig::capability_generation()
}

#[cfg(not(all(
    feature = "hwcodec",
    not(any(target_os = "android", target_os = "ios"))
)))]
fn hwcodec_capability_generation() -> u64 {
    0
}

struct ConnectionRenderLifetime<T: InvokeUiSession> {
    handler: T,
    round: u32,
}

impl<T: InvokeUiSession> Drop for ConnectionRenderLifetime<T> {
    fn drop(&mut self) {
        self.handler.end_connection_runtime(self.round);
    }
}

/// What the host is told about sound when the application goes off screen or comes back.
/// Off screen there is none. Back, it is the user's own setting again: sound that the user
/// has switched off stays off.
fn suspended_audio_option(suspended: bool, user_disabled: bool) -> BoolOption {
    if suspended || user_disabled {
        BoolOption::Yes
    } else {
        BoolOption::No
    }
}

fn client_outbound_message_kind(message: &Message) -> &'static str {
    if let Some(message::Union::Misc(misc)) = &message.union {
        if matches!(&misc.union, Some(misc::Union::VideoFeedback(_))) {
            return "Misc::VideoFeedback";
        }
        return "Misc";
    }
    "Message"
}

fn client_outbound_latest_key(message: &Message) -> Option<u64> {
    let Some(message::Union::Misc(misc)) = &message.union else {
        return None;
    };
    let Some(misc::Union::VideoFeedback(feedback)) = &misc.union else {
        return None;
    };
    Some(CLIENT_VIDEO_FEEDBACK_LATEST_KEY_BASE | u64::from(feedback.display as u32))
}

fn is_critical_client_input(message: &Message) -> bool {
    match message.union.as_ref() {
        Some(message::Union::KeyEvent(_))
        | Some(message::Union::KeyboardInput(_))
        | Some(message::Union::PointerDeviceEvent(_)) => true,
        Some(message::Union::MouseEvent(event)) => {
            let event_type = event.mask & MOUSE_TYPE_MASK;
            event_type != 0 && event_type != MOUSE_TYPE_MOVE_RELATIVE
        }
        _ => false,
    }
}

pub(super) fn is_would_block_error(error: &hbb_common::anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|error| error.kind() == std::io::ErrorKind::WouldBlock)
    })
}

fn should_wait_for_startup_keyframe(
    frame_id: u64,
    payload_stats: Option<(usize, usize, bool)>,
) -> bool {
    frame_id != 0 && payload_stats.is_some_and(|(_, _, has_keyframe)| !has_keyframe)
}

fn effective_movie_mode_for_viewer(
    profile: VideoProfile,
    host_supported: bool,
    full_transport: bool,
    resource_mode: ResourceMode,
) -> EffectiveMovieMode {
    if resource_mode != ResourceMode::Normal {
        // A resource ceiling intentionally projects Movie as standard: the
        // host is capped and the viewer must not report movie buffering or
        // pacing while it is active.
        EffectiveMovieMode::ResourceLimited
    } else {
        EffectiveMovieMode::for_viewer(profile, host_supported, full_transport)
    }
}

fn display_metadata_requires_decoder_reset(
    retained_metadata_echo: bool,
    previous: Option<(i32, i32)>,
    next: (i32, i32),
) -> bool {
    // A metadata echo for a retained stream does not own its decoder lifetime.
    // Preserve unsolicited/legacy reset behavior and actual resolution changes.
    !retained_metadata_echo || next.0 <= 0 || next.1 <= 0 || previous != Some(next)
}

#[derive(Debug)]
struct DisplayStartupState {
    activation_generation: u64,
    stream_id: u64,
    render_stream_id: Arc<AtomicU64>,
    first_frame_received: bool,
    received_frame_id: u64,
    resume_after: Option<(u64, u64)>,
    recovery: StartupRecovery,
}

impl DisplayStartupState {
    fn new(activation_generation: u64) -> Self {
        Self {
            activation_generation,
            stream_id: 0,
            render_stream_id: Arc::new(AtomicU64::new(0)),
            first_frame_received: false,
            received_frame_id: 0,
            resume_after: None,
            recovery: StartupRecovery::default(),
        }
    }

    fn begin_stream(&mut self, stream_id: u64, now: Instant) -> Result<bool, u64> {
        if self.stream_id == stream_id {
            return Ok(false);
        }
        if self.stream_id != 0 && (stream_id == 0 || stream_id < self.stream_id) {
            return Err(self.stream_id);
        }
        self.stream_id = stream_id;
        self.render_stream_id.store(stream_id, Ordering::Release);
        self.first_frame_received = false;
        self.received_frame_id = 0;
        self.recovery.new_stream(now);
        Ok(true)
    }

    fn reset_for_video_resume(&mut self) -> Option<(u64, u64)> {
        let previous = (self.stream_id, self.received_frame_id);
        if previous.0 != 0 && previous.1 != 0 {
            self.resume_after = Some(previous);
        }
        self.render_stream_id.store(0, Ordering::Release);
        self.stream_id = 0;
        self.first_frame_received = false;
        self.received_frame_id = 0;
        self.recovery = StartupRecovery::default();
        self.resume_after
    }
}

#[derive(Debug, PartialEq, Eq)]
enum DisplayStartupFrameAction {
    RejectUndesired,
    RejectRetiredFrame,
    RejectStaleStream {
        expected_stream_id: u64,
    },
    WaitForKeyframe,
    Accept {
        first_for_display: bool,
        stream_changed: bool,
        activation_generation: u64,
    },
}

#[derive(Default)]
struct DisplayStartupController {
    logical_session_generation: u64,
    aggregate_generation: u64,
    displays: BTreeMap<usize, DisplayStartupState>,
}

impl DisplayStartupController {
    fn reconcile(&mut self, intent: &DisplayMediaIntent) -> Vec<usize> {
        let mut retired = self
            .displays
            .iter()
            .filter_map(|(display, state)| {
                (!intent
                    .activation(*display)
                    .is_some_and(|activation| activation.generation == state.activation_generation))
                .then_some(*display)
            })
            .collect::<Vec<_>>();
        for display in &retired {
            if let Some(state) = self.displays.remove(display) {
                state.render_stream_id.store(0, Ordering::Release);
            }
        }
        for activation in &intent.displays {
            self.displays
                .entry(activation.display)
                .or_insert_with(|| DisplayStartupState::new(activation.generation));
        }
        retired.sort_unstable();
        self.logical_session_generation = intent.logical_session_generation;
        self.aggregate_generation = intent.aggregate_generation;
        retired
    }

    fn ensure_legacy_display(&mut self, display: usize) -> DisplayActivation {
        let state = self
            .displays
            .entry(display)
            .or_insert_with(|| DisplayStartupState::new(1));
        DisplayActivation {
            display,
            generation: state.activation_generation,
            view_count: 1,
        }
    }

    fn activation(&self, display: usize) -> Option<DisplayActivation> {
        self.displays.get(&display).map(|state| DisplayActivation {
            display,
            generation: state.activation_generation,
            view_count: 1,
        })
    }

    fn observe_frame(
        &mut self,
        display: usize,
        stream_id: u64,
        frame_id: u64,
        payload_stats: Option<(usize, usize, bool)>,
        now: Instant,
    ) -> DisplayStartupFrameAction {
        let Some(state) = self.displays.get_mut(&display) else {
            return DisplayStartupFrameAction::RejectUndesired;
        };
        if let Some((previous_stream, previous_frame)) = state.resume_after {
            if stream_id < previous_stream {
                return DisplayStartupFrameAction::RejectStaleStream {
                    expected_stream_id: previous_stream,
                };
            }
            if stream_id == previous_stream && frame_id != 0 && frame_id <= previous_frame {
                return DisplayStartupFrameAction::RejectRetiredFrame;
            }
        }
        let stream_changed = match state.begin_stream(stream_id, now) {
            Ok(changed) => changed,
            Err(expected_stream_id) => {
                return DisplayStartupFrameAction::RejectStaleStream { expected_stream_id };
            }
        };
        state.received_frame_id = state.received_frame_id.max(frame_id);
        let dropped_delta = !state.first_frame_received
            && should_wait_for_startup_keyframe(frame_id, payload_stats);
        state.recovery.received(
            payload_stats.is_some_and(|(_, _, keyframe)| keyframe),
            dropped_delta,
            now,
        );
        if dropped_delta {
            return DisplayStartupFrameAction::WaitForKeyframe;
        }
        let first_for_display = !state.first_frame_received;
        if first_for_display {
            state.first_frame_received = true;
        }
        state.resume_after = None;
        DisplayStartupFrameAction::Accept {
            first_for_display,
            stream_changed,
            activation_generation: state.activation_generation,
        }
    }

    fn tick(
        &mut self,
        expects_video: bool,
        is_connected: bool,
        scoped_supported: bool,
        now: Instant,
    ) -> Vec<(usize, StartupRecoveryAction)> {
        if !expects_video || !is_connected {
            return Vec::new();
        }
        self.displays
            .iter_mut()
            .filter_map(|(display, state)| {
                let action = state.recovery.next(
                    now,
                    state.stream_id != 0 && state.received_frame_id != 0,
                    scoped_supported,
                )?;
                Some((*display, action))
            })
            .collect()
    }

    fn reset_for_video_resume(&mut self) -> Vec<(usize, u64, u64)> {
        self.displays
            .iter_mut()
            .filter_map(|(display, state)| {
                state
                    .reset_for_video_resume()
                    .map(|(stream_id, received_frame_id)| (*display, stream_id, received_frame_id))
            })
            .collect()
    }
}

pub struct Remote<T: InvokeUiSession> {
    handler: Session<T>,
    audio_sender: MediaSender,
    receiver: mpsc::UnboundedReceiver<Data>,
    sender: mpsc::UnboundedSender<Data>,
    // Stop sending local audio to remote client.
    stop_voice_call_sender: Option<std::sync::mpsc::Sender<()>>,
    voice_call_request_timestamp: Option<NonZeroI64>,
    read_jobs: Vec<fs::TransferJob>,
    write_jobs: Vec<fs::TransferJob>,
    remove_jobs: HashMap<i32, RemoveJob>,
    timer: crate::RustDeskInterval,
    last_update_jobs_status: (Instant, HashMap<i32, u64>),
    is_connected: bool,
    connection_video_ready: bool,
    display_startup: DisplayStartupController,
    display_outbox: DisplayIntentOutbox,
    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    client_conn_id: i32, // used for file clipboard
    data_count: Arc<AtomicUsize>,
    video_format: CodecFormat,
    elevation_requested: bool,
    peer_info: ParsedPeerInfo,
    video_threads: HashMap<usize, VideoThread>,
    wayland_capture_paused: bool,
    chroma: Arc<RwLock<Option<Chroma>>>,
    last_record_state: bool,
    sent_close_reason: bool,
    last_fps_control_summary_log: Option<Instant>,
    connection_round: u32,
    last_hwcodec_generation: u64,
    last_sent_resource_mode: Option<ResourceMode>,
    /// None until the host reports which profile it applied to the shared stream.
    host_movie_full: Option<bool>,
    last_sent_video_suspended: Option<bool>,
    /// Whether the host was last told to stop the sound because the application is hidden.
    /// `None`: nothing was sent, the host has the user's own setting from the login.
    last_sent_audio_suspended: Option<bool>,
    resource_resume_pending: bool,
    last_supported_resource_mode: Option<ResourceMode>,
    // What the host reports about its cursor, waiting for the picture it belongs to.
    cursor_delay: client::CursorDelay,
}

#[derive(Default)]
struct ParsedPeerInfo {
    platform: String,
    is_installed: bool,
    idd_impl: String,
    support_view_camera: bool,
    support_terminal: bool,
    support_video_reference_refresh: bool,
    support_resource_mode: bool,
    display_set_starts_capture: bool,
}

fn session_permission_response_msgbox_type(approved: bool) -> &'static str {
    if approved {
        "custom-nocancel-success"
    } else {
        "custom-nocancel-error"
    }
}

impl ParsedPeerInfo {
    fn is_support_virtual_display(&self) -> bool {
        self.is_installed
            && self.platform == "Windows"
            && (self.idd_impl == "rustdesk_idd" || self.idd_impl == "amyuni_idd")
    }
}

impl<T: InvokeUiSession> Remote<T> {
    pub fn new(
        handler: Session<T>,
        receiver: mpsc::UnboundedReceiver<Data>,
        sender: mpsc::UnboundedSender<Data>,
    ) -> Self {
        Self {
            handler,
            audio_sender: crate::client::start_audio_thread(),
            receiver,
            sender,
            read_jobs: Vec::new(),
            write_jobs: Vec::new(),
            remove_jobs: Default::default(),
            timer: crate::rustdesk_interval(time::interval(SEC30)),
            last_update_jobs_status: (Instant::now(), Default::default()),
            is_connected: false,
            connection_video_ready: false,
            display_startup: DisplayStartupController::default(),
            display_outbox: DisplayIntentOutbox::default(),
            #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
            client_conn_id: 0,
            data_count: Arc::new(AtomicUsize::new(0)),
            video_format: CodecFormat::Unknown,
            stop_voice_call_sender: None,
            voice_call_request_timestamp: None,
            elevation_requested: false,
            peer_info: Default::default(),
            video_threads: Default::default(),
            wayland_capture_paused: false,
            chroma: Default::default(),
            last_record_state: false,
            sent_close_reason: false,
            last_fps_control_summary_log: None,
            connection_round: 0,
            last_hwcodec_generation: 0,
            last_sent_resource_mode: None,
            host_movie_full: None,
            last_sent_video_suspended: None,
            last_sent_audio_suspended: None,
            resource_resume_pending: false,
            last_supported_resource_mode: None,
            cursor_delay: Default::default(),
        }
    }

    async fn refresh_supported_decodings_if_changed(&mut self, peer: &mut Stream) {
        let generation = hwcodec_capability_generation();
        let resource_mode = self.handler.local_resource_mode();
        if self.last_hwcodec_generation == generation
            && self.last_supported_resource_mode == Some(resource_mode)
        {
            return;
        }
        let msg = self
            .handler
            .lc
            .read()
            .unwrap()
            .update_supported_decodings_for_resource_mode(resource_mode, false);
        match peer.send(&msg).await {
            Ok(()) => {
                self.last_hwcodec_generation = generation;
                self.last_supported_resource_mode = Some(resource_mode);
                self.handler.ui_handler.update_codec_capabilities();
            }
            Err(error) => {
                log::warn!("failed to refresh peer supported decodings: {error}");
            }
        }
    }

    fn resource_policy_snapshot(&self) -> (ResourceMode, ResourceMode, bool, bool) {
        let (local, remote, recording) = {
            let lc = self.handler.lc.read().unwrap();
            (
                lc.resource_mode(false),
                lc.resource_mode(true),
                lc.record_state && lc.record_permission,
            )
        };
        let resources = self.handler.viewer_resources.lock().unwrap();
        let suspended = resources.should_suspend(local, recording);
        let audio_suspended = resources.should_suspend_audio(recording);
        (local, remote, suspended, audio_suspended)
    }

    fn suspend_video_locally(&mut self) {
        for state in self.display_startup.displays.values() {
            state.render_stream_id.store(0, Ordering::Release);
        }
        // Dropping a VideoThread retires its decoder worker and its queue. The
        // display startup state remains so the desired intent can continue to
        // synchronize while video is suspended.
        self.video_threads.clear();
    }

    async fn resume_video_locally(&mut self, peer: &mut Stream) -> bool {
        self.video_threads.clear();
        let previous = self.display_startup.reset_for_video_resume();
        let mut previous_by_display = BTreeMap::new();
        for (display, stream_id, received_frame_id) in previous {
            previous_by_display.insert(display, (stream_id, received_frame_id));
        }
        let displays = self.display_startup.displays.keys().copied().collect::<Vec<_>>();
        let mut sent = true;
        for display in displays {
            let message = if self.peer_info.support_video_reference_refresh {
                previous_by_display
                    .get(&display)
                    .map(|(stream_id, received_frame_id)| {
                        let mut misc = Misc::new();
                        misc.set_video_reference_refresh(VideoReferenceRefresh {
                            display: i32::try_from(display).unwrap_or_default(),
                            stream_id: *stream_id,
                            received_frame_id: *received_frame_id,
                            strict_recovery: true,
                            ..Default::default()
                        });
                        let mut message = Message::new();
                        message.set_misc(misc);
                        message
                    })
                    .unwrap_or_else(|| self.startup_refresh_message(display))
            } else {
                self.startup_refresh_message(display)
            };
            if let Err(error) = peer.send_tagged("ResourcePolicyResume", &message).await {
                sent = false;
                log::warn!(
                    "video resume refresh pending: display={display}, error={error}"
                );
            }
        }
        sent
    }

    async fn sync_resource_policy_to_peer(&mut self, peer: &mut Stream) {
        let (local, requested, suspended, audio_suspended) = self.resource_policy_snapshot();
        let (previous_local_mode, previous_suspended) = {
            let mut resources = self.handler.viewer_resources.lock().unwrap();
            let previous = (
                resources.local_mode,
                resources.suspended,
            );
            resources.local_mode = local;
            resources.suspended = suspended;
            // Frames that are still on their way are not played.
            resources.audio_suspended = audio_suspended;
            previous
        };
        let local_mode_changed = previous_local_mode != local;
        let resume_video = !suspended && previous_suspended;
        if suspended && !previous_suspended {
            self.resource_resume_pending = false;
            self.suspend_video_locally();
        } else if !suspended
            && (resume_video || (local_mode_changed && self.connection_video_ready))
        {
            self.suspend_video_locally();
            self.resource_resume_pending = true;
        }

        if !self.is_connected
            || !self
                .handler
                .is_current_connection_attempt(self.connection_round)
        {
            return;
        }

        // The sound setting is sent only when the suspension changes: until then the host has
        // the user's own setting from the login, which this must not overwrite.
        let audio_changed = self.last_sent_audio_suspended.unwrap_or(false) != audio_suspended;
        let wire_changed = self.last_sent_resource_mode != Some(requested)
            || self.last_sent_video_suspended != Some(suspended)
            || audio_changed;
        if wire_changed {
            let mut option = OptionMessage::new();
            if self.last_sent_resource_mode != Some(requested) {
                requested.write_option(&mut option);
            }
            option.video_suspended = (if suspended {
                BoolOption::Yes
            } else {
                BoolOption::No
            })
            .into();
            if audio_changed {
                // The user's own setting, or a Text profile that runs without sound.
                let user_disabled = self.handler.lc.read().unwrap().audio_disabled();
                option.disable_audio =
                    suspended_audio_option(audio_suspended, user_disabled).into();
                log::info!(
                    "viewer sound suspended={audio_suspended}: the application is {}",
                    if audio_suspended { "hidden" } else { "back" }
                );
            }
            let mut misc = Misc::new();
            misc.set_option(option);
            let mut message = Message::new();
            message.set_misc(misc);
            match peer.send_tagged("ResourcePolicy", &message).await {
                Ok(()) => {
                    self.last_sent_resource_mode = Some(requested);
                    self.last_sent_video_suspended = Some(suspended);
                    self.last_sent_audio_suspended = Some(audio_suspended);
                }
                Err(error) => {
                    log::warn!(
                        "resource policy update pending: requested={}, suspended={}, host_support={}, error={error}",
                        requested.config_value(),
                        suspended,
                        self.peer_info.support_resource_mode
                    );
                }
            }
        }

        // The host must observe the unsuspended policy before it receives a
        // scoped refresh. Otherwise it may discard the refresh while its
        // encoder is still stopped.
        if self.resource_resume_pending
            && self.last_sent_resource_mode == Some(requested)
            && self.last_sent_video_suspended == Some(false)
        {
            self.resource_resume_pending = !self.resume_video_locally(peer).await;
        }

        if local_mode_changed
            && (self.handler.is_default() || self.handler.is_view_camera())
        {
            self.refresh_supported_decodings_if_changed(peer).await;
        }
    }

    fn reconcile_display_intent(&mut self, intent: &DisplayMediaIntent) {
        self.display_outbox.observe(self.connection_round, intent);
        if let Some(display) = intent
            .replacement_display
            .filter(|_| self.is_connected)
            .and_then(|display| i32::try_from(display).ok())
        {
            let config = self.handler.lc.read().unwrap();
            self.display_outbox.replace(
                self.connection_round,
                intent,
                display,
                config.get_custom_resolution(display).unwrap_or((0, 0)),
                super::display_control::replacement_refresh_required(
                    crate::common::is_support_multi_ui_session_num(config.version),
                    !cfg!(any(target_os = "android", target_os = "ios")),
                    self.peer_info.display_set_starts_capture,
                ),
            );
        }
        if (
            intent.logical_session_generation,
            intent.aggregate_generation,
        ) <= (
            self.display_startup.logical_session_generation,
            self.display_startup.aggregate_generation,
        ) {
            return;
        }
        let previous_generation = self.display_startup.aggregate_generation;
        let retired = self.display_startup.reconcile(intent);
        for display in &retired {
            self.video_threads.remove(display);
        }
        if previous_generation != intent.aggregate_generation || !retired.is_empty() {
            log::info!(
                "diag viewer display intent reconciled: logical_generation={}, connection_generation={}, aggregate_generation={}, previous_aggregate_generation={}, active={:?}, retired={retired:?}",
                intent.logical_session_generation,
                self.connection_round,
                intent.aggregate_generation,
                previous_generation,
                intent
                    .displays
                    .iter()
                    .map(|entry| (entry.display, entry.generation, entry.view_count))
                    .collect::<Vec<_>>()
            );
        }
    }

    fn startup_refresh_message(&self, display: usize) -> Message {
        if crate::common::is_support_multi_ui_session_num(self.handler.lc.read().unwrap().version) {
            client::LoginConfigHandler::refresh_display(display)
        } else {
            client::LoginConfigHandler::refresh()
        }
    }

    async fn recover_display_startup(&mut self, peer: &mut Stream, expects_video: bool) {
        if !expects_video
            || !self.is_connected
            || self.handler.video_suspended()
            || !self
                .handler
                .is_current_connection_attempt(self.connection_round)
        {
            return;
        }
        for (display, state) in self.display_startup.displays.iter_mut() {
            if let Some(thread) = self
                .video_threads
                .get(display)
                .filter(|thread| thread.stream_id == state.stream_id)
            {
                let feedback = thread.video_feedback.lock().unwrap();
                if (feedback.stream_id == state.stream_id && feedback.decoded_frame_id != 0)
                    || (state.stream_id == 0 && thread.frame_resolution.read().unwrap().is_some())
                {
                    state.recovery.decoded();
                }
            }
            self.handler.ui_handler.display_startup_state(
                RenderFrameContext {
                    connection_generation: self.connection_round,
                    screen_authority_generation: self
                        .handler
                        .ui_handler
                        .screen_authority_generation(),
                    display_activation_generation: state.activation_generation,
                    stream_id: state.stream_id,
                    frame_id: state.received_frame_id,
                },
                *display,
                state.recovery.is_failed(),
            );
        }
        let actions = self.display_startup.tick(
            true,
            true,
            self.peer_info.support_video_reference_refresh,
            Instant::now(),
        );
        for (display, action) in actions {
            if !self
                .handler
                .is_current_connection_attempt(self.connection_round)
            {
                break;
            }
            let Some(state) = self.display_startup.displays.get(&display) else {
                continue;
            };
            let context = RenderFrameContext {
                connection_generation: self.connection_round,
                screen_authority_generation: self.handler.ui_handler.screen_authority_generation(),
                display_activation_generation: state.activation_generation,
                stream_id: state.stream_id,
                frame_id: state.received_frame_id,
            };
            if action == StartupRecoveryAction::Failed {
                self.handler
                    .ui_handler
                    .display_startup_state(context, display, true);
                log::warn!("display startup recovery exhausted: connection={}, display={}, activation={}, stream={}", self.connection_round, display, state.activation_generation, state.stream_id);
                continue;
            }
            let message = if action == StartupRecoveryAction::Reference {
                let Ok(display) = i32::try_from(display) else {
                    continue;
                };
                let mut misc = Misc::new();
                misc.set_video_reference_refresh(VideoReferenceRefresh {
                    display,
                    stream_id: state.stream_id,
                    received_frame_id: state.received_frame_id,
                    dropped_frames: state.recovery.dropped_deltas,
                    strict_recovery: true,
                    ..Default::default()
                });
                let mut message = Message::new();
                message.set_misc(misc);
                message
            } else {
                self.startup_refresh_message(display)
            };
            if let Some(state) = self.display_startup.displays.get_mut(&display) {
                state.recovery.attempted(Instant::now());
            }
            match peer.send_tagged("DisplayStartupRecovery", &message).await {
                Ok(()) => {
                    if let Some(state) = self.display_startup.displays.get_mut(&display) { state.recovery.admitted(action, Instant::now()); }
                    log::info!("display startup recovery admitted: connection={}, display={}, activation={}, stream={}, action={action:?}", self.connection_round, display, context.display_activation_generation, context.stream_id);
                }
                Err(error) => log::warn!("display startup recovery pending: display={display}, action={action:?}, err={error}"),
            }
        }
    }

    async fn sync_display_intent_to_peer(&mut self, peer: &mut Stream) {
        let Some(intent) = self.handler.ui_handler.display_media_intent() else {
            if let Some(display) = self
                .handler
                .lc
                .read()
                .unwrap()
                .peer_info
                .as_ref()
                .and_then(|peer_info| usize::try_from(peer_info.current_display).ok())
            {
                self.display_startup.ensure_legacy_display(display);
            }
            return;
        };
        self.reconcile_display_intent(&intent);
        if !self.is_connected
            || !self
                .handler
                .is_current_connection_attempt(self.connection_round)
        {
            return;
        }
        let supports_set =
            crate::common::is_support_multi_ui_session_num(self.handler.lc.read().unwrap().version);
        // Bound work per wakeup, including the legacy replacement's optional
        // select/refresh. Re-read the owner between admission attempts.
        for _ in 0..3 {
            if !self
                .handler
                .is_current_connection_attempt(self.connection_round)
            {
                break;
            }
            if let Some(latest) = self.handler.ui_handler.display_media_intent() {
                self.reconcile_display_intent(&latest);
            }
            let Some(command) = self
                .display_outbox
                .pending(self.connection_round, supports_set)
            else {
                break;
            };
            match peer.send_tagged("DisplayIntent", &command.message()).await {
                Ok(()) => {
                    if let DisplayControlCommand::Refresh(display) = command {
                        if let Some(thread) = self.video_threads.get_mut(&(display as usize)) {
                            thread.begin_keyframe_wait();
                        }
                    }
                    self.display_outbox.admit(self.connection_round, &command);
                    log::info!(
                        "diag viewer display intent admitted: logical_generation={}, connection_generation={}, aggregate_generation={}, command={command:?}",
                        self.display_startup.logical_session_generation,
                        self.connection_round, self.display_startup.aggregate_generation,
                    );
                }
                Err(error) => {
                    if self.display_outbox.record_failure() {
                        log::warn!(
                            "diag viewer display intent pending: logical_generation={}, connection_generation={}, aggregate_generation={}, command={command:?}, err={error}",
                            self.display_startup.logical_session_generation,
                            self.connection_round, self.display_startup.aggregate_generation,
                        );
                    }
                    break;
                }
            }
        }
    }

    pub async fn io_loop(&mut self, key: &str, token: &str, round: u32) {
        self.connection_round = round;
        self.display_outbox = DisplayIntentOutbox::new(round);
        let _render_lifetime = ConnectionRenderLifetime {
            handler: self.handler.ui_handler.clone(),
            round,
        };
        if let Some(intent) = self.handler.ui_handler.display_media_intent() {
            self.reconcile_display_intent(&intent);
        }
        #[cfg(target_os = "windows")]
        let _file_clip_context_holder = {
            // `is_port_forward()` will not reach here, but we still check it for clarity.
            if self.handler.is_default() {
                // It is ok to call this function multiple times.
                ContextSend::enable(true);
                Some(crate::SimpleCallOnReturn {
                    b: true,
                    f: Box::new(|| {
                        // No need to call `enable(false)` for sciter version, because each client of sciter version is a new process.
                        // It's better to check if the peers are windows(support file copy&paste), but it's not necessary.
                        #[cfg(feature = "flutter")]
                        if !crate::flutter::sessions::has_sessions_running(ConnType::DEFAULT_CONN) {
                            ContextSend::enable(false);
                        };
                    }),
                })
            } else {
                None
            }
        };

        let mut last_recv_time = Instant::now();
        let mut received = false;
        let conn_type = if self.handler.is_file_transfer() {
            ConnType::FILE_TRANSFER
        } else if self.handler.is_view_camera() {
            ConnType::VIEW_CAMERA
        } else if self.handler.is_terminal() {
            ConnType::TERMINAL
        } else {
            ConnType::default()
        };
        let expects_video =
            conn_type == ConnType::DEFAULT_CONN || conn_type == ConnType::VIEW_CAMERA;
        let hwcodec_generation_before_start = hwcodec_capability_generation();

        match Client::start(
            &self.handler.get_id(),
            key,
            token,
            conn_type,
            self.handler.clone(),
        )
        .await
        {
            Ok(((mut peer, direct, pk, kcp, stream_type), (feedback, rendezvous_server))) => {
                self.last_hwcodec_generation = hwcodec_generation_before_start;
                let _direct_peer_session =
                    client::peer_online::track_direct_peer_session(&self.handler.get_id());
                if !self
                    .handler
                    .connection_round_state
                    .lock()
                    .unwrap()
                    .set_connected(round)
                {
                    return;
                }
                self.handler.mark_remote_activity();
                self.handler
                    .set_connection_type(peer.is_secured(), direct, stream_type); // flutter -> connection_ready
                self.handler.update_direct(Some(direct));
                let peer_id = self.handler.get_id();
                let diagnostic_context = {
                    let login = self.handler.lc.read().unwrap();
                    format!("viewer_peer={} session={}", peer_id, login.session_id)
                };
                peer =
                    peer.into_duplex_with_context(CLIENT_ASYNC_OUTBOX_CAPACITY, diagnostic_context);
                // Traffic statistics of this peer: sampled each second, written at the end.
                let mut traffic = crate::traffic_stats::SessionTraffic::new(peer_id, conn_type);
                if conn_type == ConnType::DEFAULT_CONN || conn_type == ConnType::VIEW_CAMERA {
                    self.handler
                        .set_fingerprint(crate::common::pk_to_fingerprint(pk.unwrap_or_default()));
                }

                // just build for now
                #[cfg(not(any(target_os = "windows", feature = "unix-file-copy-paste")))]
                let (_tx_holder, mut rx_clip_client) = mpsc::unbounded_channel::<i32>();

                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let (_tx_holder, rx) = mpsc::unbounded_channel();
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let mut rx_clip_client_holder = (Arc::new(TokioMutex::new(rx)), None);
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                {
                    if self.handler.is_default() {
                        (self.client_conn_id, rx_clip_client_holder.0) =
                            clipboard::get_rx_cliprdr_client(&self.handler.get_id());
                        log::debug!("get cliprdr client for conn_id {}", self.client_conn_id);
                        let client_conn_id = self.client_conn_id;
                        rx_clip_client_holder.1 = Some(crate::SimpleCallOnReturn {
                            b: true,
                            f: Box::new(move || {
                                clipboard::remove_channel_by_conn_id(client_conn_id);
                            }),
                        });
                    };
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                let mut rx_clip_client = rx_clip_client_holder.0.lock().await;

                let mut status_timer =
                    crate::rustdesk_interval(time::interval(Duration::new(1, 0)));
                let mut fps_instant = Instant::now();

                let _keep_it = client::hc_connection(feedback, rendezvous_server, token).await;

                loop {
                    tokio::select! {
                        res = peer.next() => {
                            if let Some(res) = res {
                                match res {
                                    Err(err) => {
                                        self.handler.ui_handler.end_connection_runtime(round);
                                        log::warn!(
                                            "diag client stream read error: id={}, is_connected={}, video_packet_seen={}, video_format={:?}, err={}",
                                            self.handler.get_id(),
                                            self.is_connected,
                                            self.connection_video_ready,
                                            self.video_format,
                                            err
                                        );
                                        self.handler.on_establish_connection_error(err.to_string());
                                        break;
                                    }
                                    Ok(ref bytes) => {
                                        last_recv_time = Instant::now();
                                        self.handler.mark_remote_activity();
                                        if !received {
                                            received = true;
                                            self.handler.update_received(true);
                                        }
                                        self.data_count.fetch_add(bytes.len(), Ordering::Relaxed);
                                        if !self.handle_msg_from_peer(bytes, &mut peer).await {
                                            log::info!(
                                                "diag client peer handler requested exit: id={}, is_connected={}, video_packet_seen={}, video_format={:?}",
                                                self.handler.get_id(),
                                                self.is_connected,
                                                self.connection_video_ready,
                                                self.video_format
                                            );
                                            break
                                        }
                                    }
                                }
                            } else {
                                self.handler.ui_handler.end_connection_runtime(round);
                                log::warn!(
                                    "diag client stream ended by peer: id={}, is_connected={}, video_packet_seen={}, video_format={:?}",
                                    self.handler.get_id(),
                                    self.is_connected,
                                    self.connection_video_ready,
                                    self.video_format
                                );
                                if self.handler.is_restarting_remote_device() {
                                    log::info!("Restart remote device");
                                    self.handler.msgbox("restarting", "Restarting remote device", "remote_restarting_tip", "");
                                } else {
                                    log::info!("Reset by the peer");
                                    self.handler.msgbox("error", "Connection Error", "Reset by the peer", "");
                                }
                                break;
                            }
                        }
                        d = self.receiver.recv() => {
                            if let Some(d) = d {
                                if !self.handle_msg_from_ui(d, &mut peer).await {
                                    break;
                                }
                            }
                        }
                        _msg = rx_clip_client.recv() => {
                            #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                            self.handle_local_clipboard_msg(&mut peer, _msg).await;
                        }
                        _ = Self::cursor_wake(self.cursor_delay.next_due()) => {
                            self.apply_due_cursor_events();
                        }
                        _ = self.timer.tick() => {
                            if last_recv_time.elapsed() >= SEC30 {
                                self.handler.ui_handler.end_connection_runtime(round);
                                log::warn!(
                                    "diag client receive timeout: id={}, is_connected={}, video_packet_seen={}, video_format={:?}, elapsed_ms={}",
                                    self.handler.get_id(),
                                    self.is_connected,
                                    self.connection_video_ready,
                                    self.video_format,
                                    last_recv_time.elapsed().as_millis()
                                );
                                self.handler.msgbox("error", "Connection Error", "Timeout", "");
                                break;
                            }
                            if !self.read_jobs.is_empty() {
                                if let Err(err) = fs::handle_read_jobs(&mut self.read_jobs, &mut peer).await {
                                    self.handler.msgbox("error", "Connection Error", &err.to_string(), "");
                                    break;
                                }
                                self.update_jobs_status();
                            } else {
                                self.timer = crate::rustdesk_interval(time::interval_at(Instant::now() + SEC30, SEC30));
                            }
                        }
                        _ = status_timer.tick() => {
                            traffic.sample(peer.traffic());
                            self.sync_resource_policy_to_peer(&mut peer).await;
                            self.sync_display_intent_to_peer(&mut peer).await;
                            if !self.handler.video_suspended() {
                                self.handler.ui_handler.tick_render_liveness();
                                self.recover_display_startup(&mut peer, expects_video).await;
                            }
                            if expects_video {
                                #[cfg(all(
                                    feature = "hwcodec",
                                    not(any(target_os = "android", target_os = "ios"))
                                ))]
                                if self.handler.local_resource_mode().hardware_allowed() {
                                    scrap::hwcodec::ensure_local_hwcodec_config();
                                }
                                self.refresh_supported_decodings_if_changed(&mut peer).await;
                            }

                            let elapsed = fps_instant.elapsed().as_millis();
                            if elapsed < 1000 {
                                continue;
                            }
                            fps_instant = Instant::now();
                            let mut speed = self.data_count.swap(0, Ordering::Relaxed);
                            speed = speed * 1000 / elapsed as usize;
                            let speed = format!("{:.2}kB/s", speed as f32 / 1024 as f32);

                            let fps = self.video_threads.iter().map(|(k, v)| {
                                // Correcting the inaccuracy of status_timer
                                (k.clone(), (*v.frame_count.read().unwrap() as i32) * 1000 / elapsed as i32)
                            }).collect::<HashMap<usize, i32>>();
                            let decode_fps = self
                                .video_threads
                                .iter()
                                .filter_map(|(display, thread)| {
                                    thread
                                        .decode_fps
                                        .read()
                                        .unwrap()
                                        .map(|decode_fps| (*display, decode_fps))
                                })
                                .collect::<HashMap<usize, usize>>();
                            let video_queue = self
                                .video_threads
                                .iter()
                                .map(|(display, thread)| {
                                    (*display, thread.video_queue.len())
                                })
                                .collect::<HashMap<usize, usize>>();
                            let frame_resolution = self
                                .video_threads
                                .iter()
                                .filter_map(|(display, thread)| {
                                    thread
                                        .frame_resolution
                                        .read()
                                        .unwrap()
                                        .map(|(w, h)| (*display, format!("{w}x{h}")))
                                })
                                .collect::<HashMap<usize, String>>();
                            let feedback_snapshots = self
                                .video_threads
                                .iter()
                                .map(|(display, thread)| {
                                    (*display, thread.video_feedback.lock().unwrap().snapshot())
                                })
                                .collect::<HashMap<usize, client::VideoFeedbackSnapshot>>();
                            let video_progress = feedback_snapshots
                                .iter()
                                .map(|(display, snapshot)| {
                                    (
                                        *display,
                                        format!(
                                            "{}/{}/{}",
                                            snapshot.received_frame_id,
                                            snapshot.decoded_frame_id,
                                            snapshot.render_submitted_frame_id
                                        ),
                                    )
                                })
                                .collect::<HashMap<usize, String>>();
                            let video_dropped = feedback_snapshots
                                .iter()
                                .map(|(display, snapshot)| (*display, snapshot.dropped_frames))
                                .collect::<HashMap<usize, u64>>();
                            let video_decode_time_us = feedback_snapshots
                                .iter()
                                .map(|(display, snapshot)| (*display, snapshot.decode_time_us))
                                .collect::<HashMap<usize, u32>>();
                            let video_render_submit_time_us = feedback_snapshots
                                .iter()
                                .map(|(display, snapshot)| {
                                    (*display, snapshot.render_submit_time_us)
                                })
                                .collect::<HashMap<usize, u32>>();
                            let video_feedback_queue = feedback_snapshots
                                .iter()
                                .map(|(display, snapshot)| {
                                    (*display, snapshot.queue_depth_frames)
                                })
                                .collect::<HashMap<usize, u32>>();
                            // Shown in the quality monitor. A desktop viewer knows the rate
                            // of its screen from the user interface; that value stays here and
                            // is not part of the feedback to the host.
                            let viewer_refresh_millihz = client::viewer_display_refresh_millihz();
                            let display_refresh_millihz = feedback_snapshots
                                .iter()
                                .map(|(display, snapshot)| {
                                    (
                                        *display,
                                        if snapshot.display_refresh_millihz > 0 {
                                            snapshot.display_refresh_millihz
                                        } else {
                                            viewer_refresh_millihz
                                        },
                                    )
                                })
                                .collect::<HashMap<usize, u32>>();
                            let decoder = self.video_thread_label(|thread| {
                                *thread.decoder_backend.read().unwrap()
                            });
                            let renderer = self
                                .video_thread_label(|thread| *thread.renderer.read().unwrap());
                            self.video_threads.iter().for_each(|(_, v)| {
                                *v.frame_count.write().unwrap() = 0;
                            });
                            if !self.handler.video_suspended() {
                                self.fps_control(direct, fps.clone());
                            }
                            let chroma = self.chroma.read().unwrap().clone();
                            let chroma = match chroma {
                                Some(Chroma::I444) => "4:4:4",
                                Some(Chroma::I420) => "4:2:0",
                                None => "-",
                            };
                            let chroma = Some(chroma.to_string());
                            let codec_format = if self.video_format == CodecFormat::Unknown {
                                None
                            } else {
                                Some(self.video_format.clone())
                            };
                            let lc = self.handler.lc.read().unwrap();
                            let fixed_fps = lc.image_quality == "custom"
                                && lc.get_option(config::keys::OPTION_CUSTOM_FPS_MODE) == "fixed";
                            let requested_video_profile = VideoProfile::from_config(
                                &lc.get_option(config::keys::OPTION_VIDEO_PROFILE),
                            );
                            let host_movie_supported = lc.supported_encoding.movie_mode;
                            let movie_target_fps = lc
                                .get_option(config::keys::OPTION_CUSTOM_FPS)
                                .parse::<i32>()
                                .ok()
                                .and_then(i32::checked_abs)
                                .map(|fps| fps as u32)
                                .unwrap_or(MOVIE_DEFAULT_TARGET_FPS)
                                .clamp(1, 120);
                            let last_auto_fps = lc.last_auto_fps;
                            drop(lc);
                            #[cfg(feature = "quic-transport")]
                            let quic_stats = peer.quic_stats();
                            #[cfg(feature = "quic-transport")]
                            let full_movie_transport = quic_stats.is_some_and(|stats| {
                                stats.application_protocol >= 4
                                    && stats.reliable_keyframes
                                    && stats.reliable_keyframe_barrier
                            });
                            #[cfg(not(feature = "quic-transport"))]
                            let full_movie_transport = false;
                            let effective_movie_mode = effective_movie_mode_for_viewer(
                                requested_video_profile,
                                host_movie_supported,
                                full_movie_transport,
                                self.handler.movie_resource_mode(),
                            );
                            let full_movie_mode = effective_movie_mode == EffectiveMovieMode::Full
                                && self.host_movie_full.unwrap_or(true);
                            let fps_mode = if full_movie_mode {
                                "movie"
                            } else if fixed_fps {
                                "fixed"
                            } else {
                                "adaptive"
                            }
                            .to_owned();
                            let auto_fps = if fixed_fps || full_movie_mode {
                                None
                            } else {
                                last_auto_fps
                            };
                            let movie_fallback_reason = match effective_movie_mode.fallback_reason()
                            {
                                "none" => None,
                                reason => Some(reason),
                            };
                            self.handler.update_quality_status(QualityStatus {
                                speed: Some(speed),
                                fps,
                                chroma,
                                codec_format,
                                connection_type: Some(stream_type.to_owned()),
                                #[cfg(feature = "quic-transport")]
                                transport_mtu: quic_stats.map(|stats| stats.current_mtu),
                                #[cfg(feature = "quic-transport")]
                                transport_rtt_ms: quic_stats
                                    .map(|stats| stats.rtt_us.saturating_add(500) / 1_000),
                                #[cfg(feature = "quic-transport")]
                                transport_lost_packets: quic_stats
                                    .map(|stats| stats.lost_packets),
                                #[cfg(feature = "quic-transport")]
                                datagram_payload: quic_stats
                                    .and_then(|stats| stats.max_datagram_size),
                                #[cfg(feature = "quic-transport")]
                                negotiated_datagram_payload: quic_stats
                                    .and_then(|stats| stats.negotiated_datagram_size),
                                #[cfg(feature = "quic-transport")]
                                quic_protocol: quic_stats.and_then(|stats| {
                                    (stats.application_protocol != 0)
                                        .then(|| format!("v{}", stats.application_protocol))
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_video_transport: quic_stats.map(|stats| {
                                    if stats.reliable_keyframe_barrier {
                                        "DATAGRAM + reliable KF barrier".to_owned()
                                    } else if stats.reliable_keyframes {
                                        "DATAGRAM + reliable KF".to_owned()
                                    } else {
                                        "DATAGRAM".to_owned()
                                    }
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_reassembly_drops: quic_stats
                                    .map(|stats| stats.video_reassembly_drops),
                                #[cfg(feature = "quic-transport")]
                                quic_reassembly_reasons: quic_stats.map(|stats| {
                                    format!(
                                        "{}/{}/{}/{}",
                                        stats.video_reassembly_expired,
                                        stats.video_reassembly_evicted,
                                        stats.video_reassembly_obsolete,
                                        stats.video_reassembly_pre_keyframe,
                                    )
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_reassembly_frame: quic_stats.map(|stats| {
                                    format!(
                                        "{}KB/{}f miss {}",
                                        stats.video_reassembly_last_frame_bytes / 1024,
                                        stats.video_reassembly_last_frame_fragments,
                                        stats.video_reassembly_missing_fragments,
                                    )
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_reassembly_timing: quic_stats.map(|stats| {
                                    format!(
                                        "{}/{}/{}ms",
                                        stats.video_reassembly_last_us / 1000,
                                        stats.video_reassembly_max_us / 1000,
                                        stats.video_reassembly_max_gap_us / 1000,
                                    )
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_keyframe_requests: quic_stats
                                    .map(|stats| stats.video_keyframe_requests),
                                #[cfg(feature = "quic-transport")]
                                quic_keyframe_barrier: quic_stats.and_then(|stats| {
                                    stats.reliable_keyframe_barrier.then(|| {
                                        format!(
                                            "{}/{}/{}/{}/{}",
                                            stats.video_keyframe_barrier_held,
                                            stats.video_keyframe_barrier_released,
                                            stats.video_keyframe_barrier_timeouts,
                                            stats.video_keyframe_barrier_overflows,
                                            stats.video_keyframe_barrier_gap_events,
                                        )
                                    })
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_receiver_recovery: quic_stats.map(|stats| {
                                    format!(
                                        "{}/{}/{}",
                                        stats.video_source_frame_gaps,
                                        stats.video_recovery_suppressed_frames,
                                        stats.video_keyframe_barrier_gap_skipped_frames,
                                    )
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_sender_recovery: quic_stats.map(|stats| {
                                    format!(
                                        "{}/{}",
                                        stats.video_sender_replacements,
                                        stats.video_sender_reference_resets
                                    )
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_sender_admission: quic_stats.and_then(|stats| {
                                    (stats.video_datagram_frames_sent > 0
                                        || stats.video_datagram_frames_rejected_active > 0)
                                        .then(|| {
                                            format!(
                                                "{}/{}",
                                                stats.video_datagram_frames_sent,
                                                stats.video_datagram_frames_rejected_active,
                                            )
                                        })
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_sender_frame: quic_stats.and_then(|stats| {
                                    (stats.video_datagram_frames_sent > 0
                                        || stats.video_datagram_frames_rejected_active > 0)
                                        .then(|| {
                                            format!(
                                                "{}KB/{}f peak {}KB/{}f",
                                                stats.video_datagram_frame_bytes / 1024,
                                                stats.video_datagram_frame_fragments,
                                                stats.video_datagram_frame_bytes_peak / 1024,
                                                stats.video_datagram_frame_fragments_peak,
                                            )
                                        })
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_sender_percentiles: quic_stats.and_then(|stats| {
                                    (stats.video_datagram_frame_bytes_p99 > 0
                                        || stats.video_datagram_required_bytes_p99 > 0)
                                        .then(|| {
                                            format!(
                                                "D {}/{}KB R {}/{}KB",
                                                stats.video_datagram_frame_bytes_p95 / 1024,
                                                stats.video_datagram_frame_bytes_p99 / 1024,
                                                stats.video_datagram_required_bytes_p95 / 1024,
                                                stats.video_datagram_required_bytes_p99 / 1024,
                                            )
                                        })
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_sender_space: quic_stats.and_then(|stats| {
                                    (stats.video_datagram_frames_sent > 0
                                        || stats.video_datagram_frames_rejected_active > 0)
                                        .then(|| {
                                            format!(
                                                "q {}/{}KB age {}ms free {}/{}KB",
                                                stats.datagram_send_buffer_queued / 1024,
                                                stats.video_datagram_queue_budget / 1024,
                                                stats.video_datagram_queue_delay_us / 1000,
                                                stats.datagram_send_buffer_space / 1024,
                                                stats.datagram_send_buffer_space_min / 1024,
                                            )
                                        })
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_disposable_drops: quic_stats.and_then(|stats| {
                                    (stats.audio_datagram_drops > 0
                                        || stats.mouse_datagram_drops > 0)
                                        .then(|| {
                                            format!(
                                                "{}/{}",
                                                stats.audio_datagram_drops,
                                                stats.mouse_datagram_drops,
                                            )
                                        })
                                }),
                                #[cfg(feature = "quic-transport")]
                                quic_video_queue_target_ms: quic_stats.map(|stats| {
                                    stats.video_datagram_queue_target_us / 1_000
                                }),
                                decoder,
                                renderer,
                                decode_fps,
                                video_queue,
                                frame_resolution,
                                video_threads: Some(self.video_threads.len()),
                                texture_render: Some(crate::ui_interface::use_texture_render()),
                                direct: Some(direct),
                                fps_mode: Some(fps_mode),
                                auto_fps,
                                video_progress,
                                video_dropped,
                                video_decode_time_us,
                                video_render_submit_time_us,
                                video_feedback_queue,
                                display_refresh_millihz,
                                // Once the host reports the stream's profile, local status
                                // ticks must not overwrite it with this viewer's preference.
                                requested_video_profile: self.host_movie_full.is_none()
                                    .then(|| requested_video_profile.config_value().to_owned()),
                                effective_video_profile: self.host_movie_full.is_none()
                                    .then(|| effective_movie_mode.profile_label().to_owned()),
                                movie_target_fps: (self.host_movie_full.is_none()
                                    && requested_video_profile == VideoProfile::Movie)
                                    .then_some(movie_target_fps),
                                movie_fallback_reason: movie_fallback_reason
                                    .filter(|_| self.host_movie_full.is_none())
                                    .map(str::to_owned),
                                // Only where a presentation clock really delays the
                                // frames; the profile alone does not.
                                movie_playout_delay_ms: (full_movie_mode
                                    && self.playout_clock_active())
                                .then_some(MOVIE_PLAYOUT_DELAY_MS),
                                ..Default::default()
                            });
                        }
                    }
                }
                traffic.finish(peer.traffic());
                self.handler.ui_handler.end_connection_runtime(round);
                log::debug!("Exit io_loop of id={}", self.handler.get_id());
                // Stop client audio server.
                if let Some(s) = self.stop_voice_call_sender.take() {
                    s.send(()).ok();
                }
                if kcp.is_some() {
                    // Send the close reason if it hasn't been sent yet, as KCP cannot detect the socket close event.
                    self.send_close_reason(&mut peer, "kcp").await;
                    // KCP does not send messages immediately, so wait to ensure the last message is sent.
                    // 1ms works in my test, but 30ms is more reliable.
                    tokio::time::sleep(Duration::from_millis(30)).await;
                }
            }
            Err(err) => {
                self.handler.ui_handler.end_connection_runtime(round);
                if self.handler.is_current_connection_attempt(round) {
                    self.handler.on_establish_connection_error(err.to_string());
                }
            }
        }
        // The outer attempt lifetime publishes Disconnected after cleanup.
        let _current_attempt = self.handler.is_current_connection_attempt(round);

        #[cfg(not(target_os = "ios"))]
        if self.handler.is_default() {
            #[cfg(feature = "flutter")]
            {
                Client::unregister_clipboard_channel(&self.handler.get_id(), self.connection_round);
                crate::flutter::update_text_clipboard_required();
                #[cfg(feature = "unix-file-copy-paste")]
                crate::flutter::update_file_clipboard_required();
                Client::try_stop_clipboard();
            }
            #[cfg(not(feature = "flutter"))]
            if _current_attempt {
                Client::try_stop_clipboard();
            }
        }

        #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
        if self.handler.is_default() && _current_attempt {
            crate::clipboard::try_empty_clipboard_files(ClipboardSide::Client, self.client_conn_id);
        }
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    async fn handle_local_clipboard_msg(
        &self,
        peer: &mut Stream,
        msg: Option<clipboard::ClipboardFile>,
    ) {
        match msg {
            Some(clip) => match clip {
                clipboard::ClipboardFile::NotifyCallback {
                    r#type,
                    title,
                    text,
                } => {
                    self.handler.msgbox(&r#type, &title, &text, "");
                }
                _ => {
                    let is_stopping_allowed = clip.is_stopping_allowed();
                    let server_file_transfer_enabled =
                        *self.handler.server_file_transfer_enabled.read().unwrap();
                    let file_transfer_enabled =
                        self.handler.lc.read().unwrap().enable_file_copy_paste.v;
                    let view_only = self.handler.lc.read().unwrap().view_only.v;
                    use crate::cliprdr_gate::{cliprdr_verdict, CliprdrVerdict};
                    let file_clipboard_on = !view_only
                        && self.is_connected
                        && server_file_transfer_enabled
                        && file_transfer_enabled;
                    let verdict = cliprdr_verdict(file_clipboard_on, is_stopping_allowed);
                    log::debug!(
                        "Process clipboard message from system, verdict: {:?}, is_stopping_allowed: {}, view_only: {}, server_file_transfer_enabled: {}, file_transfer_enabled: {}",
                        verdict, is_stopping_allowed, view_only, server_file_transfer_enabled, file_transfer_enabled
                    );
                    if verdict == CliprdrVerdict::Stop {
                        #[cfg(target_os = "windows")]
                        {
                            ContextSend::set_is_stopped();
                        }
                    } else if verdict == CliprdrVerdict::Drop {
                        // With the file clipboard off nothing leaves, an answer to a request
                        // included.
                    } else if !crate::cliprdr_gate::direction_check_passes(
                        &clip,
                        true,
                        crate::clipboard::is_local_to_remote_clipboard_allowed(
                            crate::clipboard::ClipboardSide::Client,
                        ),
                        crate::clipboard::is_remote_to_local_clipboard_allowed(
                            crate::clipboard::ClipboardSide::Client,
                        ),
                        "client",
                    ) {
                        // Refused by the clipboard direction policy (enforce mode).
                    } else {
                        #[cfg(target_os = "windows")]
                        if let Err(e) = ContextSend::make_sure_enabled() {
                            log::error!("failed to restart clipboard context: {}", e);
                            // to-do: Show msgbox with "Don't show again" option
                        };
                        log::debug!("Send system clipboard message to remote");
                        let msg = crate::clipboard_file::clip_2_msg(clip);
                        allow_err!(peer.send(&msg).await);
                    }
                }
            },
            None => {
                // unreachable!()
            }
        }
    }

    fn handle_job_status(&mut self, id: i32, file_num: i32, err: Option<String>) {
        if let Some(job) = self.remove_jobs.get_mut(&id) {
            if job.no_confirm {
                let file_num = (file_num + 1) as usize;
                if file_num < job.files.len() {
                    let path = format!("{}{}{}", job.path, job.sep, job.files[file_num].name);
                    self.sender
                        .send(Data::RemoveFile((id, path, file_num as i32, job.is_remote)))
                        .ok();
                    let elapsed = job.last_update_job_status.elapsed().as_millis() as i32;
                    if elapsed >= 1000 {
                        job.last_update_job_status = Instant::now();
                    } else {
                        return;
                    }
                } else {
                    self.remove_jobs.remove(&id);
                }
            }
        }
        if let Some(err) = err {
            self.handler.job_error(id, err, file_num);
        } else {
            self.handler.job_done(id, file_num);
        }
    }

    fn stop_voice_call(&mut self) {
        let voice_call_sender = std::mem::replace(&mut self.stop_voice_call_sender, None);
        if let Some(stopper) = voice_call_sender {
            let _ = stopper.send(());
        }
    }

    // Start a voice call recorder, records audio and send to remote
    fn start_voice_call(&mut self) -> Option<std::sync::mpsc::Sender<()>> {
        if self.handler.is_file_transfer()
            || self.handler.is_port_forward()
            || self.handler.is_terminal()
        {
            return None;
        }
        // iOS does not have this server.
        #[cfg(not(any(target_os = "ios")))]
        {
            // NOTE:
            // The client server and --server both use the same sound input device.
            // It's better to distinguish the server side and client side.
            // But it' not necessary for now, because it's not a common case.
            // And it is immediately known when the input device is changed.
            crate::audio_service::set_voice_call_input_device(get_default_sound_input(), false);
            // Create a channel to receive error or closed message
            let (tx, rx) = std::sync::mpsc::channel();
            let (tx_audio_data, mut rx_audio_data) =
                hbb_common::tokio::sync::mpsc::unbounded_channel();
            // Create a stand-alone inner, add subscribe to audio service
            let conn_id = CLIENT_SERVER.write().unwrap().get_new_id();
            let client_conn_inner = ConnInner::new(conn_id.clone(), Some(tx_audio_data), None);
            // now we subscribe
            CLIENT_SERVER.write().unwrap().subscribe(
                audio_service::NAME,
                client_conn_inner.clone(),
                true,
            );
            let tx_audio = self.sender.clone();
            std::thread::spawn(move || {
                loop {
                    // check if client is closed
                    match rx.try_recv() {
                        Ok(_) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                            log::debug!("Exit voice call audio service of client");
                            // unsubscribe
                            CLIENT_SERVER.write().unwrap().subscribe(
                                audio_service::NAME,
                                client_conn_inner,
                                false,
                            );
                            crate::audio_service::set_voice_call_input_device(None, true);
                            break;
                        }
                        _ => {}
                    }
                    match rx_audio_data.try_recv() {
                        Ok((_instant, msg)) => match &msg.union {
                            Some(message::Union::AudioFrame(frame)) => {
                                let mut msg = Message::new();
                                msg.set_audio_frame(frame.clone());
                                tx_audio.send(Data::Message(msg)).ok();
                            }
                            Some(message::Union::Misc(misc)) => {
                                let mut msg = Message::new();
                                msg.set_misc(misc.clone());
                                tx_audio.send(Data::Message(msg)).ok();
                            }
                            _ => {}
                        },
                        Err(err) => {
                            if err == TryRecvError::Empty {
                                // ignore
                            } else {
                                log::debug!("Failed to record local audio channel: {}", err);
                            }
                        }
                    }
                }
            });
            return Some(tx);
        }
        #[cfg(target_os = "ios")]
        {
            None
        }
    }

    async fn send_close_reason(&mut self, peer: &mut Stream, reason: &str) {
        if self.sent_close_reason {
            return;
        }
        let mut misc = Misc::new();
        misc.set_close_reason(reason.to_owned());
        let mut msg = Message::new();
        msg.set_misc(misc);
        match tokio::time::timeout(
            CLIENT_CLOSE_SEND_TIMEOUT,
            peer.send_tagged_and_wait("CloseReason", &msg),
        )
        .await
        {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                log::warn!("failed to send close reason: {error}");
            }
            Err(_) => {
                log::warn!(
                    "timed out waiting for close reason write after {}ms",
                    CLIENT_CLOSE_SEND_TIMEOUT.as_millis()
                );
            }
        }
        self.sent_close_reason = true;
    }

    async fn handle_msg_from_ui(&mut self, data: Data, peer: &mut Stream) -> bool {
        match data {
            Data::Close => {
                self.handler
                    .ui_handler
                    .end_connection_runtime(self.connection_round);
                log::info!(
                    "diag client io_loop received Data::Close: id={}, is_connected={}, video_packet_seen={}, video_format={:?}, video_threads={}, sent_close_reason={}",
                    self.handler.get_id(),
                    self.is_connected,
                    self.connection_video_ready,
                    self.video_format,
                    self.video_threads.len(),
                    self.sent_close_reason
                );
                self.send_close_reason(peer, "").await;
                #[cfg(feature = "quic-transport")]
                if peer.is_quic() {
                    if peer.wait_quic_closed(CLIENT_QUIC_CLOSE_ACK_TIMEOUT).await {
                        log::info!("diag client QUIC close acknowledged by peer");
                    } else {
                        log::warn!(
                            "diag client QUIC close acknowledgement timed out after {}ms; sending transport close",
                            CLIENT_QUIC_CLOSE_ACK_TIMEOUT.as_millis()
                        );
                        peer.begin_quic_teardown(b"client session closing");
                        tokio::time::sleep(CLIENT_QUIC_CLOSE_FALLBACK_DRAIN).await;
                    }
                }
                return false;
            }
            Data::Login((os_username, os_password, password, remember)) => {
                self.handler
                    .handle_login_from_ui(os_username, os_password, password, remember, peer)
                    .await;
            }
            #[cfg(all(target_os = "windows", not(feature = "flutter")))]
            Data::ToggleClipboardFile => {
                self.check_clipboard_file_context();
            }
            Data::Message(msg) => {
                // Legacy helpers (including software-rendered SwitchDisplay) may
                // still enqueue a per-view set. Flutter's aggregate owner wins.
                if matches!(msg.misc().union, Some(misc::Union::CaptureDisplays(_)))
                    && self.handler.ui_handler.display_media_intent().is_some()
                {
                    self.sync_display_intent_to_peer(peer).await;
                    return true;
                }
                match &msg.union {
                    Some(message::Union::Misc(misc)) => match misc.union {
                        Some(misc::Union::RefreshVideo(_)) => {
                            self.video_threads.iter().for_each(|(_, v)| {
                                v.begin_keyframe_wait();
                            });
                        }
                        Some(misc::Union::RefreshVideoDisplay(display)) => {
                            if let Some(v) = self.video_threads.get_mut(&(display as usize)) {
                                v.begin_keyframe_wait();
                            }
                        }
                        _ => {}
                    },
                    _ => {}
                }
                let kind = client_outbound_message_kind(&msg);
                let critical_input = is_critical_client_input(&msg);
                let mut retry_count = 0usize;
                let send_result = loop {
                    let result = if let Some(key) = client_outbound_latest_key(&msg) {
                        peer.send_latest(key, kind, &msg).await
                    } else {
                        peer.send_tagged(kind, &msg).await
                    };
                    if critical_input
                        && result.as_ref().is_err_and(is_would_block_error)
                        && retry_count < CRITICAL_INPUT_RETRY_DELAYS.len()
                    {
                        let delay = CRITICAL_INPUT_RETRY_DELAYS[retry_count];
                        retry_count += 1;
                        log::debug!(
                            "diag client critical input backpressure: id={}, kind={}, retry={}/{}, delay_ms={}",
                            self.handler.get_id(),
                            kind,
                            retry_count,
                            CRITICAL_INPUT_RETRY_DELAYS.len(),
                            delay.as_millis()
                        );
                        time::sleep(delay).await;
                        continue;
                    }
                    break result;
                };
                match send_result {
                    Ok(()) => {
                        if retry_count > 0 {
                            log::debug!(
                                "diag client critical input enqueue recovered: id={}, kind={}, retries={}",
                                self.handler.get_id(),
                                kind,
                                retry_count
                            );
                        }
                    }
                    Err(err) => {
                        log::warn!(
                            "diag client stream enqueue failed: id={}, kind={}, critical_input={}, retries={}, err={}",
                            self.handler.get_id(),
                            kind,
                            critical_input,
                            retry_count,
                            err
                        );
                    }
                }
            }
            Data::SendFiles((id, r#type, path, to, file_num, include_hidden, is_remote)) => {
                log::info!("send files, is remote {}", is_remote);
                let od = can_enable_overwrite_detection(self.handler.lc.read().unwrap().version);
                fs::reserve_job_id(id);
                if is_remote {
                    log::debug!("New job {}, write to {} from remote {}", id, to, path);
                    if r#type == fs::JobType::Generic {
                        // The interface builds this path from a name in the peer's listing.
                        if let Err(err) = fs::validate_local_destination(&to) {
                            log::warn!("transfer job {}: destination refused: {}", id, err);
                            self.handle_job_status(id, -1, Some(err.to_string()));
                            return true;
                        }
                    }
                    let to = match r#type {
                        fs::JobType::Generic => fs::DataSource::FilePath(PathBuf::from(&to)),
                        fs::JobType::Printer => {
                            fs::DataSource::MemoryCursor(std::io::Cursor::new(Vec::new()))
                        }
                    };
                    let mut job = fs::TransferJob::new_write(
                        id,
                        r#type,
                        path.clone(),
                        to,
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    );
                    if let Err(err) = job.claim_destination() {
                        log::warn!("transfer job {}: {}", id, err);
                        self.handle_job_status(id, -1, Some(err.to_string()));
                        return true;
                    }
                    self.write_jobs.push(job);
                    allow_err!(
                        peer.send(&fs::new_send(id, r#type, path, file_num, include_hidden))
                            .await
                    );
                } else {
                    // Listing the files reads the disk, so it runs off the async threads.
                    let remote = to.clone();
                    let source = fs::DataSource::FilePath(PathBuf::from(&path));
                    let job = hbb_common::tokio::task::spawn_blocking(move || {
                        fs::TransferJob::new_read(
                            id,
                            r#type,
                            remote,
                            source,
                            file_num,
                            include_hidden,
                            is_remote,
                            od,
                        )
                    })
                    .await
                    .unwrap_or_else(|err| Err(hbb_common::anyhow::anyhow!("walk failed: {}", err)));
                    match job {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(job) => {
                            log::debug!(
                                "New job {}, read {} to remote {}, {} files",
                                id,
                                path,
                                to,
                                job.files().len()
                            );
                            self.handler.update_folder_files(
                                job.id(),
                                job.files(),
                                path,
                                !is_remote,
                                true,
                            );
                            #[cfg(not(windows))]
                            let files = job.files().clone();
                            #[cfg(windows)]
                            let mut files = job.files().clone();
                            #[cfg(windows)]
                            if self.handler.peer_platform() != "Windows" {
                                // peer is not windows, need transform \ to /
                                fs::transform_windows_path(&mut files);
                            }
                            let total_size = job.total_size();
                            let request = fs::new_receive(id, to, file_num, files, total_size);
                            if let Some(err) = crate::file_message_limit::upload_list_error(
                                &request,
                                peer.file_message_limit(),
                            ) {
                                // Sending it would be refused, and the job would wait forever.
                                log::warn!("transfer job {}: {}", id, err);
                                self.handle_job_status(id, -1, Some(err));
                            } else {
                                self.read_jobs.push(job);
                                self.timer = crate::rustdesk_interval(time::interval(MILLI1));
                                allow_err!(peer.send(&request).await);
                            }
                        }
                    }
                }
            }
            Data::AddJob((id, r#type, path, to, file_num, include_hidden, is_remote)) => {
                let od = can_enable_overwrite_detection(self.handler.lc.read().unwrap().version);
                // A restored job keeps the id it had in an earlier run. New jobs must not
                // get the same one.
                fs::reserve_job_id(id);
                if is_remote {
                    log::debug!(
                        "new write waiting job {}, write to {} from remote {}",
                        id,
                        to,
                        path
                    );
                    if let Err(err) = fs::validate_local_destination(&to) {
                        log::warn!("transfer job {}: destination refused: {}", id, err);
                        self.handle_job_status(id, -1, Some(err.to_string()));
                        return true;
                    }
                    let mut job = fs::TransferJob::new_write(
                        id,
                        r#type,
                        path.clone(),
                        fs::DataSource::FilePath(PathBuf::from(&to)),
                        file_num,
                        include_hidden,
                        is_remote,
                        od,
                    );
                    job.is_last_job = true;
                    self.write_jobs.push(job);
                } else {
                    // Listing the files reads the disk, so it runs off the async threads.
                    let remote = to.clone();
                    let source = fs::DataSource::FilePath(PathBuf::from(&path));
                    let job = hbb_common::tokio::task::spawn_blocking(move || {
                        fs::TransferJob::new_read(
                            id,
                            r#type,
                            remote,
                            source,
                            file_num,
                            include_hidden,
                            is_remote,
                            od,
                        )
                    })
                    .await
                    .unwrap_or_else(|err| Err(hbb_common::anyhow::anyhow!("walk failed: {}", err)));
                    match job {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(mut job) => {
                            log::debug!(
                                "new read waiting job {}, read {} to remote {}, {} files",
                                id,
                                path,
                                to,
                                job.files().len()
                            );
                            self.handler.update_folder_files(
                                job.id(),
                                job.files(),
                                path,
                                !is_remote,
                                true,
                            );
                            job.is_last_job = true;
                            self.read_jobs.push(job);
                            self.timer = crate::rustdesk_interval(time::interval(MILLI1));
                        }
                    }
                }
            }
            Data::ResumeJob((id, is_remote)) => {
                if is_remote {
                    let busy = get_job(id, &mut self.write_jobs)
                        .and_then(|job| job.claim_destination().err());
                    if let Some(err) = busy {
                        // Another job is writing there now; this one stays in the list.
                        log::warn!("transfer job {}: {}", id, err);
                        self.handle_job_status(id, -1, Some(err.to_string()));
                    } else if let Some(job) = get_job(id, &mut self.write_jobs) {
                        job.is_last_job = false;
                        job.is_resume = true;
                        allow_err!(
                            peer.send(&fs::new_send(
                                id,
                                fs::JobType::Generic,
                                job.remote.clone(),
                                job.file_num,
                                job.show_hidden
                            ))
                            .await
                        );
                    }
                } else {
                    let mut oversize_resume = None;
                    if let Some(job) = get_job(id, &mut self.read_jobs) {
                        match &job.data_source {
                            fs::DataSource::FilePath(_p) => {
                                job.is_last_job = false;
                                job.is_resume = true;
                                job.set_finished_size_on_resume();
                                #[cfg(not(windows))]
                                let files = job.files().clone();
                                #[cfg(windows)]
                                let mut files = job.files().clone();
                                #[cfg(windows)]
                                if self.handler.peer_platform() != "Windows" {
                                    // peer is not windows, need transform \ to /
                                    fs::transform_windows_path(&mut files);
                                }
                                let request = fs::new_receive(
                                    id,
                                    job.remote.clone(),
                                    job.file_num,
                                    files,
                                    job.total_size(),
                                );
                                match crate::file_message_limit::upload_list_error(
                                    &request,
                                    peer.file_message_limit(),
                                ) {
                                    Some(err) => oversize_resume = Some(err),
                                    None => allow_err!(peer.send(&request).await),
                                }
                            }
                            fs::DataSource::MemoryCursor(_) => {
                                // unreachable!()
                                log::error!("Resume job with memory cursor");
                            }
                        }
                    }
                    if let Some(err) = oversize_resume {
                        // Sending it would be refused, and the job would wait forever.
                        log::warn!("transfer job {}: {}", id, err);
                        let _ = fs::remove_job(id, &mut self.read_jobs);
                        self.handle_job_status(id, -1, Some(err));
                    }
                }
            }
            Data::SetNoConfirm(id) => {
                if let Some(job) = self.remove_jobs.get_mut(&id) {
                    job.no_confirm = true;
                }
            }
            Data::ConfirmDeleteFiles((id, file_num)) => {
                if let Some(job) = self.remove_jobs.get_mut(&id) {
                    let i = file_num as usize;
                    if i < job.files.len() {
                        self.handler.ui_handler.confirm_delete_files(
                            id,
                            file_num,
                            job.files[i].name.clone(),
                        );
                    }
                }
            }
            Data::SetConfirmOverrideFile((id, file_num, need_override, remember, is_upload)) => {
                if is_upload {
                    if let Some(job) = fs::get_job(id, &mut self.read_jobs) {
                        if remember {
                            job.set_overwrite_strategy(Some(need_override));
                        }
                        job.confirm(&FileTransferSendConfirmRequest {
                            id,
                            file_num,
                            union: if need_override {
                                Some(file_transfer_send_confirm_request::Union::OffsetBlk(0))
                            } else {
                                Some(file_transfer_send_confirm_request::Union::Skip(true))
                            },
                            ..Default::default()
                        })
                        .await;
                    }
                } else {
                    if let Some(job) = fs::get_job(id, &mut self.write_jobs) {
                        if remember {
                            job.set_overwrite_strategy(Some(need_override));
                        }
                        let mut msg = Message::new();
                        let mut file_action = FileAction::new();
                        let req = FileTransferSendConfirmRequest {
                            id,
                            file_num,
                            union: if need_override {
                                Some(file_transfer_send_confirm_request::Union::OffsetBlk(0))
                            } else {
                                Some(file_transfer_send_confirm_request::Union::Skip(true))
                            },
                            ..Default::default()
                        };
                        job.confirm(&req).await;
                        file_action.set_send_confirm(req);
                        msg.set_file_action(file_action);
                        allow_err!(peer.send(&msg).await);
                    }
                }
            }
            Data::RemoveDirAll((id, path, is_remote, include_hidden)) => {
                let sep = self.handler.get_path_sep(is_remote);
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_all_files(ReadAllFiles {
                        id,
                        path: path.clone(),
                        include_hidden,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                    self.remove_jobs
                        .insert(id, RemoveJob::new(Vec::new(), path, sep, is_remote));
                } else {
                    // The walk reads the disk, so it runs off the async threads.
                    let walk_path = path.clone();
                    let walked = hbb_common::tokio::task::spawn_blocking(move || {
                        fs::get_recursive_files(&walk_path, include_hidden)
                    })
                    .await
                    .unwrap_or_else(|err| Err(hbb_common::anyhow::anyhow!("walk failed: {}", err)));
                    match walked {
                        Ok(entries) => {
                            self.handler.update_folder_files(
                                id,
                                &entries,
                                path.clone(),
                                !is_remote,
                                false,
                            );
                            self.remove_jobs
                                .insert(id, RemoveJob::new(entries, path, sep, is_remote));
                        }
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                    }
                }
            }
            Data::CancelJob(id) => {
                self.cancel_transfer_job(id, peer).await;
            }
            Data::RemoveDir((id, path)) => {
                let mut msg_out = Message::new();
                let mut file_action = FileAction::new();
                file_action.set_remove_dir(FileRemoveDir {
                    id,
                    path,
                    recursive: true,
                    ..Default::default()
                });
                msg_out.set_file_action(file_action);
                allow_err!(peer.send(&msg_out).await);
            }
            Data::RemoveFile((id, path, file_num, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_remove_file(FileRemoveFile {
                        id,
                        path,
                        file_num,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    match fs::remove_file(&path) {
                        Err(err) => {
                            self.handle_job_status(id, file_num, Some(err.to_string()));
                        }
                        Ok(()) => {
                            self.handle_job_status(id, file_num, None);
                        }
                    }
                }
            }
            Data::CreateDir((id, path, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_create(FileDirCreate {
                        id,
                        path,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    // The interface may build this path from what the peer reported.
                    match fs::validate_local_destination(&path).and_then(|_| fs::create_dir(&path))
                    {
                        Err(err) => {
                            self.handle_job_status(id, -1, Some(err.to_string()));
                        }
                        Ok(()) => {
                            self.handle_job_status(id, -1, None);
                        }
                    }
                }
            }
            Data::RenameFile((id, path, new_name, is_remote)) => {
                if is_remote {
                    let mut msg_out = Message::new();
                    let mut file_action = FileAction::new();
                    file_action.set_rename(FileRename {
                        id,
                        path,
                        new_name,
                        ..Default::default()
                    });
                    msg_out.set_file_action(file_action);
                    allow_err!(peer.send(&msg_out).await);
                } else {
                    let err = fs::rename_file(&path, &new_name)
                        .err()
                        .map(|e| e.to_string());
                    self.handle_job_status(id, -1, err);
                }
            }
            Data::ResourcePolicyChanged => {
                self.sync_resource_policy_to_peer(peer).await;
            }
            Data::RecordScreen(start) => {
                self.handler.lc.write().unwrap().record_state = start;
                if start {
                    // A hidden resource-mode viewer must resume before a
                    // recorder is created so recording never starts against a
                    // retired decoder worker.
                    self.sync_resource_policy_to_peer(peer).await;
                    self.update_record_state();
                } else {
                    self.update_record_state();
                    self.sync_resource_policy_to_peer(peer).await;
                }
            }
            Data::ElevateDirect => {
                let mut request = ElevationRequest::new();
                request.set_direct(true);
                let mut misc = Misc::new();
                misc.set_elevation_request(request);
                let mut msg = Message::new();
                msg.set_misc(misc);
                allow_err!(peer.send(&msg).await);
                self.elevation_requested = true;
            }
            Data::ElevateWithLogon(username, password) => {
                let mut request = ElevationRequest::new();
                request.set_logon(ElevationRequestWithLogon {
                    username,
                    password,
                    ..Default::default()
                });
                let mut misc = Misc::new();
                misc.set_elevation_request(request);
                let mut msg = Message::new();
                msg.set_misc(misc);
                allow_err!(peer.send(&msg).await);
                self.elevation_requested = true;
            }
            Data::NewVoiceCall => {
                let msg = new_voice_call_request(true);
                // Save the voice call request timestamp for the further validation.
                self.voice_call_request_timestamp = Some(
                    NonZeroI64::new(msg.voice_call_request().req_timestamp)
                        .unwrap_or(NonZeroI64::new(get_time()).unwrap()),
                );
                allow_err!(peer.send(&msg).await);
                self.handler.on_voice_call_waiting();
            }
            Data::CloseVoiceCall => {
                self.stop_voice_call();
                let msg = new_voice_call_request(false);
                self.handler
                    .on_voice_call_closed("Closed manually by the peer");
                allow_err!(peer.send(&msg).await);
            }
            Data::ResetDecoder(display) => match display {
                Some(display) => {
                    if let Some(v) = self.video_threads.get_mut(&display) {
                        v.video_sender.send(MediaData::Reset(None)).ok();
                    }
                }
                None => {
                    for (_, v) in self.video_threads.iter_mut() {
                        v.video_sender.send(MediaData::Reset(None)).ok();
                    }
                }
            },
            Data::DisplayIntent(_) => {
                // Events can arrive after a newer UI transaction. Read the owner,
                // never replay the event's stale snapshot onto the peer.
                self.sync_display_intent_to_peer(peer).await;
            }
            Data::TakeScreenshot((display, sid)) => {
                let mut msg = Message::new();
                msg.set_screenshot_request(ScreenshotRequest {
                    display,
                    sid,
                    ..Default::default()
                });
                allow_err!(peer.send(&msg).await);
            }
            _ => {}
        }
        true
    }

    #[inline]
    fn update_job_status(
        job: &fs::TransferJob,
        elapsed: i32,
        last_update_jobs_status: &mut (Instant, HashMap<i32, u64>),
        handler: &Session<T>,
    ) {
        if elapsed <= 0 {
            return;
        }
        let transferred = job.transferred();
        let last_transferred = {
            if let Some(v) = last_update_jobs_status.1.get(&job.id()) {
                v.to_owned()
            } else {
                0
            }
        };
        last_update_jobs_status.1.insert(job.id(), transferred);
        let speed = (transferred - last_transferred) as f64 / (elapsed as f64 / 1000.);
        let file_num = job.file_num() - 1;
        handler.job_progress(job.id(), file_num, speed, job.finished_size() as f64);
    }

    fn update_jobs_status(&mut self) {
        let elapsed = self.last_update_jobs_status.0.elapsed().as_millis() as i32;
        if elapsed >= 1000 {
            for job in self.read_jobs.iter() {
                Self::update_job_status(
                    job,
                    elapsed,
                    &mut self.last_update_jobs_status,
                    &self.handler,
                );
            }
            for job in self.write_jobs.iter() {
                Self::update_job_status(
                    job,
                    elapsed,
                    &mut self.last_update_jobs_status,
                    &mut self.handler,
                );
            }
            self.last_update_jobs_status.0 = Instant::now();
        }
    }

    async fn cancel_transfer_job(&mut self, id: i32, peer: &mut Stream) {
        let mut msg_out = Message::new();
        let mut file_action = FileAction::new();
        file_action.set_cancel(FileTransferCancel {
            id,
            ..Default::default()
        });
        msg_out.set_file_action(file_action);
        allow_err!(peer.send(&msg_out).await);
        if let Some(job) = fs::remove_job(id, &mut self.write_jobs) {
            job.remove_download_file();
        }
        let _ = fs::remove_job(id, &mut self.read_jobs);
        self.remove_jobs.remove(&id);
    }

    pub async fn sync_jobs_status_to_local(&mut self) -> bool {
        if !self.is_connected {
            return false;
        }
        let mut config: PeerConfig = self.handler.load_config();
        let mut transfer_metas = TransferSerde::default();
        for job in self.read_jobs.iter() {
            let json_str = serde_json::to_string(&job.gen_meta()).unwrap_or_default();
            transfer_metas.read_jobs.push(json_str);
        }
        for job in self.write_jobs.iter() {
            let json_str = serde_json::to_string(&job.gen_meta()).unwrap_or_default();
            transfer_metas.write_jobs.push(json_str);
        }
        log::info!("meta: {:?}", transfer_metas);
        if config.transfer != transfer_metas {
            config.transfer = transfer_metas;
            self.handler.save_config(config);
        }
        true
    }

    async fn send_toggle_virtual_display_msg(&self, peer: &mut Stream) {
        if !self.peer_info.is_support_virtual_display() {
            return;
        }
        // The lock is not held across the sends below.
        let displays = self
            .handler
            .lc
            .read()
            .unwrap()
            .get_option("virtual-display");
        for d in displays.split(',') {
            if let Ok(index) = d.parse::<i32>() {
                let mut misc = Misc::new();
                misc.set_toggle_virtual_display(ToggleVirtualDisplay {
                    display: index,
                    on: true,
                    ..Default::default()
                });
                let mut msg_out = Message::new();
                msg_out.set_misc(misc);
                allow_err!(peer.send(&msg_out).await);
            }
        }
    }

    async fn send_toggle_privacy_mode_msg(&self, peer: &mut Stream) {
        // Read what is needed and release the lock before sending.
        let (enabled, impl_key) = {
            let lc = self.handler.lc.read().unwrap();
            (
                lc.version >= hbb_common::get_version_number("1.2.4")
                    && lc.get_toggle_option("privacy-mode"),
                lc.get_option("privacy-mode-impl-key"),
            )
        };
        if enabled {
            if impl_key == crate::privacy_mode::PRIVACY_MODE_IMPL_WIN_VIRTUAL_DISPLAY
                && !self.peer_info.is_support_virtual_display()
            {
                return;
            }
            let mut misc = Misc::new();
            misc.set_toggle_privacy_mode(TogglePrivacyMode {
                impl_key,
                on: true,
                ..Default::default()
            });
            let mut msg_out = Message::new();
            msg_out.set_misc(misc);
            allow_err!(peer.send(&msg_out).await);
        }
    }

    fn contains_key_frame(vf: &VideoFrame) -> bool {
        use video_frame::Union::*;
        match &vf.union {
            Some(vf) => match vf {
                Vp8s(f) | Vp9s(f) | Av1s(f) | H264s(f) | H265s(f) => f.frames.iter().any(|e| e.key),
                _ => false,
            },
            None => false,
        }
    }

    // Currently, this function only considers decoding speed and queue length, not network delay.
    // The controlled end can consider auto fps as the maximum decoding fps.
    #[inline]
    /// Whether a presentation clock holds the picture of some display back.
    fn playout_clock_active(&self) -> bool {
        let resource_mode = self.handler.local_resource_mode();
        self.video_threads
            .keys()
            .any(|display| client::movie_playout_clock_active(*display, resource_mode))
    }

    /// What the host reports about its cursor is applied when the picture it belongs to is
    /// shown: at once, or after the playout delay where the Movie profile holds the picture
    /// back.
    fn cursor_event(&mut self, event: client::CursorEvent) {
        let full_movie_mode = self
            .video_threads
            .values()
            .any(|thread| thread.movie_mode.load(Ordering::Relaxed));
        let delay = if full_movie_mode && self.playout_clock_active() {
            Duration::from_millis(u64::from(MOVIE_PLAYOUT_DELAY_MS))
        } else {
            Duration::ZERO
        };
        if let Some(event) = self
            .cursor_delay
            .push(event, std::time::Instant::now(), delay)
        {
            self.apply_cursor_event(event);
        }
    }

    fn apply_cursor_event(&self, event: client::CursorEvent) {
        match event {
            client::CursorEvent::Data(cd) => self.handler.set_cursor_data(cd),
            client::CursorEvent::Id(id) => self.handler.set_cursor_id(id),
            client::CursorEvent::Position(cp) => self.handler.set_cursor_position(cp),
        }
    }

    fn apply_due_cursor_events(&mut self) {
        let now = std::time::Instant::now();
        while let Some(event) = self.cursor_delay.pop_due(now) {
            self.apply_cursor_event(event);
        }
    }

    /// Completes when the oldest waiting cursor event is due; never, when none waits.
    async fn cursor_wake(due: Option<std::time::Instant>) {
        match due {
            Some(due) => time::sleep_until(Instant::from_std(due)).await,
            None => std::future::pending::<()>().await,
        }
    }

    fn fps_control(&mut self, direct: bool, real_fps_map: HashMap<usize, i32>) {
        let now = Instant::now();
        let log_summary = self
            .last_fps_control_summary_log
            .map(|last| now.saturating_duration_since(last) >= FPS_CONTROL_SUMMARY_LOG_INTERVAL)
            .unwrap_or(true);
        if log_summary {
            self.last_fps_control_summary_log = Some(now);
        }

        self.video_threads.iter_mut().for_each(|(k, v)| {
            let real_fps = real_fps_map.get(k).cloned().unwrap_or_default();
            if real_fps == 0 {
                v.fps_control.inactive_counter += 1;
            } else {
                v.fps_control.inactive_counter = 0;
            }
        });
        let lc = self.handler.lc.read().unwrap();
        let custom_profile = lc.image_quality == "custom";
        let fixed_fps =
            custom_profile && lc.get_option(config::keys::OPTION_CUSTOM_FPS_MODE) == "fixed";
        let custom_fps = lc.custom_fps.clone();
        let last_auto_fps = lc.last_auto_fps;
        drop(lc);
        let full_movie_mode = self
            .video_threads
            .iter()
            .any(|(_, thread)| thread.movie_mode.load(Ordering::Relaxed));
        if full_movie_mode {
            if log_summary {
                let (decode_fps_by_display, queue_len_by_display, inactive_by_display) =
                    self.fps_control_snapshot();
                log::info!(
                    "diag fps control: id={}, mode=movie-controller, direct={}, codec={:?}, real_fps={:?}, decode_fps={:?}, queue_len={:?}, inactive={:?}",
                    self.handler.get_id(),
                    direct,
                    self.video_format,
                    real_fps_map,
                    decode_fps_by_display,
                    queue_len_by_display,
                    inactive_by_display
                );
            }
            return;
        }
        let custom_fps = custom_fps.lock().unwrap().clone();
        let mut custom_fps = if custom_profile {
            custom_fps.unwrap_or(30)
        } else {
            30
        };
        if custom_fps < 5 || custom_fps > 120 {
            custom_fps = 30;
        }
        let inactive_threshold = 15;
        let max_queue_len = self
            .video_threads
            .iter()
            .map(|v| v.1.video_queue.len())
            .max()
            .unwrap_or_default();
        let min_decode_fps = self
            .video_threads
            .iter()
            .filter(|v| v.1.fps_control.inactive_counter < inactive_threshold)
            .map(|v| *v.1.decode_fps.read().unwrap())
            .min()
            .flatten();
        let Some(min_decode_fps) = min_decode_fps else {
            if log_summary {
                let (decode_fps_by_display, queue_len_by_display, inactive_by_display) =
                    self.fps_control_snapshot();
                log::info!(
                    "diag fps control: id={}, mode={}, direct={}, codec={:?}, custom_fps={}, last_auto_fps={:?}, real_fps={:?}, decode_fps={:?}, queue_len={:?}, inactive={:?}, reason=no_active_decode_fps",
                    self.handler.get_id(),
                    if fixed_fps { "fixed" } else { "adaptive" },
                    direct,
                    self.video_format,
                    custom_fps,
                    last_auto_fps,
                    real_fps_map,
                    decode_fps_by_display,
                    queue_len_by_display,
                    inactive_by_display
                );
            }
            return;
        };
        if fixed_fps {
            if log_summary {
                let (decode_fps_by_display, queue_len_by_display, inactive_by_display) =
                    self.fps_control_snapshot();
                log::info!(
                    "diag fps control: id={}, mode=fixed, direct={}, codec={:?}, custom_fps={}, last_auto_fps={:?}, real_fps={:?}, decode_fps={:?}, min_decode_fps={}, max_queue_len={}, queue_len={:?}, inactive={:?}",
                    self.handler.get_id(),
                    direct,
                    self.video_format,
                    custom_fps,
                    last_auto_fps,
                    real_fps_map,
                    decode_fps_by_display,
                    min_decode_fps,
                    max_queue_len,
                    queue_len_by_display,
                    inactive_by_display
                );
            }
        } else {
            let mut limited_fps = if direct {
                min_decode_fps * 9 / 10 // 30 got 27
            } else {
                min_decode_fps * 4 / 5 // 30 got 24
            };
            if limited_fps > custom_fps {
                limited_fps = custom_fps;
            }
            let displays = self.video_threads.keys().cloned().collect::<Vec<_>>();
            let mut fps_trending = |display: usize| {
                let thread = self.video_threads.get_mut(&display)?;
                let ctl = &mut thread.fps_control;
                let len = thread.video_queue.len();
                let decode_fps = thread.decode_fps.read().unwrap().clone()?;
                let last_auto_fps = last_auto_fps.unwrap_or(custom_fps as _);
                if ctl.inactive_counter > inactive_threshold {
                    return None;
                }
                if len > 1 && last_auto_fps > limited_fps || len > std::cmp::max(1, decode_fps / 2)
                {
                    ctl.idle_counter = 0;
                    return Some(false);
                }
                if len <= 1 {
                    ctl.idle_counter += 1;
                    if ctl.idle_counter > 3 && last_auto_fps + 3 <= limited_fps {
                        return Some(true);
                    }
                }
                if len > 1 {
                    ctl.idle_counter = 0;
                }
                None
            };
            let trendings: Vec<_> = displays.iter().map(|k| fps_trending(*k)).collect();
            let should_decrease = trendings.iter().any(|v| *v == Some(false));
            let should_increase = !should_decrease && trendings.iter().any(|v| *v == Some(true));
            // limited_fps to ensure decoding is faster than encoding
            let mut auto_fps = limited_fps;
            if should_decrease && limited_fps < max_queue_len {
                auto_fps = limited_fps / 2;
            }
            if auto_fps < 1 {
                auto_fps = 1;
            }
            let should_send_auto_fps =
                (last_auto_fps.is_none() || should_decrease || should_increase)
                    && Some(auto_fps) != last_auto_fps;
            if log_summary || should_send_auto_fps {
                let (decode_fps_by_display, queue_len_by_display, inactive_by_display) =
                    self.fps_control_snapshot();
                if log_summary {
                    log::info!(
                        "diag fps control: id={}, mode=adaptive, direct={}, codec={:?}, custom_fps={}, last_auto_fps={:?}, real_fps={:?}, decode_fps={:?}, min_decode_fps={}, limited_fps={}, max_queue_len={}, queue_len={:?}, inactive={:?}, trendings={:?}, decrease={}, increase={}",
                        self.handler.get_id(),
                        direct,
                        self.video_format,
                        custom_fps,
                        last_auto_fps,
                        real_fps_map,
                        decode_fps_by_display,
                        min_decode_fps,
                        limited_fps,
                        max_queue_len,
                        queue_len_by_display,
                        inactive_by_display,
                        trendings,
                        should_decrease,
                        should_increase
                    );
                }
                if should_send_auto_fps {
                    let mut misc = Misc::new();
                    misc.set_option(OptionMessage {
                        custom_fps: auto_fps as _,
                        ..Default::default()
                    });
                    let mut msg = Message::new();
                    msg.set_misc(misc);
                    self.sender.send(Data::Message(msg)).ok();
                    log::info!(
                        "diag fps control set_auto_fps: id={}, auto_fps={}, previous_auto_fps={:?}, direct={}, codec={:?}, custom_fps={}, min_decode_fps={}, limited_fps={}, max_queue_len={}, real_fps={:?}, decode_fps={:?}, queue_len={:?}, inactive={:?}, trendings={:?}, decrease={}, increase={}",
                        self.handler.get_id(),
                        auto_fps,
                        last_auto_fps,
                        direct,
                        self.video_format,
                        custom_fps,
                        min_decode_fps,
                        limited_fps,
                        max_queue_len,
                        real_fps_map,
                        decode_fps_by_display,
                        queue_len_by_display,
                        inactive_by_display,
                        trendings,
                        should_decrease,
                        should_increase
                    );
                    self.handler.lc.write().unwrap().last_auto_fps = Some(auto_fps);
                }
            }
        }
        // send refresh
        for (display, thread) in self.video_threads.iter_mut() {
            let ctl = &mut thread.fps_control;
            let video_queue = &thread.video_queue;
            let tolerable = std::cmp::min(min_decode_fps, video_queue.capacity() / 2);
            if ctl.refresh_times < 20 // enough
                    && (video_queue.len() > tolerable
                            && (ctl.refresh_times == 0 || ctl.last_refresh_instant.map(|t|t.elapsed().as_secs() > 10).unwrap_or(false)))
            {
                // Refresh causes client set_display, left frames cause flickering.
                self.handler.refresh_video(*display as _);
                log::info!("Refresh display {} to reduce delay", display);
                ctl.refresh_times += 1;
                ctl.last_refresh_instant = Some(Instant::now());
            }
        }
    }

    fn fps_control_snapshot(
        &self,
    ) -> (
        Vec<(usize, usize)>,
        Vec<(usize, usize)>,
        Vec<(usize, usize)>,
    ) {
        let decode_fps_by_display = self
            .video_threads
            .iter()
            .filter_map(|(display, thread)| {
                thread
                    .decode_fps
                    .read()
                    .unwrap()
                    .map(|decode_fps| (*display, decode_fps))
            })
            .collect::<Vec<_>>();
        let queue_len_by_display = self
            .video_threads
            .iter()
            .map(|(display, thread)| (*display, thread.video_queue.len()))
            .collect::<Vec<_>>();
        let inactive_by_display = self
            .video_threads
            .iter()
            .map(|(display, thread)| (*display, thread.fps_control.inactive_counter))
            .collect::<Vec<_>>();
        (
            decode_fps_by_display,
            queue_len_by_display,
            inactive_by_display,
        )
    }

    fn video_thread_label<F>(&self, mut get: F) -> Option<String>
    where
        F: FnMut(&VideoThread) -> Option<&'static str>,
    {
        let mut labels = self
            .video_threads
            .iter()
            .filter_map(|(display, thread)| get(thread).map(|label| (*display, label)))
            .collect::<Vec<_>>();
        labels.sort_by_key(|(display, _)| *display);
        match labels.len() {
            0 => None,
            1 => Some(labels[0].1.to_owned()),
            _ => Some(
                labels
                    .iter()
                    .map(|(display, label)| format!("{display}:{label}"))
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
        }
    }

    fn check_view_camera_support(&self, peer_version: &str, peer_platform: &str) -> bool {
        if self.peer_info.support_view_camera {
            return true;
        }
        if hbb_common::get_version_number(&peer_version) < hbb_common::get_version_number("1.3.9")
            && (peer_platform == "Windows" || peer_platform == "Linux")
        {
            self.handler.msgbox(
                "error",
                "Download new version",
                "upgrade_remote_rustdesk_client_to_{1.3.9}_tip",
                "",
            );
        } else {
            self.handler.on_error("view_camera_unsupported_tip");
        }
        return false;
    }

    fn check_terminal_support(&self, peer_version: &str) -> bool {
        if self.peer_info.support_terminal {
            return true;
        }
        if hbb_common::get_version_number(&peer_version) < hbb_common::get_version_number("1.4.1") {
            self.handler.msgbox(
                "error",
                "Remote terminal not supported",
                "Remote terminal is not supported by the remote side. Please upgrade to version 1.4.1 or higher.",
                "",
            );
        } else {
            self.handler
                .on_error("Remote terminal is not supported by the remote side");
        }
        return false;
    }

    async fn handle_msg_from_peer(&mut self, data: &[u8], peer: &mut Stream) -> bool {
        if let Ok(msg_in) = Message::parse_from_bytes(&data) {
            match msg_in.union {
                Some(message::Union::VideoFrame(vf)) => {
                    let (effective_resource_mode, video_suspended) =
                        self.handler.movie_resource_runtime();
                    if video_suspended {
                        // Video suspension is connection-scoped. Drop only
                        // the media payload; control, permission, and ACK
                        // messages continue through this dispatcher.
                        return true;
                    }
                    let Ok(display) = usize::try_from(vf.display) else {
                        log::warn!("ignored video frame with negative display {}", vf.display);
                        return true;
                    };
                    if let Some(intent) = self.handler.ui_handler.display_media_intent() {
                        if intent.aggregate_generation != self.display_startup.aggregate_generation
                        {
                            self.reconcile_display_intent(&intent);
                        }
                        if intent.activation(display).is_none() {
                            log::debug!(
                                "diag viewer ignored undesired legacy media: connection_generation={}, aggregate_generation={}, display={}, stream_id={}, frame_id={}",
                                self.connection_round,
                                intent.aggregate_generation,
                                display,
                                vf.stream_id,
                                vf.frame_id
                            );
                            return true;
                        }
                    } else {
                        self.display_startup.ensure_legacy_display(display);
                    }

                    let payload_stats = scrap::codec::video_frame_payload_stats(&vf);
                    let (payload_bytes, frame_count, has_keyframe) =
                        payload_stats.unwrap_or((0, 0, false));
                    let startup_action = self.display_startup.observe_frame(
                        display,
                        vf.stream_id,
                        vf.frame_id,
                        payload_stats,
                        Instant::now(),
                    );
                    let (first_for_display, stream_changed, activation_generation) =
                        match startup_action {
                            DisplayStartupFrameAction::RejectUndesired
                            | DisplayStartupFrameAction::RejectRetiredFrame => return true,
                            DisplayStartupFrameAction::RejectStaleStream { expected_stream_id } => {
                                log::debug!(
                                    "diag viewer ignored stale media stream: connection_generation={}, aggregate_generation={}, display={}, activation_generation={}, expected_stream_id={}, stale_stream_id={}, frame_id={}",
                                    self.connection_round,
                                    self.display_startup.aggregate_generation,
                                    display,
                                    self.display_startup
                                        .activation(display)
                                        .map(|activation| activation.generation)
                                        .unwrap_or_default(),
                                    expected_stream_id,
                                    vf.stream_id,
                                    vf.frame_id
                                );
                                return true;
                            }
                            DisplayStartupFrameAction::WaitForKeyframe => {
                                self.recover_display_startup(peer, true).await;
                                return true;
                            }
                            DisplayStartupFrameAction::Accept {
                                first_for_display,
                                stream_changed,
                                activation_generation,
                            } => (first_for_display, stream_changed, activation_generation),
                        };
                    if first_for_display && has_keyframe && self.wayland_capture_paused {
                        self.wayland_capture_paused = false;
                        self.handler
                            .cancel_msgbox(client::WAYLAND_CAPTURE_PAUSED_TYPE);
                    }
                    if first_for_display {
                        log::info!(
                            "diag first video frame received for display activation: connection_generation={}, aggregate_generation={}, display={}, activation_generation={}, stream_id={}, frame_id={}, stream_changed={}, capture_ms={}, format={:?}, payload_bytes={}, frame_count={}, keyframe={}",
                            self.connection_round,
                            self.display_startup.aggregate_generation,
                            display,
                            activation_generation,
                            vf.stream_id,
                            vf.frame_id,
                            stream_changed,
                            vf.capture_time_ms,
                            CodecFormat::from(&vf),
                            payload_bytes,
                            frame_count,
                            has_keyframe
                        );
                    }
                    if !self.connection_video_ready {
                        self.connection_video_ready = true;
                        self.handler.close_success();
                        self.handler.adapt_size();
                        self.send_toggle_virtual_display_msg(peer).await;
                        self.send_toggle_privacy_mode_msg(peer).await;
                    }
                    self.video_format = CodecFormat::from(&vf);

                    if self.video_threads.get(&display).is_some_and(|thread| {
                        thread.activation_generation != activation_generation
                            || thread.stream_id != vf.stream_id
                    }) {
                        self.video_threads.remove(&display);
                    }
                    if !self.video_threads.contains_key(&display) {
                        let Some(render_stream_id) = self
                            .display_startup
                            .displays
                            .get(&display)
                            .map(|state| state.render_stream_id.clone())
                        else {
                            return true;
                        };
                        self.new_video_thread(
                            display,
                            activation_generation,
                            vf.stream_id,
                            render_stream_id,
                        );
                    }
                    let Some(thread) = self.video_threads.get_mut(&display) else {
                        return true;
                    };
                    let (requested_video_profile, host_movie_supported) = {
                        let lc = self.handler.lc.read().unwrap();
                        (
                            VideoProfile::from_config(
                                &lc.get_option(config::keys::OPTION_VIDEO_PROFILE),
                            ),
                            lc.supported_encoding.movie_mode,
                        )
                    };
                    #[cfg(feature = "quic-transport")]
                    let full_movie_transport = peer.quic_stats().is_some_and(|stats| {
                        stats.application_protocol >= 4
                            && stats.reliable_keyframes
                            && stats.reliable_keyframe_barrier
                    });
                    #[cfg(not(feature = "quic-transport"))]
                    let full_movie_transport = false;
                    let movie_mode = effective_movie_mode_for_viewer(
                        requested_video_profile,
                        host_movie_supported,
                        full_movie_transport,
                        effective_resource_mode,
                    ) == EffectiveMovieMode::Full && self.host_movie_full.unwrap_or(true);
                    thread.movie_mode.store(movie_mode, Ordering::Relaxed);
                    #[cfg(all(target_os = "android", feature = "mediacodec"))]
                    scrap::mediacodec::set_movie_presentation_mode(display, movie_mode);
                    let (new_feedback_stream, previous_received_frame_id) = {
                        let mut feedback = thread.video_feedback.lock().unwrap();
                        let previous_received_frame_id = feedback.snapshot().received_frame_id;
                        (feedback.record_received(&vf), previous_received_frame_id)
                    };
                    if new_feedback_stream {
                        thread
                            .newest_capture_time_ms
                            .store(vf.capture_time_ms, Ordering::Relaxed);
                    } else if vf.frame_id > previous_received_frame_id {
                        let previous_capture_time_ms =
                            thread.newest_capture_time_ms.load(Ordering::Relaxed);
                        let source_clock_regressed = client::movie_source_clock_regressed(
                            previous_received_frame_id,
                            &vf,
                            previous_capture_time_ms,
                        );
                        if source_clock_regressed && movie_mode {
                            thread
                                .newest_capture_time_ms
                                .store(vf.capture_time_ms, Ordering::Relaxed);
                            thread.begin_keyframe_wait();
                            if client::movie_video_refresh_due(
                                &thread.movie_queue_refresh,
                                std::time::Instant::now(),
                            ) {
                                self.handler.refresh_video(display as _);
                            }
                            log::warn!(
                                "Movie source clock regressed; requesting full stream refresh: display={}, stream_id={}, frame_id={}, previous_capture_ms={}, current_capture_ms={}",
                                display,
                                vf.stream_id,
                                vf.frame_id,
                                previous_capture_time_ms,
                                vf.capture_time_ms
                            );
                        } else {
                            thread
                                .newest_capture_time_ms
                                .fetch_max(vf.capture_time_ms, Ordering::Relaxed);
                        }
                    }
                    // Keyframes and deltas wait in one queue, in the order they arrived; the
                    // message to the decoder thread only says that there is something.
                    let keyframe = Self::contains_key_frame(&vf);
                    let limit = if movie_mode {
                        MOVIE_VIDEO_QUEUE_MAX_FRAMES
                    } else {
                        usize::MAX
                    };
                    let dropped_frames = thread.video_queue.push(vf, keyframe, limit);
                    thread.video_sender.send(MediaData::VideoQueue).ok();
                    if dropped_frames > 0 {
                        // The frames behind the removed ones reference them (the queue marks
                        // the place); decode again only from the requested keyframe.
                        thread.begin_keyframe_wait();
                        if movie_mode {
                            if !client::recover_movie_queue_drops(
                                &self.handler,
                                &thread.video_feedback,
                                &thread.movie_queue_refresh,
                                display,
                                dropped_frames,
                                "arrival-overflow",
                            ) {
                                self.handler.refresh_video(display as _);
                            }
                        } else {
                            thread
                                .video_feedback
                                .lock()
                                .unwrap()
                                .record_drops(dropped_frames);
                            // One request for an overflow, not one for every removed frame.
                            if client::movie_video_refresh_due(
                                &thread.movie_queue_refresh,
                                std::time::Instant::now(),
                            ) {
                                self.handler.refresh_video(display as _);
                            }
                        }
                    }
                    thread
                        .video_feedback
                        .lock()
                        .unwrap()
                        .record_queue_depth(thread.video_queue.len());
                    client::send_video_feedback(
                        &self.handler,
                        &thread.video_feedback,
                        new_feedback_stream,
                    );
                }
                Some(message::Union::Hash(hash)) => {
                    self.handler
                        .handle_hash(&self.handler.password.clone(), hash, peer)
                        .await;
                }
                Some(message::Union::LoginResponse(lr)) => match lr.union {
                    Some(login_response::Union::Error(err)) => {
                        if err == client::REQUIRE_2FA {
                            self.handler.lc.write().unwrap().enable_trusted_devices =
                                lr.enable_trusted_devices;
                        }
                        if !self.handler.handle_login_error(&err) {
                            return false;
                        }
                    }
                    Some(login_response::Union::PeerInfo(pi)) => {
                        let peer_version = pi.version.clone();
                        let peer_platform = pi.platform.clone();
                        self.set_peer_info(&pi);
                        if self.handler.is_view_camera() {
                            if !self.check_view_camera_support(&peer_version, &peer_platform) {
                                self.handler.lc.write().unwrap().handle_peer_info(&pi);
                                return false;
                            }
                        }
                        if self.handler.is_terminal() {
                            if !self.check_terminal_support(&peer_version) {
                                self.handler.lc.write().unwrap().handle_peer_info(&pi);
                                return false;
                            }
                        }
                        self.handler.handle_peer_info(pi);
                        self.handler
                            .ui_handler
                            .authorize_connection_runtime(self.connection_round);
                        #[cfg(all(target_os = "windows", not(feature = "flutter")))]
                        self.check_clipboard_file_context();
                        if self.handler.is_default() {
                            #[cfg(feature = "flutter")]
                            #[cfg(not(target_os = "ios"))]
                            {
                                let text = self.handler.is_text_clipboard_required();
                                #[cfg(any(
                                    target_os = "windows",
                                    feature = "unix-file-copy-paste"
                                ))]
                                let file = self.handler.is_file_clipboard_required();
                                #[cfg(not(any(
                                    target_os = "windows",
                                    feature = "unix-file-copy-paste"
                                )))]
                                let file = false;
                                Client::register_clipboard_channel(
                                    &self.handler.get_id(),
                                    self.connection_round,
                                    text,
                                    file,
                                );
                            }
                            #[cfg(feature = "flutter")]
                            #[cfg(not(target_os = "ios"))]
                            let rx = Client::try_start_clipboard(None);
                            #[cfg(not(feature = "flutter"))]
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            let rx = Client::try_start_clipboard(Some(
                                crate::client::ClientClipboardContext {
                                    cfg: self.handler.get_permission_config(),
                                    tx: self.sender.clone(),
                                    #[cfg(feature = "unix-file-copy-paste")]
                                    is_file_supported: crate::is_support_file_copy_paste(
                                        &peer_version,
                                    ),
                                },
                            ));
                            // To make sure current text clipboard data is updated.
                            #[cfg(not(target_os = "ios"))]
                            if let Some(mut rx) = rx {
                                timeout(CLIPBOARD_INTERVAL, rx.recv()).await.ok();
                            }

                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            if self.handler.lc.read().unwrap().sync_init_clipboard.v
                                && self
                                    .handler
                                    .get_permission_config()
                                    .is_text_clipboard_required()
                            {
                                if let Some(msg_out) = crate::clipboard::get_current_clipboard_msg(
                                    &peer_version,
                                    &peer_platform,
                                    crate::clipboard::ClipboardSide::Client,
                                ) {
                                    let sender = self.sender.clone();
                                    tokio::spawn(async move {
                                        sender.send(Data::Message(msg_out)).ok();
                                    });
                                }
                            }
                            // to-do: Android, is `sync_init_clipboard` really needed?
                            // https://github.com/rustdesk/rustdesk/discussions/9010

                            #[cfg(feature = "flutter")]
                            #[cfg(not(target_os = "ios"))]
                            crate::flutter::update_text_clipboard_required();

                            #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
                            crate::flutter::update_file_clipboard_required();

                            // on connection established client
                            #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                            #[cfg(not(any(target_os = "android", target_os = "ios")))]
                            crate::plugin::handle_listen_event(
                                crate::plugin::EVENT_ON_CONN_CLIENT.to_owned(),
                                self.handler.get_id(),
                            );
                        }

                        if self.handler.is_file_transfer() {
                            self.handler.load_last_jobs();
                        }

                        self.is_connected = true;
                        #[cfg(feature = "quic-transport")]
                        if peer
                            .quic_stats()
                            .is_some_and(|stats| stats.application_protocol >= 3)
                        {
                            self.peer_info.support_video_reference_refresh = true;
                        }
                        self.sync_display_intent_to_peer(peer).await;
                        self.sync_resource_policy_to_peer(peer).await;
                    }
                    _ => {}
                },
                Some(message::Union::CursorData(cd)) => {
                    self.cursor_event(client::CursorEvent::Data(cd));
                }
                Some(message::Union::CursorId(id)) => {
                    self.cursor_event(client::CursorEvent::Id(id.to_string()));
                }
                Some(message::Union::CursorPosition(cp)) => {
                    self.cursor_event(client::CursorEvent::Position(cp));
                }
                Some(message::Union::Clipboard(cb)) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        let (apply, clipboard_policy) = {
                            let lc = self.handler.lc.read().unwrap();
                            (
                                lc.remote_clipboard_apply_allowed(),
                                lc.clipboard_direction_policy(),
                            )
                        };
                        if apply {
                            update_clipboard_with_direction(
                                vec![cb],
                                ClipboardSide::Client,
                                clipboard_policy,
                            );
                        }
                    }
                    #[cfg(target_os = "ios")]
                    if self
                        .handler
                        .lc
                        .read()
                        .unwrap()
                        .remote_clipboard_apply_allowed()
                    {
                        if let Some(content) =
                            crate::clipboard_text::first_text_clipboard(std::slice::from_ref(&cb))
                        {
                            self.handler.clipboard(content);
                        }
                    }
                    #[cfg(target_os = "android")]
                    {
                        let lc = self.handler.lc.read().unwrap();
                        if lc.remote_clipboard_apply_allowed() {
                            drop(lc);
                            crate::clipboard::handle_msg_clipboard(cb);
                        }
                    }
                }
                Some(message::Union::MultiClipboards(_mcb)) => {
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    {
                        let (apply, clipboard_policy) = {
                            let lc = self.handler.lc.read().unwrap();
                            (
                                lc.remote_clipboard_apply_allowed(),
                                lc.clipboard_direction_policy(),
                            )
                        };
                        if apply {
                            update_clipboard_with_direction(
                                _mcb.clipboards,
                                ClipboardSide::Client,
                                clipboard_policy,
                            );
                        }
                    }
                    #[cfg(target_os = "android")]
                    {
                        let lc = self.handler.lc.read().unwrap();
                        if lc.remote_clipboard_apply_allowed() {
                            drop(lc);
                            crate::clipboard::handle_msg_multi_clipboards(_mcb);
                        }
                    }
                    #[cfg(target_os = "ios")]
                    if self
                        .handler
                        .lc
                        .read()
                        .unwrap()
                        .remote_clipboard_apply_allowed()
                    {
                        if let Some(content) =
                            crate::clipboard_text::first_text_clipboard(&_mcb.clipboards)
                        {
                            self.handler.clipboard(content);
                        }
                    }
                }
                #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
                Some(message::Union::Cliprdr(clip)) => {
                    self.handle_cliprdr_msg(clip, peer).await;
                }
                Some(message::Union::FileResponse(fr)) => {
                    match fr.union {
                        Some(file_response::Union::EmptyDirs(res)) => {
                            self.handler.update_empty_dirs(res);
                        }
                        Some(file_response::Union::Dir(fd)) => {
                            #[cfg(windows)]
                            let entries = fd.entries.to_vec();
                            #[cfg(not(windows))]
                            let mut entries = fd.entries.to_vec();
                            #[cfg(not(windows))]
                            {
                                if self.handler.peer_platform() == "Windows" {
                                    fs::transform_windows_path(&mut entries);
                                }
                            }
                            // We cannot call cancel_transfer_job/handle_job_status while holding
                            // a mutable borrow from fs::get_job(&mut self.write_jobs), so defer
                            // the error handling until after the borrow scope ends.
                            let mut set_files_err = None;
                            if let Some(job) = fs::get_job(fd.id, &mut self.write_jobs) {
                                log::info!("job set_files: {:?}", entries);
                                if let Err(err) = job.set_files(entries) {
                                    set_files_err = Some(err.to_string());
                                } else {
                                    job.set_finished_size_on_resume();
                                    self.handler.update_folder_files(
                                        fd.id,
                                        job.files(),
                                        fd.path,
                                        false,
                                        false,
                                    );
                                }
                            } else if let Some(job) = self.remove_jobs.get_mut(&fd.id) {
                                // Intentionally keep raw entries here:
                                // - remote remove flow executes deletions on peer side;
                                // - local remove flow is populated from local get_recursive_files().
                                job.files = entries;
                                self.handler
                                    .update_folder_files(fd.id, &job.files, fd.path, false, false);
                            } else {
                                self.handler
                                    .update_folder_files(fd.id, &entries, fd.path, false, false);
                            }
                            if let Some(err) = set_files_err {
                                log::warn!(
                                    "Rejected unsafe file list from remote peer for job {}: {}",
                                    fd.id,
                                    err
                                );
                                self.cancel_transfer_job(fd.id, peer).await;
                                self.handle_job_status(fd.id, -1, Some(err));
                            }
                        }
                        Some(file_response::Union::Digest(digest)) => {
                            if digest.is_upload {
                                if let Some(job) = fs::get_job(digest.id, &mut self.read_jobs) {
                                    if let Some(file) = job.files().get(digest.file_num as usize) {
                                        if let fs::DataSource::FilePath(p) = &job.data_source {
                                            let read_path =
                                                get_string(&fs::TransferJob::join(p, &file.name));
                                            let mut overwrite_strategy =
                                                job.default_overwrite_strategy();
                                            let mut offset = 0;
                                            if digest.is_identical && job.is_resume {
                                                if digest.transferred_size > 0 {
                                                    overwrite_strategy = Some(true);
                                                    offset = digest.transferred_size as _;
                                                }
                                            }
                                            if let Some(overwrite) = overwrite_strategy {
                                                let req = FileTransferSendConfirmRequest {
                                                    id: digest.id,
                                                    file_num: digest.file_num,
                                                    union: Some(if overwrite {
                                                        file_transfer_send_confirm_request::Union::OffsetBlk(offset)
                                                    } else {
                                                        file_transfer_send_confirm_request::Union::Skip(
                                                            true,
                                                        )
                                                    }),
                                                    ..Default::default()
                                                };
                                                job.confirm(&req).await;
                                                let msg = new_send_confirm(req);
                                                allow_err!(peer.send(&msg).await);
                                            } else {
                                                self.handler.override_file_confirm(
                                                    digest.id,
                                                    digest.file_num,
                                                    read_path,
                                                    true,
                                                    digest.is_identical,
                                                );
                                            }
                                        }
                                    }
                                }
                            } else {
                                if let Some(job) = fs::get_job(digest.id, &mut self.write_jobs) {
                                    if let Some(file) = job.files().get(digest.file_num as usize) {
                                        if let fs::DataSource::FilePath(p) = &job.data_source {
                                            let write_path =
                                                get_string(&fs::TransferJob::join(p, &file.name));
                                            job.set_digest(digest.file_size, digest.last_modified);
                                            let peer_ver = self.handler.lc.read().unwrap().version;
                                            let is_support_resume =
                                                crate::is_support_file_transfer_resume_num(
                                                    peer_ver,
                                                );
                                            match fs::is_write_need_confirmation(
                                                is_support_resume && job.is_resume,
                                                &write_path,
                                                &digest,
                                            ) {
                                                Ok(res) => match res {
                                                    DigestCheckResult::IsSame => {
                                                        let req = FileTransferSendConfirmRequest {
                                                            id: digest.id,
                                                            file_num: digest.file_num,
                                                            union: Some(file_transfer_send_confirm_request::Union::Skip(true)),
                                                            ..Default::default()
                                                        };
                                                        job.confirm(&req).await;
                                                        let msg = new_send_confirm(req);
                                                        allow_err!(peer.send(&msg).await);
                                                    }
                                                    DigestCheckResult::NeedConfirm(digest) => {
                                                        let mut overwrite_strategy =
                                                            job.default_overwrite_strategy();
                                                        let mut offset = 0;
                                                        if digest.is_identical
                                                            && job.is_resume
                                                            && digest.transferred_size > 0
                                                        {
                                                            overwrite_strategy = Some(true);
                                                            offset = digest.transferred_size as _;
                                                        }
                                                        if let Some(overwrite) = overwrite_strategy
                                                        {
                                                            let req =
                                                                FileTransferSendConfirmRequest {
                                                                    id: digest.id,
                                                                    file_num: digest.file_num,
                                                                    union: Some(if overwrite {
                                                                        file_transfer_send_confirm_request::Union::OffsetBlk(offset)
                                                                    } else {
                                                                        file_transfer_send_confirm_request::Union::Skip(true)
                                                                    }),
                                                                    ..Default::default()
                                                                };
                                                            job.confirm(&req).await;
                                                            let msg = new_send_confirm(req);
                                                            allow_err!(peer.send(&msg).await);
                                                        } else {
                                                            self.handler.override_file_confirm(
                                                                digest.id,
                                                                digest.file_num,
                                                                write_path,
                                                                false,
                                                                digest.is_identical,
                                                            );
                                                        }
                                                    }
                                                    DigestCheckResult::NoSuchFile => {
                                                        let req = FileTransferSendConfirmRequest {
                                                        id: digest.id,
                                                        file_num: digest.file_num,
                                                        union: Some(file_transfer_send_confirm_request::Union::OffsetBlk(0)),
                                                        ..Default::default()
                                                    };
                                                        job.confirm(&req).await;
                                                        let msg = new_send_confirm(req);
                                                        allow_err!(peer.send(&msg).await);
                                                    }
                                                },
                                                Err(err) => {
                                                    println!("error receiving digest: {}", err);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Some(file_response::Union::Block(block)) => {
                            let (id, file_num) = (block.id, block.file_num);
                            let mut failed = None;
                            if let Some(job) = fs::get_job(id, &mut self.write_jobs) {
                                let job_type = job.r#type;
                                if let Err(err) = job.write(block).await {
                                    failed = Some((job_type, err.to_string()));
                                } else if job_type == fs::JobType::Generic {
                                    self.update_jobs_status();
                                }
                            }
                            if let Some((job_type, err)) = failed {
                                // The file cannot be completed. Stop the sender, drop the job
                                // with its partial file, and tell the user: carrying on would
                                // end with a damaged file reported as transferred.
                                log::error!(
                                    "transfer job {}: writing file {} failed: {}",
                                    id,
                                    file_num,
                                    err
                                );
                                self.cancel_transfer_job(id, peer).await;
                                if job_type == fs::JobType::Generic {
                                    self.handle_job_status(id, file_num, Some(err));
                                }
                            }
                        }
                        Some(file_response::Union::Done(d)) => {
                            let mut err: Option<String> = None;
                            let mut job_type = fs::JobType::Generic;
                            let mut printer_data = None;
                            if let Some(mut job) = fs::remove_job(d.id, &mut self.write_jobs) {
                                // The last file is complete only if this succeeds.
                                err = match job.finish_file().await {
                                    Ok(()) => job.job_error(),
                                    Err(finish_err) => {
                                        log::error!(
                                            "transfer job {}: completing file {} failed: {}",
                                            d.id,
                                            d.file_num,
                                            finish_err
                                        );
                                        Some(finish_err.to_string())
                                    }
                                };
                                job_type = job.r#type;
                                printer_data = match job.get_buf_data().await {
                                    Ok(d) => d,
                                    Err(e) => {
                                        log::error!("Failed to get the printer data: {}", e);
                                        None
                                    }
                                };
                            }
                            match job_type {
                                fs::JobType::Generic => {
                                    self.handle_job_status(d.id, d.file_num, err);
                                }
                                fs::JobType::Printer => {
                                    if let Some(err) = err {
                                        log::error!("Receive print job failed, error {err}");
                                    } else {
                                        log::info!(
                                            "Receive print job done, data len: {:?}",
                                            printer_data.as_ref().map(|d| d.len()).unwrap_or(0)
                                        );
                                        #[cfg(target_os = "windows")]
                                        if let Some(data) = printer_data {
                                            let printer_name = self
                                                .handler
                                                .printer_names
                                                .write()
                                                .unwrap()
                                                .remove(&d.id);
                                            // Spawn a new thread to handle the print job.
                                            // Or print job will block the ui thread.
                                            std::thread::spawn(move || {
                                                if let Err(e) =
                                                    crate::platform::send_raw_data_to_printer(
                                                        printer_name,
                                                        data,
                                                    )
                                                {
                                                    log::error!("Print job error: {}", e);
                                                }
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        Some(file_response::Union::Error(e)) => {
                            let job = fs::remove_job(e.id, &mut self.write_jobs)
                                .or_else(|| fs::remove_job(e.id, &mut self.read_jobs));
                            if job.is_none() && e.id == 0 && !e.error.is_empty() {
                                // Job ids start at 1. This answers a request that is not a
                                // job, such as opening a folder, and nothing else shows it.
                                self.handler.msgbox("custom-error", "Error", &e.error, "");
                            }
                            let job_type = job.map(|j| j.r#type).unwrap_or(fs::JobType::Generic);
                            match job_type {
                                fs::JobType::Generic => {
                                    self.handle_job_status(e.id, e.file_num, Some(e.error));
                                }
                                fs::JobType::Printer => {
                                    log::error!("Printer job error: {}", e.error);
                                }
                            }
                        }
                        _ => {}
                    }
                }
                Some(message::Union::Misc(misc)) => match misc.union {
                    Some(misc::Union::AudioFormat(f)) => {
                        self.audio_sender.send(MediaData::AudioFormat(f)).ok();
                    }
                    Some(misc::Union::ChatMessage(c)) => {
                        self.handler.new_message(c.text);
                    }
                    Some(misc::Union::DebugEvent(event)) => {
                        #[cfg(not(target_os = "ios"))]
                        crate::clipboard::log_remote_debug_event(event);
                        #[cfg(target_os = "ios")]
                        let _ = event;
                    }
                    Some(misc::Union::PermissionInfo(p)) => {
                        log::info!(
                            "Host permission update received: {:?} -> {}",
                            p.permission,
                            p.enabled
                        );
                        // https://github.com/rustdesk/rustdesk/issues/3703#issuecomment-1474734754
                        match p.permission.enum_value() {
                            Ok(Permission::Keyboard) => {
                                *self.handler.server_keyboard_enabled.write().unwrap() = p.enabled;
                                #[cfg(feature = "flutter")]
                                #[cfg(not(target_os = "ios"))]
                                crate::flutter::update_text_clipboard_required();
                                #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
                                crate::flutter::update_file_clipboard_required();
                                self.handler.set_permission("keyboard", p.enabled);
                            }
                            Ok(Permission::Clipboard) => {
                                *self.handler.server_clipboard_enabled.write().unwrap() = p.enabled;
                                #[cfg(feature = "flutter")]
                                #[cfg(not(target_os = "ios"))]
                                crate::flutter::update_text_clipboard_required();
                                self.handler.set_permission("clipboard", p.enabled);
                            }
                            Ok(Permission::Audio) => {
                                self.handler.set_permission("audio", p.enabled);
                            }
                            Ok(Permission::File) => {
                                *self.handler.server_file_transfer_enabled.write().unwrap() =
                                    p.enabled;
                                if !p.enabled && self.handler.is_file_transfer() {
                                    return true;
                                }
                                #[cfg(all(feature = "flutter", feature = "unix-file-copy-paste"))]
                                crate::flutter::update_file_clipboard_required();
                                self.handler.set_permission("file", p.enabled);
                                #[cfg(feature = "unix-file-copy-paste")]
                                if !p.enabled {
                                    try_empty_clipboard_files(
                                        ClipboardSide::Client,
                                        self.client_conn_id,
                                    );
                                }
                            }
                            Ok(Permission::Restart) => {
                                self.handler.set_permission("restart", p.enabled);
                            }
                            Ok(Permission::Recording) => {
                                self.handler.lc.write().unwrap().record_permission = p.enabled;
                                self.update_record_state();
                                self.handler.set_permission("recording", p.enabled);
                            }
                            Ok(Permission::BlockInput) => {
                                self.handler.set_permission("block_input", p.enabled);
                            }
                            _ => {}
                        }
                    }
                    Some(misc::Union::SessionPermissionResponse(r)) => {
                        log::info!(
                            "Host permission request response: request_id={}, name={}, enabled={}, approved={}, reason={}",
                            r.request_id,
                            r.name,
                            r.enabled,
                            r.approved,
                            r.reason
                        );
                        if r.approved
                            && matches!(
                                r.name.as_str(),
                                "file_transfer" | "port_forward" | "view_camera" | "terminal"
                            )
                        {
                            self.handler.set_permission(&r.name, true);
                        }
                        let text = if r.approved {
                            if matches!(
                                r.name.as_str(),
                                "file_transfer" | "port_forward" | "view_camera" | "terminal"
                            ) {
                                "Permission approved. Open the requested tool again.".to_owned()
                            } else {
                                "Permission approved.".to_owned()
                            }
                        } else if r.reason.is_empty() {
                            "Permission request declined.".to_owned()
                        } else {
                            r.reason
                        };
                        let msgtype = session_permission_response_msgbox_type(r.approved);
                        self.handler
                            .msgbox(msgtype, "Permission request", &text, "");
                    }
                    Some(misc::Union::SwitchDisplay(s)) => {
                        // PeerInfo dimensions can predate a custom resolution.
                        // Prefer the dimensions of the retained decoded stream.
                        let previous_dimensions = self
                            .video_threads
                            .get(&(s.display as usize))
                            .and_then(|thread| *thread.frame_resolution.read().unwrap())
                            .and_then(|(width, height)| {
                                Some((i32::try_from(width).ok()?, i32::try_from(height).ok()?))
                            })
                            .or_else(|| {
                                self.handler
                                    .lc
                                    .read()
                                    .unwrap()
                                    .peer_info
                                    .as_ref()
                                    .and_then(|pi| pi.displays.get(s.display as usize))
                                    .map(|display| (display.width, display.height))
                            });
                        let retained_metadata_echo =
                            self.display_outbox.take_metadata_selection(s.display)
                                && self
                                    .display_startup
                                    .displays
                                    .get(&(s.display as usize))
                                    .is_some_and(|state| state.first_frame_received);
                        let reset_decoder = display_metadata_requires_decoder_reset(
                            retained_metadata_echo,
                            previous_dimensions,
                            (s.width, s.height),
                        );
                        self.handler.handle_peer_switch_display(&s);
                        if let Some(thread) = self
                            .video_threads
                            .get_mut(&(s.display as usize))
                            .filter(|_| reset_decoder)
                        {
                            let dimensions = (s.width > 0 && s.height > 0)
                                .then_some((s.width as usize, s.height as usize));
                            thread.video_sender.send(MediaData::Reset(dimensions)).ok();
                        }

                        let mut scale = 1.0;
                        if let Some(pi) = &self.handler.lc.read().unwrap().peer_info {
                            if let Some(d) = pi.displays.get(s.display as usize) {
                                scale = d.scale;
                            }
                        }

                        if s.width > 0 && s.height > 0 {
                            self.handler.set_display(
                                s.x,
                                s.y,
                                s.width,
                                s.height,
                                s.cursor_embedded,
                                scale,
                            );
                        }
                    }
                    Some(misc::Union::CloseReason(c)) => {
                        self.handler
                            .ui_handler
                            .end_connection_runtime(self.connection_round);
                        log::warn!(
                            "diag client received remote close reason: id={}, is_connected={}, video_packet_seen={}, video_format={:?}, reason={}",
                            self.handler.get_id(),
                            self.is_connected,
                            self.connection_video_ready,
                            self.video_format,
                            c
                        );
                        self.sent_close_reason = true; // The controlled end will close, no need to send close reason
                        #[cfg(feature = "flutter")]
                        if c == client::WAYLAND_SIGN_IN_SWITCHING {
                            self.handler.msgbox("wayland-sign-in", "Connection Error", &c, "");
                            return false;
                        }
                        self.handler.msgbox("error", "Connection Error", &c, "");
                        return false;
                    }
                    Some(misc::Union::BackNotification(notification)) => {
                        if !self.handle_back_notification(notification).await {
                            return false;
                        }
                    }
                    Some(misc::Union::Uac(uac)) => {
                        let keyboard = self.handler.server_keyboard_enabled.read().unwrap().clone();
                        #[cfg(feature = "flutter")]
                        {
                            if uac && keyboard {
                                self.handler.msgbox(
                                    "on-uac",
                                    "Prompt",
                                    "Please wait for confirmation of UAC...",
                                    "",
                                );
                            } else {
                                self.handler.cancel_msgbox("on-uac");
                                self.handler.cancel_msgbox("wait-uac");
                                self.handler.cancel_msgbox("elevation-error");
                            }
                        }
                        #[cfg(not(feature = "flutter"))]
                        {
                            let msgtype = "custom-uac-nocancel";
                            let title = "Prompt";
                            let text = "Please wait for confirmation of UAC...";
                            let link = "";
                            if uac && keyboard {
                                self.handler.msgbox(msgtype, title, text, link);
                            } else {
                                self.handler.cancel_msgbox(&format!(
                                    "{}-{}-{}-{}",
                                    msgtype, title, text, link,
                                ));
                            }
                        }
                    }
                    Some(misc::Union::ForegroundWindowElevated(elevated)) => {
                        let keyboard = self.handler.server_keyboard_enabled.read().unwrap().clone();
                        #[cfg(feature = "flutter")]
                        {
                            if elevated && keyboard {
                                self.handler.msgbox(
                                    "on-foreground-elevated",
                                    "Prompt",
                                    "elevated_foreground_window_tip",
                                    "",
                                );
                            } else {
                                self.handler.cancel_msgbox("on-foreground-elevated");
                                self.handler.cancel_msgbox("wait-uac");
                                self.handler.cancel_msgbox("elevation-error");
                            }
                        }
                        #[cfg(not(feature = "flutter"))]
                        {
                            let msgtype = "custom-elevated-foreground-nocancel";
                            let title = "Prompt";
                            let text = "elevated_foreground_window_tip";
                            let link = "";
                            if elevated && keyboard {
                                self.handler.msgbox(msgtype, title, text, link);
                            } else {
                                self.handler.cancel_msgbox(&format!(
                                    "{}-{}-{}-{}",
                                    msgtype, title, text, link,
                                ));
                            }
                        }
                    }
                    Some(misc::Union::ElevationResponse(err)) => {
                        if err.is_empty() {
                            self.handler.msgbox("wait-uac", "", "", "");
                        } else {
                            self.handler.cancel_msgbox("wait-uac");
                            self.handler
                                .msgbox("elevation-error", "Elevation Error", &err, "");
                        }
                    }
                    Some(misc::Union::PortableServiceRunning(b)) => {
                        self.handler.portable_service_running(b);
                        if self.elevation_requested && b {
                            self.handler.msgbox(
                                "custom-nocancel-success",
                                "Successful",
                                "Elevate successfully",
                                "",
                            );
                        }
                    }
                    #[cfg(feature = "flutter")]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::SwitchBack(_)) => {
                        let allow_switch_back = self
                            .handler
                            .lc
                            .write()
                            .unwrap()
                            .consume_switch_back_permission();
                        if allow_switch_back {
                            self.handler.switch_back(&self.handler.get_id());
                        } else {
                            log::warn!(
                                "Ignored unsolicited SwitchBack from {}",
                                self.handler.get_id()
                            );
                        }
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::PluginRequest(p)) => {
                        allow_err!(crate::plugin::handle_server_event(
                            &p.id,
                            &self.handler.get_id(),
                            &p.content
                        ));
                        // to-do: show message box on UI when error occurs?
                    }
                    #[cfg(all(feature = "flutter", feature = "plugin_framework"))]
                    #[cfg(not(any(target_os = "android", target_os = "ios")))]
                    Some(misc::Union::PluginFailure(p)) => {
                        let name = if p.name.is_empty() {
                            "plugin".to_string()
                        } else {
                            p.name
                        };
                        self.handler.msgbox("custom-nocancel", &name, &p.msg, "");
                    }
                    Some(misc::Union::SupportedEncoding(e)) => {
                        log::info!("update supported encoding:{:?}", e);
                        self.handler.lc.write().unwrap().supported_encoding = e;
                        self.handler.ui_handler.update_codec_capabilities();
                    }
                    Some(misc::Union::SharedViewers(roster)) => {
                        self.handler.ui_handler.update_shared_viewers(self.connection_round, roster);
                    }
                    Some(misc::Union::TextInputFocus(focus)) => {
                        self.handler.ui_handler.text_input_focus(focus.editable);
                    }
                    Some(misc::Union::FollowCurrentDisplay(d_idx)) => {
                        self.handler.set_current_display(d_idx);
                    }
                    _ => {}
                },
                Some(message::Union::TestDelay(t)) => {
                    if !t.from_client && !t.effective_video_profile.is_empty() {
                        self.host_movie_full =
                            Some(t.effective_video_profile == EffectiveMovieMode::Full.profile_label());
                    }
                    self.handler.handle_test_delay(t, peer).await;
                }
                Some(message::Union::AudioFrame(frame)) => {
                    if !self.handler.lc.read().unwrap().audio_disabled()
                        && !self.handler.audio_suspended()
                    {
                        self.audio_sender
                            .send(MediaData::AudioFrame(Box::new(frame)))
                            .ok();
                    }
                }
                Some(message::Union::FileAction(action)) => match action.union {
                    Some(file_action::Union::Send(_s)) => match _s.file_type.enum_value() {
                        #[cfg(target_os = "windows")]
                        Ok(file_transfer_send_request::FileType::Printer) => {
                            #[cfg(feature = "flutter")]
                            let action = LocalConfig::get_option(
                                config::keys::OPTION_PRINTER_INCOMING_JOB_ACTION,
                            );
                            #[cfg(not(feature = "flutter"))]
                            let action = "";
                            if action == "dismiss" {
                                // Just ignore the incoming print job.
                            } else {
                                let id = fs::get_next_job_id();
                                #[cfg(feature = "flutter")]
                                let allow_auto_print = LocalConfig::get_bool_option(
                                    config::keys::OPTION_PRINTER_ALLOW_AUTO_PRINT,
                                );
                                #[cfg(not(feature = "flutter"))]
                                let allow_auto_print = false;
                                if allow_auto_print {
                                    let printer_name = if action == "" {
                                        "".to_string()
                                    } else {
                                        LocalConfig::get_option(
                                            config::keys::OPTION_PRINTER_SELECTED_NAME,
                                        )
                                    };
                                    self.handler.printer_response(id, _s.path, printer_name);
                                } else {
                                    self.handler.printer_request(id, _s.path);
                                }
                            }
                        }
                        _ => {}
                    },
                    Some(file_action::Union::SendConfirm(c)) => {
                        if let Some(job) = fs::get_job(c.id, &mut self.read_jobs) {
                            job.confirm(&c).await;
                        }
                    }
                    _ => {}
                },
                Some(message::Union::MessageBox(msgbox)) => {
                    if !msgbox.link.is_empty() {
                        log::warn!("Message box ignored external link");
                    }
                    if msgbox.msgtype == client::WAYLAND_CAPTURE_PAUSED_TYPE {
                        self.wayland_capture_paused = true;
                    }
                    // The text is the peer's own: tagged as such for the UI.
                    self.handler
                        .msgbox_from_peer(&msgbox.msgtype, &msgbox.title, &msgbox.text, "");
                }
                Some(message::Union::VoiceCallRequest(request)) => {
                    if request.is_connect {
                        // TODO: maybe we will do a voice call from the peer in the future.
                    } else {
                        log::debug!("The remote has requested to close the voice call");
                        if let Some(sender) = self.stop_voice_call_sender.take() {
                            allow_err!(sender.send(()));
                            self.handler.on_voice_call_closed("");
                        }
                    }
                }
                Some(message::Union::VoiceCallResponse(response)) => {
                    let ts = std::mem::replace(&mut self.voice_call_request_timestamp, None);
                    if let Some(ts) = ts {
                        if response.req_timestamp != ts.get() {
                            log::debug!("Possible encountering a voice call attack.");
                        } else {
                            if response.accepted {
                                // The peer accepted the voice call.
                                self.handler.on_voice_call_started();
                                self.stop_voice_call_sender = self.start_voice_call();
                            } else {
                                // The peer refused the voice call.
                                self.handler.on_voice_call_closed("");
                            }
                        }
                    }
                }
                Some(message::Union::PeerInfo(pi)) => {
                    self.handler.set_displays(&pi.displays);
                    self.handler.set_platform_additions(&pi.platform_additions);
                }
                Some(message::Union::ScreenshotResponse(response)) => {
                    crate::client::screenshot::set_screenshot(response.data);
                    self.handler
                        .handle_screenshot_resp(response.sid, response.msg);
                }
                Some(message::Union::TerminalResponse(response)) => {
                    use hbb_common::message_proto::terminal_response::Union;
                    if let Some(Union::Opened(opened)) = &response.union {
                        if opened.success && !opened.service_id.is_empty() {
                            let mut lc = self.handler.lc.write().unwrap();
                            let key = lc.get_key_terminal_service_id().to_owned();
                            lc.set_option(key, opened.service_id.clone());
                        }
                    }
                    self.handler.handle_terminal_response(response);
                }
                _ => {}
            }
        }
        true
    }

    fn set_peer_info(&mut self, pi: &PeerInfo) {
        self.peer_info.platform = pi.platform.clone();
        self.peer_info.support_video_reference_refresh = false;
        self.peer_info.display_set_starts_capture = false;

        // Check features field for terminal support
        if let Some(features) = pi.features.as_ref() {
            self.peer_info.support_terminal = features.terminal;
        }

        if let Ok(platform_additions) =
            serde_json::from_str::<HashMap<String, serde_json::Value>>(&pi.platform_additions)
        {
            self.peer_info.support_video_reference_refresh = platform_additions
                .get("support_video_reference_refresh")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            self.peer_info.support_resource_mode = platform_additions
                .get("support_resource_mode")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            self.peer_info.display_set_starts_capture = platform_additions
                .get("display_set_starts_capture")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            self.peer_info.is_installed = platform_additions
                .get("is_installed")
                .map(|v| v.as_bool())
                .flatten()
                .unwrap_or(false);
            self.peer_info.idd_impl = platform_additions
                .get("idd_impl")
                .map(|v| v.as_str())
                .flatten()
                .unwrap_or_default()
                .to_string();
            self.peer_info.support_view_camera = platform_additions
                .get("support_view_camera")
                .map(|v| v.as_bool())
                .flatten()
                .unwrap_or(false);
        }
    }

    async fn handle_back_notification(&mut self, notification: BackNotification) -> bool {
        match notification.union {
            Some(back_notification::Union::BlockInputState(state)) => {
                self.handle_back_msg_block_input(
                    state.enum_value_or(back_notification::BlockInputState::BlkStateUnknown),
                    notification.details,
                )
                .await;
            }
            Some(back_notification::Union::PrivacyModeState(state)) => {
                if !self
                    .handle_back_msg_privacy_mode(
                        state.enum_value_or(back_notification::PrivacyModeState::PrvStateUnknown),
                        notification.details,
                        notification.impl_key,
                    )
                    .await
                {
                    return false;
                }
            }
            _ => {}
        }
        true
    }

    #[inline(always)]
    fn update_block_input_state(&mut self, on: bool) {
        self.handler.update_block_input_state(on);
    }

    async fn handle_back_msg_block_input(
        &mut self,
        state: back_notification::BlockInputState,
        details: String,
    ) {
        match state {
            back_notification::BlockInputState::BlkOnSucceeded => {
                self.update_block_input_state(true);
            }
            back_notification::BlockInputState::BlkOnFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Block user input",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
                self.update_block_input_state(false);
            }
            back_notification::BlockInputState::BlkOffSucceeded => {
                self.update_block_input_state(false);
            }
            back_notification::BlockInputState::BlkOffFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Unblock user input",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
            }
            _ => {}
        }
    }

    #[inline(always)]
    fn update_privacy_mode(&mut self, impl_key: String, on: bool) {
        let mut config = self.handler.load_config();
        config.privacy_mode.v = on;
        if on {
            // For compatibility, version < 1.2.4, the default value is 'privacy_mode_impl_mag'.
            let impl_key = if impl_key.is_empty() {
                "privacy_mode_impl_mag".to_string()
            } else {
                impl_key
            };
            config
                .options
                .insert("privacy-mode-impl-key".to_string(), impl_key);
        }
        self.handler.save_config(config);

        self.handler.update_privacy_mode();
    }

    async fn handle_back_msg_privacy_mode(
        &mut self,
        state: back_notification::PrivacyModeState,
        details: String,
        impl_key: String,
    ) -> bool {
        match state {
            back_notification::PrivacyModeState::PrvOnByOther => {
                self.handler.msgbox(
                    "error",
                    "Connecting...",
                    "Someone turns on privacy mode, exit",
                    "",
                );
                return false;
            }
            back_notification::PrivacyModeState::PrvNotSupported => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Unsupported", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnSucceeded => {
                self.handler
                    .msgbox("custom-nocancel", "Privacy mode", "Enter privacy mode", "");
                self.update_privacy_mode(impl_key, true);
            }
            back_notification::PrivacyModeState::PrvOnFailedDenied => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Peer denied", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnFailedPlugin => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Please install plugins", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOnFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Privacy mode",
                    if details.is_empty() {
                        "Failed"
                    } else {
                        &details
                    },
                    "",
                );
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffSucceeded => {
                self.handler
                    .msgbox("custom-nocancel", "Privacy mode", "Exit privacy mode", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffByPeer => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Peer exit", "");
                self.update_privacy_mode(impl_key, false);
            }
            back_notification::PrivacyModeState::PrvOffFailed => {
                self.handler.msgbox(
                    "custom-error",
                    "Privacy mode",
                    if details.is_empty() {
                        "Failed to turn off"
                    } else {
                        &details
                    },
                    "",
                );
            }
            back_notification::PrivacyModeState::PrvOffUnknown => {
                self.handler
                    .msgbox("custom-error", "Privacy mode", "Turned off", "");
                // log::error!("Privacy mode is turned off with unknown reason");
                self.update_privacy_mode(impl_key, false);
            }
            _ => {}
        }
        true
    }

    #[cfg(all(target_os = "windows", not(feature = "flutter")))]
    fn check_clipboard_file_context(&self) {
        let enabled = *self.handler.server_file_transfer_enabled.read().unwrap()
            && self.handler.lc.read().unwrap().enable_file_copy_paste.v;
        ContextSend::enable(enabled);
    }

    #[cfg(any(target_os = "windows", feature = "unix-file-copy-paste"))]
    async fn handle_cliprdr_msg(
        &mut self,
        clip: hbb_common::message_proto::Cliprdr,
        _peer: &mut Stream,
    ) {
        log::debug!("handling cliprdr msg from server peer");
        #[cfg(feature = "flutter")]
        if let Some(hbb_common::message_proto::cliprdr::Union::FormatList(_)) = &clip.union {
            if self.client_conn_id
                != clipboard::get_client_conn_id(&crate::flutter::get_cur_peer_id()).unwrap_or(0)
            {
                return;
            }
        }

        let Some(clip) = crate::clipboard_file::msg_2_clip(clip) else {
            log::warn!("failed to decode cliprdr msg from server peer");
            return;
        };

        let is_stopping_allowed = clip.is_beginning_message();
        let file_transfer_enabled = self.handler.is_file_clipboard_required();
        // With the file clipboard off nothing from the peer is processed. Only a new
        // exchange used to be stopped; a request sent out of the blue was answered.
        let verdict =
            crate::cliprdr_gate::cliprdr_verdict(file_transfer_enabled, is_stopping_allowed);
        let mut stop = verdict != crate::cliprdr_gate::CliprdrVerdict::Process;
        log::debug!(
                "Process clipboard message from server peer, verdict: {:?}, is_stopping_allowed: {}, file_transfer_enabled: {}",
                verdict, is_stopping_allowed, file_transfer_enabled);
        if !stop {
            if let Some(size) = crate::cliprdr_gate::note_file_contents_request(&clip) {
                log::info!(
                    "largest file contents request from the peer so far: {} bytes",
                    size
                );
            }
            if let Some(refusal) = crate::cliprdr_gate::refusal_for_oversize_request(&clip) {
                log::warn!("a file contents request above the limit from the peer is refused");
                allow_err!(
                    _peer
                        .send(&crate::clipboard_file::clip_2_msg(refusal))
                        .await
                );
                stop = true;
            } else if !crate::cliprdr_gate::direction_check_passes(
                &clip,
                false,
                crate::clipboard::is_local_to_remote_clipboard_allowed(
                    crate::clipboard::ClipboardSide::Client,
                ),
                crate::clipboard::is_remote_to_local_clipboard_allowed(
                    crate::clipboard::ClipboardSide::Client,
                ),
                "client",
            ) {
                stop = true;
            }
        }
        if !stop {
            #[cfg(any(
                target_os = "windows",
                all(target_os = "macos", feature = "unix-file-copy-paste")
            ))]
            if let Err(e) = ContextSend::make_sure_enabled() {
                log::error!("failed to restart clipboard context: {}", e);
            };
            #[cfg(target_os = "windows")]
            {
                let _ = ContextSend::proc(|context| -> ResultType<()> {
                    context
                        .server_clip_file(self.client_conn_id, clip)
                        .map_err(|e| e.into())
                });
            }
            #[cfg(feature = "unix-file-copy-paste")]
            if crate::is_support_file_copy_paste_num(self.handler.lc.read().unwrap().version) {
                let mut out_msgs = vec![];

                #[cfg(target_os = "macos")]
                if clipboard::platform::unix::macos::should_handle_msg(&clip) {
                    if let Err(e) = ContextSend::proc(|context| -> ResultType<()> {
                        context
                            .server_clip_file(self.client_conn_id, clip)
                            .map_err(|e| e.into())
                    }) {
                        log::error!("failed to handle cliprdr msg: {}", e);
                    }
                } else {
                    out_msgs = unix_file_clip::serve_clip_messages(
                        ClipboardSide::Client,
                        clip,
                        self.client_conn_id,
                    );
                }

                #[cfg(not(target_os = "macos"))]
                {
                    out_msgs = unix_file_clip::serve_clip_messages(
                        ClipboardSide::Client,
                        clip,
                        self.client_conn_id,
                    );
                }

                for msg in out_msgs.into_iter() {
                    allow_err!(_peer.send(&msg).await);
                }
            }
        }
    }

    fn new_video_thread(
        &mut self,
        display: usize,
        activation_generation: u64,
        stream_id: u64,
        render_stream_id: Arc<AtomicU64>,
    ) {
        let video_queue = Arc::new(client::VideoIngress::new(client::VIDEO_QUEUE_SIZE));
        let (video_sender, video_receiver) = std::sync::mpsc::channel::<MediaData>();
        let decode_fps = Arc::new(RwLock::new(None));
        let decoder_backend = Arc::new(RwLock::new(None));
        let renderer = Arc::new(RwLock::new(None));
        let frame_resolution = Arc::new(RwLock::new(None));
        let frame_count = Arc::new(RwLock::new(0));
        let movie_mode = Arc::new(AtomicBool::new(false));
        let newest_capture_time_ms = Arc::new(AtomicU64::new(0));
        let movie_queue_refresh = Arc::new(std::sync::Mutex::new(None));
        let keyframe_wait = Arc::new(std::sync::Mutex::new(client::KeyframeWait::default()));
        let video_feedback = Arc::new(std::sync::Mutex::new(
            client::VideoFeedbackTracker::default(),
        ));
        let video_thread = VideoThread {
            activation_generation,
            stream_id,
            video_queue: video_queue.clone(),
            video_sender,
            decode_fps: decode_fps.clone(),
            decoder_backend: decoder_backend.clone(),
            renderer: renderer.clone(),
            frame_resolution: frame_resolution.clone(),
            frame_count: frame_count.clone(),
            video_feedback: video_feedback.clone(),
            fps_control: Default::default(),
            movie_mode: movie_mode.clone(),
            newest_capture_time_ms: newest_capture_time_ms.clone(),
            movie_queue_refresh: movie_queue_refresh.clone(),
            keyframe_wait: keyframe_wait.clone(),
        };
        let handler = self.handler.ui_handler.clone();
        let connection_generation = self.connection_round;
        let screen_authority_generation = handler.screen_authority_generation();
        crate::client::start_video_thread(
            self.handler.clone(),
            display,
            video_receiver,
            video_queue,
            decode_fps,
            decoder_backend,
            renderer,
            frame_resolution,
            self.chroma.clone(),
            video_feedback,
            movie_mode,
            newest_capture_time_ms,
            movie_queue_refresh,
            keyframe_wait,
            move |display: usize,
                  stream_id: u64,
                  frame_id: u64,
                  data: &mut scrap::ImageRgb,
                  _texture: *mut c_void,
                  pixelbuffer: bool|
                  -> RenderFrameOutcome {
                *frame_count.write().unwrap() += 1;
                if render_stream_id.load(Ordering::Acquire) != stream_id {
                    return RenderFrameOutcome::default();
                }
                let context = RenderFrameContext {
                    connection_generation,
                    screen_authority_generation,
                    display_activation_generation: activation_generation,
                    stream_id,
                    frame_id,
                };
                if pixelbuffer {
                    handler.on_rgba(context, display, data)
                } else {
                    #[cfg(any(
                        all(feature = "vram", feature = "flutter"),
                        all(target_os = "android", feature = "mediacodec")
                    ))]
                    {
                        return handler.on_texture(context, display, _texture);
                    }
                    #[cfg(not(any(
                        all(feature = "vram", feature = "flutter"),
                        all(target_os = "android", feature = "mediacodec")
                    )))]
                    {
                        RenderFrameOutcome::default()
                    }
                }
            },
        );
        self.video_threads.insert(display, video_thread);
        if self.video_threads.len() == 1 {
            let auto_record =
                LocalConfig::get_bool_option(config::keys::OPTION_ALLOW_AUTO_RECORD_OUTGOING);
            self.handler.lc.write().unwrap().record_state = auto_record;
            self.update_record_state();
        }
    }

    fn update_record_state(&mut self) {
        // state
        let permission = self.handler.lc.read().unwrap().record_permission;
        if !permission {
            self.handler.lc.write().unwrap().record_state = false;
        }
        let state = self.handler.lc.read().unwrap().record_state;
        let start = state && permission;
        if self.last_record_state == start {
            return;
        }
        self.last_record_state = start;
        log::info!("record screen start: {start}");
        // update local
        for (_, v) in self.video_threads.iter_mut() {
            v.video_sender.send(MediaData::RecordScreen(start)).ok();
        }
        self.handler.update_record_status(start);
        // update remote
        let mut misc = Misc::new();
        misc.set_client_record_status(start);
        let mut msg = Message::new();
        msg.set_misc(misc);
        self.sender.send(Data::Message(msg)).ok();
    }
}

struct RemoveJob {
    files: Vec<FileEntry>,
    path: String,
    sep: &'static str,
    is_remote: bool,
    no_confirm: bool,
    last_update_job_status: Instant,
}

impl RemoveJob {
    fn new(files: Vec<FileEntry>, path: String, sep: &'static str, is_remote: bool) -> Self {
        Self {
            files,
            path,
            sep,
            is_remote,
            no_confirm: false,
            last_update_job_status: Instant::now(),
        }
    }

    pub fn _gen_meta(&self) -> RemoveJobMeta {
        RemoveJobMeta {
            path: self.path.clone(),
            is_remote: self.is_remote,
            no_confirm: self.no_confirm,
        }
    }
}

#[derive(Debug, Default)]
struct FpsControl {
    refresh_times: usize,
    last_refresh_instant: Option<Instant>,
    idle_counter: usize,
    inactive_counter: usize,
}

struct VideoThread {
    activation_generation: u64,
    stream_id: u64,
    video_queue: Arc<client::VideoIngress<VideoFrame>>,
    video_sender: MediaSender,
    decode_fps: Arc<RwLock<Option<usize>>>,
    decoder_backend: Arc<RwLock<Option<&'static str>>>,
    renderer: Arc<RwLock<Option<&'static str>>>,
    frame_resolution: Arc<RwLock<Option<(usize, usize)>>>,
    frame_count: Arc<RwLock<usize>>,
    video_feedback: Arc<std::sync::Mutex<client::VideoFeedbackTracker>>,
    movie_mode: Arc<AtomicBool>,
    newest_capture_time_ms: Arc<AtomicU64>,
    movie_queue_refresh: Arc<std::sync::Mutex<Option<std::time::Instant>>>,
    keyframe_wait: Arc<std::sync::Mutex<client::KeyframeWait>>,
    fps_control: FpsControl,
}

impl VideoThread {
    /// Delta frames are discarded from now until a keyframe is decoded. The wait has a
    /// deadline: the decoder thread asks for a full refresh again while it lasts.
    fn begin_keyframe_wait(&self) {
        let first_fallback = if self.movie_mode.load(Ordering::Relaxed) {
            client::MOVIE_KEYFRAME_FALLBACK_DELAY
        } else {
            client::KEYFRAME_FALLBACK_DELAY
        };
        self.keyframe_wait
            .lock()
            .unwrap()
            .begin(std::time::Instant::now(), first_fallback);
    }
}

impl Drop for VideoThread {
    fn drop(&mut self) {
        // since channels are buffered, messages sent before the disconnect will still be properly received.
        self.begin_keyframe_wait();
    }
}

#[cfg(test)]
mod tests {
    use super::{
        effective_movie_mode_for_viewer, is_critical_client_input, is_would_block_error,
        session_permission_response_msgbox_type, should_wait_for_startup_keyframe,
        DisplayStartupController, DisplayStartupFrameAction, StartupRecoveryAction,
    };
    use crate::client::{DisplayActivation, DisplayMediaIntent};
    use crate::input::{MOUSE_TYPE_DOWN, MOUSE_TYPE_MOVE_RELATIVE};
    use crate::video_profile::{EffectiveMovieMode, VideoProfile};
    use hbb_common::message_proto::{message, KeyEvent, Message, MouseEvent, PointerDeviceEvent};
    use hbb_common::resource_policy::ResourceMode;
    use hbb_common::tokio::time::{Duration, Instant};

    /// In the background the host sends no sound. Back on screen it gets the user's own
    /// setting: sound that the user has switched off stays off.
    #[test]
    fn a_hidden_application_stops_the_sound_and_returns_the_users_setting() {
        use super::suspended_audio_option;
        use hbb_common::message_proto::option_message::BoolOption;

        assert_eq!(suspended_audio_option(true, false), BoolOption::Yes);
        assert_eq!(suspended_audio_option(true, true), BoolOption::Yes);
        assert_eq!(suspended_audio_option(false, false), BoolOption::No);
        assert_eq!(suspended_audio_option(false, true), BoolOption::Yes);
    }

    #[test]
    fn resource_mode_projects_movie_as_standard_without_buffering() {
        assert_eq!(
            effective_movie_mode_for_viewer(
                VideoProfile::Movie,
                true,
                true,
                ResourceMode::Normal,
            ),
            EffectiveMovieMode::Full
        );
        assert_eq!(
            effective_movie_mode_for_viewer(
                VideoProfile::Movie,
                true,
                true,
                ResourceMode::LowPower,
            ),
            EffectiveMovieMode::ResourceLimited
        );
        assert_eq!(
            effective_movie_mode_for_viewer(
                VideoProfile::Standard,
                false,
                false,
                ResourceMode::MinimizeGpu,
            ),
            EffectiveMovieMode::ResourceLimited
        );
    }

    #[test]
    fn retained_display_metadata_does_not_reset_decoder_but_resolution_change_does() {
        assert!(!super::display_metadata_requires_decoder_reset(
            true,
            Some((1920, 1080)),
            (1920, 1080)
        ));
        assert!(super::display_metadata_requires_decoder_reset(
            true,
            Some((1920, 1080)),
            (1280, 720)
        ));
        assert!(super::display_metadata_requires_decoder_reset(
            false,
            Some((1920, 1080)),
            (1920, 1080)
        ));
        assert!(super::display_metadata_requires_decoder_reset(
            true,
            None,
            (1920, 1080)
        ));
    }

    #[test]
    fn critical_input_retry_excludes_disposable_mouse_movement() {
        let mut message = Message::new();
        message.set_key_event(KeyEvent::new());
        assert!(is_critical_client_input(&message));

        message.set_pointer_device_event(PointerDeviceEvent::new());
        assert!(is_critical_client_input(&message));

        message.set_mouse_event(MouseEvent {
            mask: MOUSE_TYPE_DOWN,
            ..Default::default()
        });
        assert!(is_critical_client_input(&message));

        if let Some(message::Union::MouseEvent(event)) = message.union.as_mut() {
            event.mask = 0;
        }
        assert!(!is_critical_client_input(&message));

        if let Some(message::Union::MouseEvent(event)) = message.union.as_mut() {
            event.mask = MOUSE_TYPE_MOVE_RELATIVE;
        }
        assert!(!is_critical_client_input(&message));
    }

    #[test]
    fn critical_input_retry_only_recognizes_would_block() {
        let would_block = hbb_common::anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "full",
        ));
        assert!(is_would_block_error(&would_block));

        let broken_pipe = hbb_common::anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "closed",
        ));
        assert!(!is_would_block_error(&broken_pipe));
    }

    #[test]
    fn permission_response_dialogs_do_not_close_session_on_ok() {
        assert!(session_permission_response_msgbox_type(true).contains("custom"));
        assert!(session_permission_response_msgbox_type(false).contains("custom"));
    }

    #[test]
    fn startup_video_waits_for_keyframe_only_for_stamped_encoded_frames() {
        assert!(should_wait_for_startup_keyframe(2, Some((512, 1, false))));
        assert!(!should_wait_for_startup_keyframe(1, Some((4096, 1, true))));
        assert!(!should_wait_for_startup_keyframe(0, Some((512, 1, false))));
        assert!(!should_wait_for_startup_keyframe(2, None));
    }

    fn media_intent(generation: u64, displays: &[(usize, u64)]) -> DisplayMediaIntent {
        DisplayMediaIntent {
            logical_session_generation: 1,
            aggregate_generation: generation,
            replacement_display: None,
            displays: displays
                .iter()
                .map(|(display, activation_generation)| DisplayActivation {
                    display: *display,
                    generation: *activation_generation,
                    view_count: 1,
                })
                .collect(),
        }
    }

    #[test]
    fn first_frame_on_a_does_not_stop_b_startup_watchdog() {
        let start = Instant::now();
        let mut startup = DisplayStartupController::default();
        startup.reconcile(&media_intent(1, &[(0, 1), (1, 1)]));

        assert!(matches!(
            startup.observe_frame(0, 7, 1, Some((100, 1, true)), start),
            DisplayStartupFrameAction::Accept {
                first_for_display: true,
                ..
            }
        ));
        startup.displays.get_mut(&0).unwrap().recovery.decoded();
        assert!(startup.tick(true, true, false, start).is_empty());
        let actions = startup.tick(
            true,
            true,
            false,
            start + super::super::startup_recovery::FIRST_CAPTURE_RETRY,
        );

        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].0, 1);
        assert!(matches!(actions[0].1, StartupRecoveryAction::Capture));
    }

    #[test]
    fn a_keyframe_does_not_clear_b_startup_recovery() {
        let start = Instant::now();
        let mut startup = DisplayStartupController::default();
        startup.reconcile(&media_intent(1, &[(0, 1), (1, 1)]));

        assert!(matches!(
            startup.observe_frame(1, 8, 2, Some((100, 1, false)), start),
            DisplayStartupFrameAction::WaitForKeyframe
        ));
        assert!(matches!(
            startup.observe_frame(0, 7, 1, Some((100, 1, true)), start),
            DisplayStartupFrameAction::Accept { .. }
        ));
        assert_eq!(
            startup.observe_frame(
                1,
                8,
                3,
                Some((100, 1, false)),
                start + Duration::from_millis(375),
            ),
            DisplayStartupFrameAction::WaitForKeyframe
        );
    }

    #[test]
    fn retained_activation_keeps_its_startup_progress_across_newer_intent() {
        let start = Instant::now();
        let mut startup = DisplayStartupController::default();
        startup.reconcile(&media_intent(41, &[(0, 3), (1, 5)]));
        startup.observe_frame(1, 8, 1, Some((100, 1, true)), start);

        let retired = startup.reconcile(&media_intent(42, &[(0, 3), (1, 5), (2, 1)]));

        assert!(retired.is_empty());
        assert!(startup.displays.get(&1).unwrap().first_frame_received);
        assert!(!startup.displays.get(&2).unwrap().first_frame_received);
    }

    #[test]
    fn readded_display_gets_fresh_startup_state_and_rejects_old_activation() {
        let start = Instant::now();
        let mut startup = DisplayStartupController::default();
        startup.reconcile(&media_intent(1, &[(1, 4)]));
        startup.observe_frame(1, 8, 1, Some((100, 1, true)), start);
        assert_eq!(startup.reconcile(&media_intent(2, &[])), vec![1]);
        startup.reconcile(&media_intent(3, &[(1, 5)]));

        let state = startup.displays.get(&1).unwrap();
        assert_eq!(state.activation_generation, 5);
        assert!(!state.first_frame_received);
        assert_eq!(state.stream_id, 0);
    }

    #[test]
    fn delayed_older_stream_cannot_replace_the_current_display_stream() {
        let start = Instant::now();
        let mut startup = DisplayStartupController::default();
        startup.reconcile(&media_intent(1, &[(1, 4)]));
        assert!(matches!(
            startup.observe_frame(1, 9, 1, Some((100, 1, true)), start),
            DisplayStartupFrameAction::Accept { .. }
        ));

        assert_eq!(
            startup.observe_frame(
                1,
                8,
                20,
                Some((100, 1, true)),
                start + Duration::from_millis(1),
            ),
            DisplayStartupFrameAction::RejectStaleStream {
                expected_stream_id: 9,
            }
        );
        let state = startup.displays.get(&1).unwrap();
        assert_eq!(state.stream_id, 9);
        assert_eq!(
            state
                .render_stream_id
                .load(std::sync::atomic::Ordering::Acquire),
            9
        );
    }

    #[test]
    fn resume_resets_same_stream_startup_and_requires_a_fresh_keyframe() {
        let start = Instant::now();
        let mut startup = DisplayStartupController::default();
        startup.reconcile(&media_intent(1, &[(0, 7)]));
        assert!(matches!(
            startup.observe_frame(0, 42, 9, Some((100, 1, true)), start),
            DisplayStartupFrameAction::Accept {
                first_for_display: true,
                ..
            }
        ));

        assert_eq!(startup.reset_for_video_resume(), vec![(0, 42, 9)]);
        // A queued old keyframe must not reseed the new decoder, and a retry
        // before any new frames must retain the same resume watermark.
        assert_eq!(startup.reset_for_video_resume(), vec![(0, 42, 9)]);
        assert_eq!(
            startup.observe_frame(0, 42, 8, Some((100, 1, true)), start),
            DisplayStartupFrameAction::RejectRetiredFrame,
        );
        assert_eq!(
            startup.observe_frame(0, 41, 100, Some((100, 1, true)), start),
            DisplayStartupFrameAction::RejectStaleStream { expected_stream_id: 42 },
        );
        let state = startup.displays.get(&0).unwrap();
        assert_eq!(state.activation_generation, 7);
        assert_eq!(state.stream_id, 0);
        assert!(!state.first_frame_received);
        assert_eq!(
            state
                .render_stream_id
                .load(std::sync::atomic::Ordering::Acquire),
            0
        );
        assert_eq!(
            startup.observe_frame(0, 42, 10, Some((100, 1, false)), start),
            DisplayStartupFrameAction::WaitForKeyframe
        );
    }
}

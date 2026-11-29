// 24FPS (actually 23.976FPS) is what video professionals ages ago determined to be the
// slowest playback rate that still looks smooth enough to feel real.
// Our eyes can see a slight difference and even though 30FPS actually shows
// more information and is more realistic.
// 60FPS is commonly used in game, teamviewer 12 support this for video editing user.
// how to capture with mouse cursor:
// https://docs.microsoft.com/zh-cn/windows/win32/direct3ddxgi/desktop-dup-api?redirectedfrom=MSDN

// RECORD: The following Project has implemented audio capture, hardware codec and mouse cursor drawn.
// https://github.com/PHZ76/DesktopSharing

// dxgi memory leak issue
// https://stackoverflow.com/questions/47801238/memory-leak-in-creating-direct2d-device
// but per my test, it is more related to AcquireNextFrame,
// https://forums.developer.nvidia.com/t/dxgi-outputduplication-memory-leak-when-using-nv-but-not-amd-drivers/108582

// to-do:
// https://slhck.info/video/2017/03/01/rate-control.html

use super::{
    display_service::check_display_changed,
    service::ServiceTmpl,
    video_qos::{
        MovieCadenceController, MovieCadenceSample, VideoQoS, MOVIE_BOOTSTRAP_FPS,
        MOVIE_BOOTSTRAP_TIMEOUT,
    },
    *,
};
#[cfg(target_os = "linux")]
use crate::common::SimpleCallOnReturn;
#[cfg(target_os = "linux")]
use crate::platform::linux::is_x11;
#[cfg(any(windows, test))]
use crate::platform::windows_desktop::CaptureDesktopState;
use crate::privacy_mode::{get_privacy_mode_conn_id, INVALID_PRIVACY_MODE_CONN_ID};
#[cfg(windows)]
use crate::{
    platform::windows::{capture_desktop_state, is_process_consent_running},
    platform::windows_desktop::InputDesktopClassification,
    privacy_mode::{is_current_privacy_mode_impl, PRIVACY_MODE_IMPL_WIN_MAG},
    server::user_capture_helper::UserCaptureBackend,
    ui_interface::is_installed,
};
use hbb_common::{
    anyhow::anyhow,
    config,
    message_proto::option_message::CaptureBackend,
    resource_policy::ResourceMode,
    tokio::sync::{
        mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender},
        Mutex as TokioMutex,
    },
};
#[cfg(feature = "hwcodec")]
use scrap::hwcodec::{HwEncoderProfile, HwRamEncoder, HwRamEncoderConfig};
#[cfg(feature = "vram")]
use scrap::vram::{VRamEncoder, VRamEncoderConfig};
use scrap::{
    aom::AomEncoderConfig,
    codec::{Encoder, EncoderCfg, DEFAULT_ENCODER_FPS},
    record::{Recorder, RecorderContext},
    vpxcodec::{VpxEncoderConfig, VpxVideoCodecId},
    Capturer, CodecFormat, Display, EncodeInput, Pixfmt, TraitCapturer, TraitPixelBuffer,
};
#[cfg(windows)]
use std::sync::Once;
use std::{
    collections::HashSet,
    io::ErrorKind::WouldBlock,
    ops::{Deref, DerefMut},
    sync::atomic::{AtomicU64, Ordering as AtomicOrdering},
    time::{self, Duration, Instant},
};

pub const OPTION_REFRESH: &'static str = "refresh";
pub const OPTION_REFERENCE_REFRESH: &'static str = "reference-refresh";
const ENCODE_NO_VALID_FRAME: &str = "no valid frame";
const HW_ENCODER_WARMUP_TIMEOUT: Duration = Duration::from_secs(3);
const HOST_VIDEO_DIAG_INTERVAL: Duration = Duration::from_secs(5);
const HOST_VIDEO_DIAG_SAMPLE_CAPACITY: usize = 512;
const HQ_REFERENCE_REFRESH_BITRATE_MULTIPLIER: u32 = 3;
const HQ_REFERENCE_REFRESH_BITRATE_DIVISOR: u32 = 2;
const HQ_REFERENCE_REFRESH_COOLDOWN: Duration = Duration::from_secs(6);
// Per-connection recovery is already rate-limited. Keep only a short
// service-wide coalescing window so one lost refresh cannot create a 2s stall.
const DELIVERY_REFERENCE_REFRESH_COOLDOWN: Duration = Duration::from_millis(250);
const IN_PLACE_REFERENCE_REFRESH_TIMEOUT: Duration = Duration::from_secs(1);
/// The video service of a display is not restarted more often than this for a reference
/// refresh that no frame carries.
const STRANDED_REFRESH_RESTART_COOLDOWN: Duration = Duration::from_secs(3);
#[cfg(windows)]
const INSTALLED_SECURE_CAPTURE_HELPER_START_COOLDOWN: Duration = Duration::from_secs(5);
#[cfg(any(windows, test))]
const SECURE_DESKTOP_EXIT_DEBOUNCE: Duration = Duration::from_millis(500);
static NEXT_VIDEO_STREAM_ID: AtomicU64 = AtomicU64::new(1);

fn next_video_stream_id() -> u64 {
    let id = NEXT_VIDEO_STREAM_ID.fetch_add(1, AtomicOrdering::Relaxed);
    if id == 0 {
        NEXT_VIDEO_STREAM_ID.store(2, AtomicOrdering::Relaxed);
        1
    } else {
        id
    }
}

// Last started stream, for subscription diagnostics only; never a liveness signal.
pub(super) const OPTION_DIAGNOSTIC_STREAM_ID: &str = "diagnostic-stream-id";

fn stamp_video_frame(
    vf: &mut hbb_common::message_proto::VideoFrame,
    stream_id: u64,
    next_frame_id: &mut u64,
    capture_time_ms: i64,
) -> u64 {
    let frame_id = (*next_frame_id).max(1);
    *next_frame_id = frame_id.wrapping_add(1).max(1);
    vf.stream_id = stream_id;
    vf.frame_id = frame_id;
    vf.capture_time_ms = capture_time_ms.max(0) as u64;
    frame_id
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReferenceRefreshReason {
    StartupSafeEnded,
    SignificantBitrateIncrease,
    DeliveryRecovery,
    SecureDesktopTransition,
    MovieCadenceChange,
    SubscriberJoin,
}

#[derive(Debug, PartialEq, Eq)]
enum SubscriberJoinAction {
    Wait,
    Reference,
    Restart,
}

fn subscriber_join_action(
    pending: bool,
    has_encoded_frame: bool,
    replayable_frame: bool,
    started: &mut Option<Instant>,
    now: Instant,
) -> SubscriberJoinAction {
    if !pending {
        *started = None;
        SubscriberJoinAction::Wait
    } else if !has_encoded_frame {
        // Hardware encoders can consume several inputs before emitting their
        // first packet. An empty output is not a completed startup or a join.
        SubscriberJoinAction::Wait
    } else if !replayable_frame
        || started.is_some_and(|at| now.saturating_duration_since(at) >= Duration::from_secs(10))
    {
        SubscriberJoinAction::Restart
    } else if started.is_none() {
        *started = Some(now);
        SubscriberJoinAction::Reference
    } else {
        SubscriberJoinAction::Wait
    }
}

/// A reference refresh was asked for and nothing has been encoded since. An encoder that is
/// fed from RAM gets the last frame again and answers with a keyframe. A texture encoder
/// has no frame to repeat: on a screen that does not change the request stays unanswered
/// until a pixel moves, and the viewer that asked keeps a damaged or frozen picture. The
/// video service of the display is restarted instead; its first frame is a keyframe.
///
/// `unserved_since`: when the oldest refresh that no frame has carried was asked for.
fn stranded_refresh_needs_restart(
    texture_input: bool,
    has_encoded_frame: bool,
    unserved_since: Option<Instant>,
    last_restart: Option<Instant>,
    now: Instant,
) -> bool {
    // Before the first frame of this run there is nothing to refresh: it will be a keyframe.
    if !texture_input || !has_encoded_frame {
        return false;
    }
    let Some(since) = unserved_since else {
        return false;
    };
    now.saturating_duration_since(since) >= IN_PLACE_REFERENCE_REFRESH_TIMEOUT
        && !last_restart
            .is_some_and(|at| now.saturating_duration_since(at) < STRANDED_REFRESH_RESTART_COOLDOWN)
}

fn starts_with_keyframe(frame: &hbb_common::message_proto::VideoFrame) -> bool {
    use hbb_common::message_proto::video_frame::Union;
    match frame.union.as_ref() {
        Some(
            Union::Vp8s(frames)
            | Union::Vp9s(frames)
            | Union::Av1s(frames)
            | Union::H264s(frames)
            | Union::H265s(frames),
        ) => frames
            .frames
            .first()
            .is_some_and(|frame| frame.key && !frame.data.is_empty()),
        _ => false,
    }
}

#[derive(Debug)]
struct HqReferenceRefreshPolicy {
    startup_safe: bool,
    reference_bitrate: u32,
    last_refresh: Option<Instant>,
    last_delivery_refresh_attempt: Option<Instant>,
    delivery_refresh_pending: bool,
}

impl HqReferenceRefreshPolicy {
    fn new(startup_safe: bool, bitrate: u32) -> Self {
        Self {
            startup_safe,
            reference_bitrate: bitrate,
            last_refresh: None,
            last_delivery_refresh_attempt: None,
            delivery_refresh_pending: false,
        }
    }

    fn evaluate(
        &mut self,
        eligible: bool,
        startup_safe: bool,
        bitrate: u32,
        now: Instant,
    ) -> Option<ReferenceRefreshReason> {
        let startup_safe_ended = self.startup_safe && !startup_safe;
        self.startup_safe = startup_safe;
        if !eligible || startup_safe || bitrate == 0 {
            return None;
        }
        if startup_safe_ended {
            return Some(ReferenceRefreshReason::StartupSafeEnded);
        }
        let threshold = self
            .reference_bitrate
            .saturating_mul(HQ_REFERENCE_REFRESH_BITRATE_MULTIPLIER)
            / HQ_REFERENCE_REFRESH_BITRATE_DIVISOR;
        let cooldown_elapsed = self.last_refresh.map_or(true, |last_refresh| {
            now.duration_since(last_refresh) >= HQ_REFERENCE_REFRESH_COOLDOWN
        });
        if self.reference_bitrate > 0 && bitrate >= threshold && cooldown_elapsed {
            return Some(ReferenceRefreshReason::SignificantBitrateIncrease);
        }
        None
    }

    fn record_refresh(&mut self, bitrate: u32, now: Instant) {
        self.reference_bitrate = bitrate;
        self.last_refresh = Some(now);
        self.delivery_refresh_pending = false;
    }

    fn request_delivery_refresh(
        &mut self,
        requested: bool,
        now: Instant,
    ) -> Option<ReferenceRefreshReason> {
        if requested {
            self.delivery_refresh_pending = true;
        }
        if !self.delivery_refresh_pending {
            return None;
        }
        // A refresh that has just gone out covers the requests that follow it closely, for
        // all viewers. The caller passes a request on once, so one that arrives in that time
        // is kept and served when the time is over; it used to be forgotten. A refresh made
        // meanwhile for another reason serves it too (`record_refresh`).
        if self.last_refresh.is_some_and(|last_refresh| {
            now.saturating_duration_since(last_refresh) < DELIVERY_REFERENCE_REFRESH_COOLDOWN
        }) {
            return None;
        }
        if self
            .last_delivery_refresh_attempt
            .is_some_and(|last_attempt| {
                now.duration_since(last_attempt) < DELIVERY_REFERENCE_REFRESH_COOLDOWN
            })
        {
            return None;
        }
        self.last_delivery_refresh_attempt = Some(now);
        Some(ReferenceRefreshReason::DeliveryRecovery)
    }
}

/// How long the screen stays still before the Text profile sends it once more at its best
/// quality.
const TEXT_REFINE_IDLE: Duration = Duration::from_millis(500);

/// The Text profile lets the quality drop while much of the screen changes (the encoder goes
/// up to the upper quantizer of the bitrate target). Once the screen has been still for a
/// moment, the last frame is encoded once more with the quantizer held at the lower one: the
/// parts coded coarsely become sharp, and the parts that already are cost almost nothing (a
/// few hundred bytes after typing, tens of kilobytes after a change of the whole page).
#[derive(Debug, Default)]
struct TextIdleRefinement {
    last_frame_at: Option<Instant>,
    refined: bool,
}

impl TextIdleRefinement {
    fn frame_captured(&mut self, now: Instant) {
        self.last_frame_at = Some(now);
        self.refined = false;
    }

    /// Whether to refine now: once per still period, in the Text profile only.
    fn due(&mut self, text_profile: bool, now: Instant) -> bool {
        if !text_profile || self.refined {
            return false;
        }
        let Some(last_frame_at) = self.last_frame_at else {
            return false;
        };
        if now.saturating_duration_since(last_frame_at) < TEXT_REFINE_IDLE {
            return false;
        }
        self.refined = true;
        true
    }
}

#[derive(Clone, Copy, Debug)]
struct PendingReferenceRefresh {
    reason: ReferenceRefreshReason,
    requested_at: Instant,
    non_keyframe_frames: u32,
}

#[derive(Clone, Copy, Debug)]
struct QosUpdate {
    startup_safe: bool,
    ratio_changed: bool,
    previous_bitrate: u32,
    current_bitrate: u32,
    /// Text profile with grayscale on: drop the colour before encoding.
    text_grayscale: bool,
    /// The Text profile applies: libaom at the bitrate target.
    text_profile: bool,
}

fn capture_frame_label(frame: &scrap::Frame<'_>) -> &'static str {
    match frame {
        scrap::Frame::Texture(_) => "GPU texture frame",
        scrap::Frame::PixelBuffer(pixelbuffer) => match pixelbuffer.pixfmt() {
            Pixfmt::BGRA => "CPU BGRA frame",
            Pixfmt::RGBA => "CPU RGBA frame",
            Pixfmt::RGB565LE => "CPU RGB565 frame",
            Pixfmt::I420 => "CPU I420 frame",
            Pixfmt::NV12 => "CPU NV12 frame",
            Pixfmt::I444 => "CPU I444 frame",
        },
    }
}

#[cfg(any(windows, test))]
fn capture_backend_allows_user_helper_retry(preference: CaptureBackend) -> bool {
    matches!(
        preference,
        CaptureBackend::CaptureBackendAuto
            | CaptureBackend::CaptureBackendNotSet
            | CaptureBackend::CaptureBackendWgc
            | CaptureBackend::CaptureBackendDxgi
    )
}

/// Only an automatic backend may be walked down the startup ladder (WGC/DXGI
/// to magnifier to GDI) because the first frames did not come: on a static
/// desktop the first frames legitimately do not come, and a backend that was
/// chosen by hand must stay what was chosen.
#[cfg(any(windows, test))]
/// Whether the start-up fallback for a capturer that shows no image (the magnifier, then GDI)
/// may replace this capturer. Not a user capture helper: it has its own start-up handling (the
/// start-up timeout, the GDI start inside the helper), and its first frame comes later than
/// the four tries of this fallback. It used to be kept out as CPU-only; in texture mode it is
/// not CPU-only.
fn startup_no_image_fallback_applies(
    is_gdi: bool,
    is_cpu_only: bool,
    is_user_capture_helper: bool,
    preference: CaptureBackend,
) -> bool {
    !is_gdi && !is_cpu_only && !is_user_capture_helper && startup_fallback_permitted(preference)
}

fn startup_fallback_permitted(preference: CaptureBackend) -> bool {
    matches!(
        preference,
        CaptureBackend::CaptureBackendAuto | CaptureBackend::CaptureBackendNotSet
    )
}

type FrameFetchedNotifierSender = UnboundedSender<(i32, Option<Instant>)>;
type FrameFetchedNotifierReceiver = Arc<TokioMutex<UnboundedReceiver<(i32, Option<Instant>)>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct VideoStreamKey {
    source: VideoSource,
    display_idx: usize,
}

impl VideoStreamKey {
    fn new(source: VideoSource, display_idx: usize) -> Self {
        Self {
            source,
            display_idx,
        }
    }
}

lazy_static::lazy_static! {
    // When the video service of a display was last restarted for a stranded reference
    // refresh; by service name.
    static ref STRANDED_REFRESH_RESTARTS: Mutex<HashMap<String, Instant>> = Default::default();
}

lazy_static::lazy_static! {
    // Why a display is encoded in software although the session started with a hardware
    // encoder; for the quality monitor.
    static ref SOFTWARE_FALLBACK_REASONS: Mutex<super::encoder_ladder::RungFailures> =
        Default::default();
}

#[cfg(feature = "vram")]
lazy_static::lazy_static! {
    static ref TEXTURE_ENCODING_FAILURES: Mutex<super::encoder_ladder::RungFailures> =
        Default::default();
}

/// The texture encoder of this display failed: the next runs of its video service use the
/// hardware encoder through RAM instead, and the session keeps its codec.
#[cfg(feature = "vram")]
fn texture_encoding_failed(service: &str, reason: &str) {
    log::warn!(
        "video encoder ladder: service={}, GPU texture encoding is off for {} s, next is the hardware encoder through RAM: {}",
        service,
        super::encoder_ladder::RETRY_AFTER.as_secs(),
        reason
    );
    TEXTURE_ENCODING_FAILURES
        .lock()
        .unwrap()
        .record(service, reason.to_owned(), Instant::now());
}

/// The capturer can no longer feed a texture encoder: a user capture helper hands frames
/// over in RAM again (this display is encoded through RAM, and textures are tried again after
/// the ladder's pause), or another capturer fell back to GDI.
#[cfg(all(windows, feature = "vram"))]
fn leave_texture_encoding(service: &str, c: &CapturerInfo) {
    if c.is_user_capture_helper() {
        texture_encoding_failed(
            service,
            &c.texture_off_reason()
                .unwrap_or_else(|| "the capture helper hands frames over in RAM".into()),
        );
    } else {
        VRamEncoder::set_fallback_gdi(service.to_owned(), true);
    }
}

/// Why this display is not encoded from a GPU texture: the host option, or a recent failure.
/// Whether a user capture helper is offered shared textures, so that its frames reach a
/// texture encoder without a copy through RAM: unless `capture-helper-gpu-texture` is `N`,
/// unless texture encoding is off for the display, and only for the codecs a texture encoder
/// takes.
#[cfg(any(test, all(windows, feature = "vram")))]
fn helper_textures_wanted(option: &str, texture_encoding_off: bool, codec: CodecFormat) -> bool {
    option != "N" && !texture_encoding_off && matches!(codec, CodecFormat::H264 | CodecFormat::H265)
}

#[cfg(windows)]
fn user_helper_textures_wanted(display: usize) -> bool {
    #[cfg(feature = "vram")]
    {
        helper_textures_wanted(
            &Config::get_option(hbb_common::config::keys::OPTION_CAPTURE_HELPER_GPU_TEXTURE),
            texture_encoding_off_reason(&get_service_name(VideoSource::Monitor, display)).is_some(),
            Encoder::negotiated_codec(),
        )
    }
    #[cfg(not(feature = "vram"))]
    {
        let _ = display;
        false
    }
}

#[cfg(feature = "vram")]
fn texture_encoding_off_reason(service: &str) -> Option<String> {
    let failure = TEXTURE_ENCODING_FAILURES
        .lock()
        .unwrap()
        .reason(service, Instant::now());
    super::encoder_ladder::texture_off_reason(
        &Config::get_option(hbb_common::config::keys::OPTION_ENABLE_TEXTURE_ENCODE),
        failure,
    )
}

/// The hardware encoder of this run failed for good. A texture encoder steps down to the
/// hardware encoder through RAM and the session keeps its codec; anything else falls back
/// to software VP8 or VP9, as before. Returns what the next run encodes with, or `None`
/// when there is nothing to fall back to.
fn step_down_from_failed_encoder(
    _service: &str,
    _encoder: &Encoder,
    _reason: &str,
) -> Option<String> {
    #[cfg(feature = "vram")]
    if _encoder.input_texture() {
        texture_encoding_failed(_service, _reason);
        return Some("the hardware encoder through RAM".to_owned());
    }
    let fallback = Encoder::set_software_fallback_codec()?;
    hardware_encoding_failed(_service, _reason);
    Some(format!("{fallback:?}"))
}

/// The session goes on in software because its hardware encoder failed: remembered for the
/// quality monitor.
fn hardware_encoding_failed(service: &str, reason: &str) {
    SOFTWARE_FALLBACK_REASONS
        .lock()
        .unwrap()
        .record(service, reason.to_owned(), Instant::now());
}

lazy_static::lazy_static! {
    static ref FRAME_FETCHED_NOTIFIERS: Mutex<HashMap<VideoStreamKey, (FrameFetchedNotifierSender, FrameFetchedNotifierReceiver)>> = Mutex::new(HashMap::default());

    // (source, display_idx) -> set of conn id.
    // Used to record which connections need to be notified when
    // 1. A new frame is received from a web client.
    //   Because web client does not send the display index in message `VideoReceived`.
    // 2. The client is closing.
    static ref DISPLAY_CONN_IDS: Arc<Mutex<HashMap<VideoStreamKey, HashSet<i32>>>> = Default::default();
    pub static ref VIDEO_QOS: Arc<Mutex<VideoQoS>> = Default::default();
    // Serialize aggregate snapshots with the codec-side update. The QoS lock
    // is released before the codec setter runs, but concurrent login/close
    // callbacks must not apply an older aggregate after a newer one.
    static ref RESOURCE_MODE_REQUEST_UPDATE: Mutex<()> = Mutex::new(());
    static ref CAPTURE_BACKEND_PREFERENCE: Mutex<CaptureBackend> =
        Mutex::new(CaptureBackend::CaptureBackendAuto);
    pub static ref IS_UAC_RUNNING: Arc<Mutex<bool>> = Default::default();
    pub static ref IS_FOREGROUND_WINDOW_ELEVATED: Arc<Mutex<bool>> = Default::default();
    static ref SCREENSHOTS: Mutex<HashMap<usize, Screenshot>> = Default::default();
}

#[cfg(windows)]
lazy_static::lazy_static! {
    static ref LAST_INSTALLED_SECURE_CAPTURE_HELPER_START: std::sync::Mutex<Option<Instant>> =
        Default::default();
    static ref USER_CAPTURE_HELPERS:
        Arc<std::sync::Mutex<super::helper_retry::HelperCoordinator>> = Default::default();
}

struct Screenshot {
    sid: String,
    tx: Sender,
    restore_vram: bool,
}

#[inline]
pub fn notify_video_frame_fetched(
    source: VideoSource,
    display_idx: usize,
    conn_id: i32,
    frame_tm: Option<Instant>,
) {
    let key = VideoStreamKey::new(source, display_idx);
    if let Some(notifier) = FRAME_FETCHED_NOTIFIERS.lock().unwrap().get(&key) {
        notifier.0.send((conn_id, frame_tm)).ok();
    }
}

#[inline]
pub fn notify_video_frame_fetched_by_conn_id(conn_id: i32, frame_tm: Option<Instant>) {
    let stream_keys: Vec<VideoStreamKey> = {
        let display_conn_ids = DISPLAY_CONN_IDS.lock().unwrap();
        display_conn_ids
            .iter()
            .filter_map(|(stream_key, conn_ids)| {
                if conn_ids.contains(&conn_id) {
                    Some(*stream_key)
                } else {
                    None
                }
            })
            .collect()
    };
    let notifiers = FRAME_FETCHED_NOTIFIERS.lock().unwrap();
    for stream_key in stream_keys {
        if let Some(notifier) = notifiers.get(&stream_key) {
            notifier.0.send((conn_id, frame_tm)).ok();
        }
    }
}

pub fn set_capture_backend_preference(backend: CaptureBackend) {
    let normalized = match backend {
        CaptureBackend::CaptureBackendDxgi
        | CaptureBackend::CaptureBackendWgc
        | CaptureBackend::CaptureBackendWinMag
        | CaptureBackend::CaptureBackendGdi => backend,
        _ => CaptureBackend::CaptureBackendAuto,
    };
    let mut preference = CAPTURE_BACKEND_PREFERENCE.lock().unwrap();
    if *preference == normalized {
        return;
    }
    *preference = normalized;
    drop(preference);
    #[cfg(windows)]
    if capture_backend_allows_user_helper_retry(normalized) {
        reset_user_capture_helper_retry("capture backend requested");
    } else {
        disable_user_capture_helper_retry("manual capture backend requested");
    }
    log::info!("capture backend preference set to {:?}", normalized);
}

/// What a viewer's capture-backend option means for the host-wide preference.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CaptureBackendAction {
    /// Nothing to do: not set, or the default sent with every login.
    Ignore,
    /// The viewer went back to Auto after login: its earlier choice is dropped.
    Withdraw,
    /// An explicit backend: this viewer's choice.
    Request(CaptureBackend),
}

pub(crate) fn capture_backend_action(
    at_login: bool,
    requested: CaptureBackend,
) -> CaptureBackendAction {
    match requested {
        CaptureBackend::CaptureBackendNotSet => CaptureBackendAction::Ignore,
        // Every login carries Auto when the user never chose: that must not
        // undo what another viewer asked for.
        CaptureBackend::CaptureBackendAuto if at_login => CaptureBackendAction::Ignore,
        CaptureBackend::CaptureBackendAuto => CaptureBackendAction::Withdraw,
        explicit => CaptureBackendAction::Request(explicit),
    }
}

/// The preference in force for the live requests: the most recent explicit
/// one, Auto when there is none.
pub(crate) fn effective_capture_backend(requests: &[(i32, u64, CaptureBackend)]) -> CaptureBackend {
    requests
        .iter()
        .max_by_key(|(_, seq, _)| *seq)
        .map(|(_, _, backend)| *backend)
        .unwrap_or(CaptureBackend::CaptureBackendAuto)
}

lazy_static::lazy_static! {
    /// (connection id, sequence, explicit backend) of the viewers that asked.
    static ref CAPTURE_BACKEND_REQUESTS: Mutex<(u64, Vec<(i32, u64, CaptureBackend)>)> =
        Mutex::new((0, Vec::new()));
}

/// Applies one viewer's request. Returns whether the host-wide preference
/// changed (and with it, whether the video services must be restarted).
pub(crate) fn apply_capture_backend_action(conn_id: i32, action: CaptureBackendAction) -> bool {
    let mut state = CAPTURE_BACKEND_REQUESTS.lock().unwrap();
    let before = effective_capture_backend(&state.1);
    match action {
        CaptureBackendAction::Ignore => return false,
        CaptureBackendAction::Withdraw => state.1.retain(|(id, _, _)| *id != conn_id),
        CaptureBackendAction::Request(backend) => {
            state.0 += 1;
            let seq = state.0;
            state.1.retain(|(id, _, _)| *id != conn_id);
            state.1.push((conn_id, seq, backend));
        }
    }
    let after = effective_capture_backend(&state.1);
    drop(state);
    if before == after {
        return false;
    }
    set_capture_backend_preference(after);
    true
}

/// A closing connection no longer has a say.
pub(crate) fn withdraw_capture_backend_request(conn_id: i32) -> bool {
    apply_capture_backend_action(conn_id, CaptureBackendAction::Withdraw)
}

fn apply_resource_mode_request(requested: Option<ResourceMode>) -> bool {
    let Some(requested) = requested else {
        return false;
    };
    let previous = scrap::codec::host_resource_mode();
    // The codec worker owns the host setting and combines this request with
    // the persisted local host policy. Keep this call outside VIDEO_QOS so a
    // codec-side config read cannot be made while the QoS lock is held.
    Encoder::set_resource_mode(requested);
    previous != scrap::codec::host_resource_mode()
}

/// Apply one viewer's host resource-mode request.
///
/// Returns whether the effective host mode changed after the codec worker
/// combined the strongest live request with the local host configuration.
pub fn set_resource_mode_request(conn_id: i32, mode: ResourceMode) -> bool {
    let _update_guard = RESOURCE_MODE_REQUEST_UPDATE.lock().unwrap();
    let requested = {
        let mut video_qos = VIDEO_QOS.lock().unwrap();
        video_qos.set_resource_mode_request(conn_id, mode)
    };
    apply_resource_mode_request(requested)
}

/// Remove one viewer's host resource-mode request.
///
/// Other live viewers' requests remain in force. Returns whether the
/// effective host mode changed after withdrawal.
pub fn clear_resource_mode_request(conn_id: i32) -> bool {
    let _update_guard = RESOURCE_MODE_REQUEST_UPDATE.lock().unwrap();
    let requested = {
        let mut video_qos = VIDEO_QOS.lock().unwrap();
        video_qos.clear_resource_mode_request(conn_id)
    };
    apply_resource_mode_request(requested)
}

#[cfg(windows)]
fn reset_user_capture_helper_retry(reason: &str) {
    USER_CAPTURE_HELPERS.lock().unwrap().reset(true);
    log::info!("user capture helper coordinator reset: reason={reason}");
}

#[cfg(windows)]
fn disable_user_capture_helper_retry(reason: &str) {
    USER_CAPTURE_HELPERS.lock().unwrap().reset(false);
    log::info!("user capture helper coordinator disabled: reason={reason}");
}

#[cfg(windows)]
fn helper_key(
    owner: &mut super::helper_retry::HelperCoordinator,
    display: usize,
    backend: UserCaptureBackend,
) -> super::helper_retry::HelperKey {
    // Sample under the coordinator lock so concurrent capture threads cannot
    // publish an older observation after a newer desktop transition.
    let session = crate::platform::windows::get_current_process_session_id().unwrap_or(u32::MAX);
    let secure = crate::platform::windows::capture_desktop_state().persistent_secure_identity();
    super::helper_retry::HelperKey {
        desktop_generation: owner.observe_desktop(session, secure),
        display,
        backend: backend as u32,
    }
}

#[cfg(windows)]
fn queue_user_capture_helper_retry_if_due(display: usize, preference: CaptureBackend) -> bool {
    let mut owner = USER_CAPTURE_HELPERS.lock().unwrap();
    let backends: &[UserCaptureBackend] = match preference {
        CaptureBackend::CaptureBackendDxgi => &[UserCaptureBackend::Dxgi],
        CaptureBackend::CaptureBackendWgc => &[UserCaptureBackend::Wgc],
        _ => &[UserCaptureBackend::Wgc, UserCaptureBackend::Dxgi],
    };
    backends.iter().any(|backend| {
        let key = helper_key(&mut owner, display, *backend);
        owner.retry_due(key, Instant::now())
    })
}

#[cfg(windows)]
fn helper_startup_protects_refresh(display: usize) -> bool {
    let mut owner = USER_CAPTURE_HELPERS.lock().unwrap();
    let _ = helper_key(&mut owner, display, UserCaptureBackend::Wgc);
    owner.protects_refresh(display, Instant::now())
}

struct VideoFrameController {
    stream_key: VideoStreamKey,
    cur: Instant,
    send_conn_ids: HashSet<i32>,
    /// The runtime of the waits for the viewers' fetch. One was built for every wait, that is
    /// at least once a frame, also with nobody to wait for (26 us in a debug build).
    runtime: Option<tokio::runtime::Runtime>,
}

impl VideoFrameController {
    fn new(source: VideoSource, display_idx: usize) -> Self {
        Self {
            stream_key: VideoStreamKey::new(source, display_idx),
            cur: Instant::now(),
            send_conn_ids: HashSet::new(),
            runtime: Self::build_runtime(),
        }
    }

    fn build_runtime() -> Option<tokio::runtime::Runtime> {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => Some(runtime),
            Err(err) => {
                log::warn!("no runtime for the frame fetch waits: {err}");
                None
            }
        }
    }

    fn reset(&mut self) {
        self.send_conn_ids.clear();
    }

    fn set_send(&mut self, tm: Instant, conn_ids: HashSet<i32>) {
        if !conn_ids.is_empty() {
            self.cur = tm;
            self.send_conn_ids = conn_ids;
            DISPLAY_CONN_IDS
                .lock()
                .unwrap()
                .insert(self.stream_key, self.send_conn_ids.clone());
        }
    }

    fn delivery_ready(&self, fetched_conn_ids: &HashSet<i32>) -> bool {
        if self.send_conn_ids.is_empty() {
            return true;
        }
        let fetched_expected = self
            .send_conn_ids
            .iter()
            .filter(|id| fetched_conn_ids.contains(id))
            .count();
        fetched_expected == self.send_conn_ids.len()
            || (self.send_conn_ids.len() > 1 && fetched_expected > 0)
    }

    fn try_wait_next(&mut self, fetched_conn_ids: &mut HashSet<i32>, timeout_millis: u64) {
        if self.send_conn_ids.is_empty() {
            return;
        }
        if self.runtime.is_none() {
            self.runtime = Self::build_runtime();
        }
        let Some(runtime) = self.runtime.as_ref() else {
            // As a wait that timed out, so that the caller's loop does not spin.
            std::thread::sleep(Duration::from_millis(timeout_millis));
            return;
        };
        runtime.block_on(Self::wait_next(
            &self.stream_key,
            &self.send_conn_ids,
            fetched_conn_ids,
            timeout_millis,
        ));
    }

    async fn wait_next(
        stream_key: &VideoStreamKey,
        send_conn_ids: &HashSet<i32>,
        fetched_conn_ids: &mut HashSet<i32>,
        timeout_millis: u64,
    ) {
        let timeout_dur = Duration::from_millis(timeout_millis as u64);
        let receiver = {
            match FRAME_FETCHED_NOTIFIERS.lock().unwrap().get(stream_key) {
                Some(notifier) => notifier.1.clone(),
                None => {
                    return;
                }
            }
        };
        let mut receiver_guard = receiver.lock().await;
        match tokio::time::timeout(timeout_dur, receiver_guard.recv()).await {
            Err(_) => {
                // break if timeout
                // log::error!("blocking wait frame receiving timeout {}", timeout_millis);
            }
            Ok(Some((id, instant))) => {
                if let Some(tm) = instant {
                    log::trace!("Channel recv latency: {}", tm.elapsed().as_secs_f32());
                }
                if send_conn_ids.contains(&id) {
                    fetched_conn_ids.insert(id);
                }
            }
            Ok(None) => {
                // this branch would never be reached
            }
        }
        while !receiver_guard.is_empty() {
            if let Some((id, instant)) = receiver_guard.recv().await {
                if let Some(tm) = instant {
                    log::trace!("Channel recv latency: {}", tm.elapsed().as_secs_f32());
                }
                if send_conn_ids.contains(&id) {
                    fetched_conn_ids.insert(id);
                }
            }
        }
    }

    fn drain_available(&mut self, fetched_conn_ids: &mut HashSet<i32>) -> usize {
        if self.send_conn_ids.is_empty() {
            return 0;
        }
        let receiver = {
            match FRAME_FETCHED_NOTIFIERS
                .lock()
                .unwrap()
                .get(&self.stream_key)
            {
                Some(notifier) => notifier.1.clone(),
                None => return 0,
            }
        };
        let Ok(mut receiver_guard) = receiver.try_lock() else {
            return 0;
        };
        let mut drained = 0;
        while let Ok((id, _)) = receiver_guard.try_recv() {
            drained += 1;
            if self.send_conn_ids.contains(&id) {
                fetched_conn_ids.insert(id);
            }
        }
        drained
    }
}

/// The deadlines of the Standard path. It slept one period from `now`, a time taken after the
/// first part of the loop's work, so that work and the sleep's overshoot were added to every
/// period. Each deadline is now one period after the previous one; a loop more than a period
/// late starts again from its own time, so a stall is not followed by a burst of frames.
#[derive(Debug, Default)]
struct StandardLoopDeadline {
    last: Option<Instant>,
    period: Duration,
}

impl StandardLoopDeadline {
    /// The sleep at `at`, the end of a loop that measured its work from `started`.
    fn sleep_at(&mut self, started: Instant, at: Instant, period: Duration) -> Duration {
        let deadline = match self.last {
            Some(last) if self.period == period && at < last + period * 2 => last + period,
            _ => started + period,
        };
        self.last = Some(deadline);
        self.period = period;
        deadline.saturating_duration_since(at)
    }
}

fn standard_loop_deadline_enabled() -> bool {
    Config::get_option(hbb_common::config::keys::OPTION_STANDARD_LOOP_DEADLINE) != "N"
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct MoviePacerDecision {
    scheduled_at: Instant,
    missed_slots: u64,
}

#[derive(Debug)]
struct MovieFramePacer {
    period: Duration,
    next_deadline: Instant,
    skipped_slots: u64,
}

impl MovieFramePacer {
    fn new(fps: u32, now: Instant) -> Self {
        let fps = scrap::codec::normalized_encoder_fps(fps);
        Self {
            period: Duration::from_nanos(1_000_000_000 / u64::from(fps)),
            next_deadline: now,
            skipped_slots: 0,
        }
    }

    fn plan_at(&mut self, now: Instant) -> MoviePacerDecision {
        let mut scheduled_at = self.next_deadline;
        let mut missed_slots = 0;
        if now > scheduled_at {
            let late = now.saturating_duration_since(scheduled_at);
            missed_slots = late
                .as_nanos()
                .checked_div(self.period.as_nanos())
                .unwrap_or_default()
                .min(u128::from(u32::MAX)) as u32;
            if missed_slots > 0 {
                scheduled_at += self.period * missed_slots;
                self.skipped_slots = self.skipped_slots.saturating_add(u64::from(missed_slots));
            }
        }
        self.next_deadline = scheduled_at + self.period;
        MoviePacerDecision {
            scheduled_at,
            missed_slots: u64::from(missed_slots),
        }
    }

    fn wait_next(&mut self) -> MoviePacerDecision {
        let decision = self.plan_at(Instant::now());
        let now = Instant::now();
        if now < decision.scheduled_at {
            std::thread::sleep(decision.scheduled_at - now);
        }
        decision
    }

    fn set_fps(&mut self, fps: u32, now: Instant) {
        let fps = scrap::codec::normalized_encoder_fps(fps);
        self.period = Duration::from_nanos(1_000_000_000 / u64::from(fps));
        self.next_deadline = now + self.period;
    }
}

fn resource_mode_idle(mode: ResourceMode, last_changed_at: Instant, now: Instant) -> bool {
    mode.idle_fps().is_some() && now.saturating_duration_since(last_changed_at) >= mode.idle_after()
}

fn resource_mode_period(mode: ResourceMode, idle: bool) -> Option<Duration> {
    let fps = if idle {
        mode.idle_fps()
    } else {
        mode.active_fps_cap()
    }?;
    Some(Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1))))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct DurationSummary {
    p50_us: u64,
    p75_us: u64,
    p95_us: u64,
    max_us: u64,
}

#[derive(Debug, Default)]
struct DurationSamples {
    samples_us: Vec<u64>,
    next_index: usize,
}

impl DurationSamples {
    fn record(&mut self, duration: Duration) {
        let duration_us = u64::try_from(duration.as_micros()).unwrap_or(u64::MAX);
        if self.samples_us.len() < HOST_VIDEO_DIAG_SAMPLE_CAPACITY {
            self.samples_us.push(duration_us);
            return;
        }
        self.samples_us[self.next_index] = duration_us;
        self.next_index = (self.next_index + 1) % HOST_VIDEO_DIAG_SAMPLE_CAPACITY;
    }

    fn summary(&self) -> DurationSummary {
        if self.samples_us.is_empty() {
            return DurationSummary::default();
        }
        let mut sorted = self.samples_us.clone();
        sorted.sort_unstable();
        DurationSummary {
            p50_us: percentile_us(&sorted, 50),
            p75_us: percentile_us(&sorted, 75),
            p95_us: percentile_us(&sorted, 95),
            max_us: sorted.last().copied().unwrap_or_default(),
        }
    }
}

const MOVIE_CADENCE_SAMPLE_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct MovieHostCadenceMetrics {
    pipeline_p95_us: u64,
    pipeline_p75_us: u64,
    iterations: u64,
    missed_slots: u64,
}

#[derive(Debug)]
struct MovieHostCadenceWindow {
    started_at: Instant,
    iterations: u64,
    missed_slots: u64,
    capture: DurationSamples,
    pipeline: DurationSamples,
}

impl MovieHostCadenceWindow {
    fn new(now: Instant) -> Self {
        Self {
            started_at: now,
            iterations: 0,
            missed_slots: 0,
            capture: DurationSamples::default(),
            pipeline: DurationSamples::default(),
        }
    }

    fn record_iteration(&mut self) {
        self.iterations = self.iterations.saturating_add(1);
    }

    fn record_missed_slots(&mut self, missed_slots: u64) {
        self.missed_slots = self.missed_slots.saturating_add(missed_slots);
    }

    fn record_pipeline(&mut self, elapsed: Duration) {
        self.pipeline.record(elapsed);
    }

    fn record_capture(&mut self, elapsed: Duration) {
        self.capture.record(elapsed);
    }

    fn take_if_due(&mut self, now: Instant) -> Option<MovieHostCadenceMetrics> {
        if now.saturating_duration_since(self.started_at) < MOVIE_CADENCE_SAMPLE_INTERVAL {
            return None;
        }
        let capture = std::mem::take(&mut self.capture).summary();
        let pipeline = std::mem::take(&mut self.pipeline).summary();
        let metrics = MovieHostCadenceMetrics {
            pipeline_p95_us: capture.p95_us.saturating_add(pipeline.p95_us),
            pipeline_p75_us: capture.p75_us.saturating_add(pipeline.p75_us),
            iterations: self.iterations,
            missed_slots: self.missed_slots,
        };
        self.started_at = now;
        self.iterations = 0;
        self.missed_slots = 0;
        Some(metrics)
    }
}

fn percentile_us(sorted: &[u64], percentile: usize) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let rank = sorted.len().saturating_mul(percentile).saturating_add(99) / 100;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

struct HostVideoDiagnostics {
    last_log: Instant,
    last_loop_started: Option<Instant>,
    last_valid_capture: Option<Instant>,
    loop_iterations: usize,
    pacing_missed_slots: u64,
    encoder_recreations: u64,
    valid_capture: usize,
    invalid_capture: usize,
    would_block: usize,
    encode_calls: usize,
    repeat_encode_calls: usize,
    sent_batches: usize,
    sent_targets: usize,
    empty_send_results: usize,
    wait_frames: usize,
    wait_timeouts: usize,
    wait_total_ms: u128,
    wait_max_ms: u128,
    loop_intervals: DurationSamples,
    capture_intervals: DurationSamples,
    capture_calls: DurationSamples,
    encode_pipelines: DurationSamples,
    ack_waits: DurationSamples,
    loop_totals: DurationSamples,
}

impl HostVideoDiagnostics {
    fn new() -> Self {
        Self {
            last_log: Instant::now(),
            last_loop_started: None,
            last_valid_capture: None,
            loop_iterations: 0,
            pacing_missed_slots: 0,
            encoder_recreations: 0,
            valid_capture: 0,
            invalid_capture: 0,
            would_block: 0,
            encode_calls: 0,
            repeat_encode_calls: 0,
            sent_batches: 0,
            sent_targets: 0,
            empty_send_results: 0,
            wait_frames: 0,
            wait_timeouts: 0,
            wait_total_ms: 0,
            wait_max_ms: 0,
            loop_intervals: DurationSamples::default(),
            capture_intervals: DurationSamples::default(),
            capture_calls: DurationSamples::default(),
            encode_pipelines: DurationSamples::default(),
            ack_waits: DurationSamples::default(),
            loop_totals: DurationSamples::default(),
        }
    }

    fn record_loop_start(&mut self, now: Instant) {
        self.loop_iterations += 1;
        if let Some(previous) = self.last_loop_started.replace(now) {
            self.loop_intervals
                .record(now.saturating_duration_since(previous));
        }
    }

    fn record_valid_capture(&mut self, now: Instant) {
        self.valid_capture += 1;
        if let Some(previous) = self.last_valid_capture.replace(now) {
            self.capture_intervals
                .record(now.saturating_duration_since(previous));
        }
    }

    fn record_capture_call(&mut self, elapsed: Duration) {
        self.capture_calls.record(elapsed);
    }

    fn record_encode_pipeline(&mut self, elapsed: Duration) {
        self.encode_pipelines.record(elapsed);
    }

    fn record_loop_total(&mut self, elapsed: Duration) {
        self.loop_totals.record(elapsed);
    }

    fn record_pacing_missed_slots(&mut self, missed_slots: u64) {
        self.pacing_missed_slots = self.pacing_missed_slots.saturating_add(missed_slots);
    }

    fn record_encoder_recreation(&mut self) {
        self.encoder_recreations = self.encoder_recreations.saturating_add(1);
    }

    fn record_send_result(&mut self, send_conn_count: usize) {
        self.encode_calls += 1;
        if send_conn_count == 0 {
            self.empty_send_results += 1;
            return;
        }
        self.sent_batches += 1;
        self.sent_targets += send_conn_count;
    }

    fn record_wait(&mut self, expected: usize, fetched: usize, elapsed: Duration) {
        if expected == 0 {
            return;
        }
        let elapsed_ms = elapsed.as_millis();
        self.wait_frames += 1;
        self.wait_total_ms += elapsed_ms;
        self.wait_max_ms = self.wait_max_ms.max(elapsed_ms);
        self.ack_waits.record(elapsed);
        if fetched < expected {
            self.wait_timeouts += 1;
        }
    }

    fn maybe_log(
        &mut self,
        service_name: &str,
        source: VideoSource,
        display_idx: usize,
        negotiated_codec: CodecFormat,
        hardware: bool,
        bitrate: u32,
        quality: f32,
        spf: Duration,
        gdi: bool,
    ) {
        let window_elapsed = self.last_log.elapsed();
        if window_elapsed < HOST_VIDEO_DIAG_INTERVAL {
            return;
        }
        let target_fps = if spf.as_nanos() == 0 {
            0.0
        } else {
            1.0 / spf.as_secs_f64()
        };
        let wait_avg_ms = if self.wait_frames == 0 {
            0
        } else {
            self.wait_total_ms / self.wait_frames as u128
        };
        let window_secs = window_elapsed.as_secs_f64().max(f64::EPSILON);
        let loop_rate = self.loop_iterations as f64 / window_secs;
        let capture_fps = self.valid_capture as f64 / window_secs;
        let encoded_fps = self.sent_batches as f64 / window_secs;
        let loop_interval = self.loop_intervals.summary();
        let capture_interval = self.capture_intervals.summary();
        let capture_call = self.capture_calls.summary();
        let encode_pipeline = self.encode_pipelines.summary();
        let ack_wait = self.ack_waits.summary();
        let loop_total = self.loop_totals.summary();
        log::info!(
            "diag host fps: service={}, source={:?}, display_idx={}, codec={:?}, hardware={}, bitrate={}, quality={:.3}, target_fps={:.1}, loop_rate={:.1}, capture_fps={:.1}, encoded_fps={:.1}, pacing_missed_slots={}, encoder_recreations={}, gdi={}, valid_capture={}, invalid_capture={}, would_block={}, encode_calls={}, repeat_encode_calls={}, sent_batches={}, sent_targets={}, empty_send_results={}, wait_frames={}, wait_timeouts={}, wait_avg_ms={}, wait_max_ms={}, loop_interval_p50_us={}, loop_interval_p95_us={}, loop_interval_max_us={}, capture_interval_p50_us={}, capture_interval_p95_us={}, capture_interval_max_us={}, capture_call_p50_us={}, capture_call_p95_us={}, capture_call_max_us={}, encode_pipeline_p50_us={}, encode_pipeline_p95_us={}, encode_pipeline_max_us={}, ack_wait_p50_us={}, ack_wait_p95_us={}, ack_wait_max_us={}, loop_total_p50_us={}, loop_total_p95_us={}, loop_total_max_us={}",
            service_name,
            source,
            display_idx,
            negotiated_codec,
            hardware,
            bitrate,
            quality,
            target_fps,
            loop_rate,
            capture_fps,
            encoded_fps,
            self.pacing_missed_slots,
            self.encoder_recreations,
            gdi,
            self.valid_capture,
            self.invalid_capture,
            self.would_block,
            self.encode_calls,
            self.repeat_encode_calls,
            self.sent_batches,
            self.sent_targets,
            self.empty_send_results,
            self.wait_frames,
            self.wait_timeouts,
            wait_avg_ms,
            self.wait_max_ms,
            loop_interval.p50_us,
            loop_interval.p95_us,
            loop_interval.max_us,
            capture_interval.p50_us,
            capture_interval.p95_us,
            capture_interval.max_us,
            capture_call.p50_us,
            capture_call.p95_us,
            capture_call.max_us,
            encode_pipeline.p50_us,
            encode_pipeline.p95_us,
            encode_pipeline.max_us,
            ack_wait.p50_us,
            ack_wait.p95_us,
            ack_wait.max_us,
            loop_total.p50_us,
            loop_total.p95_us,
            loop_total.max_us
        );
        *self = Self::new();
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum VideoSource {
    #[default]
    Monitor,
    Camera,
}

impl VideoSource {
    pub fn service_name_prefix(&self) -> &'static str {
        match self {
            VideoSource::Monitor => "monitor",
            VideoSource::Camera => "camera",
        }
    }

    pub fn is_monitor(&self) -> bool {
        matches!(self, VideoSource::Monitor)
    }

    pub fn is_camera(&self) -> bool {
        matches!(self, VideoSource::Camera)
    }
}

#[derive(Clone)]
pub struct VideoService {
    sp: GenericService,
    idx: usize,
    source: VideoSource,
}

impl Deref for VideoService {
    type Target = ServiceTmpl<ConnInner>;

    fn deref(&self) -> &Self::Target {
        &self.sp
    }
}

impl DerefMut for VideoService {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.sp
    }
}

pub fn get_service_name(source: VideoSource, idx: usize) -> String {
    format!("{}{}", source.service_name_prefix(), idx)
}

pub fn new(source: VideoSource, idx: usize) -> GenericService {
    let stream_key = VideoStreamKey::new(source, idx);
    let _ = FRAME_FETCHED_NOTIFIERS
        .lock()
        .unwrap()
        .entry(stream_key)
        .or_insert_with(|| {
            let (tx, rx) = unbounded_channel();
            (tx, Arc::new(TokioMutex::new(rx)))
        });
    let vs = VideoService {
        sp: GenericService::new(get_service_name(source, idx), true),
        idx,
        source,
    };
    GenericService::run(&vs, run);
    vs.sp
}

#[cfg(any(windows, test))]
fn keep_privileged_stream_for_secure_transition(
    using_privileged_secure_capture: bool,
    secure_input_desktop: bool,
) -> bool {
    using_privileged_secure_capture && secure_input_desktop
}

#[cfg(any(windows, test))]
struct SecureDesktopHandoff {
    last_secure_seen: Instant,
}

#[cfg(any(windows, test))]
impl SecureDesktopHandoff {
    fn new(now: Instant) -> Self {
        Self {
            last_secure_seen: now,
        }
    }

    fn observe(&mut self, state: CaptureDesktopState, now: Instant) -> bool {
        // Thread attachment may lag behind the actual input desktop. It must
        // not keep resetting the timer that permits rebinding that thread.
        if state.persistent_secure_identity() {
            self.last_secure_seen = now;
            return false;
        }
        now.saturating_duration_since(self.last_secure_seen) >= SECURE_DESKTOP_EXIT_DEBOUNCE
    }
}

#[cfg(any(windows, test))]
fn stale_secure_capture_helper_on_user_desktop(
    portable_service_running: bool,
    desktop_state: CaptureDesktopState,
) -> bool {
    portable_service_running && desktop_state.allows_interactive_capture()
}

#[cfg(windows)]
fn should_use_user_capture_helper(
    portable_service_running: bool,
    privacy_mode_id: i32,
    backend: UserCaptureBackend,
    display: usize,
) -> Option<super::helper_retry::HelperAttemptLease> {
    let privacy_mode_ok = privacy_mode_id == INVALID_PRIVACY_MODE_CONN_ID;
    let is_root = crate::platform::is_root();
    let installed = is_installed();
    let desktop_state = crate::platform::windows::capture_desktop_state();
    let prerequisites_met = privacy_mode_ok
        && !portable_service_running
        && is_root
        && installed
        && !desktop_state.requires_secure_capture();
    let mut owner = USER_CAPTURE_HELPERS.lock().unwrap();
    let key = helper_key(&mut owner, display, backend);
    let attempt = prerequisites_met
        .then(|| owner.begin(key, Instant::now()))
        .flatten();
    let use_helper = attempt.is_some();
    let retry_state = owner.state(key);
    drop(owner);
    let mut blocked_by = Vec::new();
    if !privacy_mode_ok {
        blocked_by.push("privacy_mode");
    }
    if portable_service_running {
        blocked_by.push("portable_service");
    }
    if !is_root {
        blocked_by.push("not_service");
    }
    if !installed {
        blocked_by.push("not_installed");
    }
    if desktop_state.prelogin {
        blocked_by.push("prelogin");
    }
    if desktop_state.locked {
        blocked_by.push("locked");
    }
    if desktop_state.desktop_changed {
        blocked_by.push("desktop_changed");
    }
    if desktop_state.input_desktop.requires_secure_capture() {
        blocked_by.push(match desktop_state.input_desktop {
            InputDesktopClassification::NonDefault => "input_desktop_non_default",
            InputDesktopClassification::Unknown => "input_desktop_unknown",
            InputDesktopClassification::Default => "input_desktop_default",
        });
    }
    if desktop_state.logon_ui {
        blocked_by.push("logon_ui");
    }
    if prerequisites_met && attempt.is_none() {
        blocked_by.push(retry_state);
    }
    let blocked_by = if blocked_by.is_empty() {
        "none".to_owned()
    } else {
        blocked_by.join(",")
    };
    log::info!(
        "user capture helper decision: use_helper={}, backend={}, display={}, blocked_by={}, retry_state={}, key={:?}, attempt={:?}, privacy_mode_id={}, portable_service_running={}, is_root={}, installed={}, prelogin={}, locked={}, desktop_changed={}, logon_ui={}, input_desktop={}",
        use_helper,
        backend.as_str(),
        display,
        blocked_by,
        retry_state,
        key,
        attempt,
        privacy_mode_id,
        portable_service_running,
        is_root,
        installed,
        desktop_state.prelogin,
        desktop_state.locked,
        desktop_state.desktop_changed,
        desktop_state.logon_ui,
        desktop_state.input_desktop.as_str()
    );
    attempt.map(|token| {
        super::helper_retry::HelperAttemptLease::new(USER_CAPTURE_HELPERS.clone(), token)
    })
}

#[cfg(windows)]
fn can_use_direct_wgc(privacy_mode_id: i32) -> bool {
    privacy_mode_id == INVALID_PRIVACY_MODE_CONN_ID
        && !crate::platform::windows::capture_desktop_state().requires_secure_capture()
}

#[cfg(windows)]
fn create_wgc_priority_capturer(
    privacy_mode_id: i32,
    current: usize,
    portable_service_running: bool,
    width: usize,
    height: usize,
) -> ResultType<Box<dyn TraitCapturer>> {
    if let Some(attempt) = should_use_user_capture_helper(
        portable_service_running,
        privacy_mode_id,
        UserCaptureBackend::Wgc,
        current,
    ) {
        match crate::server::user_capture_helper::client::create_capturer(
            UserCaptureBackend::Wgc,
            current,
            width,
            height,
            user_helper_textures_wanted(current),
            attempt,
        ) {
            Ok(capturer) => {
                log::info!("Create capturer via user WGC helper");
                return Ok(capturer);
            }
            Err(err) => {
                log::warn!(
                    "Failed to create user WGC helper capturer, falling back to direct WGC: {}",
                    err
                );
            }
        }
    }

    if !can_use_direct_wgc(privacy_mode_id) {
        bail!("direct WGC is not valid for current desktop state");
    }
    if !scrap::CapturerWgc::is_supported() {
        bail!("WGC is not supported");
    }
    let mut displays = Display::all().with_context(|| "Failed to enumerate displays for WGC")?;
    if displays.len() <= current {
        bail!(
            "Failed to get display {} for WGC capturer, display_count={}",
            current,
            displays.len()
        );
    }
    let wgc_display = displays.remove(current);
    let capturer = scrap::CapturerWgc::new(wgc_display)
        .with_context(|| "Failed to create direct WGC capturer")?;
    log::info!("Create direct WGC capturer");
    Ok(Box::new(capturer))
}

#[cfg(windows)]
fn create_magnifier_priority_capturer(
    privacy_mode_id: i32,
    origin: (i32, i32),
    width: usize,
    height: usize,
) -> ResultType<Box<dyn TraitCapturer>> {
    if privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID {
        bail!("magnifier priority capture is skipped in privacy mode");
    }
    if !can_try_magnifier_fallback("auto_priority") {
        bail!("magnifier priority capture is not valid for current desktop state");
    }
    let mag = scrap::CapturerMag::new(origin, width, height)
        .with_context(|| "Failed to create magnifier capturer")?;
    log::info!(
        "Create magnifier capturer by priority: origin={:?}, width={}, height={}",
        origin,
        width,
        height
    );
    Ok(Box::new(mag))
}

#[cfg(windows)]
fn create_dxgi_priority_capturer(
    privacy_mode_id: i32,
    display: Display,
    current: usize,
    portable_service_running: bool,
) -> ResultType<Box<dyn TraitCapturer>> {
    let width = display.width();
    let height = display.height();
    if let Some(attempt) = should_use_user_capture_helper(
        portable_service_running,
        privacy_mode_id,
        UserCaptureBackend::Dxgi,
        current,
    ) {
        match crate::server::user_capture_helper::client::create_capturer(
            UserCaptureBackend::Dxgi,
            current,
            width,
            height,
            user_helper_textures_wanted(current),
            attempt,
        ) {
            Ok(capturer) => {
                log::info!(
                    "Create capturer via user DXGI helper: display={}, size={}x{}",
                    current,
                    width,
                    height
                );
                return Ok(capturer);
            }
            Err(err) => {
                log::warn!(
                    "Failed to create user DXGI helper capturer, falling back to direct dxgi|gdi: {}",
                    err
                );
            }
        }
    }
    log::debug!("Create direct capturer dxgi|gdi");
    crate::portable_service::client::create_capturer(current, display, portable_service_running)
}

#[cfg(any(windows, test))]
fn should_force_privileged_secure_capturer(
    portable_service_running: bool,
    installed_service_running: bool,
    desktop_state: CaptureDesktopState,
) -> bool {
    (portable_service_running || installed_service_running)
        && desktop_state.requires_secure_capture()
}

#[cfg(any(windows, test))]
fn secure_capture_helper_ready(
    portable_service_running: bool,
    installed_secure_helper_ready: bool,
) -> bool {
    portable_service_running || installed_secure_helper_ready
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowsCaptureRoute {
    SecureHelper,
    Auto,
    Manual(CaptureBackend),
}

#[cfg(any(windows, test))]
fn windows_capture_route(
    preference: CaptureBackend,
    secure_desktop_requires_helper: bool,
    directx_enabled: bool,
) -> WindowsCaptureRoute {
    if secure_desktop_requires_helper {
        return WindowsCaptureRoute::SecureHelper;
    }
    if !directx_enabled {
        // "DirectX capture" off means no DXGI and no WGC (both are Direct3D
        // based): the magnifier if it was asked for, GDI otherwise.
        return match preference {
            CaptureBackend::CaptureBackendWinMag => {
                WindowsCaptureRoute::Manual(CaptureBackend::CaptureBackendWinMag)
            }
            _ => WindowsCaptureRoute::Manual(CaptureBackend::CaptureBackendGdi),
        };
    }
    match preference {
        CaptureBackend::CaptureBackendDxgi
        | CaptureBackend::CaptureBackendWgc
        | CaptureBackend::CaptureBackendWinMag
        | CaptureBackend::CaptureBackendGdi => WindowsCaptureRoute::Manual(preference),
        CaptureBackend::CaptureBackendAuto | CaptureBackend::CaptureBackendNotSet => {
            WindowsCaptureRoute::Auto
        }
    }
}

#[cfg(windows)]
fn installed_service_can_use_secure_capture_helper() -> bool {
    crate::platform::is_root() && is_installed()
}

#[cfg(windows)]
fn ensure_installed_secure_capture_helper(desktop_state: CaptureDesktopState) -> bool {
    if !should_force_privileged_secure_capturer(
        false,
        installed_service_can_use_secure_capture_helper(),
        desktop_state,
    ) {
        return false;
    }
    if crate::portable_service::client::running() {
        return true;
    }
    if crate::portable_service::client::active() {
        log::debug!(
            "installed service secure desktop capture helper is still starting: lifecycle={:?}",
            crate::portable_service::client::lifecycle()
        );
        return false;
    }
    if !crate::portable_service::client::secure_capture_recovery_allowed() {
        log::error!(
            "installed service secure desktop capture helper recovery is exhausted; waiting for desktop state reset"
        );
        return false;
    }
    let now = Instant::now();
    {
        let mut last_start = LAST_INSTALLED_SECURE_CAPTURE_HELPER_START.lock().unwrap();
        if last_start.is_some_and(|last| {
            now.saturating_duration_since(last) < INSTALLED_SECURE_CAPTURE_HELPER_START_COOLDOWN
        }) {
            return false;
        }
        *last_start = Some(now);
    }
    match crate::portable_service::client::start_portable_service(
        crate::portable_service::client::StartPara::SecureDesktop,
    ) {
        Ok(()) => {
            log::info!(
                "installed service secure desktop capture helper started: prelogin={}, locked={}, desktop_changed={}, logon_ui={}, input_desktop={}",
                desktop_state.prelogin,
                desktop_state.locked,
                desktop_state.desktop_changed,
                desktop_state.logon_ui,
                desktop_state.input_desktop.as_str()
            );
            crate::portable_service::client::running()
        }
        Err(err) => {
            log::warn!(
                "failed to start installed service secure desktop capture helper: prelogin={}, locked={}, desktop_changed={}, logon_ui={}, input_desktop={}, err={}",
                desktop_state.prelogin,
                desktop_state.locked,
                desktop_state.desktop_changed,
                desktop_state.logon_ui,
                desktop_state.input_desktop.as_str(),
                err
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        capture_backend_allows_user_helper_retry, keep_privileged_stream_for_secure_transition,
        resource_mode_idle, resource_mode_period, secure_capture_helper_ready,
        should_force_privileged_secure_capturer, stale_secure_capture_helper_on_user_desktop,
        stamp_video_frame, windows_capture_route, DurationSamples, HqReferenceRefreshPolicy,
        MovieFramePacer, MovieHostCadenceWindow, ReferenceRefreshReason, SecureDesktopHandoff,
        VideoFrameController,
        VideoSource, VideoStreamKey, WindowsCaptureRoute, DELIVERY_REFERENCE_REFRESH_COOLDOWN,
        HOST_VIDEO_DIAG_SAMPLE_CAPACITY, HQ_REFERENCE_REFRESH_COOLDOWN,
        SECURE_DESKTOP_EXIT_DEBOUNCE,
    };
    use crate::platform::windows_desktop::{CaptureDesktopState, InputDesktopClassification};
    use hbb_common::message_proto::{option_message::CaptureBackend, VideoFrame};
    use hbb_common::resource_policy::ResourceMode;
    use std::{
        collections::HashSet,
        sync::{Arc, Mutex},
        time::{Duration, Instant},
    };

    #[test]
    fn test_privileged_secure_capture_routing_requires_secure_desktop() {
        let ordinary = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::Default,
        );
        assert!(!should_force_privileged_secure_capturer(
            false, false, ordinary
        ));
        assert!(!should_force_privileged_secure_capturer(
            true, false, ordinary
        ));

        for secure_state in [
            CaptureDesktopState::new(
                true,
                false,
                false,
                false,
                InputDesktopClassification::Default,
            ),
            CaptureDesktopState::new(
                false,
                true,
                false,
                false,
                InputDesktopClassification::Default,
            ),
            CaptureDesktopState::new(
                false,
                false,
                true,
                false,
                InputDesktopClassification::Default,
            ),
            CaptureDesktopState::new(
                false,
                false,
                false,
                true,
                InputDesktopClassification::Default,
            ),
            CaptureDesktopState::new(
                false,
                false,
                false,
                false,
                InputDesktopClassification::NonDefault,
            ),
            CaptureDesktopState::new(
                false,
                false,
                false,
                false,
                InputDesktopClassification::Unknown,
            ),
        ] {
            assert!(!should_force_privileged_secure_capturer(
                false,
                false,
                secure_state
            ));
            assert!(should_force_privileged_secure_capturer(
                true,
                false,
                secure_state
            ));
            assert!(should_force_privileged_secure_capturer(
                false,
                true,
                secure_state
            ));
        }
    }

    #[test]
    fn uac_identity_survives_thread_binding_restart_and_second_monitor() {
        let before_thread_binding = CaptureDesktopState::new(
            false,
            false,
            true,
            false,
            InputDesktopClassification::NonDefault,
        );
        assert!(before_thread_binding.requires_secure_capture());
        assert!(before_thread_binding.persistent_secure_identity());
        assert!(!stale_secure_capture_helper_on_user_desktop(
            true,
            before_thread_binding
        ));

        let after_thread_binding = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::NonDefault,
        );
        assert!(after_thread_binding.requires_secure_capture());
        assert!(after_thread_binding.persistent_secure_identity());
        assert_eq!(
            windows_capture_route(
                CaptureBackend::CaptureBackendWgc,
                should_force_privileged_secure_capturer(true, false, after_thread_binding),
                true,
            ),
            WindowsCaptureRoute::SecureHelper
        );
        assert!(!stale_secure_capture_helper_on_user_desktop(
            true,
            after_thread_binding
        ));

        let mut helper_coordinator = super::super::helper_retry::HelperCoordinator::default();
        let before_generation = helper_coordinator
            .observe_desktop(42, before_thread_binding.persistent_secure_identity());
        let after_binding_generation = helper_coordinator
            .observe_desktop(42, after_thread_binding.persistent_secure_identity());
        let second_monitor_generation = helper_coordinator
            .observe_desktop(42, after_thread_binding.persistent_secure_identity());
        assert_eq!(before_generation, after_binding_generation);
        assert_eq!(after_binding_generation, second_monitor_generation);

        let unknown = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::Unknown,
        );
        assert!(unknown.requires_secure_capture());
        assert!(!stale_secure_capture_helper_on_user_desktop(true, unknown));

        let attachment_only = CaptureDesktopState::new(
            false,
            false,
            true,
            false,
            InputDesktopClassification::Default,
        );
        assert!(attachment_only.requires_secure_capture());
        assert!(!attachment_only.persistent_secure_identity());

        let returned_to_default = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::Default,
        );
        assert!(returned_to_default.allows_interactive_capture());
        assert!(!returned_to_default.persistent_secure_identity());
        let normal_generation = helper_coordinator
            .observe_desktop(42, returned_to_default.persistent_secure_identity());
        assert_ne!(second_monitor_generation, normal_generation);
        assert!(stale_secure_capture_helper_on_user_desktop(
            true,
            returned_to_default
        ));
    }

    #[test]
    fn refresh_that_no_frame_carries_restarts_a_texture_encoder_after_the_timeout() {
        use super::{
            stranded_refresh_needs_restart, IN_PLACE_REFERENCE_REFRESH_TIMEOUT,
            STRANDED_REFRESH_RESTART_COOLDOWN,
        };
        let start = Instant::now();
        let timeout = IN_PLACE_REFERENCE_REFRESH_TIMEOUT;
        let cooldown = STRANDED_REFRESH_RESTART_COOLDOWN;
        let ms = Duration::from_millis;
        // (texture input, a frame was encoded, refresh unserved for, last restart ago, restart)
        let table = [
            // Nothing is asked for.
            (true, true, None, None, false),
            // Asked for, and the timeout has not passed: a changed pixel may still come.
            (true, true, Some(ms(0)), None, false),
            (true, true, Some(timeout - ms(1)), None, false),
            // The screen is still and the request has waited long enough.
            (true, true, Some(timeout), None, true),
            (true, true, Some(timeout * 5), None, true),
            // An encoder fed from RAM repeats its last frame; that path is not touched.
            (false, true, Some(timeout * 5), None, false),
            // Before the first frame of a run the next frame is a keyframe anyway.
            (true, false, Some(timeout * 5), None, false),
            // Not again right after a restart for the same reason...
            (true, true, Some(timeout), Some(ms(0)), false),
            (true, true, Some(timeout), Some(cooldown - ms(1)), false),
            // ...but again once the cooldown is over.
            (true, true, Some(timeout), Some(cooldown), true),
        ];
        // Far enough from the start of the process clock for the subtractions below.
        let now = start + Duration::from_secs(3_600);
        for (index, (texture, encoded, unserved_for, restart_ago, restart)) in
            table.into_iter().enumerate()
        {
            assert_eq!(
                stranded_refresh_needs_restart(
                    texture,
                    encoded,
                    unserved_for.map(|waited| now - waited),
                    restart_ago.map(|ago| now - ago),
                    now,
                ),
                restart,
                "row {index}"
            );
        }
    }

    #[test]
    fn subscriber_join_waits_for_encoder_warmup_and_bounds_reference_wait() {
        use super::{subscriber_join_action, SubscriberJoinAction::*};
        let now = Instant::now();
        let mut started = None;
        for second in 0..5 {
            assert_eq!(
                subscriber_join_action(
                    true,
                    false,
                    false,
                    &mut started,
                    now + Duration::from_secs(second)
                ),
                Wait
            );
        }
        assert_eq!(
            subscriber_join_action(true, true, true, &mut started, now),
            Reference
        );
        assert_eq!(
            subscriber_join_action(true, true, true, &mut started, now + Duration::from_secs(1)),
            Wait
        );
        assert_eq!(
            subscriber_join_action(
                true,
                true,
                true,
                &mut started,
                now + Duration::from_secs(10)
            ),
            Restart
        );
        assert_eq!(
            subscriber_join_action(false, true, true, &mut started, now),
            Wait
        );
        assert!(started.is_none());
        assert_eq!(
            subscriber_join_action(true, true, false, &mut started, now),
            Restart
        );
    }

    #[test]
    fn subscriber_join_requires_a_nonempty_leading_reference_frame() {
        use hbb_common::message_proto::{EncodedVideoFrame, EncodedVideoFrames};
        let key = EncodedVideoFrame {
            key: true,
            data: vec![1].into(),
            ..Default::default()
        };
        let delta = EncodedVideoFrame {
            key: false,
            data: vec![2].into(),
            ..Default::default()
        };
        let mut vf = VideoFrame::new();
        vf.set_vp9s(EncodedVideoFrames {
            frames: vec![delta.clone(), key.clone()],
            ..Default::default()
        });
        assert!(!super::starts_with_keyframe(&vf));
        vf.set_h264s(EncodedVideoFrames {
            frames: vec![key, delta],
            ..Default::default()
        });
        assert!(super::starts_with_keyframe(&vf));
        vf.set_h265s(EncodedVideoFrames {
            frames: vec![EncodedVideoFrame {
                key: true,
                ..Default::default()
            }],
            ..Default::default()
        });
        assert!(!super::starts_with_keyframe(&vf));
    }

    #[test]
    fn cached_cpu_reference_decodes_for_existing_and_new_viewer() {
        use scrap::{
            codec::{Encoder, EncoderCfg},
            EncodeInput, VpxDecoder, VpxDecoderConfig, VpxEncoderConfig, VpxVideoCodecId,
        };
        for codec in [VpxVideoCodecId::VP8, VpxVideoCodecId::VP9] {
            let config = EncoderCfg::VPX(VpxEncoderConfig {
                width: 64,
                height: 64,
                quality: 1.0,
                fps: 30,
                codec,
                keyframe_interval: None,
            });
            let mut encoder = Encoder::new(config.clone(), false).unwrap();
            let format = encoder.yuvfmt();
            let yuv = vec![128; format.v + format.stride[2] * format.h.div_ceil(2)];
            let initial = encoder
                .encode_to_message(EncodeInput::YUV(&yuv), 0)
                .unwrap();
            let payload = |frame: &VideoFrame| match frame.union.as_ref().unwrap() {
                hbb_common::message_proto::video_frame::Union::Vp8s(frames)
                | hbb_common::message_proto::video_frame::Union::Vp9s(frames) => {
                    frames.frames[0].data.clone()
                }
                _ => panic!("unexpected test codec"),
            };
            let mut existing = VpxDecoder::new(VpxDecoderConfig { codec }).unwrap();
            assert_eq!(existing.decode(&payload(&initial)).unwrap().count(), 1);
            // Production fallback replaces only the encoder, retaining capture,
            // cached YUV, stream/frame counters, and the existing decoder.
            if !encoder.request_keyframe() {
                encoder = super::recreate_encoder_at_quality(&config, false, 1.0).unwrap();
            }
            let reference = encoder
                .encode_to_message(EncodeInput::YUV(&yuv), 33)
                .unwrap();
            assert!(super::starts_with_keyframe(&reference));
            assert_eq!(existing.decode(&payload(&reference)).unwrap().count(), 1);
            let mut newcomer = VpxDecoder::new(VpxDecoderConfig { codec }).unwrap();
            assert_eq!(newcomer.decode(&payload(&reference)).unwrap().count(), 1);
        }
    }

    #[test]
    fn test_secure_capture_waits_for_authenticated_helper_readiness() {
        assert!(!secure_capture_helper_ready(false, false));
        assert!(secure_capture_helper_ready(true, false));
        assert!(secure_capture_helper_ready(false, true));
    }

    #[test]
    fn privileged_secure_capture_keeps_stream_only_while_secure_state_remains() {
        assert!(keep_privileged_stream_for_secure_transition(true, true));
        assert!(!keep_privileged_stream_for_secure_transition(false, true));
        assert!(!keep_privileged_stream_for_secure_transition(true, false));
        assert!(!keep_privileged_stream_for_secure_transition(false, false));
    }

    #[test]
    fn secure_capture_exit_stabilizes_while_video_thread_needs_rebinding() {
        let start = Instant::now();
        let secure = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::NonDefault,
        );
        let stale_thread = CaptureDesktopState::new(
            false,
            false,
            true,
            false,
            InputDesktopClassification::Default,
        );
        assert!(stale_thread.requires_secure_capture());
        let mut handoff = SecureDesktopHandoff::new(start);
        assert!(!handoff.observe(secure, start));
        assert!(!handoff.observe(stale_thread, start + SECURE_DESKTOP_EXIT_DEBOUNCE / 2));
        assert!(handoff.observe(stale_thread, start + SECURE_DESKTOP_EXIT_DEBOUNCE));
        // A repeated observation of the stale thread must not rearm the delay.
        assert!(handoff.observe(stale_thread, start + SECURE_DESKTOP_EXIT_DEBOUNCE * 2));

        let rebound = CaptureDesktopState {
            desktop_changed: false,
            ..stale_thread
        };
        assert!(rebound.allows_interactive_capture());
        // A Quick Support helper may stay alive for input while this stream
        // returns to ordinary capture after its own thread has rebound.
        assert!(!should_force_privileged_secure_capturer(true, false, rebound));
        assert!(!should_force_privileged_secure_capturer(false, true, rebound));
    }

    #[test]
    fn secure_capture_exit_rearms_when_uac_or_unknown_desktop_returns() {
        let start = Instant::now();
        let ordinary = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::Default,
        );
        for secure in [
            CaptureDesktopState::new(
                false,
                false,
                false,
                false,
                InputDesktopClassification::NonDefault,
            ),
            CaptureDesktopState::new(
                false,
                false,
                false,
                false,
                InputDesktopClassification::Unknown,
            ),
            CaptureDesktopState::new(
                true,
                false,
                false,
                false,
                InputDesktopClassification::Default,
            ),
            CaptureDesktopState::new(
                false,
                true,
                false,
                false,
                InputDesktopClassification::Default,
            ),
            CaptureDesktopState::new(
                false,
                false,
                false,
                true,
                InputDesktopClassification::Default,
            ),
        ] {
            let mut handoff = SecureDesktopHandoff::new(start);
            let reentry = start + SECURE_DESKTOP_EXIT_DEBOUNCE * 2;
            assert!(handoff.observe(ordinary, reentry));
            assert!(!handoff.observe(secure, reentry));
            assert!(!handoff.observe(ordinary, reentry + SECURE_DESKTOP_EXIT_DEBOUNCE / 2));
            assert!(handoff.observe(ordinary, reentry + SECURE_DESKTOP_EXIT_DEBOUNCE));
        }
    }

    #[test]
    fn stale_secure_capture_helper_is_stopped_only_on_interactive_desktop() {
        let ordinary = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::Default,
        );
        let secure = CaptureDesktopState::new(
            false,
            false,
            false,
            false,
            InputDesktopClassification::NonDefault,
        );
        assert!(stale_secure_capture_helper_on_user_desktop(true, ordinary));
        assert!(!stale_secure_capture_helper_on_user_desktop(true, secure));
        assert!(!stale_secure_capture_helper_on_user_desktop(
            false, ordinary
        ));
        assert!(!stale_secure_capture_helper_on_user_desktop(false, secure));
    }

    #[test]
    fn secure_capture_route_overrides_manual_backend() {
        assert_eq!(
            windows_capture_route(CaptureBackend::CaptureBackendWgc, true, true),
            WindowsCaptureRoute::SecureHelper
        );
        assert_eq!(
            windows_capture_route(CaptureBackend::CaptureBackendGdi, true, true),
            WindowsCaptureRoute::SecureHelper
        );
    }

    #[test]
    fn interactive_capture_route_preserves_manual_backend() {
        for backend in [
            CaptureBackend::CaptureBackendDxgi,
            CaptureBackend::CaptureBackendWgc,
            CaptureBackend::CaptureBackendWinMag,
            CaptureBackend::CaptureBackendGdi,
        ] {
            assert_eq!(
                windows_capture_route(backend, false, true),
                WindowsCaptureRoute::Manual(backend)
            );
        }
    }

    #[test]
    fn capture_backend_requests_follow_the_most_recent_explicit_choice() {
        use super::{capture_backend_action, effective_capture_backend, CaptureBackendAction::*};
        use CaptureBackend::*;
        // Login: Auto and NotSet change nothing.
        assert_eq!(capture_backend_action(true, CaptureBackendAuto), Ignore);
        assert_eq!(capture_backend_action(true, CaptureBackendNotSet), Ignore);
        // Later: Auto means "back to default", NotSet still nothing.
        assert_eq!(capture_backend_action(false, CaptureBackendAuto), Withdraw);
        assert_eq!(capture_backend_action(false, CaptureBackendNotSet), Ignore);
        // An explicit backend is a request whenever it arrives.
        for at_login in [true, false] {
            assert_eq!(
                capture_backend_action(at_login, CaptureBackendWgc),
                Request(CaptureBackendWgc)
            );
        }

        assert_eq!(effective_capture_backend(&[]), CaptureBackendAuto);
        let requests = [
            (1, 1, CaptureBackendWgc),
            (2, 2, CaptureBackendGdi),
            (3, 3, CaptureBackendWinMag),
        ];
        assert_eq!(effective_capture_backend(&requests), CaptureBackendWinMag);
        // The latest viewer leaving reveals the one before it.
        assert_eq!(effective_capture_backend(&requests[..2]), CaptureBackendGdi);
        assert_eq!(effective_capture_backend(&requests[..1]), CaptureBackendWgc);
    }

    #[test]
    fn a_login_with_the_default_does_not_restart_capture() {
        use super::{
            apply_capture_backend_action, capture_backend_action, withdraw_capture_backend_request,
        };
        use CaptureBackend::*;
        let conn_a = 9_001;
        let conn_b = 9_002;
        // A viewer asks for GDI: the preference changes once.
        assert!(apply_capture_backend_action(
            conn_a,
            capture_backend_action(false, CaptureBackendGdi)
        ));
        // A second viewer logs in with the default: nothing changes.
        assert!(!apply_capture_backend_action(
            conn_b,
            capture_backend_action(true, CaptureBackendAuto)
        ));
        // The same explicit choice again is not a change either.
        assert!(!apply_capture_backend_action(
            conn_a,
            capture_backend_action(false, CaptureBackendGdi)
        ));
        // It leaving restores the default, once.
        assert!(withdraw_capture_backend_request(conn_a));
        assert!(!withdraw_capture_backend_request(conn_a));
        assert!(!withdraw_capture_backend_request(conn_b));
    }

    #[test]
    fn forced_secure_capture_with_no_extra_flag_is_exactly_helper_and_secure_desktop() {
        // The magnifier error paths bail out when this is true; the branches
        // that used to follow them tested the same condition and could never
        // run. Pinned here so that they are not reintroduced.
        for helper_active in [false, true] {
            for desktop_state in [
                CaptureDesktopState::new(
                    false,
                    false,
                    false,
                    false,
                    InputDesktopClassification::Default,
                ),
                CaptureDesktopState::new(
                    true,
                    false,
                    false,
                    false,
                    InputDesktopClassification::Default,
                ),
                CaptureDesktopState::new(
                    false,
                    true,
                    false,
                    false,
                    InputDesktopClassification::Default,
                ),
            ] {
                assert_eq!(
                    should_force_privileged_secure_capturer(helper_active, false, desktop_state),
                    helper_active && desktop_state.requires_secure_capture()
                );
            }
        }
    }

    #[test]
    fn gdi_fallback_is_refused_for_a_privacy_mode_capturer() {
        use crate::privacy_mode::INVALID_PRIVACY_MODE_CONN_ID;
        assert!(super::gdi_fallback_allowed(INVALID_PRIVACY_MODE_CONN_ID));
        assert!(!super::gdi_fallback_allowed(1));
        assert!(!super::gdi_fallback_allowed(42));
    }

    #[test]
    fn a_user_capture_helper_is_not_replaced_by_the_no_image_fallback() {
        use CaptureBackend::*;
        // A direct DXGI or WGC capturer that shows no image is replaced, with Auto only.
        assert!(super::startup_no_image_fallback_applies(
            false,
            false,
            false,
            CaptureBackendAuto
        ));
        assert!(!super::startup_no_image_fallback_applies(
            false,
            false,
            false,
            CaptureBackendWgc
        ));
        assert!(!super::startup_no_image_fallback_applies(
            true,
            false,
            false,
            CaptureBackendAuto
        ));
        // The helper has its own start-up handling, whether it hands frames over in RAM or,
        // in texture mode, on the GPU (then it is not CPU-only).
        assert!(!super::startup_no_image_fallback_applies(
            false,
            true,
            true,
            CaptureBackendAuto
        ));
        assert!(!super::startup_no_image_fallback_applies(
            false,
            false,
            true,
            CaptureBackendAuto
        ));
    }

    #[test]
    fn only_an_automatic_backend_walks_the_startup_ladder() {
        use CaptureBackend::*;
        assert!(super::startup_fallback_permitted(CaptureBackendAuto));
        assert!(super::startup_fallback_permitted(CaptureBackendNotSet));
        for manual in [
            CaptureBackendWgc,
            CaptureBackendDxgi,
            CaptureBackendWinMag,
            CaptureBackendGdi,
        ] {
            assert!(!super::startup_fallback_permitted(manual), "{manual:?}");
        }
    }

    #[test]
    fn directx_off_never_routes_to_a_direct3d_backend() {
        for backend in [
            CaptureBackend::CaptureBackendNotSet,
            CaptureBackend::CaptureBackendAuto,
            CaptureBackend::CaptureBackendDxgi,
            CaptureBackend::CaptureBackendWgc,
            CaptureBackend::CaptureBackendGdi,
        ] {
            assert_eq!(
                windows_capture_route(backend, false, false),
                WindowsCaptureRoute::Manual(CaptureBackend::CaptureBackendGdi),
                "{backend:?}"
            );
        }
        // The magnifier does not use Direct3D and stays available.
        assert_eq!(
            windows_capture_route(CaptureBackend::CaptureBackendWinMag, false, false),
            WindowsCaptureRoute::Manual(CaptureBackend::CaptureBackendWinMag)
        );
        // The secure-desktop helper still comes first.
        assert_eq!(
            windows_capture_route(CaptureBackend::CaptureBackendWgc, true, false),
            WindowsCaptureRoute::SecureHelper
        );
    }

    #[test]
    fn unset_capture_route_uses_auto() {
        assert_eq!(
            windows_capture_route(CaptureBackend::CaptureBackendNotSet, false, true),
            WindowsCaptureRoute::Auto
        );
        assert_eq!(
            windows_capture_route(CaptureBackend::CaptureBackendAuto, false, true),
            WindowsCaptureRoute::Auto
        );
    }

    #[test]
    fn only_automatic_wgc_and_dxgi_preferences_retry_user_helper() {
        for backend in [
            CaptureBackend::CaptureBackendAuto,
            CaptureBackend::CaptureBackendNotSet,
            CaptureBackend::CaptureBackendWgc,
            CaptureBackend::CaptureBackendDxgi,
        ] {
            assert!(capture_backend_allows_user_helper_retry(backend));
        }
        assert!(!capture_backend_allows_user_helper_retry(
            CaptureBackend::CaptureBackendWinMag
        ));
        assert!(!capture_backend_allows_user_helper_retry(
            CaptureBackend::CaptureBackendGdi
        ));
    }

    #[test]
    fn video_frame_stamp_is_monotonic_and_capture_relative() {
        let mut next_frame_id = 1;
        let mut first = VideoFrame::new();
        let mut second = VideoFrame::new();

        assert_eq!(stamp_video_frame(&mut first, 17, &mut next_frame_id, 42), 1);
        assert_eq!(
            stamp_video_frame(&mut second, 17, &mut next_frame_id, 57),
            2
        );
        assert_eq!(
            (first.stream_id, first.frame_id, first.capture_time_ms),
            (17, 1, 42)
        );
        assert_eq!(
            (second.stream_id, second.frame_id, second.capture_time_ms),
            (17, 2, 57)
        );
    }

    #[test]
    fn duration_samples_report_percentiles_and_remain_bounded() {
        let mut samples = DurationSamples::default();
        for duration_us in 1..=100 {
            samples.record(Duration::from_micros(duration_us));
        }
        let summary = samples.summary();
        assert_eq!(
            (summary.p50_us, summary.p95_us, summary.max_us),
            (50, 95, 100)
        );

        for duration_us in 101..=(HOST_VIDEO_DIAG_SAMPLE_CAPACITY as u64 + 10) {
            samples.record(Duration::from_micros(duration_us));
        }
        assert_eq!(samples.samples_us.len(), HOST_VIDEO_DIAG_SAMPLE_CAPACITY);
        assert_eq!(
            samples.summary().max_us,
            HOST_VIDEO_DIAG_SAMPLE_CAPACITY as u64 + 10
        );
    }

    #[test]
    fn resource_mode_idle_transition_is_deadline_based() {
        let start = Instant::now();
        assert!(!resource_mode_idle(
            ResourceMode::LowPower,
            start,
            start + Duration::from_secs(2) - Duration::from_millis(1)
        ));
        assert!(resource_mode_idle(
            ResourceMode::LowPower,
            start,
            start + Duration::from_secs(2)
        ));
        assert!(!resource_mode_idle(
            ResourceMode::Normal,
            start,
            start + Duration::from_secs(20)
        ));
        assert_eq!(
            resource_mode_period(ResourceMode::LowPower, false),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            resource_mode_period(ResourceMode::LowPower, true),
            Some(Duration::from_millis(500))
        );
    }

    #[test]
    fn movie_pacer_uses_absolute_deadlines_with_bounded_catch_up() {
        let start = Instant::now();
        let mut pacer = MovieFramePacer::new(60, start);
        let period = pacer.period;

        let first = pacer.plan_at(start);
        assert_eq!(first.scheduled_at, start);
        assert_eq!(first.missed_slots, 0);

        let late_now = start + period * 3 + period / 2;
        let late = pacer.plan_at(late_now);
        assert_eq!(late.scheduled_at, start + period * 3);
        assert_eq!(late.missed_slots, 2);
        assert_eq!(pacer.skipped_slots, 2);

        let next = pacer.plan_at(late_now);
        assert_eq!(next.scheduled_at, start + period * 4);
        assert_eq!(next.missed_slots, 0);
        assert_eq!(next.scheduled_at - late.scheduled_at, period);
    }

    #[test]
    fn movie_pacer_does_not_drop_a_partially_elapsed_slot() {
        let start = Instant::now();
        let mut pacer = MovieFramePacer::new(60, start);
        let period = pacer.period;
        let first = pacer.plan_at(start);

        let late = pacer.plan_at(start + period + period / 2);
        assert_eq!(late.scheduled_at, start + period);
        assert_eq!(late.missed_slots, 0);

        let next = pacer.plan_at(start + period + period / 2);
        assert_eq!(next.scheduled_at - late.scheduled_at, period);
        assert_eq!(first.scheduled_at, start);
    }

    #[test]
    fn movie_host_window_combines_capture_and_encode_pressure() {
        let start = Instant::now();
        let mut window = MovieHostCadenceWindow::new(start);
        window.record_iteration();
        window.record_missed_slots(1);
        window.record_capture(Duration::from_millis(4));
        window.record_pipeline(Duration::from_millis(6));

        let metrics = window
            .take_if_due(start + Duration::from_millis(500))
            .unwrap();
        assert_eq!(metrics.pipeline_p95_us, 10_000);
        assert_eq!(metrics.pipeline_p75_us, 10_000);
        assert_eq!(metrics.iterations, 1);
        assert_eq!(metrics.missed_slots, 1);
    }

    #[test]
    fn frame_delivery_key_isolates_monitor_and_camera_indices() {
        let monitor = VideoStreamKey::new(VideoSource::Monitor, 0);
        let camera = VideoStreamKey::new(VideoSource::Camera, 0);
        let second_monitor = VideoStreamKey::new(VideoSource::Monitor, 1);

        assert_ne!(monitor, camera);
        assert_ne!(monitor, second_monitor);
    }

    #[test]
    fn shared_stream_advances_when_one_expected_viewer_fetches_frame() {
        let mut controller = VideoFrameController::new(VideoSource::Monitor, 0);
        controller.set_send(Instant::now(), [10, 20].into_iter().collect());

        assert!(!controller.delivery_ready(&HashSet::new()));
        assert!(controller.delivery_ready(&HashSet::from([10])));
        assert!(controller.delivery_ready(&HashSet::from([10, 20])));
        assert!(!controller.delivery_ready(&HashSet::from([99])));
    }

    #[test]
    fn single_viewer_stream_still_waits_for_its_viewer() {
        let mut controller = VideoFrameController::new(VideoSource::Monitor, 0);
        controller.set_send(Instant::now(), HashSet::from([10]));

        assert!(!controller.delivery_ready(&HashSet::new()));
        assert!(!controller.delivery_ready(&HashSet::from([99])));
        assert!(controller.delivery_ready(&HashSet::from([10])));
    }

    #[cfg(feature = "hwcodec")]
    #[test]
    fn normal_and_hq_switches_recreate_the_encoder_without_changing_format() {
        use super::encoder_settings_changed;
        use scrap::{
            codec::EncoderCfg,
            hwcodec::{HwEncoderProfile, HwRamEncoderConfig},
            CodecFormat,
        };

        for (name, format) in [
            ("h264_videotoolbox", CodecFormat::H264),
            ("hevc_nvenc", CodecFormat::H265),
        ] {
            for profile in [HwEncoderProfile::Default, HwEncoderProfile::HighQuality] {
                let config = EncoderCfg::HWRAM(HwRamEncoderConfig {
                    name: name.to_owned(),
                    mc_name: None,
                    width: 640,
                    height: 360,
                    quality: 1.0,
                    fps: 30,
                    keyframe_interval: None,
                    profile,
                });
                let current_hq = profile == HwEncoderProfile::HighQuality;
                assert!(!encoder_settings_changed(
                    format, format, &config, current_hq, false
                ));
                assert!(encoder_settings_changed(
                    format,
                    format,
                    &config,
                    !current_hq,
                    false
                ));
                assert!(encoder_settings_changed(
                    format,
                    CodecFormat::VP9,
                    &config,
                    current_hq,
                    false
                ));
            }
        }
    }

    /// The Text profile moves an AV1 session from the hardware encoder (NVENC, without palette
    /// and IntraBC) to libaom, and leaves libaom alone.
    #[cfg(feature = "hwcodec")]
    #[test]
    fn the_text_profile_switches_hardware_av1_to_libaom() {
        use super::encoder_settings_changed;
        use scrap::{
            aom::AomEncoderConfig,
            codec::EncoderCfg,
            hwcodec::{HwEncoderProfile, HwRamEncoderConfig},
            CodecFormat,
        };

        let nvenc = EncoderCfg::HWRAM(HwRamEncoderConfig {
            name: "av1_nvenc".to_owned(),
            mc_name: None,
            width: 2560,
            height: 1440,
            quality: 0.33,
            fps: 10,
            keyframe_interval: None,
            profile: HwEncoderProfile::Default,
        });
        let libaom = EncoderCfg::AOM(AomEncoderConfig {
            width: 2560,
            height: 1440,
            quality: 0.33,
            fps: 10,
            keyframe_interval: None,
        });
        let av1 = CodecFormat::AV1;
        assert!(encoder_settings_changed(av1, av1, &nvenc, false, true));
        assert!(!encoder_settings_changed(av1, av1, &libaom, false, true));
        // Outside the profile the hardware encoder stays.
        assert!(!encoder_settings_changed(av1, av1, &nvenc, false, false));
    }

    #[test]
    fn text_profile_ratio_is_the_bitrate_target_over_the_base() {
        use super::text_profile_ratio;
        // 2560x1440 has a base of 3000 kbit/s.
        assert!((text_profile_ratio(1_000, (2560, 1440)) - 1.0 / 3.0).abs() < 1e-4);
        // A smaller screen needs a larger share of its smaller base for the same target.
        assert!(text_profile_ratio(1_000, (1280, 720)) > text_profile_ratio(1_000, (2560, 1440)));
    }

    #[test]
    fn a_still_text_screen_is_refined_once() {
        use super::{TextIdleRefinement, TEXT_REFINE_IDLE};
        let start = Instant::now();
        let mut refinement = TextIdleRefinement::default();
        // Nothing captured yet.
        assert!(!refinement.due(true, start + TEXT_REFINE_IDLE));
        refinement.frame_captured(start);
        assert!(!refinement.due(true, start + TEXT_REFINE_IDLE / 2));
        // Outside the profile, never.
        assert!(!refinement.due(false, start + TEXT_REFINE_IDLE));
        assert!(refinement.due(true, start + TEXT_REFINE_IDLE));
        assert!(!refinement.due(true, start + TEXT_REFINE_IDLE * 4));
        // The screen changes and stops again: one more.
        let changed = start + TEXT_REFINE_IDLE * 5;
        refinement.frame_captured(changed);
        assert!(!refinement.due(true, changed + TEXT_REFINE_IDLE / 2));
        assert!(refinement.due(true, changed + TEXT_REFINE_IDLE));
    }

    #[test]
    fn the_text_profile_follows_the_network_but_not_the_quality_setting() {
        use super::text_profile_ratio_under_qos;
        let text = 1.0 / 3.0;
        // A healthy network: the target, whatever the hidden quality setting is.
        assert_eq!(text_profile_ratio_under_qos(text, 0.1, 0.1), text);
        assert_eq!(text_profile_ratio_under_qos(text, 2.0, 1.0), text);
        // The QoS has halved the ratio: half the target.
        assert!((text_profile_ratio_under_qos(text, 0.25, 0.5) - text / 2.0).abs() < 1e-6);
        assert_eq!(text_profile_ratio_under_qos(text, 0.5, 0.0), text);
    }

    #[test]
    fn hq_reference_refreshes_when_startup_safe_mode_ends() {
        let now = Instant::now();
        let mut policy = HqReferenceRefreshPolicy::new(true, 1_000);

        assert_eq!(policy.evaluate(true, true, 1_000, now), None);
        assert_eq!(
            policy.evaluate(true, false, 4_000, now),
            Some(ReferenceRefreshReason::StartupSafeEnded)
        );
        policy.record_refresh(4_000, now);
        assert_eq!(policy.evaluate(true, false, 4_000, now), None);
    }

    #[test]
    fn hq_reference_refresh_requires_material_bitrate_growth_and_cooldown() {
        let now = Instant::now();
        let mut policy = HqReferenceRefreshPolicy::new(false, 2_000);

        assert_eq!(policy.evaluate(true, false, 2_999, now), None);
        assert_eq!(
            policy.evaluate(true, false, 3_000, now),
            Some(ReferenceRefreshReason::SignificantBitrateIncrease)
        );
        policy.record_refresh(3_000, now);
        assert_eq!(policy.evaluate(true, false, 4_500, now), None);
        assert_eq!(
            policy.evaluate(true, false, 4_500, now + HQ_REFERENCE_REFRESH_COOLDOWN),
            Some(ReferenceRefreshReason::SignificantBitrateIncrease)
        );
    }

    #[test]
    fn hq_reference_refresh_policy_ignores_ineligible_encoder() {
        let now = Instant::now();
        let mut policy = HqReferenceRefreshPolicy::new(true, 1_000);

        assert_eq!(policy.evaluate(false, false, 4_000, now), None);
        assert_eq!(
            policy.evaluate(false, false, 8_000, now + Duration::from_secs(60)),
            None
        );
    }

    #[test]
    fn recent_success_coalesces_delivery_refresh_for_all_viewers() {
        let now = Instant::now();
        let mut policy = HqReferenceRefreshPolicy::new(false, 1_000);

        assert_eq!(
            policy.request_delivery_refresh(true, now),
            Some(ReferenceRefreshReason::DeliveryRecovery)
        );
        policy.record_refresh(1_000, now);
        assert_eq!(
            policy.request_delivery_refresh(true, now + Duration::from_millis(100)),
            None
        );
        assert_eq!(
            policy.request_delivery_refresh(true, now + DELIVERY_REFERENCE_REFRESH_COOLDOWN),
            Some(ReferenceRefreshReason::DeliveryRecovery)
        );
        policy.record_refresh(1_000, now + DELIVERY_REFERENCE_REFRESH_COOLDOWN);
        assert_eq!(
            policy.request_delivery_refresh(
                false,
                now + DELIVERY_REFERENCE_REFRESH_COOLDOWN + Duration::from_millis(1)
            ),
            None
        );
    }

    /// The capture loop passes a request on once and forgets it. One that arrives right
    /// after a refresh must be served when the cooldown is over, not lost.
    #[test]
    fn delivery_refresh_right_after_a_refresh_is_deferred_not_dropped() {
        let now = Instant::now();
        let mut policy = HqReferenceRefreshPolicy::new(false, 1_000);
        assert_eq!(
            policy.request_delivery_refresh(true, now),
            Some(ReferenceRefreshReason::DeliveryRecovery)
        );
        policy.record_refresh(1_000, now);

        assert_eq!(
            policy.request_delivery_refresh(true, now + Duration::from_millis(100)),
            None
        );
        // The request is not repeated by the caller.
        assert_eq!(
            policy.request_delivery_refresh(false, now + Duration::from_millis(200)),
            None
        );
        assert_eq!(
            policy.request_delivery_refresh(false, now + DELIVERY_REFERENCE_REFRESH_COOLDOWN),
            Some(ReferenceRefreshReason::DeliveryRecovery)
        );
        // Once served it is not served again.
        policy.record_refresh(1_000, now + DELIVERY_REFERENCE_REFRESH_COOLDOWN);
        assert_eq!(
            policy.request_delivery_refresh(false, now + DELIVERY_REFERENCE_REFRESH_COOLDOWN * 3),
            None
        );
    }

    #[test]
    fn failed_delivery_reference_refresh_remains_pending() {
        let now = Instant::now();
        let mut policy = HqReferenceRefreshPolicy::new(false, 1_000);

        assert_eq!(
            policy.request_delivery_refresh(true, now),
            Some(ReferenceRefreshReason::DeliveryRecovery)
        );
        assert_eq!(
            policy.request_delivery_refresh(false, now + DELIVERY_REFERENCE_REFRESH_COOLDOWN),
            Some(ReferenceRefreshReason::DeliveryRecovery)
        );
    }
}

#[cfg(windows)]
fn create_gdi_priority_capturer(current: usize) -> ResultType<Box<dyn TraitCapturer>> {
    let mut displays = Display::all().with_context(|| "Failed to enumerate displays for GDI")?;
    if displays.len() <= current {
        bail!(
            "Failed to get display {} for GDI capturer, display_count={}",
            current,
            displays.len()
        );
    }
    let display = displays.remove(current);
    let capturer =
        Capturer::new_gdi(display).with_context(|| "Failed to create fallback GDI capturer")?;
    if !capturer.is_gdi() {
        bail!("Failed to create fallback GDI capturer");
    }
    log::info!("Create GDI capturer by final priority fallback");
    Ok(Box::new(capturer))
}

#[cfg(windows)]
const PORTABLE_SYSTEM_HELPER_CAPTURE_BACKEND: &str = "Portable SYSTEM helper capture";

#[cfg(windows)]
fn create_privileged_secure_capturer(
    display: Display,
    current: usize,
) -> ResultType<Box<dyn TraitCapturer>> {
    if !crate::portable_service::client::ready_for_capture() {
        bail!(
            "secure desktop helper is not IPC-ready: lifecycle={:?}",
            crate::portable_service::client::lifecycle()
        );
    }
    // `true` forces the authenticated portable-service shared-memory route. Do not
    // pass this state through the interactive user WGC/DXGI helper selection.
    let capturer = crate::portable_service::client::create_capturer(current, display, true)?;
    if capturer.capture_backend() != PORTABLE_SYSTEM_HELPER_CAPTURE_BACKEND {
        bail!(
            "secure desktop capture refused non-privileged backend: {}",
            capturer.capture_backend()
        );
    }
    Ok(capturer)
}

#[cfg(windows)]
fn create_windows_capturer(
    privacy_mode_id: i32,
    display: Display,
    current: usize,
    portable_service_running: bool,
    preference: CaptureBackend,
) -> ResultType<Box<dyn TraitCapturer>> {
    let origin = display.origin();
    let width = display.width();
    let height = display.height();

    let desktop_state = capture_desktop_state();
    if !desktop_state.requires_secure_capture() {
        crate::portable_service::client::reset_secure_capture_recovery_failures(
            "interactive desktop selected",
        );
    }
    let installed_service_can_secure_capture = installed_service_can_use_secure_capture_helper();
    let secure_desktop_requires_helper = should_force_privileged_secure_capturer(
        portable_service_running,
        installed_service_can_secure_capture,
        desktop_state,
    );
    let installed_secure_helper_ready =
        if portable_service_running || !secure_desktop_requires_helper {
            false
        } else {
            ensure_installed_secure_capture_helper(desktop_state)
        };
    let directx_enabled = scrap::codec::enable_directx_capture();
    let minimize_gpu_requires_gdi = scrap::codec::host_resource_mode() == ResourceMode::MinimizeGpu
        && preference == CaptureBackend::CaptureBackendGdi;
    let route = windows_capture_route(preference, secure_desktop_requires_helper, directx_enabled);
    if route == WindowsCaptureRoute::SecureHelper {
        log::info!(
            "capture backend selected: privileged SYSTEM helper, requested={:?}, prelogin={}, locked={}, desktop_changed={}, logon_ui={}, input_desktop={}, portable_service_running={}, installed_service_can_secure_capture={}, installed_secure_helper_ready={}, lifecycle={:?}",
            preference,
            desktop_state.prelogin,
            desktop_state.locked,
            desktop_state.desktop_changed,
            desktop_state.logon_ui,
            desktop_state.input_desktop.as_str(),
            portable_service_running,
            installed_service_can_secure_capture,
            installed_secure_helper_ready,
            crate::portable_service::client::lifecycle()
        );
        if !secure_capture_helper_ready(portable_service_running, installed_secure_helper_ready) {
            bail!(
                "secure desktop helper is starting or unavailable: lifecycle={:?}",
                crate::portable_service::client::lifecycle()
            );
        }
        return create_privileged_secure_capturer(display, current);
    }

    if let WindowsCaptureRoute::Manual(requested) = route {
        let requested_result = match requested {
            CaptureBackend::CaptureBackendWgc => create_wgc_priority_capturer(
                privacy_mode_id,
                current,
                portable_service_running,
                width,
                height,
            ),
            CaptureBackend::CaptureBackendWinMag => {
                create_magnifier_priority_capturer(privacy_mode_id, origin, width, height)
            }
            CaptureBackend::CaptureBackendGdi => create_gdi_priority_capturer(current),
            CaptureBackend::CaptureBackendDxgi => (|| {
                let mut displays = Display::all()
                    .with_context(|| "Failed to enumerate displays for manual DXGI capture")?;
                if displays.len() <= current {
                    bail!(
                        "Failed to get display {} for manual DXGI capture, display_count={}",
                        current,
                        displays.len()
                    );
                }
                create_dxgi_priority_capturer(
                    privacy_mode_id,
                    displays.remove(current),
                    current,
                    portable_service_running,
                )
            })(),
            CaptureBackend::CaptureBackendAuto | CaptureBackend::CaptureBackendNotSet => {
                unreachable!("automatic capture routes are handled separately")
            }
        };
        match requested_result {
            Ok(capturer) => {
                log::info!(
                    "capture manual backend selected: requested={:?}, effective={}",
                    requested,
                    capturer.capture_backend()
                );
                return Ok(capturer);
            }
            Err(err) => {
                if minimize_gpu_requires_gdi {
                    log::warn!(
                        "MinimizeGpu GDI capture failed; refusing GPU backend fallback: {}",
                        err
                    );
                    return Err(err).context("MinimizeGpu requires GDI capture");
                }
                log::warn!(
                    "capture manual backend failed; falling back to Auto: requested={:?}, err={}",
                    requested,
                    err
                );
                if !directx_enabled {
                    // The Auto ladder starts with WGC and DXGI, which the option
                    // switched off: only GDI is left to try.
                    return create_gdi_priority_capturer(current);
                }
            }
        }
    }

    log::info!(
        "capture auto backend priority requested: display={}, size={}x{}, priority=WGC,WinMag,DXGI,GDI",
        current,
        width,
        height
    );

    match create_wgc_priority_capturer(
        privacy_mode_id,
        current,
        portable_service_running,
        width,
        height,
    ) {
        Ok(capturer) => {
            log::info!("capture auto backend selected: WGC");
            return Ok(capturer);
        }
        Err(err) => {
            log::info!("capture auto backend WGC skipped: {}", err);
        }
    }

    match create_magnifier_priority_capturer(privacy_mode_id, origin, width, height) {
        Ok(capturer) => {
            log::info!("capture auto backend selected: WinMag");
            return Ok(capturer);
        }
        Err(err) => {
            log::info!("capture auto backend WinMag skipped: {}", err);
        }
    }

    match create_dxgi_priority_capturer(privacy_mode_id, display, current, portable_service_running)
    {
        Ok(capturer) => {
            log::info!(
                "capture auto backend selected: {}",
                capturer.capture_backend()
            );
            Ok(capturer)
        }
        Err(dxgi_err) => {
            log::warn!("capture auto backend DXGI/GDI failed: {}", dxgi_err);
            create_gdi_priority_capturer(current)
        }
    }
}

fn create_capturer(
    privacy_mode_id: i32,
    display: Display,
    current: usize,
    portable_service_running: bool,
    capture_backend_preference: CaptureBackend,
) -> ResultType<Box<dyn TraitCapturer>> {
    #[cfg(not(windows))]
    let _ = (
        current,
        portable_service_running,
        capture_backend_preference,
    );
    #[cfg(not(windows))]
    let c: Option<Box<dyn TraitCapturer>> = None;
    #[cfg(windows)]
    let mut c: Option<Box<dyn TraitCapturer>> = None;
    if privacy_mode_id > 0 {
        #[cfg(windows)]
        {
            if let Some(c1) = crate::privacy_mode::win_mag::create_capturer(
                privacy_mode_id,
                display.origin(),
                display.width(),
                display.height(),
            )? {
                c = Some(Box::new(c1));
            }
        }
    }

    match c {
        Some(c1) => return Ok(c1),
        None => {
            #[cfg(windows)]
            {
                return create_windows_capturer(
                    privacy_mode_id,
                    display,
                    current,
                    portable_service_running,
                    capture_backend_preference,
                );
            }
            #[cfg(not(windows))]
            {
                log::debug!("Create capturer from scrap");
                return Ok(Box::new(
                    Capturer::new(display).with_context(|| "Failed to create capturer")?,
                ));
            }
        }
    };
}

// This function works on privacy mode. Windows only for now.
pub fn test_create_capturer(
    privacy_mode_id: i32,
    display_idx: usize,
    timeout_millis: u64,
) -> String {
    let test_begin = Instant::now();
    loop {
        let err = match Display::all() {
            Ok(mut displays) => {
                if displays.len() <= display_idx {
                    anyhow!(
                        "Failed to get display {}, the displays' count is {}",
                        display_idx,
                        displays.len()
                    )
                } else {
                    let display = displays.remove(display_idx);
                    match create_capturer(
                        privacy_mode_id,
                        display,
                        display_idx,
                        false,
                        CaptureBackend::CaptureBackendAuto,
                    ) {
                        Ok(_) => return "".to_owned(),
                        Err(e) => e,
                    }
                }
            }
            Err(e) => e.into(),
        };
        if test_begin.elapsed().as_millis() >= timeout_millis as _ {
            return err.to_string();
        }
        std::thread::sleep(Duration::from_millis(300));
    }
}

// Note: This function is extremely expensive, do not call it frequently.
#[cfg(windows)]
fn check_uac_switch(privacy_mode_id: i32, capturer_privacy_mode_id: i32) -> ResultType<()> {
    if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
        && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
    {
        if !is_installed() {
            if privacy_mode_id != capturer_privacy_mode_id {
                if !is_process_consent_running()? {
                    bail!("consent.exe is not running");
                }
            }
            if is_process_consent_running()? {
                bail!("consent.exe is running");
            }
        }
    }
    Ok(())
}

pub(super) struct CapturerInfo {
    pub origin: (i32, i32),
    pub width: usize,
    pub height: usize,
    pub ndisplay: usize,
    pub current: usize,
    pub privacy_mode_id: i32,
    pub _capturer_privacy_mode_id: i32,
    pub capturer: Box<dyn TraitCapturer>,
}

impl Deref for CapturerInfo {
    type Target = Box<dyn TraitCapturer>;

    fn deref(&self) -> &Self::Target {
        &self.capturer
    }
}

impl DerefMut for CapturerInfo {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.capturer
    }
}

fn get_capturer_monitor(
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    #[cfg(target_os = "linux")]
    {
        if !is_x11() {
            return super::wayland::get_capturer_for_display(current);
        }
    }

    let mut displays = Display::all()?;
    let ndisplay = displays.len();
    if ndisplay <= current {
        bail!(
            "Failed to get display {}, displays len: {}",
            current,
            ndisplay
        );
    }

    let display = displays.remove(current);

    #[cfg(target_os = "linux")]
    if let Display::X11(inner) = &display {
        if let Err(err) = inner.get_shm_status() {
            log::warn!(
                "MIT-SHM extension not working properly on select X11 server: {:?}",
                err
            );
        }
    }

    let (origin, width, height) = (display.origin(), display.width(), display.height());
    let name = display.name();
    log::debug!(
        "#displays={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ndisplay,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        &name,
    );

    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    #[cfg(not(windows))]
    let capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    let mut capturer_privacy_mode_id = privacy_mode_id;
    #[cfg(windows)]
    {
        if capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID
            && is_current_privacy_mode_impl(PRIVACY_MODE_IMPL_WIN_MAG)
        {
            if crate::platform::windows::capture_desktop_state().requires_secure_capture() {
                log::warn!(
                    "WinMag privacy capture disabled on secure desktop; using normal service capture"
                );
                capturer_privacy_mode_id = INVALID_PRIVACY_MODE_CONN_ID;
            }
            if !is_installed() {
                if is_process_consent_running()? {
                    capturer_privacy_mode_id = INVALID_PRIVACY_MODE_CONN_ID;
                }
            }
        }
    }
    log::debug!(
        "Try create capturer with capturer privacy mode id {}",
        capturer_privacy_mode_id,
    );

    if privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID {
        if privacy_mode_id != capturer_privacy_mode_id {
            log::info!(
                "In privacy mode, but current desktop requires normal service capture for now"
            );
        } else {
            log::info!("In privacy mode, the peer side cannot watch the screen");
        }
    }
    let capture_backend_preference =
        if scrap::codec::host_resource_mode() == ResourceMode::MinimizeGpu {
            // MinimizeGpu's GDI preference is a per-service effective choice. Do
            // not overwrite the viewer-selected host preference; secure desktop
            // and privacy-mode routes still take precedence inside create_capturer.
            CaptureBackend::CaptureBackendGdi
        } else {
            *CAPTURE_BACKEND_PREFERENCE.lock().unwrap()
        };
    let capturer = create_capturer(
        capturer_privacy_mode_id,
        display,
        current,
        portable_service_running,
        capture_backend_preference,
    )?;
    let c = CapturerInfo {
        origin,
        width,
        height,
        ndisplay,
        current,
        privacy_mode_id,
        _capturer_privacy_mode_id: capturer_privacy_mode_id,
        capturer,
    };
    Ok(c)
}

fn get_capturer_camera(current: usize) -> ResultType<CapturerInfo> {
    let cameras = camera::Cameras::get_sync_cameras();
    let ncamera = cameras.len();
    if ncamera <= current {
        bail!("Failed to get camera {}, cameras len: {}", current, ncamera,);
    }
    let Some(camera) = cameras.get(current) else {
        bail!(
            "Camera of index {} doesn't exist or platform not supported",
            current
        );
    };
    let capturer = camera::Cameras::get_capturer(current)?;
    let (width, height) = (camera.width as usize, camera.height as usize);
    let origin = (camera.x as i32, camera.y as i32);
    let name = &camera.name;
    let privacy_mode_id = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    let _capturer_privacy_mode_id = privacy_mode_id;
    log::debug!(
        "#cameras={}, current={}, origin: {:?}, width={}, height={}, cpus={}/{}, name:{}",
        ncamera,
        current,
        &origin,
        width,
        height,
        num_cpus::get_physical(),
        num_cpus::get(),
        name,
    );
    return Ok(CapturerInfo {
        origin,
        width,
        height,
        ndisplay: ncamera,
        current,
        privacy_mode_id,
        _capturer_privacy_mode_id: privacy_mode_id,
        capturer,
    });
}
fn get_capturer(
    source: VideoSource,
    current: usize,
    portable_service_running: bool,
) -> ResultType<CapturerInfo> {
    match source {
        VideoSource::Monitor => get_capturer_monitor(current, portable_service_running),
        VideoSource::Camera => get_capturer_camera(current),
    }
}

#[cfg(windows)]
fn can_try_magnifier_fallback(reason: &str) -> bool {
    let desktop_state = crate::platform::windows::capture_desktop_state();
    let local_system = crate::platform::is_root();
    let can_try =
        !desktop_state.requires_secure_capture() && !(local_system && desktop_state.locked);
    if !can_try {
        log::info!(
            "capture magnifier fallback skipped: reason={}, prelogin={}, locked={}, desktop_changed={}, logon_ui={}, local_system={}",
            reason,
            desktop_state.prelogin,
            desktop_state.locked,
            desktop_state.desktop_changed,
            desktop_state.logon_ui,
            local_system
        );
    }
    can_try
}

#[cfg(windows)]
fn try_set_magnifier_fallback(c: &mut CapturerInfo, reason: &str) -> bool {
    if c._capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID || c.is_mag() {
        return false;
    }
    if !can_try_magnifier_fallback(reason) {
        return false;
    }
    match scrap::CapturerMag::new(c.origin, c.width, c.height) {
        Ok(mag) => {
            c.capturer = Box::new(mag);
            log::info!(
                "capture magnifier fallback enabled: reason={}, origin={:?}, width={}, height={}",
                reason,
                c.origin,
                c.width,
                c.height
            );
            true
        }
        Err(err) => {
            log::warn!(
                "capture magnifier fallback failed: reason={}, origin={:?}, width={}, height={}, err={}",
                reason,
                c.origin,
                c.width,
                c.height,
                err
            );
            false
        }
    }
}

#[cfg(windows)]
fn try_recreate_magnifier_capture(c: &mut CapturerInfo, reason: &str) -> bool {
    if c._capturer_privacy_mode_id != INVALID_PRIVACY_MODE_CONN_ID || !c.is_mag() {
        return false;
    }
    let desktop_state = crate::platform::windows::capture_desktop_state();
    if desktop_state.requires_secure_capture() {
        log::info!(
            "capture magnifier recreate skipped: reason={}, prelogin={}, locked={}, desktop_changed={}, logon_ui={}",
            reason,
            desktop_state.prelogin,
            desktop_state.locked,
            desktop_state.desktop_changed,
            desktop_state.logon_ui
        );
        return false;
    }
    match scrap::CapturerMag::new(c.origin, c.width, c.height) {
        Ok(mag) => {
            c.capturer = Box::new(mag);
            log::info!(
                "capture magnifier recreated: reason={}, origin={:?}, width={}, height={}",
                reason,
                c.origin,
                c.width,
                c.height
            );
            true
        }
        Err(err) => {
            log::warn!(
                "capture magnifier recreate failed: reason={}, origin={:?}, width={}, height={}, err={}",
                reason,
                c.origin,
                c.width,
                c.height,
                err
            );
            false
        }
    }
}

/// A GDI capturer does not exclude the privacy-mode window, so a capturer that
/// was created for privacy mode must not be silently replaced by one: the
/// caller restarts the service instead.
#[cfg(any(windows, test))]
fn gdi_fallback_allowed(capturer_privacy_mode_id: i32) -> bool {
    capturer_privacy_mode_id == crate::privacy_mode::INVALID_PRIVACY_MODE_CONN_ID
}

#[cfg(windows)]
fn try_set_gdi_fallback(c: &mut CapturerInfo, reason: &str) -> bool {
    if c.is_gdi() {
        return true;
    }
    if !gdi_fallback_allowed(c._capturer_privacy_mode_id) {
        log::warn!(
            "capture gdi fallback refused in privacy mode: reason={}, privacy_mode_id={}",
            reason,
            c._capturer_privacy_mode_id
        );
        return false;
    }
    if c.set_gdi() {
        log::info!("capture gdi fallback enabled: reason={}", reason);
        return true;
    }

    let mut displays = match Display::all() {
        Ok(displays) => displays,
        Err(err) => {
            log::warn!(
                "capture gdi fallback failed to enumerate displays: reason={}, err={}",
                reason,
                err
            );
            return false;
        }
    };
    if displays.len() <= c.current {
        log::warn!(
            "capture gdi fallback failed: reason={}, current={}, display_count={}",
            reason,
            c.current,
            displays.len()
        );
        return false;
    }
    let display = displays.remove(c.current);
    match scrap::Capturer::new(display) {
        Ok(mut capturer) => {
            if !capturer.set_gdi() {
                log::warn!(
                    "capture gdi fallback failed to enable gdi on recreated capturer: reason={}",
                    reason
                );
                return false;
            }
            c.capturer = Box::new(capturer);
            log::info!("capture gdi fallback enabled: reason={}", reason);
            true
        }
        Err(err) => {
            log::warn!(
                "capture gdi fallback failed to recreate capturer: reason={}, err={}",
                reason,
                err
            );
            false
        }
    }
}

fn run(vs: VideoService) -> ResultType<()> {
    let mut _raii = Raii::new(vs.source, vs.idx, vs.sp.name());
    // Wayland only support one video capturer for now. It is ok to call ensure_inited() here.
    //
    // ensure_inited() is needed because clear() may be called.
    // to-do: wayland ensure_inited should pass current display index.
    // But for now, we do not support multi-screen capture on wayland.
    #[cfg(target_os = "linux")]
    super::wayland::ensure_inited()?;
    #[cfg(target_os = "linux")]
    let _wayland_call_on_ret = {
        // Increment active display count when starting
        let _display_count = super::wayland::increment_active_display_count();

        SimpleCallOnReturn {
            b: true,
            f: Box::new(|| {
                // Decrement active display count and only clear if this was the last display
                let remaining_count = super::wayland::decrement_active_display_count();
                if remaining_count == 0 {
                    super::wayland::clear();
                }
            }),
        }
    };

    #[cfg(windows)]
    let last_portable_service_running = {
        let mut running = crate::portable_service::client::running();
        let desktop_state = crate::platform::windows::capture_desktop_state();
        if stale_secure_capture_helper_on_user_desktop(running, desktop_state) {
            let stop_requested = crate::portable_service::client::stop_secure_capture_helper(
                "video service restarted on interactive desktop",
            );
            log::info!(
                "video service started on interactive desktop with portable helper still ready; stop_requested={}, prelogin={}, locked={}, desktop_changed={}, logon_ui={}, input_desktop={}",
                stop_requested,
                desktop_state.prelogin,
                desktop_state.locked,
                desktop_state.desktop_changed,
                desktop_state.logon_ui,
                desktop_state.input_desktop.as_str(),
            );
            if stop_requested {
                running = false;
            }
        }
        running
    };
    #[cfg(not(windows))]
    let last_portable_service_running = false;

    let display_idx = vs.idx;
    let sp = vs.sp;
    let service_name = sp.name();
    let mut c = get_capturer(vs.source, display_idx, last_portable_service_running)?;
    #[cfg(windows)]
    if !scrap::codec::enable_directx_capture() && !c.is_gdi() {
        // The route above already avoids this; kept for capturers that do not
        // come from it. `set_gdi` reports whether the switch happened.
        let switched = c.set_gdi();
        log::info!("disable dxgi with option, fall back to gdi: switched={switched}");
    }
    // A user capture helper that could not take shared textures: the encoder is fed through
    // RAM, and the quality monitor says why, until the ladder tries textures again.
    #[cfg(all(windows, feature = "vram"))]
    if c.is_user_capture_helper() {
        if let Some(reason) = c.texture_off_reason() {
            texture_encoding_failed(&service_name, &reason);
        }
    }
    #[cfg(windows)]
    let capturer_is_gdi = c.is_gdi();
    #[cfg(not(windows))]
    let capturer_is_gdi = false;
    log::info!(
        "diag video service capturer ready: service={}, source={:?}, display_idx={}, current={}, ndisplay={}, origin={:?}, width={}, height={}, gdi={}",
        sp.name(),
        vs.source,
        display_idx,
        c.current,
        c.ndisplay,
        c.origin,
        c.width,
        c.height,
        capturer_is_gdi
    );
    #[cfg(windows)]
    let mut capture_backend = c.capture_backend();
    #[cfg(not(windows))]
    let capture_backend = "Unknown";
    let resource_mode = scrap::codec::host_resource_mode();
    let start = time::Instant::now();
    let subscriber_ids = sp.subscriber_ids();
    let mut video_qos = VIDEO_QOS.lock().unwrap();
    video_qos.sync_subscribers(&service_name, subscriber_ids);
    let effective_resource_mode = resource_mode.strongest(video_qos.resource_mode());
    let full_movie_mode = video_qos.full_movie_mode(&service_name);
    let movie_target_fps = video_qos.movie_target_fps(&service_name);
    let initial_movie_metrics = video_qos.movie_viewer_metrics(&service_name);
    let mut movie_cadence = full_movie_mode.then(|| {
        MovieCadenceController::new(
            movie_target_fps,
            initial_movie_metrics.display_refresh_millihz,
            start,
        )
    });
    let encoder_fps = movie_cadence
        .as_ref()
        .map(MovieCadenceController::current_tier)
        .unwrap_or_else(|| {
            video_qos
                .custom_encoder_fps(&service_name)
                .unwrap_or(DEFAULT_ENCODER_FPS)
        });
    let encoder_fps = effective_resource_mode
        .active_fps_cap()
        .map_or(encoder_fps, |cap| encoder_fps.min(cap));
    let mut spf = movie_cadence
        .as_ref()
        .map(|controller| Duration::from_secs_f64(1.0 / f64::from(controller.current_tier())))
        .unwrap_or_else(|| video_qos.spf(&service_name));
    let mut quality = text_capped_ratio(&mut video_qos, &service_name, (c.width, c.height));
    let record_incoming = config::option2bool(
        "allow-auto-record-incoming",
        &Config::get_option("allow-auto-record-incoming"),
    );
    let client_record = video_qos.record(&service_name);
    video_qos.store_movie_runtime_status(
        &service_name,
        if full_movie_mode { movie_target_fps } else { 0 },
        if full_movie_mode {
            MOVIE_BOOTSTRAP_FPS.min(encoder_fps).max(1)
        } else {
            0
        },
        0,
    );
    drop(video_qos);
    let (mut encoder, mut encoder_cfg, codec_format, use_i444, recorder) = match setup_encoder(
        &c,
        service_name.clone(),
        quality,
        client_record,
        record_incoming,
        last_portable_service_running,
        vs.source,
        display_idx,
        encoder_fps,
    ) {
        Ok(result) => result,
        Err(err) => {
            let Some(fallback) = Encoder::software_fallback_codec() else {
                log::error!(
                    "Failed to create encoder: {err:?}, no peer-compatible VP8/VP9 fallback"
                );
                return Err(err);
            };
            let vpx_codec = if fallback == CodecFormat::VP8 {
                VpxVideoCodecId::VP8
            } else {
                VpxVideoCodecId::VP9
            };
            log::error!("Failed to create encoder: {err:?}, fallback to {fallback:?}");
            hardware_encoding_failed(
                &service_name,
                &scrap::codec::odd_size_reason(c.width, c.height)
                    .unwrap_or_else(|| format!("the encoder could not be created: {err}")),
            );
            Encoder::set_fallback(&EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                codec: vpx_codec,
                fps: encoder_fps,
                keyframe_interval: None,
            }));
            setup_encoder(
                &c,
                service_name.clone(),
                quality,
                client_record,
                record_incoming,
                last_portable_service_running,
                vs.source,
                display_idx,
                encoder_fps,
            )?
        }
    };
    #[cfg(feature = "vram")]
    let encoder_input_texture = encoder.input_texture();
    #[cfg(not(feature = "vram"))]
    let encoder_input_texture = false;
    let encoder_backend = Encoder::backend_label(&encoder_cfg);
    // With the reason when the display is encoded a rung below what the hardware allows.
    #[cfg(feature = "vram")]
    let texture_off_reason = texture_encoding_off_reason(&service_name);
    #[cfg(not(feature = "vram"))]
    let texture_off_reason: Option<String> = None;
    let hardware_off_reason = if encoder.is_hardware() {
        None
    } else {
        SOFTWARE_FALLBACK_REASONS
            .lock()
            .unwrap()
            .reason(&service_name, Instant::now())
    };
    let encoder_input = super::encoder_ladder::encoder_input_label(
        encoder_input_texture,
        texture_off_reason.as_deref(),
        hardware_off_reason.as_deref(),
    );
    let encoder_input: &str = &encoder_input;
    log::info!(
        "diag video service encoder ready: service={}, source={:?}, display_idx={}, negotiated={:?}, cfg={:?}, capture_backend={}, encoder_backend={}, encoder_input={}, hardware={}, input_texture={}, bitrate={}, use_i444={}, quality={:?}",
        sp.name(),
        vs.source,
        display_idx,
        codec_format,
        encoder_cfg,
        capture_backend,
        encoder_backend,
        encoder_input,
        encoder.is_hardware(),
        encoder_input_texture,
        encoder.bitrate(),
        use_i444,
        quality
    );
    #[cfg(feature = "vram")]
    c.set_output_texture(encoder.input_texture());
    #[cfg(target_os = "android")]
    if vs.source.is_monitor() {
        if let Err(e) = check_change_scale(encoder.is_hardware()) {
            try_broadcast_display_changed(&sp, display_idx, &c, true).ok();
            bail!(e);
        }
    }
    {
        let mut video_qos = VIDEO_QOS.lock().unwrap();
        video_qos.store_bitrate(&service_name, encoder.bitrate());
        video_qos.store_pipeline_status(
            &service_name,
            capture_backend,
            encoder_backend,
            encoder_input,
        );
        video_qos.set_support_changing_quality(&service_name, encoder.support_changing_quality());
    }
    log::info!("initial quality: {quality:?}");

    if sp.is_option_true(OPTION_REFRESH) {
        sp.set_option_bool(OPTION_REFRESH, false);
    }
    if sp.is_option_true(OPTION_REFERENCE_REFRESH) {
        sp.set_option_bool(OPTION_REFERENCE_REFRESH, false);
    }

    let mut frame_controller = VideoFrameController::new(vs.source, display_idx);

    let bootstrap_fps = MOVIE_BOOTSTRAP_FPS.min(encoder_fps).max(1);
    let mut movie_pacer = full_movie_mode.then(|| MovieFramePacer::new(bootstrap_fps, start));
    let mut standard_deadline =
        standard_loop_deadline_enabled().then(StandardLoopDeadline::default);
    let mut movie_bootstrap_released = !full_movie_mode;
    let mut movie_host_window = full_movie_mode.then(|| MovieHostCadenceWindow::new(start));
    log::info!(
        "diag video pacing mode: service={}, full_movie={}, target_fps={}, encoder_fps={}, pacing_fps={}, legacy_ack_wait={}",
        service_name,
        full_movie_mode,
        movie_target_fps,
        encoder_fps,
        if full_movie_mode {
            bootstrap_fps
        } else {
            encoder_fps
        },
        !full_movie_mode
    );
    let mut last_check_displays = time::Instant::now();
    #[cfg(windows)]
    let mut try_gdi = 1;
    #[cfg(windows)]
    let mut mag_no_frame_count = 0u32;
    #[cfg(windows)]
    let mut last_desktop_capture_state = crate::platform::windows::capture_desktop_state();
    #[cfg(windows)]
    let mut secure_desktop_handoff = SecureDesktopHandoff::new(Instant::now());
    #[cfg(windows)]
    log::info!(
        "gdi: {}, mag: {}, user_helper: {}, cpu_only: {}",
        c.is_gdi(),
        c.is_mag(),
        c.is_user_capture_helper(),
        c.is_cpu_only()
    );
    #[cfg(windows)]
    start_uac_elevation_check();

    #[cfg(target_os = "linux")]
    let mut would_block_count = 0u32;
    let mut yuv = Vec::new();
    let mut mid_data = Vec::new();
    let mut repeat_encode_counter = 0;
    let repeat_encode_max = 10;
    let mut text_refinement = TextIdleRefinement::default();
    let mut encode_fail_counter = 0;
    let mut hw_no_valid_frame_since: Option<Instant> = None;
    let mut first_frame = true;
    let stream_id = next_video_stream_id();
    sp.set_option(OPTION_DIAGNOSTIC_STREAM_ID, &stream_id.to_string());
    let mut next_frame_id = 1;
    let mut reference_refresh_pending = None;
    // Since when a reference refresh has been waiting without a single encoded frame.
    let mut refresh_unserved_since: Option<Instant> = None;
    let mut subscriber_join_started: Option<Instant> = None;
    #[cfg(windows)]
    let mut secure_desktop_reference_refresh_pending = None;
    let mut reference_refresh_policy = HqReferenceRefreshPolicy::new(
        VIDEO_QOS.lock().unwrap().startup_safe_mode(&service_name),
        encoder.bitrate(),
    );
    let capture_width = c.width;
    let capture_height = c.height;
    let (mut second_instant, mut send_counter) = (Instant::now(), 0);
    let mut host_diag = HostVideoDiagnostics::new();
    let mut last_changed_frame_at = start;

    while sp.ok() {
        let loop_started = Instant::now();
        let current_resource_mode = scrap::codec::host_resource_mode();
        if current_resource_mode != resource_mode {
            log::info!(
                "switch due to host resource mode changed: service={}, previous={}, current={}",
                service_name,
                resource_mode.config_value(),
                current_resource_mode.config_value(),
            );
            // A root host-resource-mode change does not pass through a viewer
            // option update. Refresh peer negotiation before restarting so
            // non-VRAM builds recalculate their codec choice as well.
            Encoder::update(scrap::codec::EncodingUpdate::Check);
            bail!("SWITCH");
        }
        let resource_idle = resource_mode_idle(resource_mode, last_changed_frame_at, loop_started);
        let mut resource_period =
            resource_mode_period(resource_mode, resource_idle).map(|period| spf.max(period));
        let movie_host_metrics = movie_host_window
            .as_mut()
            .and_then(|window| window.take_if_due(loop_started));
        if let Some(window) = movie_host_window.as_mut() {
            window.record_iteration();
        }
        host_diag.record_loop_start(loop_started);
        #[cfg(windows)]
        check_uac_switch(c.privacy_mode_id, c._capturer_privacy_mode_id)?;
        let qos_update = check_qos(
            &mut encoder,
            &mut quality,
            &mut spf,
            client_record,
            &mut send_counter,
            &mut second_instant,
            &service_name,
            &sp,
            (c.width, c.height),
        )?;
        if let Some(pacer) = movie_pacer.as_ref() {
            spf = pacer.period;
        }
        if movie_pacer.is_none() {
            resource_period =
                resource_mode_period(resource_mode, resource_idle).map(|period| spf.max(period));
        }

        let movie_sample_state = if movie_cadence.is_some()
            && (!movie_bootstrap_released || movie_host_metrics.is_some())
        {
            let mut video_qos = VIDEO_QOS.lock().unwrap();
            Some((
                video_qos.movie_viewer_metrics(&service_name),
                video_qos.movie_target_fps(&service_name),
                video_qos.movie_admission_pressure_at(&service_name, loop_started),
            ))
        } else {
            None
        };
        let viewer_metrics = movie_sample_state.map(|state| state.0);
        if !movie_bootstrap_released
            && (viewer_metrics.is_some_and(|metrics| metrics.all_rendered)
                || start.elapsed() >= MOVIE_BOOTSTRAP_TIMEOUT)
        {
            if let (Some(controller), Some(pacer)) = (movie_cadence.as_ref(), movie_pacer.as_mut())
            {
                pacer.set_fps(controller.current_tier(), loop_started);
                spf = pacer.period;
                movie_bootstrap_released = true;
                VIDEO_QOS.lock().unwrap().store_movie_runtime_status(
                    &service_name,
                    controller.target_fps(),
                    controller.current_tier(),
                    0,
                );
                log::info!(
                    "diag movie bootstrap released: service={}, pacing_fps={}, first_rendered={}, timeout={}",
                    service_name,
                    controller.current_tier(),
                    viewer_metrics.is_some_and(|metrics| metrics.all_rendered),
                    start.elapsed() >= MOVIE_BOOTSTRAP_TIMEOUT
                );
            }
        }

        let mut cadence_recreated = false;
        if movie_bootstrap_released {
            if let (Some(host), Some(viewer), Some(controller), Some(pacer)) = (
                movie_host_metrics,
                viewer_metrics,
                movie_cadence.as_mut(),
                movie_pacer.as_mut(),
            ) {
                let cadence_sample = MovieCadenceSample {
                    now: loop_started,
                    target_fps: movie_sample_state
                        .map(|state| state.1)
                        .unwrap_or(movie_target_fps),
                    host_pipeline_p75_us: host.pipeline_p75_us,
                    host_iterations: host.iterations,
                    host_missed_slots: host.missed_slots,
                    viewer,
                    local_admission_pressure: movie_sample_state
                        .map(|state| state.2)
                        .unwrap_or(false),
                };
                VIDEO_QOS.lock().unwrap().store_movie_runtime_status(
                    &service_name,
                    controller.target_fps(),
                    controller.current_tier(),
                    host.pipeline_p95_us,
                );
                if let Some(decision) = controller.evaluate(cadence_sample) {
                    let recreate_started = Instant::now();
                    match movie_tier_encoder_change(
                        &encoder_cfg,
                        use_i444,
                        quality,
                        decision.current_fps,
                        keep_software_encoder_on_movie_tier_change(),
                    ) {
                        Ok(MovieTierEncoderChange::Kept(kept_cfg)) => {
                            encoder_cfg = kept_cfg;
                            pacer.set_fps(decision.current_fps, loop_started);
                            spf = pacer.period;
                            VIDEO_QOS.lock().unwrap().store_movie_runtime_status(
                                &service_name,
                                controller.target_fps(),
                                decision.current_fps,
                                host.pipeline_p95_us,
                            );
                            log::info!(
                                "diag movie cadence change: service={}, target={}, previous={}, current={}, reason={}, encoder kept (it follows the frame timestamps)",
                                service_name,
                                controller.target_fps(),
                                decision.previous_fps,
                                decision.current_fps,
                                decision.reason.as_str(),
                            );
                        }
                        Ok(MovieTierEncoderChange::Recreated(replacement, replacement_cfg)) => {
                            let previous_bitrate = encoder.bitrate();
                            let replacement_bitrate = replacement.bitrate();
                            encoder = replacement;
                            encoder_cfg = replacement_cfg;
                            #[cfg(feature = "vram")]
                            c.set_output_texture(encoder.input_texture());
                            pacer.set_fps(decision.current_fps, loop_started);
                            spf = pacer.period;
                            VIDEO_QOS.lock().unwrap().store_movie_runtime_status(
                                &service_name,
                                controller.target_fps(),
                                decision.current_fps,
                                host.pipeline_p95_us,
                            );
                            cadence_recreated = true;
                            host_diag.record_encoder_recreation();
                            VIDEO_QOS
                                .lock()
                                .unwrap()
                                .store_bitrate(&service_name, replacement_bitrate);
                            reference_refresh_policy
                                .record_refresh(replacement_bitrate, recreate_started);
                            reference_refresh_pending = Some(PendingReferenceRefresh {
                                reason: ReferenceRefreshReason::MovieCadenceChange,
                                requested_at: recreate_started,
                                non_keyframe_frames: 0,
                            });
                            repeat_encode_counter = 0;
                            encode_fail_counter = 0;
                            hw_no_valid_frame_since = None;
                            log::info!(
                                "diag movie cadence change: service={}, target={}, previous={}, current={}, reason={}, pipeline_p95_us={}, pipeline_p75_us={}, missed_slots={}, host_iterations={}, queue_depth={}, decode_us={}, render_submit_us={}, bitrate_before={}, bitrate_after={}, recreate_ms={}",
                                service_name,
                                controller.target_fps(),
                                decision.previous_fps,
                                decision.current_fps,
                                decision.reason.as_str(),
                                host.pipeline_p95_us,
                                host.pipeline_p75_us,
                                host.missed_slots,
                                host.iterations,
                                viewer.max_queue_depth_frames,
                                viewer.max_decode_time_us,
                                viewer.max_render_submit_time_us,
                                previous_bitrate,
                                replacement_bitrate,
                                recreate_started.elapsed().as_millis()
                            );
                        }
                        Err(err) => {
                            let failed_downshift = decision.current_fps < decision.previous_fps;
                            controller.reject_change(
                                decision.previous_fps,
                                decision.current_fps,
                                loop_started,
                            );
                            log::warn!(
                                "diag movie cadence change rejected: service={}, target={}, previous={}, rejected={}, reason={}, err={:?}",
                                service_name,
                                controller.target_fps(),
                                decision.previous_fps,
                                decision.current_fps,
                                decision.reason.as_str(),
                                err
                            );
                            if failed_downshift {
                                log::warn!(
                                    "Movie cadence downshift requires a service restart after encoder recreation failure"
                                );
                                bail!("SWITCH");
                            }
                        }
                    }
                }
            }
        }
        let mut reference_recreated_after_timeout = false;
        let timed_out_refresh = reference_refresh_pending.filter(|refresh| {
            refresh.non_keyframe_frames > 0
                && refresh.requested_at.elapsed() >= IN_PLACE_REFERENCE_REFRESH_TIMEOUT
        });
        if let Some(refresh) = timed_out_refresh {
            let recreate_started = Instant::now();
            match recreate_encoder_at_quality(&encoder_cfg, use_i444, quality) {
                Ok(recreated) => {
                    let bitrate = recreated.bitrate();
                    log::warn!(
                        "diag video reference refresh fell back to encoder recreation: service={}, display={}, codec={:?}, reason={:?}, waited_ms={}, non_keyframe_frames={}, bitrate={}",
                        sp.name(),
                        display_idx,
                        codec_format,
                        refresh.reason,
                        refresh.requested_at.elapsed().as_millis(),
                        refresh.non_keyframe_frames,
                        bitrate,
                    );
                    encoder = recreated;
                    VIDEO_QOS
                        .lock()
                        .unwrap()
                        .store_bitrate(&service_name, bitrate);
                    reference_refresh_policy.record_refresh(bitrate, recreate_started);
                    reference_refresh_pending = Some(PendingReferenceRefresh {
                        reason: refresh.reason,
                        requested_at: recreate_started,
                        non_keyframe_frames: 0,
                    });
                    repeat_encode_counter = 0;
                    encode_fail_counter = 0;
                    hw_no_valid_frame_since = None;
                    reference_recreated_after_timeout = true;
                }
                Err(error) => {
                    #[cfg(feature = "vram")]
                    if matches!(encoder_cfg, EncoderCfg::VRAM(_)) {
                        texture_encoding_failed(
                            &service_name,
                            &format!("the texture encoder could not be created again: {error}"),
                        );
                        bail!("SWITCH");
                    }
                    log::warn!(
                        "diag video reference refresh recreation fallback failed: service={}, display={}, codec={:?}, reason={:?}, error={:?}",
                        sp.name(),
                        display_idx,
                        codec_format,
                        refresh.reason,
                        error,
                    );
                }
            }
        }
        let reference_refresh_eligible = hq_reference_refresh_eligible(&encoder_cfg, codec_format);
        // Codec/chroma/resolution changes still use their existing SWITCH paths
        // before encoding. A compatible CPU-backed join can reuse cached YUV on
        // a static desktop. Texture-only capture has no owned replayable frame;
        // retain its compatibility restart instead of stranding a new viewer.
        let subscriber_join_reason = match subscriber_join_action(
            sp.has_pending_subscribers(),
            next_frame_id > 1,
            !yuv.is_empty(),
            &mut subscriber_join_started,
            Instant::now(),
        ) {
            SubscriberJoinAction::Wait => None,
            SubscriberJoinAction::Reference => Some(ReferenceRefreshReason::SubscriberJoin),
            SubscriberJoinAction::Restart => {
                log::info!(
                    "switch for subscriber join: replayable_frame={}, reference_timed_out={}",
                    !yuv.is_empty(),
                    subscriber_join_started.is_some()
                );
                bail!("SWITCH");
            }
        };
        let policy_refresh_reason = reference_refresh_policy.evaluate(
            reference_refresh_eligible,
            qos_update.startup_safe,
            qos_update.current_bitrate,
            Instant::now(),
        );
        let delivery_refresh_requested = sp.is_option_true(OPTION_REFERENCE_REFRESH);
        if delivery_refresh_requested {
            sp.set_option_bool(OPTION_REFERENCE_REFRESH, false);
        }
        let delivery_refresh_reason = reference_refresh_policy
            .request_delivery_refresh(delivery_refresh_requested, Instant::now());
        #[cfg(windows)]
        let secure_desktop_refresh_reason = secure_desktop_reference_refresh_pending.take();
        #[cfg(not(windows))]
        let secure_desktop_refresh_reason: Option<ReferenceRefreshReason> = None;
        let refresh_reason = secure_desktop_refresh_reason
            .or(subscriber_join_reason)
            .or(delivery_refresh_reason)
            .or(policy_refresh_reason);
        if cadence_recreated || reference_recreated_after_timeout {
            if let Some(reason) = refresh_reason {
                log::info!(
                    "diag video reference refresh coalesced with Movie cadence change: service={}, display={}, reason={:?}",
                    service_name,
                    display_idx,
                    reason
                );
            }
        } else if let Some(reason) = refresh_reason {
            let refresh_started = Instant::now();
            if encoder.request_keyframe() {
                repeat_encode_counter = 0;
                let bitrate = encoder.bitrate();
                log::info!(
                    "diag video reference refresh requested in-place: service={}, display={}, codec={:?}, reason={:?}, ratio={}, bitrate={}, qos_previous_bitrate={}, ratio_changed={}, startup_safe={}",
                    sp.name(),
                    display_idx,
                    codec_format,
                    reason,
                    quality,
                    bitrate,
                    qos_update.previous_bitrate,
                    qos_update.ratio_changed,
                    qos_update.startup_safe
                );
                reference_refresh_policy.record_refresh(bitrate, refresh_started);
                reference_refresh_pending = Some(PendingReferenceRefresh {
                    reason,
                    requested_at: refresh_started,
                    non_keyframe_frames: 0,
                });
            } else {
                match recreate_encoder_at_quality(&encoder_cfg, use_i444, quality) {
                    Ok(refreshed_encoder) => {
                        let refreshed_bitrate = refreshed_encoder.bitrate();
                        log::info!(
                            "diag video reference refresh recreated encoder: service={}, display={}, codec={:?}, reason={:?}, ratio={}, bitrate_before={}, bitrate_after={}, qos_previous_bitrate={}, ratio_changed={}, startup_safe={}",
                            sp.name(),
                            display_idx,
                            codec_format,
                            reason,
                            quality,
                            encoder.bitrate(),
                            refreshed_bitrate,
                            qos_update.previous_bitrate,
                            qos_update.ratio_changed,
                            qos_update.startup_safe
                        );
                        encoder = refreshed_encoder;
                        VIDEO_QOS
                            .lock()
                            .unwrap()
                            .store_bitrate(&service_name, refreshed_bitrate);
                        reference_refresh_policy.record_refresh(refreshed_bitrate, refresh_started);
                        reference_refresh_pending = Some(PendingReferenceRefresh {
                            reason,
                            requested_at: refresh_started,
                            non_keyframe_frames: 0,
                        });
                        repeat_encode_counter = 0;
                        encode_fail_counter = 0;
                        hw_no_valid_frame_since = None;
                    }
                    Err(err) => {
                        #[cfg(feature = "vram")]
                        if matches!(encoder_cfg, EncoderCfg::VRAM(_)) {
                            texture_encoding_failed(
                                &service_name,
                                &format!("the texture encoder could not be created again: {err}"),
                            );
                            bail!("SWITCH");
                        }
                        log::warn!(
                            "diag video reference refresh failed: service={}, display={}, codec={:?}, reason={:?}, ratio={}, bitrate={}, err={:?}",
                            sp.name(),
                            display_idx,
                            codec_format,
                            reason,
                            quality,
                            encoder.bitrate(),
                            err
                        );
                    }
                }
            }
        }
        // Encoder recreations for further requests move `requested_at`; the first request
        // that no frame has carried counts.
        match reference_refresh_pending {
            Some(PendingReferenceRefresh {
                requested_at,
                non_keyframe_frames: 0,
                ..
            }) => {
                refresh_unserved_since.get_or_insert(requested_at);
            }
            _ => refresh_unserved_since = None,
        }
        let last_stranded_restart = STRANDED_REFRESH_RESTARTS
            .lock()
            .unwrap()
            .get(&service_name)
            .copied();
        if stranded_refresh_needs_restart(
            encoder_input_texture,
            next_frame_id > 1,
            refresh_unserved_since,
            last_stranded_restart,
            Instant::now(),
        ) {
            STRANDED_REFRESH_RESTARTS
                .lock()
                .unwrap()
                .insert(service_name.clone(), Instant::now());
            log::info!(
                "switch for a reference refresh that no frame carries: service={}, display={}, waited_ms={}",
                service_name,
                display_idx,
                refresh_unserved_since.map_or(0, |since| since.elapsed().as_millis())
            );
            bail!("SWITCH");
        }
        if sp.is_option_true(OPTION_REFRESH) {
            #[cfg(windows)]
            let protected = vs.source.is_monitor() && helper_startup_protects_refresh(display_idx);
            #[cfg(not(windows))]
            let protected = false;
            if protected {
                // Consume/coalesce the request; do not cancel an active or
                // queued helper attempt, or bypass its per-key cooldown.
                sp.set_option_bool(OPTION_REFRESH, false);
                log::info!(
                    "coalesced capture refresh during helper startup: display={display_idx}"
                );
            } else {
                if vs.source.is_monitor() {
                    let _ = try_broadcast_display_changed(&sp, display_idx, &c, true);
                }
                log::info!("switch to refresh");
                bail!("SWITCH");
            }
        }
        let negotiated_codec = Encoder::negotiated_codec();
        let requested_hq = Encoder::high_quality_profile_required();
        if encoder_settings_changed(
            codec_format,
            negotiated_codec,
            &encoder_cfg,
            requested_hq,
            Encoder::text_profile_active(),
        ) {
            log::info!(
                "diag video service codec/profile switch requested: service={}, source={:?}, display_idx={}, {:?} -> {:?}, usable={:?}, current_cfg={:?}, hardware={}, bitrate={}, requested_hq={}",
                sp.name(),
                vs.source,
                display_idx,
                codec_format,
                negotiated_codec,
                Encoder::usable_encoding(),
                encoder_cfg,
                encoder.is_hardware(),
                encoder.bitrate(),
                requested_hq
            );
            bail!("SWITCH");
        }
        #[cfg(windows)]
        if last_portable_service_running != crate::portable_service::client::running() {
            log::info!("switch due to portable service running changed");
            bail!("SWITCH");
        }
        if Encoder::use_i444(&encoder_cfg) != use_i444 {
            log::info!("switch due to i444 changed");
            bail!("SWITCH");
        }
        #[cfg(all(windows, feature = "vram"))]
        if (c.is_gdi() || c.is_cpu_only()) && encoder.input_texture() {
            log::info!(
                "changed to gdi/cpu-only capture when using vram, gdi={}, cpu_only={}",
                c.is_gdi(),
                c.is_cpu_only()
            );
            leave_texture_encoding(&sp.name(), &c);
            bail!("SWITCH");
        }
        if vs.source.is_monitor() {
            check_privacy_mode_changed(&sp, display_idx, &c)?;
        }
        #[cfg(windows)]
        {
            let mut desktop_state = crate::platform::windows::capture_desktop_state();
            {
                let mut owner = USER_CAPTURE_HELPERS.lock().unwrap();
                let _ = helper_key(&mut owner, display_idx, UserCaptureBackend::Wgc);
            }
            let desktop_changed = desktop_state.desktop_changed;
            let secure_exit_stabilized =
                secure_desktop_handoff.observe(desktop_state, Instant::now());
            let portable_service_running = crate::portable_service::client::running();
            let installed_secure_helper_active = if portable_service_running {
                false
            } else {
                ensure_installed_secure_capture_helper(desktop_state)
            };
            let secure_capture_helper_active =
                portable_service_running || installed_secure_helper_active;
            let should_track_privileged_secure_capture =
                portable_service_running || installed_service_can_use_secure_capture_helper();
            if should_track_privileged_secure_capture && desktop_state != last_desktop_capture_state
            {
                let must_use_privileged_secure_capture = should_force_privileged_secure_capturer(
                    portable_service_running,
                    installed_service_can_use_secure_capture_helper(),
                    desktop_state,
                );
                let using_privileged_secure_capture =
                    c.capture_backend() == PORTABLE_SYSTEM_HELPER_CAPTURE_BACKEND;
                let keep_privileged_stream = keep_privileged_stream_for_secure_transition(
                    using_privileged_secure_capture,
                    desktop_state.persistent_secure_identity(),
                );
                log::info!(
                    "privileged secure capture desktop state changed: prelogin {}->{}, locked {}->{}, desktop_changed {}->{}, logon_ui {}->{}, input_desktop {}->{}, portable_service_running={}, installed_secure_helper_active={}",
                    last_desktop_capture_state.prelogin,
                    desktop_state.prelogin,
                    last_desktop_capture_state.locked,
                    desktop_state.locked,
                    last_desktop_capture_state.desktop_changed,
                    desktop_state.desktop_changed,
                    last_desktop_capture_state.logon_ui,
                    desktop_state.logon_ui,
                    last_desktop_capture_state.input_desktop.as_str(),
                    desktop_state.input_desktop.as_str(),
                    portable_service_running,
                    installed_secure_helper_active
                );
                last_desktop_capture_state = desktop_state;
                if must_use_privileged_secure_capture && !using_privileged_secure_capture {
                    log::info!(
                        "secure desktop requires SYSTEM helper capture; recreating current backend={}",
                        c.capture_backend()
                    );
                    bail!("SWITCH");
                }
                let secure_exit_debounced = !desktop_state.persistent_secure_identity()
                    && !secure_exit_stabilized;
                if c.is_mag() {
                    if should_force_privileged_secure_capturer(
                        portable_service_running,
                        installed_service_can_use_secure_capture_helper(),
                        desktop_state,
                    ) {
                        log::info!(
                            "secure desktop while using magnifier; switch to privileged helper capture"
                        );
                        bail!("SWITCH");
                    }
                    if !desktop_state.requires_secure_capture() {
                        log::info!(
                            "returned to user desktop while using magnifier; switch capture backend"
                        );
                        bail!("SWITCH");
                    }
                    if try_recreate_magnifier_capture(&mut c, "desktop_state_mag_recreate") {
                        log::info!(
                            "desktop state changed while using magnifier; recreated magnifier"
                        );
                    } else {
                        log::warn!(
                            "desktop state changed while using magnifier; keep magnifier on locked/secure desktop"
                        );
                    }
                } else if !using_privileged_secure_capture && !secure_exit_debounced {
                    if desktop_changed {
                        log::info!(
                            "input desktop changed; switch capture backend from current backend"
                        );
                    }
                    log::info!("desktop state changed; switch capture backend");
                    bail!("SWITCH");
                } else if keep_privileged_stream {
                    log::info!(
                        "privileged secure capture retained across desktop state change; stream_id={}, scheduling reference refresh",
                        stream_id
                    );
                    secure_desktop_reference_refresh_pending =
                        Some(ReferenceRefreshReason::SecureDesktopTransition);
                }
            }
            let using_privileged_secure_capture =
                c.capture_backend() == PORTABLE_SYSTEM_HELPER_CAPTURE_BACKEND;
            if using_privileged_secure_capture && secure_exit_stabilized {
                if desktop_state.desktop_changed {
                    // The portable capturer owns no desktop-bound graphics
                    // objects in this thread; its backend lives in the helper.
                    crate::platform::try_change_desktop();
                }
                // Recheck after rebinding: UAC may have returned or querying
                // the input desktop may now fail. Keep secure capture then.
                desktop_state = crate::platform::windows::capture_desktop_state();
                secure_desktop_handoff.observe(desktop_state, Instant::now());
                if desktop_state.allows_interactive_capture() {
                    let helper_owned =
                        crate::portable_service::client::owns_secure_capture_helper();
                    let stop_requested = helper_owned
                        && crate::portable_service::client::stop_secure_capture_helper(
                            "secure desktop exit stabilized",
                        );
                    log::info!(
                        "secure desktop exit stabilized; capture thread rebound, leaving SYSTEM helper capture after {}ms, helper_owned={}, stop_requested={}",
                        SECURE_DESKTOP_EXIT_DEBOUNCE.as_millis(),
                        helper_owned,
                        stop_requested
                    );
                    bail!("SWITCH");
                }
            }
            let retry_preference = *CAPTURE_BACKEND_PREFERENCE.lock().unwrap();
            if c.is_mag()
                && c._capturer_privacy_mode_id == INVALID_PRIVACY_MODE_CONN_ID
                && !portable_service_running
                && crate::platform::is_root()
                && is_installed()
                && !desktop_state.requires_secure_capture()
                && capture_backend_allows_user_helper_retry(retry_preference)
                && queue_user_capture_helper_retry_if_due(display_idx, retry_preference)
            {
                log::info!(
                    "interactive WinMag fallback reached user capture helper retry deadline; restarting video service"
                );
                bail!("SWITCH");
            }
            if desktop_changed && !secure_capture_helper_active {
                bail!("Desktop changed");
            }
        }
        let movie_schedule = movie_pacer.as_mut().map(MovieFramePacer::wait_next);
        if let Some(schedule) = movie_schedule {
            host_diag.record_pacing_missed_slots(schedule.missed_slots);
            if let Some(window) = movie_host_window.as_mut() {
                window.record_missed_slots(schedule.missed_slots);
            }
        }
        let now = time::Instant::now();
        if vs.source.is_monitor() && last_check_displays.elapsed().as_millis() > 1000 {
            last_check_displays = now;
            // This check may be redundant, but it is better to be safe.
            // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
            try_broadcast_display_changed(&sp, display_idx, &c, false)?;
        }

        #[cfg(windows)]
        {
            let current_capture_backend = c.capture_backend();
            if current_capture_backend != capture_backend {
                capture_backend = current_capture_backend;
                log::info!(
                    "diag video service capture backend changed: service={}, source={:?}, display_idx={}, capture_backend={}, encoder_backend={}, encoder_input={}",
                    sp.name(),
                    vs.source,
                    display_idx,
                    capture_backend,
                    encoder_backend,
                    encoder_input
                );
                VIDEO_QOS.lock().unwrap().store_pipeline_status(
                    &service_name,
                    capture_backend,
                    encoder_backend,
                    encoder_input,
                );
            }
        }

        frame_controller.reset();

        let time = movie_schedule
            .map(|schedule| schedule.scheduled_at.saturating_duration_since(start))
            .unwrap_or_else(|| now.saturating_duration_since(start));
        let ms = (time.as_secs() * 1000 + time.subsec_millis() as u64) as i64;
        let capture_call_started = Instant::now();
        let capture_timeout = if movie_pacer.is_some() {
            Duration::ZERO
        } else {
            resource_period.unwrap_or(spf)
        };
        let captured_frame = c.frame(capture_timeout);
        let capture_call_elapsed = capture_call_started.elapsed();
        host_diag.record_capture_call(capture_call_elapsed);
        if let Some(window) = movie_host_window.as_mut() {
            window.record_capture(capture_call_elapsed);
        }
        let res = match captured_frame {
            // A user capture helper that gives up the shared textures (a rotated display, a
            // capture on another adapter, a format it cannot copy, no texture in time) hands
            // the frame of that same call over in RAM. A texture encoder cannot take it, and
            // the conversion error ended the run before the check at the top of the loop had
            // recorded the switch: the service started again with textures, about once a
            // second, and the viewer saw nothing.
            #[cfg(all(windows, feature = "vram"))]
            Ok(frame)
                if encoder.input_texture() && matches!(frame, scrap::Frame::PixelBuffer(_)) =>
            {
                drop(frame);
                log::info!(
                    "a texture encoder got a frame in RAM, gdi={}, cpu_only={}",
                    c.is_gdi(),
                    c.is_cpu_only()
                );
                leave_texture_encoding(&sp.name(), &c);
                bail!("SWITCH");
            }
            Ok(frame) => {
                repeat_encode_counter = 0;
                if frame.valid() {
                    text_refinement.frame_captured(now);
                    #[cfg(windows)]
                    {
                        mag_no_frame_count = 0;
                    }
                    host_diag.record_valid_capture(Instant::now());
                    let capture_frame = capture_frame_label(&frame);
                    let capture_frame_changed = {
                        let mut video_qos = VIDEO_QOS.lock().unwrap();
                        video_qos.store_capture_frame(&service_name, capture_frame)
                    };
                    if capture_frame_changed {
                        log::info!(
                            "diag video service capture frame: service={}, source={:?}, display_idx={}, capture_backend={}, capture_frame={}, encoder_input={}",
                            sp.name(),
                            vs.source,
                            display_idx,
                            capture_backend,
                            capture_frame,
                            encoder_input
                        );
                    }
                    let screenshot = SCREENSHOTS.lock().unwrap().remove(&display_idx);
                    if let Some(mut screenshot) = screenshot {
                        let restore_vram = screenshot.restore_vram;
                        let (msg, w, h, data) = match &frame {
                            scrap::Frame::PixelBuffer(f) => match get_rgba_from_pixelbuf(f) {
                                Ok(rgba) => ("".to_owned(), f.width(), f.height(), rgba),
                                Err(e) => {
                                    let serr = e.to_string();
                                    log::error!(
                                        "Failed to convert the pix format into rgba, {}",
                                        &serr
                                    );
                                    (format!("Convert pixfmt: {}", serr), 0, 0, vec![])
                                }
                            },
                            scrap::Frame::Texture(_) => {
                                if restore_vram {
                                    // Already set one time, just ignore to break infinite loop.
                                    // Though it's unreachable, this branch is kept to avoid infinite loop.
                                    (
                                        "Please change codec and try again.".to_owned(),
                                        0,
                                        0,
                                        vec![],
                                    )
                                } else {
                                    #[cfg(all(windows, feature = "vram"))]
                                    VRamEncoder::set_not_use(sp.name(), true);
                                    screenshot.restore_vram = true;
                                    SCREENSHOTS.lock().unwrap().insert(display_idx, screenshot);
                                    _raii.try_vram = false;
                                    bail!("SWITCH");
                                }
                            }
                        };
                        std::thread::spawn(move || {
                            handle_screenshot(screenshot, msg, w, h, data);
                        });
                        if restore_vram {
                            bail!("SWITCH");
                        }
                    }

                    let encode_pipeline_started = Instant::now();
                    let frame = frame.to_with(
                        encoder.yuvfmt(),
                        &mut yuv,
                        &mut mid_data,
                        qos_update.text_grayscale,
                    )?;
                    // Capturers report equal desktop frames as WouldBlock and
                    // only return Ok for a dirty frame. Texture capturers use
                    // their source dirty events, so do not read back or cache
                    // a full frame here just to rediscover that distinction.
                    if resource_mode != ResourceMode::Normal {
                        last_changed_frame_at = Instant::now();
                        resource_period = resource_mode_period(resource_mode, false)
                            .map(|period| spf.max(period));
                    }
                    let send_conn_ids = handle_one_frame(
                        display_idx,
                        &sp,
                        frame,
                        ms,
                        &mut encoder,
                        recorder.clone(),
                        &mut encode_fail_counter,
                        &mut hw_no_valid_frame_since,
                        &mut first_frame,
                        stream_id,
                        &mut next_frame_id,
                        &mut reference_refresh_pending,
                        capture_width,
                        capture_height,
                    )?;
                    let encode_pipeline_elapsed = encode_pipeline_started.elapsed();
                    host_diag.record_encode_pipeline(encode_pipeline_elapsed);
                    if let Some(window) = movie_host_window.as_mut() {
                        window.record_pipeline(encode_pipeline_elapsed);
                    }
                    host_diag.record_send_result(send_conn_ids.len());
                    frame_controller.set_send(now, send_conn_ids);
                    send_counter += 1;
                } else {
                    host_diag.invalid_capture += 1;
                }
                #[cfg(windows)]
                {
                    #[cfg(feature = "vram")]
                    if try_gdi == 1 && !c.is_gdi() {
                        VRamEncoder::set_fallback_gdi(sp.name(), false);
                    }
                    try_gdi = 0;
                }
                Ok(())
            }
            Err(err) => Err(err),
        };

        match res {
            Err(ref e) if e.kind() == WouldBlock => {
                host_diag.would_block += 1;
                #[cfg(windows)]
                if c.is_mag() {
                    mag_no_frame_count = mag_no_frame_count.saturating_add(1);
                    let portable_service_running = crate::portable_service::client::running();
                    let desktop_state = crate::platform::windows::capture_desktop_state();
                    let installed_secure_helper_active = if portable_service_running {
                        false
                    } else {
                        ensure_installed_secure_capture_helper(desktop_state)
                    };
                    let secure_capture_helper_active =
                        portable_service_running || installed_secure_helper_active;
                    if should_force_privileged_secure_capturer(
                        secure_capture_helper_active,
                        false,
                        desktop_state,
                    ) {
                        log::info!(
                            "magnifier produced no frames on secure desktop; switch to privileged helper capture, no_frame_count={}, portable_service_running={}, installed_secure_helper_active={}",
                            mag_no_frame_count,
                            portable_service_running,
                            installed_secure_helper_active
                        );
                        bail!("SWITCH");
                    }
                }
                #[cfg(windows)]
                if try_gdi > 0
                    && startup_no_image_fallback_applies(
                        c.is_gdi(),
                        c.is_cpu_only(),
                        c.is_user_capture_helper(),
                        *CAPTURE_BACKEND_PREFERENCE.lock().unwrap(),
                    )
                {
                    if try_gdi > 3 {
                        if try_set_magnifier_fallback(&mut c, "no_image_mag") {
                            try_gdi = 0;
                            log::info!("No image, fall back to magnifier capture");
                            continue;
                        }
                        if try_set_gdi_fallback(&mut c, "no_image") {
                            log::info!("No image, fall back to gdi");
                        } else {
                            log::warn!("No image, failed to fall back to gdi");
                        }
                        try_gdi = 0;
                    }
                    try_gdi += 1;
                }
                #[cfg(target_os = "linux")]
                {
                    would_block_count += 1;
                    if !is_x11() {
                        if would_block_count >= 100 {
                            // to-do: Unknown reason for WouldBlock 100 times (seconds = 100 * 1 / fps)
                            // https://github.com/rustdesk/rustdesk/blob/63e6b2f8ab51743e77a151e2b7ff18816f5fa2fb/libs/scrap/src/common/wayland.rs#L81
                            //
                            // Do not reset the capturer for now, as it will cause the prompt to show every few minutes.
                            // https://github.com/rustdesk/rustdesk/issues/4276
                            //
                            // super::wayland::clear();
                            // bail!("Wayland capturer none 100 times, try restart capture");
                        }
                    }
                }
                let must_repeat = if resource_mode == ResourceMode::Normal {
                    !encoder.latency_free() || reference_refresh_pending.is_some()
                } else {
                    first_frame
                        || reference_refresh_pending.is_some()
                        || sp.has_pending_subscribers()
                };
                if must_repeat && !yuv.is_empty() {
                    // yun.len() > 0 means the frame is not texture.
                    if repeat_encode_counter < repeat_encode_max {
                        repeat_encode_counter += 1;
                        host_diag.repeat_encode_calls += 1;
                        let encode_pipeline_started = Instant::now();
                        let send_conn_ids = handle_one_frame(
                            display_idx,
                            &sp,
                            EncodeInput::YUV(&yuv),
                            ms,
                            &mut encoder,
                            recorder.clone(),
                            &mut encode_fail_counter,
                            &mut hw_no_valid_frame_since,
                            &mut first_frame,
                            stream_id,
                            &mut next_frame_id,
                            &mut reference_refresh_pending,
                            capture_width,
                            capture_height,
                        )?;
                        let encode_pipeline_elapsed = encode_pipeline_started.elapsed();
                        host_diag.record_encode_pipeline(encode_pipeline_elapsed);
                        if let Some(window) = movie_host_window.as_mut() {
                            window.record_pipeline(encode_pipeline_elapsed);
                        }
                        host_diag.record_send_result(send_conn_ids.len());
                        frame_controller.set_send(now, send_conn_ids);
                        send_counter += 1;
                    }
                }
                // `yuv` holds the last frame, grayscale already applied.
                if !yuv.is_empty()
                    && text_refinement.due(qos_update.text_profile, now)
                    && encoder.hold_best_quality(quality).unwrap_or(false)
                {
                    log::debug!(
                        "text profile: refining the still screen, service={}, ratio={:.3}",
                        sp.name(),
                        quality
                    );
                    let encode_pipeline_started = Instant::now();
                    let refined = handle_one_frame(
                        display_idx,
                        &sp,
                        EncodeInput::YUV(&yuv),
                        ms,
                        &mut encoder,
                        recorder.clone(),
                        &mut encode_fail_counter,
                        &mut hw_no_valid_frame_since,
                        &mut first_frame,
                        stream_id,
                        &mut next_frame_id,
                        &mut reference_refresh_pending,
                        capture_width,
                        capture_height,
                    );
                    // Back to the target for the frames that follow.
                    allow_err!(encoder.set_quality(quality));
                    let send_conn_ids = refined?;
                    host_diag.repeat_encode_calls += 1;
                    host_diag.record_encode_pipeline(encode_pipeline_started.elapsed());
                    host_diag.record_send_result(send_conn_ids.len());
                    frame_controller.set_send(now, send_conn_ids);
                    send_counter += 1;
                }
            }
            Err(err) => {
                // This check may be redundant, but it is better to be safe.
                // The previous check in `sp.is_option_true(OPTION_REFRESH)` block may be enough.
                if vs.source.is_monitor() {
                    try_broadcast_display_changed(&sp, display_idx, &c, true)?;
                }

                #[cfg(windows)]
                if c.is_user_capture_helper() {
                    log::warn!(
                        "User capture helper returned capture error; switching to bounded fallback: {:?}",
                        err
                    );
                    bail!("SWITCH");
                }

                #[cfg(windows)]
                if c.is_mag() {
                    let portable_service_running = crate::portable_service::client::running();
                    let desktop_state = crate::platform::windows::capture_desktop_state();
                    let installed_secure_helper_active = if portable_service_running {
                        false
                    } else {
                        ensure_installed_secure_capture_helper(desktop_state)
                    };
                    let secure_capture_helper_active =
                        portable_service_running || installed_secure_helper_active;
                    if should_force_privileged_secure_capturer(
                        secure_capture_helper_active,
                        false,
                        desktop_state,
                    ) {
                        log::info!(
                            "magnifier capture error on secure desktop; switch to privileged helper capture: {:?}, portable_service_running={}, installed_secure_helper_active={}",
                            err,
                            portable_service_running,
                            installed_secure_helper_active
                        );
                        bail!("SWITCH");
                    }
                    if try_set_gdi_fallback(&mut c, "mag_error") {
                        log::info!("magnifier capture error, fall back to gdi: {:?}", err);
                        continue;
                    }
                    return Err(err.into());
                }

                #[cfg(windows)]
                if !c.is_gdi() {
                    if try_set_magnifier_fallback(&mut c, "capture_error_mag") {
                        log::info!("capture error, fall back to magnifier: {:?}", err);
                        continue;
                    }
                    if try_set_gdi_fallback(&mut c, "capture_error") {
                        log::info!("dxgi error, fall back to gdi: {:?}", err);
                        continue;
                    }
                    return Err(err.into());
                }
                return Err(err.into());
            }
            _ => {
                #[cfg(target_os = "linux")]
                {
                    would_block_count = 0;
                }
            }
        }

        if movie_pacer.is_some() {
            let mut fetched_conn_ids = HashSet::new();
            frame_controller.drain_available(&mut fetched_conn_ids);
        } else {
            let mut fetched_conn_ids = HashSet::new();
            let timeout_millis = 3_000u64;
            let wait_begin = Instant::now();
            while wait_begin.elapsed().as_millis() < timeout_millis as _ {
                if scrap::codec::host_resource_mode() != resource_mode {
                    log::info!(
                        "switch during frame delivery wait due to host resource mode change: service={}",
                        service_name,
                    );
                    Encoder::update(scrap::codec::EncodingUpdate::Check);
                    bail!("SWITCH");
                }
                if vs.source.is_monitor() {
                    check_privacy_mode_changed(&sp, display_idx, &c)?;
                }
                frame_controller.try_wait_next(&mut fetched_conn_ids, 300);
                // break if all connections have received current frame
                if frame_controller.delivery_ready(&fetched_conn_ids) {
                    break;
                }
            }
            host_diag.record_wait(
                frame_controller.send_conn_ids.len(),
                fetched_conn_ids.len(),
                wait_begin.elapsed(),
            );
        }
        DISPLAY_CONN_IDS
            .lock()
            .unwrap()
            .remove(&VideoStreamKey::new(vs.source, display_idx));

        let elapsed = now.elapsed();
        // may need to enable frame(timeout)
        log::trace!("{:?} {:?}", time::Instant::now(), elapsed);
        let loop_period = resource_period.unwrap_or(spf);
        if movie_pacer.is_none() {
            let sleep = match standard_deadline.as_mut() {
                Some(deadline) => deadline.sleep_at(now, now + elapsed, loop_period),
                None => loop_period.saturating_sub(elapsed),
            };
            if !sleep.is_zero() {
                std::thread::sleep(sleep);
            }
        }
        host_diag.record_loop_total(loop_started.elapsed());
        #[cfg(windows)]
        let current_gdi = c.is_gdi();
        #[cfg(not(windows))]
        let current_gdi = false;
        let service_name = sp.name();
        host_diag.maybe_log(
            &service_name,
            vs.source,
            display_idx,
            codec_format,
            encoder.is_hardware(),
            encoder.bitrate(),
            quality,
            spf,
            current_gdi,
        );
    }

    Ok(())
}

struct Raii {
    source: VideoSource,
    display_idx: usize,
    name: String,
    try_vram: bool,
}

impl Raii {
    fn new(source: VideoSource, display_idx: usize, name: String) -> Self {
        log::info!("new video service: {}", name);
        VIDEO_QOS.lock().unwrap().new_display(name.clone());
        Raii {
            source,
            display_idx,
            name,
            try_vram: true,
        }
    }
}

impl Drop for Raii {
    fn drop(&mut self) {
        log::info!("stop video service: {}", self.name);
        #[cfg(feature = "vram")]
        if self.try_vram {
            VRamEncoder::set_not_use(self.name.clone(), false);
        }
        #[cfg(feature = "vram")]
        Encoder::update(scrap::codec::EncodingUpdate::Check);
        VIDEO_QOS.lock().unwrap().remove_display(&self.name);
        DISPLAY_CONN_IDS
            .lock()
            .unwrap()
            .remove(&VideoStreamKey::new(self.source, self.display_idx));
    }
}

fn setup_encoder(
    c: &CapturerInfo,
    name: String,
    quality: f32,
    client_record: bool,
    record_incoming: bool,
    last_portable_service_running: bool,
    source: VideoSource,
    display_idx: usize,
    encoder_fps: u32,
) -> ResultType<(
    Encoder,
    EncoderCfg,
    CodecFormat,
    bool,
    Arc<Mutex<Option<Recorder>>>,
)> {
    #[allow(unused_mut)]
    let mut encoder_cfg = get_encoder_config(
        &c,
        name.to_string(),
        quality,
        client_record || record_incoming,
        last_portable_service_running,
        source,
        encoder_fps,
    )?;
    // The ladder, first rung: a texture encoder that cannot be created gives way to the
    // hardware encoder through RAM, with the same codec. The config that is built after the
    // failure was recorded is not a texture one.
    #[cfg(feature = "vram")]
    let mut texture_encoder = None;
    #[cfg(feature = "vram")]
    if matches!(encoder_cfg, EncoderCfg::VRAM(_)) {
        match Encoder::new(encoder_cfg.clone(), Encoder::use_i444(&encoder_cfg)) {
            Ok(encoder) => texture_encoder = Some(encoder),
            Err(err) => {
                texture_encoding_failed(
                    &name,
                    &format!("the texture encoder could not be created: {err}"),
                );
                encoder_cfg = get_encoder_config(
                    &c,
                    name.to_string(),
                    quality,
                    client_record || record_incoming,
                    last_portable_service_running,
                    source,
                    encoder_fps,
                )?;
            }
        }
    }
    Encoder::set_fallback(&encoder_cfg);
    let codec_format = Encoder::negotiated_codec();
    let recorder = get_recorder(record_incoming, display_idx, source == VideoSource::Camera);
    let use_i444 = Encoder::use_i444(&encoder_cfg);
    log::info!(
        "diag host selected encoder config: service={}, source={:?}, display_idx={}, capture={}x{}, negotiated={:?}, cfg={:?}, use_i444={}, quality={:?}, client_record={}, record_incoming={}, portable_service={}",
        name,
        source,
        display_idx,
        c.width,
        c.height,
        codec_format,
        encoder_cfg,
        use_i444,
        quality,
        client_record,
        record_incoming,
        last_portable_service_running
    );
    #[cfg(feature = "vram")]
    let encoder = match texture_encoder {
        Some(encoder) => encoder,
        None => Encoder::new(encoder_cfg.clone(), use_i444)?,
    };
    #[cfg(not(feature = "vram"))]
    let encoder = Encoder::new(encoder_cfg.clone(), use_i444)?;
    Ok((encoder, encoder_cfg, codec_format, use_i444, recorder))
}

fn encoder_settings_changed(
    current: CodecFormat,
    requested: CodecFormat,
    config: &EncoderCfg,
    requested_hq: bool,
    text_profile: bool,
) -> bool {
    current != requested
        || config.is_high_quality() != requested_hq
        // The Text profile encodes with software AV1 (libaom, tuned for screen content).
        || (text_profile && requested == CodecFormat::AV1 && !matches!(config, EncoderCfg::AOM(_)))
}

fn hq_reference_refresh_eligible(encoder_cfg: &EncoderCfg, codec_format: CodecFormat) -> bool {
    #[cfg(feature = "hwcodec")]
    {
        matches!(codec_format, CodecFormat::H264 | CodecFormat::H265)
            && matches!(
                encoder_cfg,
                EncoderCfg::HWRAM(HwRamEncoderConfig {
                    profile: HwEncoderProfile::HighQuality,
                    keyframe_interval: None,
                    ..
                })
            )
    }
    #[cfg(not(feature = "hwcodec"))]
    {
        let _ = (encoder_cfg, codec_format);
        false
    }
}

fn recreate_encoder_at_quality(
    encoder_cfg: &EncoderCfg,
    use_i444: bool,
    quality: f32,
) -> ResultType<Encoder> {
    let mut encoder_cfg = encoder_cfg.clone();
    match &mut encoder_cfg {
        EncoderCfg::VPX(config) => config.quality = quality,
        EncoderCfg::AOM(config) => config.quality = quality,
        #[cfg(feature = "hwcodec")]
        EncoderCfg::HWRAM(config) => config.quality = quality,
        #[cfg(feature = "vram")]
        EncoderCfg::VRAM(config) => config.quality = quality,
    }
    Encoder::new(encoder_cfg, use_i444)
}

/// Whether the encoder takes the frame rate from the timestamps of the frames and not from its
/// configuration: libvpx and aom do.
fn encoder_follows_frame_timestamps(encoder_cfg: &EncoderCfg) -> bool {
    matches!(encoder_cfg, EncoderCfg::VPX(_) | EncoderCfg::AOM(_))
}

/// The kill switch `movie-tier-keeps-software-encoder`.
fn keep_software_encoder_on_movie_tier_change() -> bool {
    Config::get_option(hbb_common::config::keys::OPTION_MOVIE_TIER_KEEPS_SOFTWARE_ENCODER) != "N"
}

/// What a frame rate tier change of the Movie cadence controller does to the encoder.
enum MovieTierEncoderChange {
    /// The encoder follows the frame timestamps: only the configured rate is updated. A new
    /// encoder would change nothing but start with a keyframe, a burst of bits at every change.
    Kept(EncoderCfg),
    Recreated(Encoder, EncoderCfg),
}

fn movie_tier_encoder_change(
    encoder_cfg: &EncoderCfg,
    use_i444: bool,
    quality: f32,
    fps: u32,
    keep_software_encoder: bool,
) -> ResultType<MovieTierEncoderChange> {
    if keep_software_encoder && encoder_follows_frame_timestamps(encoder_cfg) {
        let mut kept_cfg = encoder_cfg.clone();
        let fps = scrap::codec::normalized_encoder_fps(fps);
        match &mut kept_cfg {
            EncoderCfg::VPX(config) => config.fps = fps,
            EncoderCfg::AOM(config) => config.fps = fps,
            #[allow(unreachable_patterns)]
            _ => {}
        }
        return Ok(MovieTierEncoderChange::Kept(kept_cfg));
    }
    let (encoder, encoder_cfg) = recreate_encoder_at_fps(encoder_cfg, use_i444, quality, fps)?;
    Ok(MovieTierEncoderChange::Recreated(encoder, encoder_cfg))
}

fn recreate_encoder_at_fps(
    encoder_cfg: &EncoderCfg,
    use_i444: bool,
    quality: f32,
    fps: u32,
) -> ResultType<(Encoder, EncoderCfg)> {
    let mut replacement_cfg = encoder_cfg.clone();
    let fps = scrap::codec::normalized_encoder_fps(fps);
    match &mut replacement_cfg {
        EncoderCfg::VPX(config) => {
            config.quality = quality;
            config.fps = fps;
        }
        EncoderCfg::AOM(config) => {
            config.quality = quality;
            config.fps = fps;
        }
        #[cfg(feature = "hwcodec")]
        EncoderCfg::HWRAM(config) => {
            config.quality = quality;
            config.fps = fps;
        }
        #[cfg(feature = "vram")]
        EncoderCfg::VRAM(config) => {
            config.quality = quality;
            config.fps = fps;
        }
    }
    let replacement = Encoder::new(replacement_cfg.clone(), use_i444)?;
    Ok((replacement, replacement_cfg))
}

fn get_encoder_config(
    c: &CapturerInfo,
    _name: String,
    quality: f32,
    record: bool,
    _portable_service: bool,
    _source: VideoSource,
    encoder_fps: u32,
) -> ResultType<EncoderCfg> {
    #[cfg(all(windows, feature = "vram"))]
    {
        let texture_off = texture_encoding_off_reason(&_name);
        if _portable_service
            || c.is_gdi()
            || c.is_cpu_only()
            || _source == VideoSource::Camera
            || texture_off.is_some()
        {
            log::info!(
                "gdi:{}, cpu_only:{}, portable:{}, texture_encoding_off:{:?}",
                c.is_gdi(),
                c.is_cpu_only(),
                _portable_service,
                texture_off
            );
            VRamEncoder::set_not_use(_name, true);
        }
    }
    #[cfg(feature = "vram")]
    Encoder::update(scrap::codec::EncodingUpdate::Check);
    // https://www.wowza.com/community/t/the-correct-keyframe-interval-in-obs-studio/95162
    let keyframe_interval = if record { Some(240) } else { None };
    let negotiated_codec = Encoder::negotiated_codec();
    match negotiated_codec {
        CodecFormat::H264 | CodecFormat::H265 => {
            let high_quality = Encoder::high_quality_profile_required();
            #[cfg(feature = "hwcodec")]
            let ram_encoder = if high_quality {
                HwRamEncoder::try_get_high_quality(negotiated_codec)
            } else {
                HwRamEncoder::preferred(negotiated_codec)
            };
            #[cfg(feature = "vram")]
            let prefer_vram = {
                #[cfg(feature = "hwcodec")]
                {
                    scrap::codec::encoder_prefers_hardware(negotiated_codec)
                        || ram_encoder
                            .as_ref()
                            .map_or(true, |encoder| encoder.is_hardware_encoder())
                }
                #[cfg(not(feature = "hwcodec"))]
                {
                    true
                }
            };
            // HQ (NVENC P5) is encoded from the texture too where the texture encoder has the
            // profile; elsewhere it stays on the RAM encoder.
            #[cfg(feature = "vram")]
            if prefer_vram {
                let feature = if high_quality {
                    VRamEncoder::try_get_high_quality(&c.device(), negotiated_codec)
                } else {
                    VRamEncoder::try_get(&c.device(), negotiated_codec)
                };
                if let Some(feature) = feature {
                    return Ok(EncoderCfg::VRAM(VRamEncoderConfig {
                        device: c.device(),
                        width: c.width,
                        height: c.height,
                        quality,
                        fps: encoder_fps,
                        feature,
                        keyframe_interval,
                        high_quality,
                    }));
                }
            }
            #[cfg(feature = "hwcodec")]
            if let Some(hw) = ram_encoder {
                return Ok(EncoderCfg::HWRAM(HwRamEncoderConfig {
                    name: hw.name,
                    mc_name: hw.mc_name,
                    width: c.width,
                    height: c.height,
                    quality,
                    fps: encoder_fps,
                    keyframe_interval,
                    profile: if high_quality {
                        HwEncoderProfile::HighQuality
                    } else {
                        HwEncoderProfile::Default
                    },
                }));
            }
            if high_quality {
                log::warn!(
                    "high-quality {:?} was negotiated but no matching HQ RAM encoder is available",
                    negotiated_codec
                );
            }
            let Some(fallback) = Encoder::software_fallback_codec() else {
                bail!(
                    "no peer-compatible VP8/VP9 fallback after {:?} encoder became unavailable",
                    negotiated_codec
                );
            };
            Ok(EncoderCfg::VPX(VpxEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                fps: encoder_fps,
                codec: if fallback == CodecFormat::VP8 {
                    VpxVideoCodecId::VP8
                } else {
                    VpxVideoCodecId::VP9
                },
                keyframe_interval,
            }))
        }
        format @ (CodecFormat::VP8 | CodecFormat::VP9) => Ok(EncoderCfg::VPX(VpxEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            fps: encoder_fps,
            codec: if format == CodecFormat::VP8 {
                VpxVideoCodecId::VP8
            } else {
                VpxVideoCodecId::VP9
            },
            keyframe_interval,
        })),
        CodecFormat::AV1 => {
            #[cfg(feature = "hwcodec")]
            if Encoder::av1_hardware_allowed() {
                if let Some(hw) = HwRamEncoder::try_get_hardware(CodecFormat::AV1) {
                    return Ok(EncoderCfg::HWRAM(HwRamEncoderConfig {
                        name: hw.name,
                        mc_name: hw.mc_name,
                        width: c.width,
                        height: c.height,
                        quality,
                        fps: encoder_fps,
                        keyframe_interval,
                        profile: Default::default(),
                    }));
                }

            }
            Ok(EncoderCfg::AOM(AomEncoderConfig {
                width: c.width as _,
                height: c.height as _,
                quality,
                fps: encoder_fps,
                keyframe_interval,
            }))
        }
        _ => Ok(EncoderCfg::VPX(VpxEncoderConfig {
            width: c.width as _,
            height: c.height as _,
            quality,
            fps: encoder_fps,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval,
        })),
    }
}

fn get_recorder(
    record_incoming: bool,
    display_idx: usize,
    camera: bool,
) -> Arc<Mutex<Option<Recorder>>> {
    #[cfg(windows)]
    let root = crate::platform::is_root();
    #[cfg(not(windows))]
    let root = false;
    let recorder = if record_incoming {
        use crate::hbbs_http::record_upload;

        let tx = if record_upload::is_enable() {
            let (tx, rx) = std::sync::mpsc::channel();
            record_upload::run(rx);
            Some(tx)
        } else {
            None
        };
        Recorder::new(RecorderContext {
            server: true,
            id: Config::get_id(),
            dir: crate::ui_interface::video_save_directory(root),
            display_idx,
            camera,
            tx,
        })
        .map_or(Default::default(), |r| Arc::new(Mutex::new(Some(r))))
    } else {
        Default::default()
    };

    recorder
}

#[cfg(target_os = "android")]
fn check_change_scale(hardware: bool) -> ResultType<()> {
    use hbb_common::config::keys::OPTION_ENABLE_ANDROID_SOFTWARE_ENCODING_HALF_SCALE as SCALE_SOFT;

    // isStart flag is set at the end of startCapture() in Android, wait it to be set.
    let n = 60; // 3s
    for i in 0..n {
        if scrap::is_start() == Some(true) {
            log::info!("start flag is set");
            break;
        }
        log::info!("wait for start, {i}");
        std::thread::sleep(Duration::from_millis(50));
        if i == n - 1 {
            log::error!("wait for start timeout");
        }
    }
    let screen_size = scrap::screen_size();
    let scale_soft = hbb_common::config::option2bool(SCALE_SOFT, &Config::get_option(SCALE_SOFT));
    let half_scale = !hardware && scale_soft;
    log::info!("hardware: {hardware}, scale_soft: {scale_soft}, screen_size: {screen_size:?}",);
    scrap::android::call_main_service_set_by_name(
        "half_scale",
        Some(half_scale.to_string().as_str()),
        None,
    )
    .ok();
    let old_scale = screen_size.2;
    let new_scale = scrap::screen_size().2;
    log::info!("old_scale: {old_scale}, new_scale: {new_scale}");
    if old_scale != new_scale {
        log::info!("switch due to scale changed, {old_scale} -> {new_scale}");
        // switch is not a must, but it is better to do so.
        bail!("SWITCH");
    }
    Ok(())
}

fn check_privacy_mode_changed(
    sp: &GenericService,
    display_idx: usize,
    ci: &CapturerInfo,
) -> ResultType<()> {
    let privacy_mode_id_2 = get_privacy_mode_conn_id().unwrap_or(INVALID_PRIVACY_MODE_CONN_ID);
    if ci.privacy_mode_id != privacy_mode_id_2 {
        if privacy_mode_id_2 != INVALID_PRIVACY_MODE_CONN_ID {
            let msg_out = crate::common::make_privacy_mode_msg(
                back_notification::PrivacyModeState::PrvOnByOther,
                "".to_owned(),
            );
            sp.send_to_others(msg_out, privacy_mode_id_2);
        }
        log::info!("switch due to privacy mode changed");
        try_broadcast_display_changed(&sp, display_idx, ci, true).ok();
        bail!("SWITCH");
    }
    Ok(())
}

#[inline]
fn handle_one_frame(
    display: usize,
    sp: &GenericService,
    frame: EncodeInput,
    ms: i64,
    encoder: &mut Encoder,
    recorder: Arc<Mutex<Option<Recorder>>>,
    encode_fail_counter: &mut usize,
    hw_no_valid_frame_since: &mut Option<Instant>,
    first_frame: &mut bool,
    stream_id: u64,
    next_frame_id: &mut u64,
    reference_refresh_pending: &mut Option<PendingReferenceRefresh>,
    width: usize,
    height: usize,
) -> ResultType<HashSet<i32>> {
    let mut send_conn_ids: HashSet<i32> = Default::default();
    let first = *first_frame;
    *first_frame = false;
    match encoder.encode_to_message(frame, ms) {
        Ok(mut vf) => {
            *encode_fail_counter = 0;
            *hw_no_valid_frame_since = None;
            vf.display = display as _;
            let frame_id = stamp_video_frame(&mut vf, stream_id, next_frame_id, ms);
            let (payload_bytes, frame_count, has_keyframe) =
                scrap::codec::video_frame_payload_stats(&vf).unwrap_or((0, 0, false));
            let admits_subscriber = starts_with_keyframe(&vf);
            let mut msg = Message::new();
            msg.set_video_frame(vf);
            recorder
                .lock()
                .unwrap()
                .as_mut()
                .map(|r| r.write_message(&msg, width, height));
            send_conn_ids = sp.send_video_frame_with_join(msg, admits_subscriber);
            if first {
                log::info!(
                    "diag first video frame encoded: service={}, display={}, stream_id={}, frame_id={}, width={}, height={}, targets={:?}, negotiated={:?}, hardware={}, bitrate={}, payload_bytes={}, frame_count={}, keyframe={}, capture_ms={}",
                    sp.name(),
                    display,
                    stream_id,
                    frame_id,
                    width,
                    height,
                    send_conn_ids,
                    Encoder::negotiated_codec(),
                    encoder.is_hardware(),
                    encoder.bitrate(),
                    payload_bytes,
                    frame_count,
                    has_keyframe,
                    ms
                );
            }
            if let Some(mut refresh) = reference_refresh_pending.take() {
                let elapsed_ms = refresh.requested_at.elapsed().as_millis();
                if has_keyframe {
                    log::info!(
                        "diag video reference refresh encoded: service={}, display={}, reason={:?}, elapsed_ms={}, non_keyframe_frames={}, bitrate={}, payload_bytes={}, frame_count={}, keyframe=true",
                        sp.name(),
                        display,
                        refresh.reason,
                        elapsed_ms,
                        refresh.non_keyframe_frames,
                        encoder.bitrate(),
                        payload_bytes,
                        frame_count,
                    );
                } else {
                    refresh.non_keyframe_frames = refresh.non_keyframe_frames.saturating_add(1);
                    if refresh.non_keyframe_frames == 1 {
                        log::info!(
                            "diag video reference refresh waiting for keyframe: service={}, display={}, reason={:?}, elapsed_ms={}",
                            sp.name(),
                            display,
                            refresh.reason,
                            elapsed_ms,
                        );
                    }
                    *reference_refresh_pending = Some(refresh);
                }
            }
        }
        Err(e) => {
            let is_hw_no_valid_frame = encoder.is_hardware()
                && e.chain()
                    .any(|cause| cause.to_string() == ENCODE_NO_VALID_FRAME);
            *encode_fail_counter += 1;
            if is_hw_no_valid_frame {
                let warmup_start = hw_no_valid_frame_since.get_or_insert_with(Instant::now);
                let warmup_elapsed = warmup_start.elapsed();
                if warmup_elapsed < HW_ENCODER_WARMUP_TIMEOUT {
                    if *encode_fail_counter == 1 {
                        log::warn!(
                            "hardware encoder has no packet yet: {e:?}, warmup_timeout_ms={}",
                            HW_ENCODER_WARMUP_TIMEOUT.as_millis()
                        );
                    }
                    // Nothing was sent: the first frame is still to come, and the low-power
                    // modes keep repeating the last frame only while it is.
                    *first_frame = first;
                    return Ok(send_conn_ids);
                }
                *encode_fail_counter = 0;
                *hw_no_valid_frame_since = None;
                let Some(fallback) = step_down_from_failed_encoder(
                    &sp.name(),
                    encoder,
                    "no packet in the warm-up time",
                ) else {
                    log::error!(
                        "hardware encoder warmup timed out with no peer-compatible VP8/VP9 fallback: elapsed_ms={}, error={e:?}",
                        warmup_elapsed.as_millis(),
                    );
                    return Err(e);
                };
                log::error!(
                    "switch to {fallback} due to hardware encoder warmup timeout: elapsed_ms={}, error={e:?}",
                    warmup_elapsed.as_millis(),
                );
                bail!("SWITCH");
            }
            *hw_no_valid_frame_since = None;
            if first {
                log::warn!(
                    "diag first video frame encode failed: service={}, display={}, negotiated={:?}, hardware={}, capture_ms={}, err={:?}",
                    sp.name(),
                    display,
                    Encoder::negotiated_codec(),
                    encoder.is_hardware(),
                    ms,
                    e
                );
            }
            // Encoding errors are not frequent except on Android
            if !cfg!(target_os = "android") {
                log::error!("encode fail: {e:?}, times: {}", *encode_fail_counter,);
            }
            let max_fail_times = if cfg!(target_os = "android") && encoder.is_hardware() {
                9
            } else {
                3
            };
            let repeat = !encoder.latency_free();
            // repeat encoders can reach max_fail_times on the first frame
            if (first && !repeat) || *encode_fail_counter >= max_fail_times {
                *encode_fail_counter = 0;
                if encoder.is_hardware() {
                    let Some(fallback) = step_down_from_failed_encoder(
                        &sp.name(),
                        encoder,
                        "encode errors in a row",
                    ) else {
                        log::error!(
                            "hardware encoding failed with no peer-compatible VP8/VP9 fallback, first frame: {first}, error: {e:?}"
                        );
                        return Err(e);
                    };
                    log::error!(
                        "switch to {fallback} due to hardware encoding fails without disabling hwcodec availability, first frame: {first}, error: {e:?}"
                    );
                    bail!("SWITCH");
                }
            }
            match e.to_string().as_str() {
                scrap::codec::ENCODE_NEED_SWITCH => {
                    let Some(fallback) = step_down_from_failed_encoder(
                        &sp.name(),
                        encoder,
                        "the encoder asked to be replaced",
                    ) else {
                        log::error!(
                            "encoder requested a switch with no peer-compatible VP8/VP9 fallback: {e:?}"
                        );
                        return Err(e);
                    };
                    log::error!(
                        "switch to {fallback} due to encoder need switch without disabling hwcodec availability"
                    );
                    bail!("SWITCH");
                }
                _ => {}
            }
        }
    }
    Ok(send_conn_ids)
}

#[inline]
pub fn refresh() {
    #[cfg(target_os = "android")]
    Display::refresh_size();
}

#[cfg(windows)]
fn start_uac_elevation_check() {
    static START: Once = Once::new();
    START.call_once(|| {
        if !crate::platform::is_installed() && !crate::platform::is_root() {
            std::thread::spawn(|| loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if let Ok(uac) = is_process_consent_running() {
                    *IS_UAC_RUNNING.lock().unwrap() = uac;
                }
                if !crate::platform::is_elevated(None).unwrap_or(false) {
                    if let Ok(elevated) = crate::platform::is_foreground_window_elevated() {
                        *IS_FOREGROUND_WINDOW_ELEVATED.lock().unwrap() = elevated;
                    }
                }
            });
        }
    });
}

#[inline]
fn try_broadcast_display_changed(
    sp: &GenericService,
    display_idx: usize,
    cap: &CapturerInfo,
    refresh: bool,
) -> ResultType<()> {
    if refresh {
        // Get display information immediately.
        crate::display_service::check_displays_changed().ok();
    }
    if let Some(display) = check_display_changed(
        cap.ndisplay,
        cap.current,
        (cap.origin.0, cap.origin.1, cap.width, cap.height),
    ) {
        log::info!("Display {} changed", display);
        if let Some(msg_out) =
            make_display_changed_msg(display_idx, Some(display), VideoSource::Monitor)
        {
            let msg_out = Arc::new(msg_out);
            sp.send_shared(msg_out.clone());
            // switch display may occur before the first video frame, add snapshot to send to new subscribers
            sp.snapshot(move |sps| {
                sps.send_shared(msg_out.clone());
                Ok(())
            })?;
            bail!("SWITCH");
        }
    }
    Ok(())
}

pub fn make_display_changed_msg(
    display_idx: usize,
    opt_display: Option<DisplayInfo>,
    source: VideoSource,
) -> Option<Message> {
    let display = match opt_display {
        Some(d) => d,
        None => match source {
            VideoSource::Monitor => display_service::get_display_info(display_idx)?,
            VideoSource::Camera => camera::Cameras::get_sync_cameras()
                .get(display_idx)?
                .clone(),
        },
    };
    let mut misc = Misc::new();
    misc.set_switch_display(SwitchDisplay {
        display: display_idx as _,
        x: display.x,
        y: display.y,
        width: display.width,
        height: display.height,
        cursor_embedded: match source {
            VideoSource::Monitor => display_service::capture_cursor_embedded(),
            VideoSource::Camera => false,
        },
        #[cfg(not(target_os = "android"))]
        resolutions: Some(SupportedResolutions {
            resolutions: match source {
                VideoSource::Monitor => {
                    if display.name.is_empty() {
                        vec![]
                    } else {
                        crate::platform::resolutions(&display.name)
                    }
                }
                VideoSource::Camera => camera::Cameras::get_camera_resolution(display_idx)
                    .ok()
                    .into_iter()
                    .collect(),
            },
            ..SupportedResolutions::default()
        })
        .into(),
        original_resolution: display.original_resolution,
        ..Default::default()
    });
    let mut msg_out = Message::new();
    msg_out.set_misc(misc);
    Some(msg_out)
}

/// How long a custom quality must stay unchanged before an encoder that cannot change its
/// quality is made again with it.
const CUSTOM_QUALITY_SETTLE_TIME: Duration = Duration::from_secs(1);

fn custom_quality_remakes_fixed_encoder() -> bool {
    Config::get_option(hbb_common::config::keys::OPTION_CUSTOM_QUALITY_REMAKES_FIXED_ENCODER) != "N"
}

/// The encoder quality ratio for the Text profile's bitrate target at this capture size. The
/// encoders' bitrate is `base_bitrate(width, height) * ratio`.
fn text_profile_ratio(bitrate_kbps: u32, (width, height): (usize, usize)) -> f32 {
    let base = scrap::codec::base_bitrate(width as u32, height as u32).max(1);
    bitrate_kbps as f32 / base as f32
}

/// The Text profile's ratio under the QoS: the bitrate target, lowered by as much as the QoS
/// has lowered the display's ratio below the viewers' quality (a slow network, the start of a
/// session). It never goes above the target, and the quality setting, which the profile
/// hides, does not move it.
fn text_profile_ratio_under_qos(text_ratio: f32, qos_ratio: f32, quality_ratio: f32) -> f32 {
    let network = if quality_ratio > 0.0 {
        (qos_ratio / quality_ratio).clamp(0.0, 1.0)
    } else {
        1.0
    };
    text_ratio * network
}

/// The quality ratio of a display for its encoder: the QoS ratio, or in the Text profile the
/// bitrate target under the QoS.
fn text_capped_ratio(video_qos: &mut VideoQoS, name: &str, capture_size: (usize, usize)) -> f32 {
    let ratio = video_qos.ratio(name);
    match video_qos.text_bitrate_kbps(name) {
        Some(kbps) => text_profile_ratio_under_qos(
            text_profile_ratio(kbps, capture_size),
            ratio,
            video_qos.latest_quality(name).ratio(),
        ),
        None => ratio,
    }
}

fn check_qos(
    encoder: &mut Encoder,
    ratio: &mut f32,
    spf: &mut Duration,
    client_record: bool,
    send_counter: &mut usize,
    second_instant: &mut Instant,
    name: &str,
    sp: &GenericService,
    capture_size: (usize, usize),
) -> ResultType<QosUpdate> {
    let update_display = second_instant.elapsed() > Duration::from_secs(1);
    let subscriber_ids = update_display.then(|| sp.subscriber_ids());
    if update_display {
        *second_instant = Instant::now();
    }
    let mut video_qos = VIDEO_QOS.lock().unwrap();
    if let Some(subscriber_ids) = subscriber_ids {
        video_qos.sync_subscribers(name, subscriber_ids);
    }
    *spf = video_qos.spf(name);
    let startup_safe = video_qos.startup_safe_mode(name);
    let next_ratio = text_capped_ratio(&mut video_qos, name, capture_size);
    let previous_bitrate = encoder.bitrate();
    let ratio_changed = *ratio != next_ratio;
    // A custom quality the encoder cannot take while it runs (VAAPI) waited for the next time
    // the encoder was made for another reason. It is now applied by making the encoder again,
    // once the viewer has left the setting alone (a slider sends many values); `ratio` keeps
    // the encoder's value until then.
    let custom_for_fixed_encoder = ratio_changed
        && !encoder.support_changing_quality()
        && !video_qos.in_vbr_state(name)
        && video_qos.latest_quality(name).is_custom()
        && custom_quality_remakes_fixed_encoder();
    if custom_for_fixed_encoder {
        if video_qos.latest_quality_age(name) >= CUSTOM_QUALITY_SETTLE_TIME {
            log::info!(
                "switch to apply a custom quality the encoder cannot change: ratio {} -> {}",
                *ratio,
                next_ratio
            );
            bail!("SWITCH");
        }
    } else if ratio_changed {
        *ratio = next_ratio;
        if encoder.support_changing_quality() {
            allow_err!(encoder.set_quality(*ratio));
            video_qos.store_bitrate(name, encoder.bitrate());
        } else {
            // Now only vaapi doesn't support changing quality
            if !video_qos.in_vbr_state(name) && !video_qos.latest_quality(name).is_custom() {
                log::info!("switch to change quality");
                bail!("SWITCH");
            }
        }
    }
    if client_record != video_qos.record(name) {
        log::info!("switch due to record changed");
        bail!("SWITCH");
    }
    if update_display {
        video_qos.update_display_data(name, *send_counter);
        *send_counter = 0;
    }
    let current_bitrate = encoder.bitrate();
    let text_grayscale = video_qos.text_grayscale(name);
    let text_profile =
        video_qos.text_bitrate_kbps(name).is_some() && Encoder::text_profile_active();
    drop(video_qos);
    Ok(QosUpdate {
        startup_safe,
        ratio_changed,
        previous_bitrate,
        current_bitrate,
        text_grayscale,
        text_profile,
    })
}

pub fn set_take_screenshot(display_idx: usize, sid: String, tx: Sender) {
    SCREENSHOTS.lock().unwrap().insert(
        display_idx,
        Screenshot {
            sid,
            tx,
            restore_vram: false,
        },
    );
}

// We need to this function, because the `stride` may be larger than `width * 4`.
fn get_rgba_from_pixelbuf<'a>(pixbuf: &scrap::PixelBuffer<'a>) -> ResultType<Vec<u8>> {
    let w = pixbuf.width();
    let h = pixbuf.height();
    let stride = pixbuf.stride();
    let Some(s) = stride.get(0) else {
        bail!("Invalid pixel buf stride.")
    };

    if *s == w * 4 {
        let mut rgba = vec![];
        scrap::convert(pixbuf, scrap::Pixfmt::RGBA, &mut rgba)?;
        Ok(rgba)
    } else {
        let bgra = pixbuf.data();
        let mut bit_flipped = Vec::with_capacity(w * h * 4);
        for y in 0..h {
            for x in 0..w {
                let i = s * y + 4 * x;
                bit_flipped.extend_from_slice(&[bgra[i + 2], bgra[i + 1], bgra[i], bgra[i + 3]]);
            }
        }
        Ok(bit_flipped)
    }
}

fn handle_screenshot(screenshot: Screenshot, msg: String, w: usize, h: usize, data: Vec<u8>) {
    let mut response = ScreenshotResponse::new();
    response.sid = screenshot.sid;
    if msg.is_empty() {
        if data.is_empty() {
            response.msg = "Failed to take screenshot, please try again later.".to_owned();
        } else {
            fn encode_png(width: usize, height: usize, rgba: Vec<u8>) -> ResultType<Vec<u8>> {
                let mut png = Vec::new();
                let mut encoder =
                    repng::Options::smallest(width as _, height as _).build(&mut png)?;
                encoder.write(&rgba)?;
                encoder.finish()?;
                Ok(png)
            }
            match encode_png(w as _, h as _, data) {
                Ok(png) => {
                    response.data = png.into();
                }
                Err(e) => {
                    response.msg = format!("Error encoding png: {}", e);
                }
            }
        }
    } else {
        response.msg = msg;
    }
    let mut msg_out = Message::new();
    msg_out.set_screenshot_response(response);
    if let Err(e) = screenshot
        .tx
        .send((hbb_common::tokio::time::Instant::now(), Arc::new(msg_out)))
    {
        log::error!("Failed to send screenshot, {}", e);
    }
}

#[cfg(test)]
mod helper_texture_tests {
    use super::*;

    #[test]
    fn a_helper_is_offered_textures_for_h26x_unless_switched_off_or_texture_encoding_is_off() {
        for codec in [CodecFormat::H264, CodecFormat::H265] {
            assert!(helper_textures_wanted("", false, codec));
            assert!(helper_textures_wanted("Y", false, codec));
            assert!(!helper_textures_wanted("N", false, codec));
            assert!(!helper_textures_wanted("", true, codec));
        }
        for codec in [CodecFormat::VP8, CodecFormat::VP9, CodecFormat::AV1] {
            assert!(!helper_textures_wanted("", false, codec));
        }
    }
}

#[cfg(test)]
mod movie_tier_tests {
    use super::*;
    use scrap::{codec::EncoderCfg, EncodeInput, VpxEncoderConfig, VpxVideoCodecId};

    fn vp9_config() -> EncoderCfg {
        EncoderCfg::VPX(VpxEncoderConfig {
            width: 64,
            height: 64,
            quality: 1.0,
            fps: 30,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval: None,
        })
    }

    /// A frame of the test pattern; `shade` changes it a little from frame to frame.
    fn yuv(encoder: &Encoder, shade: u8) -> Vec<u8> {
        let format = encoder.yuvfmt();
        vec![shade; format.v + format.stride[2] * format.h.div_ceil(2)]
    }

    /// The Movie cadence controller moves a VP9 stream from 30 to 24 frames a second, as the
    /// capture loop does it: `recreate_encoder_at_fps`. libvpx takes the rate from the frame
    /// timestamps and does not read the configured one, so the new encoder changes nothing
    /// but starts with a keyframe: a burst of bits at every tier change.
    #[test]
    fn movie_tier_change_with_vp9_costs_no_keyframe() {
        let config = vp9_config();
        let mut encoder = Encoder::new(config.clone(), false).unwrap();
        let pattern = yuv(&encoder, 100);
        let first = encoder
            .encode_to_message(EncodeInput::YUV(&pattern), 0)
            .unwrap();
        assert!(starts_with_keyframe(&first));
        let mut encoder = match movie_tier_encoder_change(&config, false, 1.0, 24, true).unwrap() {
            MovieTierEncoderChange::Kept(kept) => {
                assert!(matches!(
                    kept,
                    EncoderCfg::VPX(VpxEncoderConfig { fps: 24, .. })
                ));
                encoder
            }
            MovieTierEncoderChange::Recreated(..) => panic!("the VP9 encoder was made again"),
        };
        for (index, shade) in [104u8, 108, 112].into_iter().enumerate() {
            let pattern = yuv(&encoder, shade);
            if let Ok(frame) =
                encoder.encode_to_message(EncodeInput::YUV(&pattern), 42 * (index as i64 + 1))
            {
                assert!(
                    !starts_with_keyframe(&frame),
                    "a tier change forced a keyframe"
                );
            }
        }
    }

    /// With `movie-tier-keeps-software-encoder = N` the encoder is made again, as before, and
    /// starts with a keyframe.
    #[test]
    fn movie_tier_change_makes_a_new_encoder_with_the_kill_switch() {
        let config = vp9_config();
        match movie_tier_encoder_change(&config, false, 1.0, 24, false).unwrap() {
            MovieTierEncoderChange::Recreated(mut encoder, recreated) => {
                assert!(matches!(
                    recreated,
                    EncoderCfg::VPX(VpxEncoderConfig { fps: 24, .. })
                ));
                let pattern = yuv(&encoder, 100);
                let frame = encoder
                    .encode_to_message(EncodeInput::YUV(&pattern), 0)
                    .unwrap();
                assert!(starts_with_keyframe(&frame));
            }
            MovieTierEncoderChange::Kept(_) => panic!("the switch was not followed"),
        }
        assert!(encoder_follows_frame_timestamps(&config));
    }
}

#[cfg(test)]
mod first_frame_tests {
    use super::*;
    use hbb_common::message_proto::VideoFrame;
    use scrap::{codec::EncoderApi, EncodeYuvFormat};

    /// A hardware encoder that has taken frames but given no packet yet, as a MediaCodec or
    /// VideoToolbox encoder does with the first one.
    struct NoPacketYet;

    impl EncoderApi for NoPacketYet {
        fn new(_cfg: EncoderCfg, _i444: bool) -> ResultType<Self> {
            Ok(NoPacketYet)
        }

        fn encode_to_message(&mut self, _frame: EncodeInput, _ms: i64) -> ResultType<VideoFrame> {
            Err(hbb_common::anyhow::anyhow!(ENCODE_NO_VALID_FRAME))
        }

        fn yuvfmt(&self) -> EncodeYuvFormat {
            EncodeYuvFormat {
                pixfmt: Pixfmt::I420,
                w: 4,
                h: 4,
                stride: vec![4, 2, 2],
                u: 16,
                v: 20,
            }
        }

        #[cfg(feature = "vram")]
        fn input_texture(&self) -> bool {
            false
        }

        fn set_quality(&mut self, _ratio: f32) -> ResultType<()> {
            Ok(())
        }

        fn bitrate(&self) -> u32 {
            0
        }

        fn support_changing_quality(&self) -> bool {
            false
        }

        fn latency_free(&self) -> bool {
            false
        }

        fn is_hardware(&self) -> bool {
            true
        }
    }

    /// In the low-power modes the loop repeats the last frame only while `first_frame` (or a
    /// pending join or refresh) says so. A first frame that gave no packet has not been sent.
    #[test]
    fn the_first_frame_is_awaited_until_the_encoder_gives_a_packet() {
        let sp = GenericService::new("first-frame-test".to_owned(), false);
        let mut encoder = Encoder {
            codec: Box::new(NoPacketYet),
        };
        let mut encode_fail_counter = 0;
        let mut hw_no_valid_frame_since = None;
        let mut first_frame = true;
        let mut next_frame_id = 0;
        let mut reference_refresh_pending = None;
        let yuv = vec![0u8; 24];
        let sent = handle_one_frame(
            0,
            &sp,
            EncodeInput::YUV(&yuv),
            0,
            &mut encoder,
            Arc::new(Mutex::new(None)),
            &mut encode_fail_counter,
            &mut hw_no_valid_frame_since,
            &mut first_frame,
            1,
            &mut next_frame_id,
            &mut reference_refresh_pending,
            4,
            4,
        )
        .unwrap();
        assert!(sent.is_empty());
        assert!(hw_no_valid_frame_since.is_some());
        assert!(
            first_frame,
            "the first frame was taken as sent although the encoder gave no packet"
        );
    }
}

#[cfg(test)]
mod frame_wait_tests {
    use super::*;

    fn registered(display_idx: usize) -> VideoStreamKey {
        let key = VideoStreamKey::new(VideoSource::Camera, display_idx);
        FRAME_FETCHED_NOTIFIERS
            .lock()
            .unwrap()
            .entry(key)
            .or_insert_with(|| {
                let (tx, rx) = unbounded_channel();
                (tx, Arc::new(TokioMutex::new(rx)))
            });
        key
    }

    /// The wait for the viewers' fetch of a frame collects a fetch that came before it.
    #[test]
    fn a_fetch_that_came_first_is_collected() {
        registered(90);
        let mut controller = VideoFrameController::new(VideoSource::Camera, 90);
        controller.set_send(Instant::now(), HashSet::from([5]));
        notify_video_frame_fetched(VideoSource::Camera, 90, 5, None);
        let mut fetched = HashSet::new();
        let started = Instant::now();
        controller.try_wait_next(&mut fetched, 300);
        assert_eq!(fetched, HashSet::from([5]));
        assert!(started.elapsed() < Duration::from_millis(250));
        controller.reset();
    }

    /// What one wait costs the capture loop with no viewer to wait for, and with one whose fetch
    /// came first. Prints the cost.
    #[test]
    fn frame_wait_cost() {
        registered(91);
        let mut controller = VideoFrameController::new(VideoSource::Camera, 91);
        let mut fetched = HashSet::new();
        let calls = 2_000u32;
        let started = Instant::now();
        for _ in 0..calls {
            controller.try_wait_next(&mut fetched, 0);
        }
        let idle = started.elapsed();
        controller.set_send(Instant::now(), HashSet::from([7]));
        let started = Instant::now();
        for _ in 0..calls {
            notify_video_frame_fetched(VideoSource::Camera, 91, 7, None);
            fetched.clear();
            controller.try_wait_next(&mut fetched, 300);
            assert!(fetched.contains(&7));
        }
        let waiting = started.elapsed();
        controller.reset();
        println!(
            "frame wait cost: {:.1} us per call with no viewer to wait for, {:.1} us with one whose fetch came first",
            idle.as_secs_f64() * 1e6 / f64::from(calls),
            waiting.as_secs_f64() * 1e6 / f64::from(calls)
        );
    }
}

#[cfg(test)]
mod standard_loop_deadline_tests {
    use super::*;

    const PERIOD: Duration = Duration::from_micros(33_333);

    /// Runs `loops` loops of the Standard path on a made-up clock: `before` of work before
    /// `now` is taken, `work` after it, and every sleep `overshoot` longer than asked. Returns
    /// the average time from one loop's start to the next.
    fn average_period(
        mut deadline: Option<StandardLoopDeadline>,
        loops: u32,
        before: Duration,
        work: Duration,
        overshoot: Duration,
    ) -> Duration {
        let start = Instant::now();
        let mut clock = start;
        for _ in 0..loops {
            clock += before;
            let now = clock;
            clock += work;
            let elapsed = clock - now;
            let sleep = match deadline.as_mut() {
                Some(deadline) => deadline.sleep_at(now, now + elapsed, PERIOD),
                None => PERIOD.saturating_sub(elapsed),
            };
            if !sleep.is_zero() {
                clock += sleep + overshoot;
            }
        }
        (clock - start) / loops
    }

    fn micros(duration: Duration) -> i128 {
        duration.as_micros() as i128
    }

    #[test]
    fn the_work_before_now_and_the_overshoot_no_longer_add_to_every_period() {
        let before = Duration::from_millis(3);
        let work = Duration::from_millis(10);
        let overshoot = Duration::from_millis(1);
        let old = average_period(None, 300, before, work, overshoot);
        let new = average_period(Some(Default::default()), 300, before, work, overshoot);
        // As before: 33.3 + 3 + 1 ms, 27.5 frames a second instead of 30.
        assert!(
            (micros(old) - micros(PERIOD + before + overshoot)).abs() < 50,
            "{old:?}"
        );
        assert!((micros(new) - micros(PERIOD)).abs() < 50, "{new:?}");
    }

    #[test]
    fn the_first_loop_sleeps_as_before() {
        let mut deadline = StandardLoopDeadline::default();
        let now = Instant::now();
        let at = now + Duration::from_millis(10);
        assert_eq!(
            deadline.sleep_at(now, at, PERIOD),
            PERIOD - Duration::from_millis(10)
        );
    }

    #[test]
    fn a_loop_a_little_late_is_made_up_by_the_next() {
        let mut deadline = StandardLoopDeadline::default();
        let start = Instant::now();
        let first = deadline.sleep_at(start, start + Duration::from_millis(10), PERIOD);
        let next_start = start + Duration::from_millis(10) + first;
        // The second loop takes 40 ms, 7 ms more than a period.
        let second_end = next_start + Duration::from_millis(40);
        assert_eq!(
            deadline.sleep_at(next_start, second_end, PERIOD),
            Duration::ZERO
        );
        // The third is quick and ends its period on the deadline two periods after the first.
        let third_end = second_end + Duration::from_millis(10);
        let third = deadline.sleep_at(second_end, third_end, PERIOD);
        assert_eq!(third_end + third, start + PERIOD * 3);
    }

    #[test]
    fn a_loop_more_than_a_period_late_starts_again_without_a_burst() {
        let mut deadline = StandardLoopDeadline::default();
        let start = Instant::now();
        let first = deadline.sleep_at(start, start + Duration::from_millis(10), PERIOD);
        let next_start = start + Duration::from_millis(10) + first;
        // A stall of 100 ms, three periods.
        let stalled_end = next_start + Duration::from_millis(100);
        assert_eq!(
            deadline.sleep_at(next_start, stalled_end, PERIOD),
            Duration::ZERO
        );
        // The next loop gets a full period again instead of catching up.
        let next_end = stalled_end + Duration::from_millis(10);
        assert_eq!(
            deadline.sleep_at(stalled_end, next_end, PERIOD),
            PERIOD - Duration::from_millis(10)
        );
    }

    #[test]
    fn a_new_period_starts_from_the_loop() {
        let mut deadline = StandardLoopDeadline::default();
        let start = Instant::now();
        let first = deadline.sleep_at(start, start + Duration::from_millis(10), PERIOD);
        let next_start = start + Duration::from_millis(10) + first;
        let slower = Duration::from_millis(100);
        let next_end = next_start + Duration::from_millis(10);
        assert_eq!(
            deadline.sleep_at(next_start, next_end, slower),
            slower - Duration::from_millis(10)
        );
    }
}

#[cfg(test)]
mod custom_quality_tests {
    use super::*;
    use hbb_common::message_proto::VideoFrame;
    use scrap::{codec::EncoderApi, EncodeYuvFormat};

    const SERVICE: &str = "custom-quality-test";
    const VIEWER: i32 = 990_001;

    /// An encoder that cannot change its quality while it runs, as VAAPI.
    struct FixedQuality;

    impl EncoderApi for FixedQuality {
        fn new(_cfg: EncoderCfg, _i444: bool) -> ResultType<Self> {
            Ok(FixedQuality)
        }

        fn encode_to_message(&mut self, _frame: EncodeInput, _ms: i64) -> ResultType<VideoFrame> {
            Ok(VideoFrame::new())
        }

        fn yuvfmt(&self) -> EncodeYuvFormat {
            EncodeYuvFormat {
                pixfmt: Pixfmt::I420,
                w: 4,
                h: 4,
                stride: vec![4, 2, 2],
                u: 16,
                v: 20,
            }
        }

        #[cfg(feature = "vram")]
        fn input_texture(&self) -> bool {
            false
        }

        fn set_quality(&mut self, _ratio: f32) -> ResultType<()> {
            Ok(())
        }

        fn bitrate(&self) -> u32 {
            1_000
        }

        fn support_changing_quality(&self) -> bool {
            false
        }

        fn latency_free(&self) -> bool {
            true
        }

        fn is_hardware(&self) -> bool {
            true
        }
    }

    /// A custom quality the encoder cannot take while it runs is applied by making the encoder
    /// again (the loop restarts with `SWITCH`) once the viewer has left the setting alone for a
    /// second; before, it waited for some other reason to make the encoder again.
    #[test]
    fn a_custom_quality_reaches_an_encoder_that_cannot_change_it() {
        {
            let mut qos = VIDEO_QOS.lock().unwrap();
            qos.new_display(SERVICE.to_owned());
            qos.on_connection_open(VIEWER);
            qos.sync_subscribers(SERVICE, HashSet::from([VIEWER]));
            qos.user_image_quality(VIEWER, 75 << 8);
        }
        let sp = GenericService::new(SERVICE.to_owned(), false);
        let mut encoder = Encoder {
            codec: Box::new(FixedQuality),
        };
        let mut ratio = 0.05f32;
        let mut spf = Duration::from_millis(33);
        let mut send_counter = 0;
        let mut second_instant = Instant::now();
        let mut check = |ratio: &mut f32| {
            // Not a second since the last subscriber sync: it would drop the viewer, who is not
            // a subscriber of this test's service.
            second_instant = Instant::now();
            check_qos(
                &mut encoder,
                ratio,
                &mut spf,
                false,
                &mut send_counter,
                &mut second_instant,
                SERVICE,
                &sp,
                (1920, 1080),
            )
            .err()
            .map(|err| err.to_string())
        };
        let at_once = check(&mut ratio);
        std::thread::sleep(Duration::from_millis(1_100));
        let a_second_later = check(&mut ratio);
        VIDEO_QOS.lock().unwrap().on_connection_close(VIEWER);
        assert_eq!(
            at_once, None,
            "made again while the viewer may still move the slider"
        );
        assert_eq!(
            a_second_later.as_deref(),
            Some("SWITCH"),
            "the custom quality never reached the encoder"
        );
    }
}

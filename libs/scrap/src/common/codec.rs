use std::{
    collections::{HashMap, HashSet},
    ops::{Deref, DerefMut},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};

#[cfg(feature = "hwcodec")]
use crate::hwcodec::*;
#[cfg(feature = "mediacodec")]
use crate::mediacodec::{
    MediaCodecDecodeOutcome, MediaCodecDecoder, H264_DECODER_SUPPORT, H265_DECODER_SUPPORT,
};
#[cfg(feature = "vram")]
use crate::vram::*;
use crate::{
    aom::{AomDecoder, AomEncoder, AomEncoderConfig},
    common::GoogleImage,
    vpxcodec::{VpxDecoder, VpxDecoderConfig, VpxEncoder, VpxEncoderConfig, VpxVideoCodecId},
    CodecFormat, EncodeInput, EncodeYuvFormat, ImageRgb, ImageTexture,
};

#[cfg(target_os = "windows")]
use hbb_common::config::option2bool;
use hbb_common::{
    anyhow::anyhow,
    bail,
    config::{Config, PeerConfig},
    lazy_static, log,
    message_proto::{
        supported_decoding::PreferCodec, video_frame, Chroma, CodecAbility, EncodedVideoFrames,
        SupportedDecoding, SupportedEncoding, VideoFrame,
    },
    sysinfo::{System, SystemExt},
    ResourceMode, OPTION_HOST_RESOURCE_MODE,
    ResultType,
};

lazy_static::lazy_static! {
    static ref PEER_DECODINGS: Arc<Mutex<HashMap<i32, SupportedDecoding>>> = Default::default();
    static ref ENCODE_CODEC_FORMAT: Arc<Mutex<CodecFormat>> = Arc::new(Mutex::new(CodecFormat::VP9));
    static ref ENCODE_CODEC_PREFERENCE: Arc<Mutex<PreferCodec>> = Arc::new(Mutex::new(PreferCodec::Auto));
    static ref THREAD_LOG_TIME: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
    static ref USABLE_ENCODING: Arc<Mutex<Option<SupportedEncoding>>> = Arc::new(Mutex::new(None));
    static ref REQUESTED_RESOURCE_MODE: Arc<Mutex<ResourceMode>> =
        Arc::new(Mutex::new(ResourceMode::Normal));
    /// The viewer whose most recent video request owns the shared encoder policy.
    /// `None` preserves the legacy aggregate policy used before shared-viewer
    /// ownership was introduced.
    static ref SHARED_POLICY_VIEWER: Arc<Mutex<Option<i32>>> = Arc::new(Mutex::new(None));
    /// Connections that asked for the Text video profile.
    static ref TEXT_PROFILE_PEERS: Arc<Mutex<HashSet<i32>>> = Default::default();
}

/// The negotiated Text profile uses software AV1 and requires AV1 support on every viewer.
static TEXT_PROFILE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether all of these connections asked for the Text profile (and there is one at least).
fn all_request_text_profile<'a>(
    mut connections: impl Iterator<Item = &'a i32>,
    text_peers: &HashSet<i32>,
) -> bool {
    let mut any = false;
    connections.all(|id| {
        any = true;
        text_peers.contains(id)
    }) && any
}

pub const ENCODE_NEED_SWITCH: &'static str = "ENCODE_NEED_SWITCH";
pub const DEFAULT_ENCODER_FPS: u32 = 30;
pub const MAX_ENCODER_FPS: u32 = 120;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DecoderPreference {
    #[default]
    Auto,
    Hardware,
    Software,
}

impl DecoderPreference {
    pub fn from_option(value: &str) -> Self {
        if value.ends_with("-sw") {
            Self::Software
        } else if value.ends_with("-hw")
            || matches!(value, "h264" | "h265" | "h264-hq" | "h265-hq")
        {
            Self::Hardware
        } else {
            Self::Auto
        }
    }

    pub fn use_hardware(self, prefer_hardware: bool) -> bool {
        match self {
            Self::Auto => prefer_hardware,
            Self::Hardware => true,
            Self::Software => false,
        }
    }
}

pub(super) fn decoder_backend_order(prefer_hardware: bool, fallback: usize) -> [bool; 2] {
    // Retry the other implementation first after a stream-local failure.
    let hardware_first = prefer_hardware ^ (fallback % 2 != 0);
    [hardware_first, !hardware_first]
}

fn decoder_backend_order_for_resource_mode(
    prefer_hardware: bool,
    fallback: usize,
    mode: ResourceMode,
) -> [bool; 2] {
    if mode.hardware_allowed() {
        decoder_backend_order(prefer_hardware, fallback)
    } else {
        [false, false]
    }
}

pub fn host_resource_mode() -> ResourceMode {
    ResourceMode::from_config(&Config::get_option(OPTION_HOST_RESOURCE_MODE))
        .strongest(*REQUESTED_RESOURCE_MODE.lock().unwrap())
}

fn configured_prefer_hardware_codec() -> bool {
    use hbb_common::config::keys::OPTION_ENABLE_HWCODEC;
    hbb_common::config::option2bool(
        OPTION_ENABLE_HWCODEC,
        &Config::get_option(OPTION_ENABLE_HWCODEC),
    )
}

pub fn prefer_hardware_codec() -> bool {
    configured_prefer_hardware_codec()
}

pub fn encoder_prefers_hardware(format: CodecFormat) -> bool {
    if !host_resource_mode().hardware_allowed() {
        return false;
    }
    encoder_backend_preference(
        &Config::get_option(hbb_common::config::keys::OPTION_ENCODER_CODEC_PREFERENCE),
        format,
        prefer_hardware_codec(),
    )
}

fn encoder_backend_preference(option: &str, format: CodecFormat, prefer_hardware: bool) -> bool {
    // A viewer may request a different format. Only apply a format-specific
    // host backend choice to that format; otherwise resolve the Auto backend.
    let selected = preference_from_codec_option(option);
    if selected == PreferCodec::Auto
        || codec_for_preference(selected, CodecFormat::Unknown) != format
    {
        prefer_hardware
    } else {
        DecoderPreference::from_option(option).use_hardware(prefer_hardware)
    }
}

pub fn encoder_capabilities() -> HashMap<&'static str, bool> {
    #[allow(unused_mut)]
    let mut caps = HashMap::from([
        ("encVp8", true),
        ("encVp9", true),
        ("encAv1Sw", !disable_av1()),
        ("encAv1Hw", false),
        ("encH264Sw", false),
        ("encH264Hw", false),
        ("encH264Hq", false),
        ("encH265Sw", false),
        ("encH265Hw", false),
        ("encH265Hq", false),
    ]);
    #[cfg(feature = "hwcodec")]
    if host_resource_mode().hardware_allowed() {
        for (format, hardware, software, hq) in [
            (CodecFormat::AV1, "encAv1Hw", "encAv1Sw", None),
            (
                CodecFormat::H264,
                "encH264Hw",
                "encH264Sw",
                Some("encH264Hq"),
            ),
            (
                CodecFormat::H265,
                "encH265Hw",
                "encH265Sw",
                Some("encH265Hq"),
            ),
        ] {
            caps.insert(
                hardware,
                (format != CodecFormat::AV1 || !disable_av1())
                    && HwRamEncoder::try_get_hardware(format).is_some(),
            );
            if format != CodecFormat::AV1 {
                caps.insert(software, HwRamEncoder::try_get_software(format).is_some());
            }
            if let Some(hq) = hq {
                caps.insert(hq, HwRamEncoder::try_get_high_quality(format).is_some());
            }
        }
    }
    #[cfg(feature = "vram")]
    if enable_vram_option(true) {
        *caps.entry("encH264Hw").or_default() |=
            !VRamEncoder::available(CodecFormat::H264).is_empty();
        *caps.entry("encH265Hw").or_default() |=
            !VRamEncoder::available(CodecFormat::H265).is_empty();
    }
    if !host_resource_mode().hardware_allowed() {
        for key in [
            "encAv1Sw",
            "encAv1Hw",
            "encH264Sw",
            "encH264Hw",
            "encH264Hq",
            "encH265Sw",
            "encH265Hw",
            "encH265Hq",
        ] {
            caps.insert(key, false);
        }
    }
    for (format, hardware, software) in [
        ("encAv1", "encAv1Hw", "encAv1Sw"),
        ("encH264", "encH264Hw", "encH264Sw"),
        ("encH265", "encH265Hw", "encH265Sw"),
    ] {
        caps.insert(format, caps[hardware] || caps[software]);
    }
    caps
}

pub fn decoder_capabilities() -> HashMap<&'static str, bool> {
    decoder_capabilities_for_rendering(true, None)
}

/// Return decoder capabilities that are safe to advertise without consulting
/// GPU state. The key set matches `decoder_capabilities_for_rendering`; every
/// hardware entry is false and the aggregate entries describe software only.
pub fn software_decoder_capabilities() -> HashMap<&'static str, bool> {
    let mut caps = HashMap::from([
        ("vp8", true),
        ("vp9", true),
        ("av1Sw", !disable_av1()),
        ("av1Hw", false),
        ("h264Sw", false),
        ("h264Hw", false),
        ("h265Sw", false),
        ("h265Hw", false),
    ]);
    #[cfg(feature = "hwcodec")]
    {
        // This cache probes only the optional software FFmpeg decoders. It
        // does not load GPU configuration or instantiate a hardware backend.
        let software = hwcodec::ffmpeg_ram::decode::Decoder::available_software_decoders();
        caps.insert(
            "h264Sw",
            software
                .iter()
                .any(|codec| matches!(codec.format, hwcodec::common::DataFormat::H264)),
        );
        caps.insert(
            "h265Sw",
            software
                .iter()
                .any(|codec| matches!(codec.format, hwcodec::common::DataFormat::H265)),
        );
    }
    for (format, hardware, software) in [
        ("av1", "av1Hw", "av1Sw"),
        ("h264", "h264Hw", "h264Sw"),
        ("h265", "h265Hw", "h265Sw"),
    ] {
        caps.insert(
            format,
            caps.get(hardware).copied().unwrap_or(false)
                || caps.get(software).copied().unwrap_or(false),
        );
    }
    caps
}

pub fn decoder_capabilities_for_rendering(
    _texture_render: bool,
    _luid: Option<i64>,
) -> HashMap<&'static str, bool> {
    #[allow(unused_mut)]
    let mut caps = HashMap::from([
        ("vp8", true),
        ("vp9", true),
        ("av1Sw", !disable_av1()),
        ("av1Hw", false),
        ("h264Sw", false),
        ("h264Hw", false),
        ("h265Sw", false),
        ("h265Hw", false),
    ]);
    #[cfg(feature = "hwcodec")]
    for (format, hardware, software) in [
        (CodecFormat::AV1, "av1Hw", "av1Sw"),
        (CodecFormat::H264, "h264Hw", "h264Sw"),
        (CodecFormat::H265, "h265Hw", "h265Sw"),
    ] {
        caps.insert(hardware, HwRamDecoder::supports(format, true));
        if format != CodecFormat::AV1 {
            caps.insert(software, HwRamDecoder::supports(format, false));
        }
    }
    #[cfg(feature = "vram")]
    if _texture_render && allow_d3d_render() {
        let hardware = match _luid {
            Some(luid) => (
                !VRamDecoder::available(CodecFormat::H264, Some(luid)).is_empty(),
                !VRamDecoder::available(CodecFormat::H265, Some(luid)).is_empty(),
            ),
            None => VRamDecoder::possible_available_without_check(),
        };
        *caps.entry("h264Hw").or_default() |= hardware.0;
        *caps.entry("h265Hw").or_default() |= hardware.1;
    }
    #[cfg(feature = "mediacodec")]
    {
        *caps.entry("h264Hw").or_default() |=
            H264_DECODER_SUPPORT.load(std::sync::atomic::Ordering::SeqCst);
        *caps.entry("h265Hw").or_default() |=
            H265_DECODER_SUPPORT.load(std::sync::atomic::Ordering::SeqCst);
    }
    for (format, hardware, software) in [
        ("av1", "av1Hw", "av1Sw"),
        ("h264", "h264Hw", "h264Sw"),
        ("h265", "h265Hw", "h265Sw"),
    ] {
        caps.insert(format, caps[hardware] || caps[software]);
    }
    caps
}

pub fn format_request(preference: PreferCodec) -> PreferCodec {
    match preference {
        PreferCodec::AV1_SW | PreferCodec::AV1_HW => PreferCodec::AV1,
        PreferCodec::H264_HQ => PreferCodec::H264,
        PreferCodec::H265_HQ => PreferCodec::H265,
        other => other,
    }
}

pub fn decoders_for_remote_encoding(
    mut local: HashMap<&'static str, bool>,
    remote: &SupportedEncoding,
) -> HashMap<&'static str, bool> {
    // Visibility follows the local build; availability also checks the host.
    for key in ["h264Sw", "h265Sw"] {
        let local_key = if key == "h264Sw" {
            "local-h264Sw"
        } else {
            "local-h265Sw"
        };
        local.insert(local_key, local.get(key).copied().unwrap_or(false));
    }
    local.insert("requestH264Hq", remote.h264_hq);
    local.insert("requestH265Hq", remote.h265_hq);
    // The host has the Text video profile.
    local.insert("textMode", remote.text_mode);
    *local.entry("vp8").or_default() &= remote.vp8;
    // VP9 is the protocol baseline. Hardware flags describe the host only;
    // either implementation can produce the format a local decoder accepts.
    for (keys, supported) in [
        (["av1", "av1Hw", "av1Sw"], remote.av1 || remote.av1_hw),
        (["h264", "h264Hw", "h264Sw"], remote.h264),
        (["h265", "h265Hw", "h265Sw"], remote.h265),
    ] {
        for key in keys {
            *local.entry(key).or_default() &= supported;
        }
    }
    local
}

pub fn normalized_encoder_fps(fps: u32) -> u32 {
    if (1..=MAX_ENCODER_FPS).contains(&fps) {
        fps
    } else {
        DEFAULT_ENCODER_FPS
    }
}

#[derive(Debug, Clone)]
pub enum EncoderCfg {
    VPX(VpxEncoderConfig),
    AOM(AomEncoderConfig),
    #[cfg(feature = "hwcodec")]
    HWRAM(HwRamEncoderConfig),
    #[cfg(feature = "vram")]
    VRAM(VRamEncoderConfig),
}

impl EncoderCfg {
    pub fn is_high_quality(&self) -> bool {
        #[cfg(feature = "hwcodec")]
        if let Self::HWRAM(config) = self {
            return config.profile == HwEncoderProfile::HighQuality;
        }
        #[cfg(feature = "vram")]
        if let Self::VRAM(config) = self {
            return config.high_quality;
        }
        false
    }

    pub fn fps(&self) -> u32 {
        match self {
            Self::VPX(config) => config.fps,
            Self::AOM(config) => config.fps,
            #[cfg(feature = "hwcodec")]
            Self::HWRAM(config) => config.fps,
            #[cfg(feature = "vram")]
            Self::VRAM(config) => config.fps,
        }
    }
}

pub trait EncoderApi {
    fn new(cfg: EncoderCfg, i444: bool) -> ResultType<Self>
    where
        Self: Sized;

    fn encode_to_message(&mut self, frame: EncodeInput, ms: i64) -> ResultType<VideoFrame>;

    fn yuvfmt(&self) -> EncodeYuvFormat;

    #[cfg(feature = "vram")]
    fn input_texture(&self) -> bool;

    fn set_quality(&mut self, ratio: f32) -> ResultType<()>;

    /// Holds the quantizer at the best value `ratio` allows, for the frames that follow, until
    /// `set_quality`. A still picture encoded again is brought up to that quality; the parts
    /// that already have it cost almost nothing. `false`: the encoder cannot, nothing changed.
    fn hold_best_quality(&mut self, _ratio: f32) -> ResultType<bool> {
        Ok(false)
    }

    fn request_keyframe(&mut self) -> bool {
        false
    }

    fn bitrate(&self) -> u32;

    fn support_changing_quality(&self) -> bool;

    fn latency_free(&self) -> bool;

    fn is_hardware(&self) -> bool;
}

pub struct Encoder {
    pub codec: Box<dyn EncoderApi>,
}

#[derive(Clone, Copy)]
struct UsableCodecs {
    vp8: bool,
    vp9: bool,
    av1: bool,
    h264: bool,
    h265: bool,
}

impl UsableCodecs {
    fn supports(self, preference: PreferCodec) -> bool {
        match format_request(preference) {
            PreferCodec::Auto => true,
            PreferCodec::VP8 => self.vp8,
            PreferCodec::VP9 => self.vp9,
            PreferCodec::AV1 | PreferCodec::AV1_SW | PreferCodec::AV1_HW => self.av1,
            PreferCodec::H264 | PreferCodec::H264_HQ => self.h264,
            PreferCodec::H265 | PreferCodec::H265_HQ => self.h265,
        }
    }
}

fn explicit_codec_preference_order() -> &'static [PreferCodec] {
    &[
        PreferCodec::AV1,
        PreferCodec::H265,
        PreferCodec::H264,
        PreferCodec::VP9,
        PreferCodec::VP8,
    ]
}

fn preferred_explicit_codec(
    decodings: &HashMap<i32, SupportedDecoding>,
    usable: UsableCodecs,
) -> Option<PreferCodec> {
    let mut selected = None;
    let mut selected_count = 0;
    for preference in explicit_codec_preference_order() {
        if !usable.supports(*preference) {
            continue;
        }
        let count = decodings
            .values()
            .filter(|decoding| {
                format_request(decoding.prefer.enum_value_or(PreferCodec::Auto)) == *preference
            })
            .count();
        if count > selected_count {
            selected = Some(*preference);
            selected_count = count;
        }
    }
    selected.map(|format| {
        let hq = match format {
            PreferCodec::H264 => PreferCodec::H264_HQ,
            PreferCodec::H265 => PreferCodec::H265_HQ,
            _ => return format,
        };
        // HQ does not change decoding compatibility. Merge requests for the
        // selected format without splitting its vote between normal and HQ.
        if decodings
            .values()
            .any(|d| d.prefer.enum_value_or(PreferCodec::Auto) == hq)
        {
            hq
        } else {
            format
        }
    })
}

// Keep the effective profile in the negotiated preference, not a second
// host-option read in each video service. Unsupported HQ remains the format.
fn available_encoding_profile(
    preference: PreferCodec,
    h264_hq: bool,
    h265_hq: bool,
) -> PreferCodec {
    match preference {
        PreferCodec::H264_HQ if !h264_hq => PreferCodec::H264,
        PreferCodec::H265_HQ if !h265_hq => PreferCodec::H265,
        other => other,
    }
}

fn codec_for_preference(preference: PreferCodec, auto_codec: CodecFormat) -> CodecFormat {
    match preference {
        PreferCodec::VP8 => CodecFormat::VP8,
        PreferCodec::VP9 => CodecFormat::VP9,
        PreferCodec::AV1 | PreferCodec::AV1_SW | PreferCodec::AV1_HW => CodecFormat::AV1,
        PreferCodec::H264 | PreferCodec::H264_HQ => CodecFormat::H264,
        PreferCodec::H265 | PreferCodec::H265_HQ => CodecFormat::H265,
        PreferCodec::Auto => auto_codec,
    }
}

fn software_decoder_supports(
    capabilities: &HashMap<&'static str, bool>,
    preference: PreferCodec,
) -> bool {
    match codec_for_preference(preference, CodecFormat::Unknown) {
        CodecFormat::VP8 => capabilities.get("vp8").copied().unwrap_or(false),
        CodecFormat::VP9 => capabilities.get("vp9").copied().unwrap_or(false),
        CodecFormat::AV1 => capabilities.get("av1").copied().unwrap_or(false),
        CodecFormat::H264 => capabilities.get("h264Sw").copied().unwrap_or(false),
        CodecFormat::H265 => capabilities.get("h265Sw").copied().unwrap_or(false),
        CodecFormat::Unknown => true,
    }
}

fn normalize_software_decoder_preference(
    preference: PreferCodec,
    capabilities: &HashMap<&'static str, bool>,
) -> PreferCodec {
    match preference {
        // Resource mode controls the local decoder implementation. Keep the
        // wire preference format-only so it cannot force the host's encoder
        // backend to software.
        PreferCodec::AV1_HW | PreferCodec::AV1_SW
            if software_decoder_supports(capabilities, PreferCodec::AV1) =>
        {
            PreferCodec::AV1
        }
        PreferCodec::AV1_HW | PreferCodec::AV1_SW => PreferCodec::Auto,
        preference if software_decoder_supports(capabilities, preference) => preference,
        _ => PreferCodec::Auto,
    }
}

fn normalize_software_decoder_chroma(
    chroma: Chroma,
    capabilities: &HashMap<&'static str, bool>,
) -> Chroma {
    if chroma == Chroma::I444
        && !capabilities.get("vp9").copied().unwrap_or(false)
        && !capabilities.get("av1").copied().unwrap_or(false)
    {
        Chroma::I420
    } else {
        chroma
    }
}

fn preferred_codec(
    decodings: &HashMap<i32, SupportedDecoding>,
    usable: UsableCodecs,
    host_default: PreferCodec,
) -> PreferCodec {
    preferred_explicit_codec(decodings, usable).unwrap_or_else(|| {
        if usable.supports(host_default) {
            host_default
        } else {
            PreferCodec::Auto
        }
    })
}

fn min_gpu_codec_for_decodings(decodings: &HashMap<i32, SupportedDecoding>) -> CodecFormat {
    let has_peers = !decodings.is_empty();
    let vp8_usable = has_peers && decodings.values().all(|decoding| decoding.ability_vp8 > 0);
    if vp8_usable {
        CodecFormat::VP8
    } else if has_peers && decodings.values().all(|decoding| decoding.ability_vp9 > 0) {
        CodecFormat::VP9
    } else if !has_peers {
        CodecFormat::VP8
    } else {
        CodecFormat::Unknown
    }
}

fn auto_codec_for_resource_mode(usable: UsableCodecs, mode: ResourceMode) -> CodecFormat {
    if mode == ResourceMode::MinimizeGpu {
        if usable.vp8 {
            CodecFormat::VP8
        } else if usable.vp9 {
            CodecFormat::VP9
        } else {
            CodecFormat::Unknown
        }
    } else {
        auto_codec_for_usable(usable)
    }
}

fn preferred_codec_for_resource_mode(
    decodings: &HashMap<i32, SupportedDecoding>,
    usable: UsableCodecs,
    host_default: PreferCodec,
    mode: ResourceMode,
) -> PreferCodec {
    if mode == ResourceMode::MinimizeGpu {
        match min_gpu_codec_for_decodings(decodings) {
            CodecFormat::VP8 if usable.vp8 || decodings.is_empty() => PreferCodec::VP8,
            CodecFormat::VP9 if usable.vp9 => PreferCodec::VP9,
            _ => PreferCodec::Auto,
        }
    } else {
        preferred_codec(decodings, usable, host_default)
    }
}

fn preferred_codec_for_shared_viewer(
    decodings: &HashMap<i32, SupportedDecoding>,
    usable: UsableCodecs,
    host_default: PreferCodec,
    mode: ResourceMode,
    viewer_id: Option<i32>,
    h264_hq: bool,
    h265_hq: bool,
) -> PreferCodec {
    let owner = viewer_id.and_then(|id| decodings.get(&id));
    let Some(decoding) = owner.filter(|_| mode != ResourceMode::MinimizeGpu) else {
        return preferred_codec_for_resource_mode(decodings, usable, host_default, mode);
    };
    let requested_wire = decoding.prefer.enum_value_or(PreferCodec::Auto);
    let requested_format = format_request(requested_wire);
    if requested_format != PreferCodec::Auto && usable.supports(requested_format) {
        match requested_wire {
            PreferCodec::H264_HQ if h264_hq => PreferCodec::H264_HQ,
            PreferCodec::H265_HQ if h265_hq => PreferCodec::H265_HQ,
            _ => requested_format,
        }
    } else if usable.supports(host_default) {
        host_default
    } else {
        PreferCodec::Auto
    }
}

fn text_profile_for_shared_viewer(
    decodings: &HashMap<i32, SupportedDecoding>,
    text_peers: &HashSet<i32>,
    viewer_id: Option<i32>,
) -> bool {
    if let Some(id) = viewer_id {
        return decodings.contains_key(&id) && text_peers.contains(&id);
    }
    all_request_text_profile(decodings.keys(), text_peers)
}

pub fn preference_from_codec_option(codec: &str) -> PreferCodec {
    match codec {
        "vp8" => PreferCodec::VP8,
        "vp9" => PreferCodec::VP9,
        "av1" | "av1-hw" | "av1-sw" | "av1-legacy" => PreferCodec::AV1,
        "h264" | "h264-hw" | "h264-sw" => PreferCodec::H264,
        "h264-hq" | "h264-hq-sw" => PreferCodec::H264_HQ,
        "h265" | "h265-hw" | "h265-sw" => PreferCodec::H265,
        "h265-hq" | "h265-hq-sw" => PreferCodec::H265_HQ,
        _ => PreferCodec::Auto,
    }
}

fn auto_codec_for_usable(usable: UsableCodecs) -> CodecFormat {
    // Choose the format before the local HW/SW implementation. A software
    // AV1 encoder must not lose to hardware H26x when both peers select Auto.
    if usable.av1 {
        CodecFormat::AV1
    } else if usable.h265 {
        CodecFormat::H265
    } else if usable.h264 {
        CodecFormat::H264
    } else if usable.vp9 {
        CodecFormat::VP9
    } else if usable.vp8 {
        CodecFormat::VP8
    } else {
        CodecFormat::VP9
    }
}

fn runtime_software_fallback_codec(
    decodings: &HashMap<i32, SupportedDecoding>,
) -> Option<CodecFormat> {
    let has_peers = !decodings.is_empty();
    let vp9_usable = has_peers && decodings.values().all(|decoding| decoding.ability_vp9 > 0);
    if vp9_usable {
        return Some(CodecFormat::VP9);
    }
    let vp8_usable = has_peers && decodings.values().all(|decoding| decoding.ability_vp8 > 0);
    if vp8_usable {
        // Runtime recovery deliberately avoids libaom AV1 because emergency
        // fallback must prioritize realtime throughput. VP8 remains the
        // compatibility floor only while every active peer advertises it.
        return Some(CodecFormat::VP8);
    }
    None
}

fn runtime_software_fallback_codec_for_resource_mode(
    decodings: &HashMap<i32, SupportedDecoding>,
    mode: ResourceMode,
) -> Option<CodecFormat> {
    if mode != ResourceMode::MinimizeGpu {
        return runtime_software_fallback_codec(decodings);
    }
    let has_peers = !decodings.is_empty();
    if has_peers && decodings.values().all(|decoding| decoding.ability_vp8 > 0) {
        Some(CodecFormat::VP8)
    } else if has_peers && decodings.values().all(|decoding| decoding.ability_vp9 > 0) {
        Some(CodecFormat::VP9)
    } else {
        None
    }
}

fn minimize_gpu_encoder_config(config: EncoderCfg) -> ResultType<EncoderCfg> {
    let codec = match min_gpu_codec_for_decodings(&PEER_DECODINGS.lock().unwrap()) {
        CodecFormat::VP8 => VpxVideoCodecId::VP8,
        CodecFormat::VP9 => VpxVideoCodecId::VP9,
        _ => bail!("Minimize GPU requires a peer-compatible VP8 or VP9 software codec"),
    };
    Ok(match config {
        EncoderCfg::VPX(mut config) => {
            config.codec = codec;
            EncoderCfg::VPX(config)
        }
        EncoderCfg::AOM(config) => EncoderCfg::VPX(VpxEncoderConfig {
            width: config.width,
            height: config.height,
            quality: config.quality,
            fps: config.fps,
            codec,
            keyframe_interval: config.keyframe_interval,
        }),
        #[cfg(feature = "hwcodec")]
        EncoderCfg::HWRAM(config) => EncoderCfg::VPX(VpxEncoderConfig {
            width: config.width as _,
            height: config.height as _,
            quality: config.quality,
            fps: config.fps,
            codec,
            keyframe_interval: config.keyframe_interval,
        }),
        #[cfg(feature = "vram")]
        EncoderCfg::VRAM(config) => EncoderCfg::VPX(VpxEncoderConfig {
            width: config.width as _,
            height: config.height as _,
            quality: config.quality,
            fps: config.fps,
            codec,
            keyframe_interval: config.keyframe_interval,
        }),
    })
}

impl Deref for Encoder {
    type Target = Box<dyn EncoderApi>;

    fn deref(&self) -> &Self::Target {
        &self.codec
    }
}

impl DerefMut for Encoder {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.codec
    }
}

pub struct Decoder {
    vp8: Option<VpxDecoder>,
    vp9: Option<VpxDecoder>,
    av1: Option<AomDecoder>,
    #[cfg(feature = "hwcodec")]
    av1_ram: Option<HwRamDecoder>,
    #[cfg(feature = "hwcodec")]
    h264_ram: Option<HwRamDecoder>,
    #[cfg(feature = "hwcodec")]
    h265_ram: Option<HwRamDecoder>,
    #[cfg(feature = "vram")]
    h264_vram: Option<VRamDecoder>,
    #[cfg(feature = "vram")]
    h265_vram: Option<VRamDecoder>,
    #[cfg(feature = "mediacodec")]
    h264_media_codec: Option<MediaCodecDecoder>,
    #[cfg(feature = "mediacodec")]
    h265_media_codec: Option<MediaCodecDecoder>,
    #[cfg(feature = "mediacodec")]
    media_codec_fallback: bool,
    #[cfg(feature = "mediacodec")]
    media_codec_display: usize,
    #[cfg(feature = "mediacodec")]
    media_codec_dimensions: Option<(usize, usize)>,
    format: CodecFormat,
    valid: bool,
    #[cfg(feature = "hwcodec")]
    i420: Vec<u8>,
    #[allow(dead_code)]
    resource_mode: ResourceMode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DecodeOutcome {
    FrameReady { frame_id: Option<u64> },
    OutputPending,
    InputBackpressure,
    /// The decoder backend was replaced mid-stream. The new decoder has no
    /// reference frames, so decoding resumes at the next keyframe.
    NeedsKeyframe,
}

/// Whether each plane of a decoded 4:2:0 frame holds every row libyuv reads:
/// `height` luma rows and `(height + 1) / 2` chroma rows. `planes` lists
/// `(linesize, byte length)` with the luma plane first.
#[cfg(any(test, feature = "hwcodec"))]
pub(crate) fn yuv420_planes_complete(height: i32, planes: &[(i32, usize)]) -> bool {
    if height <= 0 || planes.is_empty() {
        return false;
    }
    let luma_rows = height as usize;
    planes.iter().enumerate().all(|(index, (linesize, len))| {
        let rows = if index == 0 {
            luma_rows
        } else {
            luma_rows.div_ceil(2)
        };
        *linesize > 0
            && (*linesize as usize)
                .checked_mul(rows)
                .is_some_and(|needed| *len >= needed)
    })
}

/// Exclusive end offset of a strided read of `rows` rows of `row_bytes` each.
#[cfg(any(test, feature = "mediacodec"))]
fn strided_read_end(offset: usize, stride: usize, rows: usize, row_bytes: usize) -> Option<usize> {
    if rows == 0 || row_bytes == 0 {
        return Some(offset);
    }
    offset
        .checked_add((rows - 1).checked_mul(stride)?)?
        .checked_add(row_bytes)
}

/// Whether a libyuv conversion of the `width` x `height` region at
/// (`left`, `top`) stays inside a MediaCodec buffer of `len` bytes that holds a
/// `stride` x `slice_height` luma plane followed by 4:2:0 chroma: one
/// interleaved UV plane with the luma stride (`semi_planar`, NV12) or U and V
/// planes with half the stride (I420).
#[cfg(any(test, feature = "mediacodec"))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn mediacodec_yuv420_read_in_bounds(
    len: usize,
    stride: usize,
    slice_height: usize,
    left: usize,
    top: usize,
    width: usize,
    height: usize,
    semi_planar: bool,
) -> bool {
    let read_end = || -> Option<usize> {
        let y_size = stride.checked_mul(slice_height)?;
        let chroma_rows = height.div_ceil(2);
        let chroma_width = width.div_ceil(2);
        let y_offset = top.checked_mul(stride)?.checked_add(left)?;
        let y_end = strided_read_end(y_offset, stride, height, width)?;
        let chroma_end = if semi_planar {
            let uv_offset = y_size
                .checked_add((top / 2).checked_mul(stride)?)?
                .checked_add((left / 2) * 2)?;
            strided_read_end(uv_offset, stride, chroma_rows, chroma_width.checked_mul(2)?)?
        } else {
            let uv_stride = stride.div_ceil(2);
            let uv_size = uv_stride.checked_mul(slice_height.div_ceil(2))?;
            let uv_offset = (top / 2).checked_mul(uv_stride)?.checked_add(left / 2)?;
            let u_end = strided_read_end(
                y_size.checked_add(uv_offset)?,
                uv_stride,
                chroma_rows,
                chroma_width,
            )?;
            let v_end = strided_read_end(
                y_size.checked_add(uv_size)?.checked_add(uv_offset)?,
                uv_stride,
                chroma_rows,
                chroma_width,
            )?;
            u_end.max(v_end)
        };
        Some(y_end.max(chroma_end))
    };
    read_end().is_some_and(|end| end <= len)
}

#[cfg(any(test, feature = "hwcodec"))]
fn contains_keyframe(frames: &EncodedVideoFrames) -> bool {
    frames.frames.iter().any(|frame| frame.key)
}

impl DecodeOutcome {
    fn from_ready(ready: bool) -> Self {
        if ready {
            Self::FrameReady { frame_id: None }
        } else {
            Self::OutputPending
        }
    }
}

#[cfg(feature = "mediacodec")]
impl From<MediaCodecDecodeOutcome> for DecodeOutcome {
    fn from(value: MediaCodecDecodeOutcome) -> Self {
        match value {
            MediaCodecDecodeOutcome::FrameReady { frame_id } => Self::FrameReady { frame_id },
            MediaCodecDecodeOutcome::OutputPending => Self::OutputPending,
            MediaCodecDecodeOutcome::InputBackpressure => Self::InputBackpressure,
        }
    }
}

/// Why a hardware H.264 or H.265 encoder cannot take this picture size, if the size is the
/// reason: they take even sizes only. Such a display is encoded in software, and without
/// this the log gave no reason for it.
pub fn odd_size_reason(width: usize, height: usize) -> Option<String> {
    (width % 2 == 1 || height % 2 == 1).then(|| {
        format!("the size {width}x{height} is odd and hardware H.264/H.265 encoders take even sizes only")
    })
}

#[derive(Debug, Clone)]
pub enum EncodingUpdate {
    Update(i32, SupportedDecoding),
    Remove(i32),
    NewOnlyVP9(i32),
    Check,
}

impl Encoder {
    /// Selects the active viewer whose last request controls the shared
    /// encoder. The owner must already be represented by a decoding entry for
    /// its request to take effect. Callers should select the replacement after
    /// removing a disconnected viewer, then this method will re-negotiate once.
    pub fn set_shared_policy_viewer(viewer_id: Option<i32>) {
        let changed = {
            let mut owner = SHARED_POLICY_VIEWER.lock().unwrap();
            if *owner == viewer_id {
                false
            } else {
                *owner = viewer_id;
                true
            }
        };
        if changed {
            Self::update(EncodingUpdate::Check);
        }
    }

    pub fn set_resource_mode(requested: ResourceMode) {
        {
            *REQUESTED_RESOURCE_MODE.lock().unwrap() = requested;
        }
        Self::update(EncodingUpdate::Check);
    }

    pub fn new(config: EncoderCfg, i444: bool) -> ResultType<Encoder> {
        let resource_mode = host_resource_mode();
        let config = if resource_mode == ResourceMode::MinimizeGpu {
            minimize_gpu_encoder_config(config)?
        } else {
            config
        };
        let i444 = if resource_mode == ResourceMode::MinimizeGpu {
            false
        } else {
            i444
        };
        log::info!("new encoder: {config:?}, i444: {i444}");
        #[cfg(feature = "hwcodec")]
        let odd_size = match &config {
            EncoderCfg::HWRAM(hw) => odd_size_reason(hw.width, hw.height),
            _ => None,
        };
        match config {
            EncoderCfg::VPX(_) => Ok(Encoder {
                codec: Box::new(VpxEncoder::new(config, i444)?),
            }),
            EncoderCfg::AOM(_) => Ok(Encoder {
                codec: Box::new(AomEncoder::new(config, i444)?),
            }),

            #[cfg(feature = "hwcodec")]
            EncoderCfg::HWRAM(_) => match HwRamEncoder::new(config, i444) {
                Ok(hw) => Ok(Encoder {
                    codec: Box::new(hw),
                }),
                Err(e) => {
                    if let Some(reason) = odd_size {
                        log::error!("new hw encoder failed: {reason}");
                    }
                    if let Some(fallback) = Self::set_software_fallback_codec() {
                        log::error!(
                            "new hw encoder failed: {e:?}, fallback to {fallback:?} for this session"
                        );
                    } else {
                        log::error!(
                            "new hw encoder failed: {e:?}, no peer-compatible VP8/VP9 fallback"
                        );
                    }
                    Err(e)
                }
            },
            #[cfg(feature = "vram")]
            EncoderCfg::VRAM(_) => match VRamEncoder::new(config, i444) {
                Ok(tex) => Ok(Encoder {
                    codec: Box::new(tex),
                }),
                Err(e) => {
                    // The session's codec is left alone: the caller steps down to the
                    // hardware encoder through RAM first, and that one falls back to
                    // software on its own if it fails too.
                    log::error!("new vram encoder failed: {e:?}");
                    Err(e)
                }
            },
        }
    }

    pub fn update(update: EncodingUpdate) {
        log::info!("update:{:?}", update);
        let mut decodings = PEER_DECODINGS.lock().unwrap();
        match update {
            EncodingUpdate::Update(id, decoding) => {
                decodings.insert(id, decoding);
            }
            EncodingUpdate::Remove(id) => {
                decodings.remove(&id);
                TEXT_PROFILE_PEERS.lock().unwrap().remove(&id);
            }
            EncodingUpdate::NewOnlyVP9(id) => {
                decodings.insert(
                    id,
                    SupportedDecoding {
                        ability_vp9: 1,
                        ..Default::default()
                    },
                );
            }
            EncodingUpdate::Check => {}
        }

        let vp8_useable = decodings.len() > 0 && decodings.iter().all(|(_, s)| s.ability_vp8 > 0);
        let vp9_useable = decodings.len() > 0 && decodings.iter().all(|(_, s)| s.ability_vp9 > 0);
        let resource_mode = host_resource_mode();
        let mut av1_useable = decodings.len() > 0
            && decodings.iter().all(|(_, s)| s.ability_av1 > 0)
            && !disable_av1();
        let _all_support_h264_decoding =
            decodings.len() > 0 && decodings.iter().all(|(_, s)| s.ability_h264 > 0);
        let _all_support_h265_decoding =
            decodings.len() > 0 && decodings.iter().all(|(_, s)| s.ability_h265 > 0);
        #[allow(unused_mut)]
        let mut h264vram_encoding = false;
        #[allow(unused_mut)]
        let mut h265vram_encoding = false;
        #[cfg(feature = "vram")]
        if resource_mode.hardware_allowed() && enable_vram_option(true) {
            if _all_support_h264_decoding {
                if VRamEncoder::available(CodecFormat::H264).len() > 0 {
                    h264vram_encoding = true;
                }
            }
            if _all_support_h265_decoding {
                if VRamEncoder::available(CodecFormat::H265).len() > 0 {
                    h265vram_encoding = true;
                }
            }
        }
        #[allow(unused_mut)]
        let mut av1hw_encoding: Option<String> = None;
        #[allow(unused_mut)]
        let mut h264hw_encoding: Option<String> = None;
        #[allow(unused_mut)]
        let mut h265hw_encoding: Option<String> = None;
        #[allow(unused_mut)]
        let mut h264hq_encoding = false;
        #[allow(unused_mut)]
        let mut h265hq_encoding = false;
        #[cfg(feature = "hwcodec")]
        if resource_mode.hardware_allowed() {
            if av1_useable {
                av1hw_encoding =
                    HwRamEncoder::try_get_hardware(CodecFormat::AV1).map_or(None, |c| Some(c.name));
            }
            if _all_support_h264_decoding {
                h264hw_encoding = HwRamEncoder::try_get_hardware(CodecFormat::H264)
                    .map_or(None, |c| Some(c.name));
                h264hq_encoding = HwRamEncoder::try_get_high_quality(CodecFormat::H264).is_some();
            }
            if _all_support_h265_decoding {
                h265hw_encoding = HwRamEncoder::try_get_hardware(CodecFormat::H265)
                    .map_or(None, |c| Some(c.name));
                h265hq_encoding = HwRamEncoder::try_get_high_quality(CodecFormat::H265).is_some();
            }
        }
        let h264hw_available = h264vram_encoding || h264hw_encoding.is_some();
        let h265hw_available = h265vram_encoding || h265hw_encoding.is_some();
        let mut av1_hw_useable = av1_useable && av1hw_encoding.is_some();
        let mut h264_useable =
            _all_support_h264_decoding && (h264vram_encoding || h264hw_encoding.is_some());
        let mut h265_useable =
            _all_support_h265_decoding && (h265vram_encoding || h265hw_encoding.is_some());
        #[cfg(feature = "hwcodec")]
        if resource_mode != ResourceMode::MinimizeGpu {
            h264_useable |= _all_support_h264_decoding
                && HwRamEncoder::try_get_software(CodecFormat::H264).is_some();
            h265_useable |= _all_support_h265_decoding
                && HwRamEncoder::try_get_software(CodecFormat::H265).is_some();
        }
        let mut h264_hq_useable = _all_support_h264_decoding && h264hq_encoding;
        let mut h265_hq_useable = _all_support_h265_decoding && h265hq_encoding;
        if resource_mode == ResourceMode::MinimizeGpu {
            av1_useable = false;
            av1_hw_useable = false;
            h264_useable = false;
            h265_useable = false;
            h264_hq_useable = false;
            h265_hq_useable = false;
        }
        let mut format = ENCODE_CODEC_FORMAT.lock().unwrap();
        let usable = UsableCodecs {
            vp8: vp8_useable,
            vp9: vp9_useable,
            av1: av1_useable,
            h264: h264_useable,
            h265: h265_useable,
        };
        *USABLE_ENCODING.lock().unwrap() = Some(SupportedEncoding {
            vp8: vp8_useable,
            av1: av1_useable,
            av1_hw: av1_hw_useable,
            h264: h264_useable,
            h265: h265_useable,
            h264_hq: h264_hq_useable,
            h265_hq: h265_hq_useable,
            ..Default::default()
        });

        let auto_codec = auto_codec_for_resource_mode(usable, resource_mode);

        let shared_policy_viewer = *SHARED_POLICY_VIEWER.lock().unwrap();
        let text_profile = av1_useable
            && text_profile_for_shared_viewer(
                &decodings,
                &TEXT_PROFILE_PEERS.lock().unwrap(),
                shared_policy_viewer,
            );
        TEXT_PROFILE_ACTIVE.store(text_profile, Ordering::Relaxed);
        let host_default = preference_from_codec_option(&Config::get_option(
            hbb_common::config::keys::OPTION_ENCODER_CODEC_PREFERENCE,
        ));
        let preference = if text_profile {
            PreferCodec::AV1
        } else {
            available_encoding_profile(
                preferred_codec_for_shared_viewer(
                    &decodings,
                    usable,
                    host_default,
                    resource_mode,
                    shared_policy_viewer,
                    h264_hq_useable,
                    h265_hq_useable,
                ),
                h264_hq_useable,
                h265_hq_useable,
            )
        };
        *format = codec_for_preference(preference, auto_codec);
        *ENCODE_CODEC_PREFERENCE.lock().unwrap() = preference;
        if decodings.len() > 0 {
            log::info!(
                "usable: vp8={vp8_useable}, vp9={vp9_useable}, av1={av1_useable}, av1_hw={av1_hw_useable}, h264={h264_useable}, h265={h265_useable}, h264_hw={h264hw_available}, h265_hw={h265hw_available}, h264_hq={h264_hq_useable}, h265_hq={h265_hq_useable}",
            );
            log::info!(
                "connection count: {}, used preference: {:?}, encoder: {:?}, text profile: {}",
                decodings.len(),
                preference,
                *format,
                text_profile
            )
        }
    }

    #[inline]
    pub fn negotiated_codec() -> CodecFormat {
        ENCODE_CODEC_FORMAT.lock().unwrap().clone()
    }

    #[inline]
    pub fn negotiated_prefer_codec() -> PreferCodec {
        ENCODE_CODEC_PREFERENCE.lock().unwrap().clone()
    }

    #[inline]
    pub fn av1_hardware_allowed() -> bool {
        !Self::text_profile_active() && encoder_prefers_hardware(CodecFormat::AV1)
    }

    /// Marks a connection as asking for the Text profile, or not; `update(Check)` then
    /// negotiates the codec again.
    pub fn set_text_profile(id: i32, text: bool) {
        let mut peers = TEXT_PROFILE_PEERS.lock().unwrap();
        if text {
            peers.insert(id);
        } else {
            peers.remove(&id);
        }
    }

    /// Whether the shared encoder is running the Text profile.
    #[inline]
    pub fn text_profile_active() -> bool {
        TEXT_PROFILE_ACTIVE.load(Ordering::Relaxed)
    }

    #[inline]
    pub fn high_quality_profile_required() -> bool {
        matches!(
            Self::negotiated_prefer_codec(),
            PreferCodec::H264_HQ | PreferCodec::H265_HQ
        )
    }

    pub fn supported_encoding() -> SupportedEncoding {
        let caps = encoder_capabilities();
        SupportedEncoding {
            vp8: caps["encVp8"],
            av1: caps["encAv1"],
            av1_hw: caps["encAv1Hw"],
            h264: caps["encH264"],
            h265: caps["encH265"],
            h264_hq: caps["encH264Hq"],
            h265_hq: caps["encH265Hq"],
            i444: Some(CodecAbility {
                vp9: true,
                av1: true,
                ..Default::default()
            })
            .into(),
            ..Default::default()
        }
    }

    pub fn usable_encoding() -> Option<SupportedEncoding> {
        USABLE_ENCODING.lock().unwrap().clone()
    }

    pub fn set_fallback(config: &EncoderCfg) {
        let format = match config {
            EncoderCfg::VPX(vpx) => match vpx.codec {
                VpxVideoCodecId::VP8 => CodecFormat::VP8,
                VpxVideoCodecId::VP9 => CodecFormat::VP9,
            },
            EncoderCfg::AOM(_) => CodecFormat::AV1,
            #[cfg(feature = "hwcodec")]
            EncoderCfg::HWRAM(hw) => {
                let name = hw.name.to_lowercase();
                if name.contains("vp8") {
                    CodecFormat::VP8
                } else if name.contains("vp9") {
                    CodecFormat::VP9
                } else if name.contains("av1") {
                    CodecFormat::AV1
                } else if name.contains("h264") || name.contains("x264") {
                    CodecFormat::H264
                } else {
                    CodecFormat::H265
                }
            }
            #[cfg(feature = "vram")]
            EncoderCfg::VRAM(vram) => match vram.feature.data_format {
                hwcodec::common::DataFormat::H264 => CodecFormat::H264,
                hwcodec::common::DataFormat::H265 => CodecFormat::H265,
                _ => {
                    log::error!(
                        "should not reach here, vram not support {:?}",
                        vram.feature.data_format
                    );
                    return;
                }
            },
        };
        Self::set_fallback_codec(format);
    }

    pub fn set_fallback_codec(format: CodecFormat) {
        let format = if host_resource_mode() == ResourceMode::MinimizeGpu {
            min_gpu_codec_for_decodings(&PEER_DECODINGS.lock().unwrap())
        } else {
            format
        };
        let mut current = ENCODE_CODEC_FORMAT.lock().unwrap();
        let mut preference = ENCODE_CODEC_PREFERENCE.lock().unwrap();
        let previous = *current;
        if apply_codec_fallback(&mut current, &mut preference, format) {
            log::info!("codec fallback: {:?} -> {:?}", previous, format);
        }
    }

    pub fn software_fallback_codec() -> Option<CodecFormat> {
        runtime_software_fallback_codec_for_resource_mode(
            &PEER_DECODINGS.lock().unwrap(),
            host_resource_mode(),
        )
    }

    pub fn set_software_fallback_codec() -> Option<CodecFormat> {
        let fallback = Self::software_fallback_codec()?;
        Self::set_fallback_codec(fallback);
        Some(fallback)
    }

    pub fn use_i444(config: &EncoderCfg) -> bool {
        if host_resource_mode() == ResourceMode::MinimizeGpu {
            return false;
        }
        let decodings = PEER_DECODINGS.lock().unwrap().clone();
        let shared_policy_viewer = *SHARED_POLICY_VIEWER.lock().unwrap();
        let prefer_i444 = if let Some(id) = shared_policy_viewer {
            decodings
                .get(&id)
                .is_some_and(|decoding| decoding.prefer_chroma == Chroma::I444.into())
        } else {
            decodings
                .iter()
                .all(|d| d.1.prefer_chroma == Chroma::I444.into())
        };
        let i444_useable = match config {
            EncoderCfg::VPX(vpx) => match vpx.codec {
                VpxVideoCodecId::VP8 => false,
                VpxVideoCodecId::VP9 => decodings.iter().all(|d| d.1.i444.vp9),
            },
            EncoderCfg::AOM(_) => decodings.iter().all(|d| d.1.i444.av1),
            #[cfg(feature = "hwcodec")]
            EncoderCfg::HWRAM(_) => false,
            #[cfg(feature = "vram")]
            EncoderCfg::VRAM(_) => false,
        };
        prefer_i444 && i444_useable && !decodings.is_empty()
    }

    pub fn backend_label(config: &EncoderCfg) -> &'static str {
        match config {
            EncoderCfg::VPX(vpx) => match vpx.codec {
                VpxVideoCodecId::VP8 => "Software libvpx VP8",
                VpxVideoCodecId::VP9 => "Software libvpx VP9",
            },
            EncoderCfg::AOM(_) => "Software libaom AV1",
            #[cfg(feature = "hwcodec")]
            EncoderCfg::HWRAM(hw) => {
                let name = hw.name.as_str();
                if name == "libx264" {
                    "Software libx264 via FFmpeg"
                } else if name == "libx265" {
                    "Software libx265 via FFmpeg"
                } else if name.contains("_nvenc") {
                    if hw.profile == HwEncoderProfile::HighQuality {
                        "Hardware NVIDIA NVENC p5 via FFmpeg"
                    } else {
                        "Hardware NVIDIA NVENC via FFmpeg"
                    }
                } else if name.contains("_qsv") {
                    "Hardware Intel QSV via FFmpeg"
                } else if name.contains("_amf") {
                    "Hardware AMD AMF via FFmpeg"
                } else if name.contains("videotoolbox") {
                    if hw.profile == HwEncoderProfile::HighQuality {
                        "Hardware VideoToolbox HQ via FFmpeg"
                    } else {
                        "Hardware VideoToolbox via FFmpeg"
                    }
                } else if name.contains("mediacodec") {
                    "Hardware MediaCodec via FFmpeg"
                } else {
                    "Hardware encoder via FFmpeg"
                }
            }
            #[cfg(feature = "vram")]
            EncoderCfg::VRAM(config) => {
                if config.high_quality {
                    "Hardware Direct3D texture encoder NVENC p5"
                } else {
                    "Hardware Direct3D texture encoder"
                }
            }
        }
    }
}

fn encoded_video_frames_payload_stats(frames: &EncodedVideoFrames) -> (usize, usize, bool) {
    let mut payload_bytes = 0;
    let mut has_keyframe = false;
    for frame in frames.frames.iter() {
        payload_bytes += frame.data.len();
        has_keyframe |= frame.key;
    }
    (payload_bytes, frames.frames.len(), has_keyframe)
}

pub fn video_frame_payload_stats(vf: &VideoFrame) -> Option<(usize, usize, bool)> {
    match vf.union.as_ref()? {
        video_frame::Union::Vp8s(frames)
        | video_frame::Union::Vp9s(frames)
        | video_frame::Union::Av1s(frames) => Some(encoded_video_frames_payload_stats(frames)),
        #[cfg(any(feature = "hwcodec", feature = "vram", feature = "mediacodec"))]
        video_frame::Union::H264s(frames) | video_frame::Union::H265s(frames) => {
            Some(encoded_video_frames_payload_stats(frames))
        }
        _ => None,
    }
}

impl Decoder {
    pub fn release(&mut self) {
        // Drop the old GPU/MediaCodec allocation before opening a replacement.
        self.vp8 = None;
        self.vp9 = None;
        self.av1 = None;
        #[cfg(feature = "hwcodec")]
        {
            self.av1_ram = None;
            self.h264_ram = None;
            self.h265_ram = None;
        }
        #[cfg(feature = "vram")]
        {
            self.h264_vram = None;
            self.h265_vram = None;
        }
        #[cfg(feature = "mediacodec")]
        {
            self.h264_media_codec = None;
            self.h265_media_codec = None;
        }
        self.valid = false;
    }

    pub fn supported_decodings(
        id_for_perfer: Option<&str>,
        _use_texture_render: bool,
        _luid: Option<i64>,
    ) -> SupportedDecoding {
        Self::supported_decodings_with_resource_mode(
            id_for_perfer,
            _use_texture_render,
            _luid,
            ResourceMode::Normal,
        )
    }

    pub fn supported_decodings_with_resource_mode(
        id_for_perfer: Option<&str>,
        _use_texture_render: bool,
        _luid: Option<i64>,
        mode: ResourceMode,
    ) -> SupportedDecoding {
        if mode == ResourceMode::MinimizeGpu {
            let (prefer, prefer_chroma) = Self::preference(id_for_perfer);
            let capabilities = software_decoder_capabilities();
            return SupportedDecoding {
                ability_vp8: i32::from(capabilities["vp8"]),
                ability_vp9: i32::from(capabilities["vp9"]),
                ability_av1: i32::from(capabilities["av1"]),
                ability_h264: i32::from(capabilities["h264Sw"]),
                ability_h265: i32::from(capabilities["h265Sw"]),
                i444: Some(CodecAbility {
                    vp9: capabilities["vp9"],
                    av1: capabilities["av1"],
                    ..Default::default()
                })
                .into(),
                prefer: normalize_software_decoder_preference(prefer, &capabilities).into(),
                prefer_chroma: normalize_software_decoder_chroma(
                    prefer_chroma,
                    &capabilities,
                )
                .into(),
                ..Default::default()
            };
        }
        let (prefer, prefer_chroma) = Self::preference(id_for_perfer);
        let av1_software_decoding = !disable_av1();

        #[allow(unused_mut)]
        let mut decoding = SupportedDecoding {
            ability_vp8: 1,
            ability_vp9: 1,
            ability_av1: if av1_software_decoding { 1 } else { 0 },
            i444: Some(CodecAbility {
                vp9: true,
                av1: av1_software_decoding,
                ..Default::default()
            })
            .into(),
            prefer: prefer.into(),
            prefer_chroma: prefer_chroma.into(),
            ..Default::default()
        };
        let capabilities = decoder_capabilities_for_rendering(
            _use_texture_render,
            Some(_luid.unwrap_or_default()),
        );
        decoding.ability_av1 = i32::from(capabilities["av1"]);
        decoding.ability_h264 = i32::from(capabilities["h264"]);
        decoding.ability_h265 = i32::from(capabilities["h265"]);
        decoding
    }

    pub fn new(
        format: CodecFormat,
        _luid: Option<i64>,
        _dimensions: Option<(usize, usize)>,
        _display: usize,
    ) -> Decoder {
        Self::new_with_fallback(format, _luid, _dimensions, _display, 0)
    }

    pub fn new_with_fallback(
        format: CodecFormat,
        _luid: Option<i64>,
        _dimensions: Option<(usize, usize)>,
        _display: usize,
        _fallback: usize,
    ) -> Decoder {
        Self::new_with_preference(
            format,
            _luid,
            _dimensions,
            _display,
            _fallback,
            DecoderPreference::Auto,
        )
    }

    pub fn new_with_preference(
        format: CodecFormat,
        _luid: Option<i64>,
        _dimensions: Option<(usize, usize)>,
        _display: usize,
        _fallback: usize,
        preference: DecoderPreference,
    ) -> Decoder {
        Self::new_with_resource_mode(
            format,
            _luid,
            _dimensions,
            _display,
            _fallback,
            preference,
            ResourceMode::Normal,
        )
    }

    pub fn new_with_resource_mode(
        format: CodecFormat,
        _luid: Option<i64>,
        _dimensions: Option<(usize, usize)>,
        _display: usize,
        _fallback: usize,
        preference: DecoderPreference,
        resource_mode: ResourceMode,
    ) -> Decoder {
        let hardware = resource_mode.hardware_allowed()
            && preference.use_hardware(configured_prefer_hardware_codec());
        log::info!(
            "try create new decoder, format: {format:?}, preference: {preference:?}, hardware: {hardware}, resource_mode: {resource_mode:?}, _luid: {_luid:?}, dimensions: {_dimensions:?}, fallback: {_fallback}"
        );
        let (mut vp8, mut vp9, mut av1) = (None, None, None);
        #[cfg(feature = "hwcodec")]
        let (mut av1_ram, mut h264_ram, mut h265_ram) = (None, None, None);
        #[cfg(feature = "vram")]
        let (mut h264_vram, mut h265_vram) = (None, None);
        #[cfg(feature = "mediacodec")]
        let (mut h264_media_codec, mut h265_media_codec) = (None, None);
        let mut valid = false;

        match format {
            CodecFormat::VP8 => {
                match VpxDecoder::new(VpxDecoderConfig {
                    codec: VpxVideoCodecId::VP8,
                }) {
                    Ok(v) => vp8 = Some(v),
                    Err(e) => log::error!("create VP8 decoder failed: {}", e),
                }
                valid = vp8.is_some();
            }
            CodecFormat::VP9 => {
                match VpxDecoder::new(VpxDecoderConfig {
                    codec: VpxVideoCodecId::VP9,
                }) {
                    Ok(v) => vp9 = Some(v),
                    Err(e) => log::error!("create VP9 decoder failed: {}", e),
                }
                valid = vp9.is_some();
            }
            CodecFormat::AV1 => {
                for hardware in decoder_backend_order_for_resource_mode(
                    hardware,
                    _fallback,
                    resource_mode,
                ) {
                    if hardware {
                        #[cfg(feature = "hwcodec")]
                        match HwRamDecoder::new_with_preference(format, 0, true) {
                            Ok(v) => {
                                av1_ram = Some(v);
                                valid = true;
                            }
                            Err(e) => log::error!("create AV1 ram decoder failed: {e}"),
                        }
                    } else {
                        match AomDecoder::new() {
                            Ok(v) => {
                                av1 = Some(v);
                                valid = true;
                            }
                            Err(e) => log::error!("create AV1 decoder failed: {e}"),
                        }
                    }
                    if valid {
                        break;
                    }
                }
                #[cfg(feature = "hwcodec")]
                if av1_ram.is_some() && av1.is_none() {
                    match AomDecoder::new() {
                        Ok(v) => av1 = Some(v),
                        Err(e) => log::warn!("create AV1 software fallback decoder failed: {e}"),
                    }
                }
            }
            CodecFormat::H264 | CodecFormat::H265 => {
                for _hardware in decoder_backend_order_for_resource_mode(
                    hardware,
                    _fallback,
                    resource_mode,
                ) {
                    if valid {
                        break;
                    }
                    // Try platform output first normally, RAM backends first during
                    // recovery. Keep the other path as a last resort on every OS.
                    for platform in [_fallback == 0, _fallback != 0] {
                        if valid {
                            break;
                        }
                        if platform {
                            #[cfg(feature = "vram")]
                            if _hardware && allow_d3d_render() && _luid.unwrap_or_default() != 0 {
                                match VRamDecoder::new(format, _luid) {
                                    Ok(v) => {
                                        valid = true;
                                        if format == CodecFormat::H264 {
                                            h264_vram = Some(v);
                                        } else {
                                            h265_vram = Some(v);
                                        }
                                    }
                                    Err(e) => log::error!("create {format:?} vram decoder failed: {e}"),
                                }
                            }
                            #[cfg(feature = "mediacodec")]
                            if !valid && _hardware {
                                let decoder = MediaCodecDecoder::new(format, _dimensions, _display);
                                valid = decoder.is_some();
                                if !valid {
                                    log::error!("create {format:?} media codec decoder failed");
                                }
                                if format == CodecFormat::H264 {
                                    h264_media_codec = decoder;
                                } else {
                                    h265_media_codec = decoder;
                                }
                            }
                        } else {
                            #[cfg(feature = "hwcodec")]
                            match HwRamDecoder::new_with_preference(
                                format,
                                _fallback.saturating_sub(1),
                                _hardware,
                            ) {
                                Ok(v) => {
                                    valid = true;
                                    if format == CodecFormat::H264 {
                                        h264_ram = Some(v);
                                    } else {
                                        h265_ram = Some(v);
                                    }
                                }
                                Err(e) => log::error!("create {format:?} ram decoder failed: {e}"),
                            }
                        }
                    }
                }
            }
            CodecFormat::Unknown => {
                log::error!("unknown codec format, cannot create decoder");
            }
        }
        if !valid {
            log::error!("failed to create {format:?} decoder");
        } else {
            log::info!("create {format:?} decoder success");
        }
        Decoder {
            vp8,
            vp9,
            av1,
            #[cfg(feature = "hwcodec")]
            av1_ram,
            #[cfg(feature = "hwcodec")]
            h264_ram,
            #[cfg(feature = "hwcodec")]
            h265_ram,
            #[cfg(feature = "vram")]
            h264_vram,
            #[cfg(feature = "vram")]
            h265_vram,
            #[cfg(feature = "mediacodec")]
            h264_media_codec,
            #[cfg(feature = "mediacodec")]
            h265_media_codec,
            #[cfg(feature = "mediacodec")]
            media_codec_fallback: false,
            #[cfg(feature = "mediacodec")]
            media_codec_display: _display,
            #[cfg(feature = "mediacodec")]
            media_codec_dimensions: _dimensions,
            format,
            valid,
            #[cfg(feature = "hwcodec")]
            i420: vec![],
            resource_mode,
        }
    }

    pub fn format(&self) -> CodecFormat {
        self.format
    }

    pub fn valid(&self) -> bool {
        self.valid
    }

    pub fn backend(&self) -> &'static str {
        match self.format {
            CodecFormat::VP8 => {
                if self.vp8.is_some() {
                    "Software libvpx"
                } else {
                    "unavailable"
                }
            }
            CodecFormat::VP9 => {
                if self.vp9.is_some() {
                    "Software libvpx"
                } else {
                    "unavailable"
                }
            }
            CodecFormat::AV1 => {
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = self.av1_ram.as_ref() {
                    return hw_decoder_backend_label(decoder);
                }
                if self.av1.is_some() {
                    "Software libaom"
                } else {
                    "unavailable"
                }
            }
            CodecFormat::H264 => {
                #[cfg(feature = "vram")]
                if self.h264_vram.is_some() {
                    return "Hardware Direct3D texture decoder";
                }
                #[cfg(feature = "mediacodec")]
                if self.h264_media_codec.is_some() {
                    return "Hardware Android MediaCodec";
                }
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = self.h264_ram.as_ref() {
                    #[cfg(feature = "mediacodec")]
                    if self.media_codec_fallback {
                        return hw_decoder_mediacodec_fallback_label(decoder);
                    }
                    return hw_decoder_backend_label(decoder);
                }
                "unavailable"
            }
            CodecFormat::H265 => {
                #[cfg(feature = "vram")]
                if self.h265_vram.is_some() {
                    return "Hardware Direct3D texture decoder";
                }
                #[cfg(feature = "mediacodec")]
                if self.h265_media_codec.is_some() {
                    return "Hardware Android MediaCodec";
                }
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = self.h265_ram.as_ref() {
                    #[cfg(feature = "mediacodec")]
                    if self.media_codec_fallback {
                        return hw_decoder_mediacodec_fallback_label(decoder);
                    }
                    return hw_decoder_backend_label(decoder);
                }
                "unavailable"
            }
            CodecFormat::Unknown => "unknown",
        }
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    pub fn handle_video_frame(
        &mut self,
        frame: &video_frame::Union,
        frame_id: u64,
        _capture_time_ms: u64,
        rgb: &mut ImageRgb,
        _texture: &mut ImageTexture,
        _pixelbuffer: &mut bool,
        chroma: &mut Option<Chroma>,
    ) -> ResultType<DecodeOutcome> {
        match frame {
            video_frame::Union::Vp8s(vp8s) => {
                if let Some(vp8) = &mut self.vp8 {
                    Decoder::handle_vpxs_video_frame(vp8, vp8s, rgb, chroma)
                        .map(DecodeOutcome::from_ready)
                } else {
                    bail!("vp8 decoder not available");
                }
            }
            video_frame::Union::Vp9s(vp9s) => {
                if let Some(vp9) = &mut self.vp9 {
                    Decoder::handle_vpxs_video_frame(vp9, vp9s, rgb, chroma)
                        .map(DecodeOutcome::from_ready)
                } else {
                    bail!("vp9 decoder not available");
                }
            }
            video_frame::Union::Av1s(av1s) => {
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = &mut self.av1_ram {
                    *chroma = Some(Chroma::I420);
                    match Decoder::handle_hwram_video_frame(decoder, av1s, rgb, &mut self.i420) {
                        Ok(v) => return Ok(DecodeOutcome::from_ready(v)),
                        Err(e) => {
                            log::warn!(
                                "AV1 hardware decoder failed, falling back to software libaom: {e}"
                            );
                            self.av1_ram = None;
                            if self.av1.is_none() {
                                return Err(e);
                            }
                            if !contains_keyframe(av1s) {
                                return Ok(DecodeOutcome::NeedsKeyframe);
                            }
                        }
                    }
                }
                if let Some(av1) = &mut self.av1 {
                    Decoder::handle_av1s_video_frame(av1, av1s, rgb, chroma)
                        .map(DecodeOutcome::from_ready)
                } else {
                    bail!("av1 decoder not available");
                }
            }
            #[cfg(any(feature = "hwcodec", feature = "vram", feature = "mediacodec"))]
            video_frame::Union::H264s(h264s) => {
                *chroma = Some(Chroma::I420);
                #[cfg(feature = "vram")]
                if let Some(decoder) = &mut self.h264_vram {
                    *_pixelbuffer = false;
                    return Decoder::handle_vram_video_frame(decoder, h264s, _texture)
                        .map(DecodeOutcome::from_ready);
                }
                #[cfg(feature = "mediacodec")]
                self.sync_mediacodec_surface(CodecFormat::H264);
                #[cfg(feature = "mediacodec")]
                if let Some(decoder) = &mut self.h264_media_codec {
                    match Decoder::handle_mediacodec_video_frame(
                        decoder,
                        h264s,
                        frame_id,
                        _capture_time_ms,
                        rgb,
                        _texture,
                        _pixelbuffer,
                    ) {
                        Ok(outcome) => return Ok(outcome),
                        Err(error) => {
                            log::warn!(
                                "Android MediaCodec H264 decode failed; switching to FFmpeg fallback: {error}"
                            );
                            self.h264_media_codec = None;
                            self.media_codec_fallback = true;
                            #[cfg(feature = "hwcodec")]
                            match if self.resource_mode.hardware_allowed() {
                                HwRamDecoder::new(CodecFormat::H264)
                            } else {
                                HwRamDecoder::new_with_preference(CodecFormat::H264, 0, false)
                            } {
                                Ok(decoder) => self.h264_ram = Some(decoder),
                                Err(fallback_error) => {
                                    return Err(anyhow!(
                                        "MediaCodec H264 failed ({error}); FFmpeg fallback failed ({fallback_error})"
                                    ));
                                }
                            }
                            #[cfg(feature = "hwcodec")]
                            if !contains_keyframe(h264s) {
                                return Ok(DecodeOutcome::NeedsKeyframe);
                            }
                            #[cfg(not(feature = "hwcodec"))]
                            return Err(error);
                        }
                    }
                }
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = &mut self.h264_ram {
                    return Decoder::handle_hwram_video_frame(decoder, h264s, rgb, &mut self.i420)
                        .map(DecodeOutcome::from_ready);
                }
                Err(anyhow!("don't support h264!"))
            }
            #[cfg(any(feature = "hwcodec", feature = "vram", feature = "mediacodec"))]
            video_frame::Union::H265s(h265s) => {
                *chroma = Some(Chroma::I420);
                #[cfg(feature = "vram")]
                if let Some(decoder) = &mut self.h265_vram {
                    *_pixelbuffer = false;
                    return Decoder::handle_vram_video_frame(decoder, h265s, _texture)
                        .map(DecodeOutcome::from_ready);
                }
                #[cfg(feature = "mediacodec")]
                self.sync_mediacodec_surface(CodecFormat::H265);
                #[cfg(feature = "mediacodec")]
                if let Some(decoder) = &mut self.h265_media_codec {
                    match Decoder::handle_mediacodec_video_frame(
                        decoder,
                        h265s,
                        frame_id,
                        _capture_time_ms,
                        rgb,
                        _texture,
                        _pixelbuffer,
                    ) {
                        Ok(outcome) => return Ok(outcome),
                        Err(error) => {
                            log::warn!(
                                "Android MediaCodec H265 decode failed; switching to FFmpeg fallback: {error}"
                            );
                            self.h265_media_codec = None;
                            self.media_codec_fallback = true;
                            #[cfg(feature = "hwcodec")]
                            match if self.resource_mode.hardware_allowed() {
                                HwRamDecoder::new(CodecFormat::H265)
                            } else {
                                HwRamDecoder::new_with_preference(CodecFormat::H265, 0, false)
                            } {
                                Ok(decoder) => self.h265_ram = Some(decoder),
                                Err(fallback_error) => {
                                    return Err(anyhow!(
                                        "MediaCodec H265 failed ({error}); FFmpeg fallback failed ({fallback_error})"
                                    ));
                                }
                            }
                            #[cfg(feature = "hwcodec")]
                            if !contains_keyframe(h265s) {
                                return Ok(DecodeOutcome::NeedsKeyframe);
                            }
                            #[cfg(not(feature = "hwcodec"))]
                            return Err(error);
                        }
                    }
                }
                #[cfg(feature = "hwcodec")]
                if let Some(decoder) = &mut self.h265_ram {
                    return Decoder::handle_hwram_video_frame(decoder, h265s, rgb, &mut self.i420)
                        .map(DecodeOutcome::from_ready);
                }
                Err(anyhow!("don't support h265!"))
            }
            _ => Err(anyhow!("unsupported video frame type!")),
        }
    }

    /// Converts the last image of one decoder call before the decoder is used
    /// again: the next decode or flush may release or reuse its buffers.
    fn convert_last_image<I: GoogleImage>(
        images: impl Iterator<Item = I>,
        rgb: &mut ImageRgb,
        chroma: &mut Option<Chroma>,
    ) -> bool {
        match images.last() {
            Some(image) => {
                *chroma = Some(image.chroma());
                image.to(rgb);
                true
            }
            None => false,
        }
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    fn handle_vpxs_video_frame(
        decoder: &mut VpxDecoder,
        vpxs: &EncodedVideoFrames,
        rgb: &mut ImageRgb,
        chroma: &mut Option<Chroma>,
    ) -> ResultType<bool> {
        let mut ready = false;
        for vpx in vpxs.frames.iter() {
            ready |= Self::convert_last_image(decoder.decode(&vpx.data)?, rgb, chroma);
        }
        ready |= Self::convert_last_image(decoder.flush()?, rgb, chroma);
        Ok(ready)
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    fn handle_av1s_video_frame(
        decoder: &mut AomDecoder,
        av1s: &EncodedVideoFrames,
        rgb: &mut ImageRgb,
        chroma: &mut Option<Chroma>,
    ) -> ResultType<bool> {
        let mut ready = false;
        for av1 in av1s.frames.iter() {
            ready |= Self::convert_last_image(decoder.decode(&av1.data)?, rgb, chroma);
        }
        ready |= Self::convert_last_image(decoder.flush()?, rgb, chroma);
        Ok(ready)
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    #[cfg(feature = "hwcodec")]
    fn handle_hwram_video_frame(
        decoder: &mut HwRamDecoder,
        frames: &EncodedVideoFrames,
        rgb: &mut ImageRgb,
        i420: &mut Vec<u8>,
    ) -> ResultType<bool> {
        let mut ret = false;
        for h264 in frames.frames.iter() {
            // Only the newest image of each call is presented.
            if let Some(image) = decoder.decode(&h264.data)?.last() {
                if image.to_fmt(rgb, i420).is_ok() {
                    ret = true;
                }
            }
        }
        return Ok(ret);
    }

    #[cfg(feature = "vram")]
    fn handle_vram_video_frame(
        decoder: &mut VRamDecoder,
        frames: &EncodedVideoFrames,
        texture: &mut ImageTexture,
    ) -> ResultType<bool> {
        let mut ret = false;
        for h26x in frames.frames.iter() {
            for image in decoder.decode(&h26x.data)? {
                *texture = ImageTexture {
                    texture: image.frame.texture,
                    w: image.frame.width as _,
                    h: image.frame.height as _,
                };
                ret = true;
            }
        }
        return Ok(ret);
    }

    // rgb [in/out] fmt and stride must be set in ImageRgb
    #[cfg(feature = "mediacodec")]
    fn handle_mediacodec_video_frame(
        decoder: &mut MediaCodecDecoder,
        frames: &EncodedVideoFrames,
        frame_id: u64,
        capture_time_ms: u64,
        rgb: &mut ImageRgb,
        texture: &mut ImageTexture,
        pixelbuffer: &mut bool,
    ) -> ResultType<DecodeOutcome> {
        if decoder.uses_surface_output() {
            *pixelbuffer = false;
            let (width, height) = decoder.output_size();
            texture.texture = std::ptr::null_mut();
            texture.w = width;
            texture.h = height;
        }
        let mut outcome = DecodeOutcome::OutputPending;
        for frame in frames.frames.iter() {
            let decoded: DecodeOutcome = decoder
                .decode(&frame.data, frame_id, capture_time_ms, rgb)?
                .into();
            match decoded {
                ready @ DecodeOutcome::FrameReady { .. } => outcome = ready,
                DecodeOutcome::InputBackpressure if outcome == DecodeOutcome::OutputPending => {
                    outcome = DecodeOutcome::InputBackpressure;
                }
                _ => {}
            }
        }
        Ok(outcome)
    }

    /// Android: asks the hardware decoder for a frame that was not ready when the last
    /// packet was handed in. `OutputPending` when there is none.
    #[cfg(feature = "mediacodec")]
    pub fn drain_media_codec(
        &mut self,
        rgb: &mut ImageRgb,
        texture: &mut ImageTexture,
        pixelbuffer: &mut bool,
    ) -> ResultType<DecodeOutcome> {
        let decoder = match self.format {
            CodecFormat::H264 => self.h264_media_codec.as_mut(),
            CodecFormat::H265 => self.h265_media_codec.as_mut(),
            _ => None,
        };
        let Some(decoder) = decoder else {
            return Ok(DecodeOutcome::OutputPending);
        };
        if !decoder.output_outstanding() {
            return Ok(DecodeOutcome::OutputPending);
        }
        if decoder.uses_surface_output() {
            *pixelbuffer = false;
            let (width, height) = decoder.output_size();
            texture.texture = std::ptr::null_mut();
            texture.w = width;
            texture.h = height;
        }
        Ok(decoder.drain(rgb)?.into())
    }

    #[cfg(feature = "mediacodec")]
    fn sync_mediacodec_surface(&mut self, format: CodecFormat) {
        let generation = crate::mediacodec::output_surface_generation(self.media_codec_display);
        let decoder = match format {
            CodecFormat::H264 => self.h264_media_codec.as_mut(),
            CodecFormat::H265 => self.h265_media_codec.as_mut(),
            _ => None,
        };
        let Some(decoder) = decoder else {
            return;
        };
        if decoder.surface_generation() == generation || decoder.update_output_surface() {
            return;
        }
        let replacement = MediaCodecDecoder::new(
            format,
            self.media_codec_dimensions,
            self.media_codec_display,
        );
        if replacement.is_none() {
            log::warn!(
                "Failed to recreate Android MediaCodec decoder after output surface change: display={}, format={:?}, generation={}",
                self.media_codec_display,
                format,
                generation
            );
            return;
        }
        let surface_output = replacement
            .as_ref()
            .map(MediaCodecDecoder::uses_surface_output)
            .unwrap_or(false);
        match format {
            CodecFormat::H264 => self.h264_media_codec = replacement,
            CodecFormat::H265 => self.h265_media_codec = replacement,
            _ => return,
        }
        self.media_codec_fallback = false;
        log::info!(
            "Android MediaCodec decoder recreated after output surface change: display={}, format={:?}, generation={}, render_path={}",
            self.media_codec_display,
            format,
            generation,
            if surface_output { "surface-texture" } else { "rgba-soft" }
        );
    }

    fn preference(id: Option<&str>) -> (PreferCodec, Chroma) {
        let id = id.unwrap_or_default();
        if id.is_empty() {
            return (PreferCodec::Auto, Chroma::I420);
        }
        let options = PeerConfig::load(id).options;
        let codec = options
            .get("codec-preference")
            .map_or("".to_owned(), |c| c.to_owned());
        let codec = preference_from_codec_option(&codec);
        let chroma = if options.get("i444") == Some(&"Y".to_string()) {
            Chroma::I444
        } else {
            Chroma::I420
        };
        (codec, chroma)
    }
}

#[cfg(feature = "hwcodec")]
fn hw_decoder_backend_label(decoder: &HwRamDecoder) -> &'static str {
    use hwcodec::ffmpeg::AVHWDeviceType;

    match decoder.info.hwdevice {
        AVHWDeviceType::AV_HWDEVICE_TYPE_NONE => "Software FFmpeg",
        AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA => "Hardware FFmpeg D3D11VA",
        AVHWDeviceType::AV_HWDEVICE_TYPE_DXVA2 => "Hardware FFmpeg DXVA2",
        AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA => "Hardware FFmpeg CUDA",
        AVHWDeviceType::AV_HWDEVICE_TYPE_QSV => "Hardware FFmpeg QSV",
        AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI => "Hardware FFmpeg VAAPI",
        AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX => "Hardware FFmpeg VideoToolbox",
        AVHWDeviceType::AV_HWDEVICE_TYPE_MEDIACODEC => "Hardware FFmpeg MediaCodec",
        AVHWDeviceType::AV_HWDEVICE_TYPE_VULKAN => "Hardware FFmpeg Vulkan",
        _ => "Hardware FFmpeg decoder",
    }
}

#[cfg(all(feature = "hwcodec", feature = "mediacodec"))]
fn hw_decoder_mediacodec_fallback_label(decoder: &HwRamDecoder) -> &'static str {
    use hwcodec::ffmpeg::AVHWDeviceType;

    match decoder.info.hwdevice {
        AVHWDeviceType::AV_HWDEVICE_TYPE_NONE => "Software FFmpeg (MediaCodec fallback)",
        AVHWDeviceType::AV_HWDEVICE_TYPE_MEDIACODEC => {
            "Hardware FFmpeg MediaCodec (native MediaCodec fallback)"
        }
        _ => "Hardware FFmpeg (MediaCodec fallback)",
    }
}

#[cfg(any(feature = "hwcodec", feature = "mediacodec"))]
pub fn enable_hwcodec_option() -> bool {
    prefer_hardware_codec()
}
#[cfg(feature = "vram")]
pub fn enable_vram_option(encode: bool) -> bool {
    if encode && !host_resource_mode().hardware_allowed() {
        return false;
    }
    if cfg!(windows) {
        if encode {
            enable_directx_capture()
        } else {
            allow_d3d_render()
        }
    } else {
        false
    }
}

#[cfg(windows)]
pub fn enable_directx_capture() -> bool {
    use hbb_common::config::keys::OPTION_ENABLE_DIRECTX_CAPTURE as OPTION;
    option2bool(OPTION, &Config::get_option(OPTION))
}

#[cfg(windows)]
pub fn allow_d3d_render() -> bool {
    use hbb_common::config::keys::OPTION_ALLOW_D3D_RENDER as OPTION;
    option2bool(OPTION, &hbb_common::config::LocalConfig::get_option(OPTION))
}

pub const BR_BEST: f32 = 1.5;
pub const BR_BALANCED: f32 = 0.67;
pub const BR_SPEED: f32 = 0.5;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Quality {
    Best,
    Balanced,
    Low,
    Custom(f32),
}

impl Default for Quality {
    fn default() -> Self {
        Self::Balanced
    }
}

impl Quality {
    pub fn is_custom(&self) -> bool {
        match self {
            Quality::Custom(_) => true,
            _ => false,
        }
    }

    pub fn ratio(&self) -> f32 {
        match self {
            Quality::Best => BR_BEST,
            Quality::Balanced => BR_BALANCED,
            Quality::Low => BR_SPEED,
            Quality::Custom(v) => *v,
        }
    }
}

pub fn base_bitrate(width: u32, height: u32) -> u32 {
    const RESOLUTION_PRESETS: &[(u32, u32, u32)] = &[
        (640, 480, 400),     // VGA, 307k pixels
        (800, 600, 500),     // SVGA, 480k pixels
        (1024, 768, 800),    // XGA, 786k pixels
        (1280, 720, 1000),   // 720p, 921k pixels
        (1366, 768, 1100),   // HD, 1049k pixels
        (1440, 900, 1300),   // WXGA+, 1296k pixels
        (1600, 900, 1500),   // HD+, 1440k pixels
        (1920, 1080, 2073),  // 1080p, 2073k pixels
        (2048, 1080, 2200),  // 2K DCI, 2211k pixels
        (2560, 1440, 3000),  // 2K QHD, 3686k pixels
        (3440, 1440, 4000),  // UWQHD, 4953k pixels
        (3840, 2160, 5000),  // 4K UHD, 8294k pixels
        (7680, 4320, 12000), // 8K UHD, 33177k pixels
    ];
    let pixels = width * height;

    let (preset_pixels, preset_bitrate) = RESOLUTION_PRESETS
        .iter()
        .map(|(w, h, bitrate)| (w * h, bitrate))
        .min_by_key(|(preset_pixels, _)| {
            if *preset_pixels >= pixels {
                preset_pixels - pixels
            } else {
                pixels - preset_pixels
            }
        })
        .unwrap_or(((1920 * 1080) as u32, &2073)); // default 1080p

    let bitrate = (*preset_bitrate as f32 * (pixels as f32 / preset_pixels as f32)).round() as u32;

    #[cfg(target_os = "android")]
    {
        let fix = crate::Display::fix_quality() as u32;
        log::debug!("Android screen, fix quality:{}", fix);
        bitrate * fix
    }
    #[cfg(not(target_os = "android"))]
    {
        bitrate
    }
}

pub fn codec_thread_num(limit: usize) -> usize {
    let max: usize = num_cpus::get();
    let mut res;
    let info;
    let mut s = System::new();
    s.refresh_memory();
    let memory = s.available_memory() / 1024 / 1024 / 1024;
    #[cfg(windows)]
    {
        res = 0;
        let percent = hbb_common::platform::windows::cpu_uage_one_minute();
        info = format!("cpu usage: {:?}", percent);
        if let Some(pecent) = percent {
            if pecent < 100.0 {
                res = ((100.0 - pecent) * (max as f64) / 200.0).round() as usize;
            }
        }
    }
    #[cfg(not(windows))]
    {
        s.refresh_cpu();
        // https://man7.org/linux/man-pages/man3/getloadavg.3.html
        let avg = s.load_average();
        info = format!("cpu loadavg: {}", avg.one);
        res = (((max as f64) - avg.one) * 0.5).round() as usize;
    }
    res = std::cmp::min(res, max / 2);
    res = std::cmp::min(res, memory as usize / 2);
    //  Use common thread count
    res = match res {
        _ if res >= 64 => 64,
        _ if res >= 32 => 32,
        _ if res >= 16 => 16,
        _ if res >= 8 => 8,
        _ if res >= 4 => 4,
        _ if res >= 2 => 2,
        _ => 1,
    };
    // https://aomedia.googlesource.com/aom/+/refs/heads/main/av1/av1_cx_iface.c#677
    // https://aomedia.googlesource.com/aom/+/refs/heads/main/aom_util/aom_thread.h#26
    // https://chromium.googlesource.com/webm/libvpx/+/refs/heads/main/vp8/vp8_cx_iface.c#148
    // https://chromium.googlesource.com/webm/libvpx/+/refs/heads/main/vp9/vp9_cx_iface.c#190
    // https://github.com/FFmpeg/FFmpeg/blob/7c16bf0829802534004326c8e65fb6cdbdb634fa/libavcodec/pthread.c#L65
    // https://github.com/FFmpeg/FFmpeg/blob/7c16bf0829802534004326c8e65fb6cdbdb634fa/libavcodec/pthread_internal.h#L26
    // libaom: MAX_NUM_THREADS = 64
    // libvpx: MAX_NUM_THREADS = 64
    // ffmpeg: MAX_AUTO_THREADS = 16
    res = std::cmp::min(res, limit);
    // avoid frequent log
    let log = match THREAD_LOG_TIME.lock().unwrap().clone() {
        Some(instant) => instant.elapsed().as_secs() > 1,
        None => true,
    };
    if log {
        log::info!("cpu num: {max}, {info}, available memory: {memory}G, codec thread: {res}");
        *THREAD_LOG_TIME.lock().unwrap() = Some(Instant::now());
    }
    res
}

fn disable_av1() -> bool {
    // aom is very slow for x86 sciter version on windows x64
    // disable it for all 32 bit platforms
    std::mem::size_of::<usize>() == 4
}

fn apply_codec_fallback(
    current: &mut CodecFormat,
    preference: &mut PreferCodec,
    fallback: CodecFormat,
) -> bool {
    if *current == fallback {
        return false;
    }
    *current = fallback;
    *preference = PreferCodec::Auto;
    true
}

#[cfg(test)]
mod text_profile_tests {
    use super::*;

    #[test]
    fn the_viewer_learns_whether_the_host_has_the_text_profile() {
        let local = HashMap::from([("av1", true), ("av1Hw", false), ("av1Sw", true)]);
        let caps = decoders_for_remote_encoding(
            local.clone(),
            &SupportedEncoding {
                av1: true,
                text_mode: true,
                ..Default::default()
            },
        );
        assert!(caps["textMode"]);
        let caps = decoders_for_remote_encoding(local, &SupportedEncoding::default());
        assert!(!caps["textMode"]);
    }

    #[test]
    fn the_text_profile_needs_every_connection() {
        let text: HashSet<i32> = HashSet::from([1, 2]);
        assert!(all_request_text_profile([1, 2].iter(), &text));
        assert!(all_request_text_profile([1].iter(), &text));
        // A viewer in another profile shares the encoder: no Text profile.
        assert!(!all_request_text_profile([1, 3].iter(), &text));
        // No connection, no profile.
        assert!(!all_request_text_profile([].iter(), &text));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static CODEC_STATE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    #[cfg(all(feature = "hwcodec", any(target_os = "macos", windows)))]
    #[ignore = "requires AV1 hardware decoding and native FFmpeg libraries"]
    fn av1_software_encoder_hardware_decoder_reference_stream() {
        use hwcodec::ffmpeg::AVHWDeviceType;
        use hwcodec::ffmpeg_ram::decode::{DecodeContext, Decoder as RamDecoder};
        #[cfg(target_os = "macos")]
        let device_type = AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX;
        #[cfg(windows)]
        let device_type = AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA;

        let mut encoder = AomEncoder::new(
            EncoderCfg::AOM(AomEncoderConfig {
                width: 1280,
                height: 720,
                quality: 1.0,
                fps: 30,
                keyframe_interval: Some(120),
            }),
            false,
        )
        .unwrap();
        let mut decoder = RamDecoder::new(DecodeContext {
            name: "av1".into(),
            device_type,
            thread_count: 1,
        })
        .expect("AV1 hardware decoder must open");
        let mut input = vec![128; 1280 * 720 * 3 / 2];
        let mut saw_delta = false;
        let mut decoded = 0;
        for index in 0..12 {
            let luma = 32 + index as u8 * 10;
            input[..1280 * 720].fill(luma);
            for packet in encoder.encode(index * 33, &input, 1).unwrap() {
                saw_delta |= !packet.key;
                let frames = decoder
                    .decode(packet.data)
                    .expect("hardware must decode RustAdmin's reference-dependent AV1 stream");
                assert_eq!(frames.len(), 1, "each frame must deliver without buffering");
                assert_eq!((frames[0].width, frames[0].height), (1280, 720));
                assert!((i16::from(frames[0].data[0][0]) - i16::from(luma)).abs() <= 8);
                decoded += frames.len();
            }
        }
        assert!(saw_delta);
        assert_eq!(decoded, 12);
    }

    fn two_frame_message(packets: Vec<(Vec<u8>, bool)>) -> EncodedVideoFrames {
        EncodedVideoFrames {
            frames: packets
                .into_iter()
                .map(|(data, key)| hbb_common::message_proto::EncodedVideoFrame {
                    data: data.into(),
                    key,
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        }
    }

    fn gray_frames(width: usize, height: usize) -> [Vec<u8>; 2] {
        let mut first = vec![128u8; width * height * 3 / 2];
        first[..width * height].fill(40);
        let mut second = first.clone();
        second[..width * height].fill(200);
        [first, second]
    }

    #[test]
    fn multi_frame_vp9_message_presents_the_newest_image() {
        let (width, height) = (320usize, 240usize);
        let mut encoder = VpxEncoder::new(
            EncoderCfg::VPX(VpxEncoderConfig {
                width: width as _,
                height: height as _,
                quality: 1.0,
                fps: 30,
                codec: VpxVideoCodecId::VP9,
                keyframe_interval: None,
            }),
            false,
        )
        .unwrap();
        let mut packets = Vec::new();
        for (index, input) in gray_frames(width, height).iter().enumerate() {
            for frame in encoder.encode(index as i64 * 33, input, 1).unwrap() {
                packets.push((frame.data.to_vec(), frame.key));
            }
            for frame in encoder.flush().unwrap() {
                packets.push((frame.data.to_vec(), frame.key));
            }
        }
        assert_eq!(packets.len(), 2);
        let mut decoder = VpxDecoder::new(VpxDecoderConfig {
            codec: VpxVideoCodecId::VP9,
        })
        .unwrap();
        let mut rgb = ImageRgb::new(crate::ImageFormat::ARGB, 1);
        let mut chroma = None;
        let ready = Decoder::handle_vpxs_video_frame(
            &mut decoder,
            &two_frame_message(packets),
            &mut rgb,
            &mut chroma,
        )
        .unwrap();
        assert!(ready);
        assert_eq!((rgb.w, rgb.h), (width, height));
        assert_eq!(chroma, Some(Chroma::I420));
        // ARGB is stored as BGRA bytes; the newest (bright) frame is shown.
        assert!(rgb.raw[0] > 150, "pixel={:?}", &rgb.raw[..4]);
    }

    #[test]
    fn multi_frame_av1_message_presents_the_newest_image() {
        let (width, height) = (320usize, 240usize);
        let mut encoder = AomEncoder::new(
            EncoderCfg::AOM(AomEncoderConfig {
                width: width as _,
                height: height as _,
                quality: 1.0,
                fps: 30,
                keyframe_interval: None,
            }),
            false,
        )
        .unwrap();
        let mut packets = Vec::new();
        for (index, input) in gray_frames(width, height).iter().enumerate() {
            for frame in encoder.encode(index as i64 * 33, input, 1).unwrap() {
                packets.push((frame.data.to_vec(), frame.key));
            }
        }
        assert_eq!(packets.len(), 2);
        let mut decoder = AomDecoder::new().unwrap();
        let mut rgb = ImageRgb::new(crate::ImageFormat::ARGB, 1);
        let mut chroma = None;
        let ready = Decoder::handle_av1s_video_frame(
            &mut decoder,
            &two_frame_message(packets),
            &mut rgb,
            &mut chroma,
        )
        .unwrap();
        assert!(ready);
        assert_eq!((rgb.w, rgb.h), (width, height));
        assert_eq!(chroma, Some(Chroma::I420));
        assert!(rgb.raw[0] > 150, "pixel={:?}", &rgb.raw[..4]);
    }

    #[test]
    fn yuv420_plane_check_requires_the_last_chroma_row() {
        // 6x5 YUV420P: luma 8x5, chroma 4x3.
        assert!(yuv420_planes_complete(5, &[(8, 40), (4, 12), (4, 12)]));
        // An old decoder that copied height / 2 chroma rows is rejected.
        assert!(!yuv420_planes_complete(5, &[(8, 40), (4, 8), (4, 8)]));
        // NV12: interleaved UV plane with (height + 1) / 2 rows.
        assert!(yuv420_planes_complete(5, &[(8, 40), (8, 24)]));
        assert!(!yuv420_planes_complete(5, &[(8, 40), (8, 16)]));
        // Even heights and larger buffers are accepted as before.
        assert!(yuv420_planes_complete(4, &[(8, 32), (8, 16)]));
        assert!(yuv420_planes_complete(4, &[(8, 64), (8, 64)]));
        // Invalid geometry is rejected.
        assert!(!yuv420_planes_complete(0, &[(8, 32), (8, 16)]));
        assert!(!yuv420_planes_complete(4, &[(0, 32), (8, 16)]));
        assert!(!yuv420_planes_complete(4, &[(-8, 32), (8, 16)]));
        assert!(!yuv420_planes_complete(4, &[]));
    }

    #[test]
    fn mediacodec_reads_are_checked_against_the_buffer() {
        // 1920x1080 in a 1920x1088 buffer, the usual MediaCodec layout.
        let i420_len = 1920 * 1088 + 2 * (960 * 544);
        let nv12_len = 1920 * 1088 + 1920 * 544;
        assert!(mediacodec_yuv420_read_in_bounds(
            i420_len, 1920, 1088, 0, 0, 1920, 1080, false
        ));
        assert!(mediacodec_yuv420_read_in_bounds(
            nv12_len, 1920, 1088, 0, 0, 1920, 1080, true
        ));
        // A cropped odd-sized region inside the planes.
        assert!(mediacodec_yuv420_read_in_bounds(
            nv12_len, 1920, 1088, 3, 5, 1915, 1081, true
        ));
        // A slice height smaller than the visible height reads past the end
        // of a minimal buffer: rejected instead of reading out of bounds.
        let short_len = 1920 * 1000 + 1920 * 500;
        assert!(!mediacodec_yuv420_read_in_bounds(
            short_len, 1920, 1000, 0, 0, 1920, 1080, true
        ));
        // A stride smaller than the width is accepted while the reads stay
        // inside the buffer (behavior of such devices is unchanged).
        assert!(mediacodec_yuv420_read_in_bounds(
            nv12_len, 1900, 1088, 0, 0, 1920, 1080, true
        ));
        assert!(!mediacodec_yuv420_read_in_bounds(
            1900 * 1088 + 1900 * 544,
            1900,
            1088,
            0,
            0,
            1920,
            1088,
            true
        ));
        // Arithmetic overflow is rejected.
        assert!(!mediacodec_yuv420_read_in_bounds(
            usize::MAX,
            usize::MAX,
            2,
            0,
            1,
            16,
            16,
            false
        ));
    }

    #[test]
    fn keyframe_detection_covers_every_frame_in_the_message() {
        let frame = |key| hbb_common::message_proto::EncodedVideoFrame {
            key,
            ..Default::default()
        };
        let frames = |keys: &[bool]| EncodedVideoFrames {
            frames: keys.iter().map(|key| frame(*key)).collect(),
            ..Default::default()
        };
        assert!(!contains_keyframe(&frames(&[])));
        assert!(!contains_keyframe(&frames(&[false, false])));
        assert!(contains_keyframe(&frames(&[false, true])));
    }

    #[test]
    fn encoder_fps_is_explicit_and_bounded() {
        assert_eq!(normalized_encoder_fps(0), DEFAULT_ENCODER_FPS);
        assert_eq!(normalized_encoder_fps(30), 30);
        assert_eq!(normalized_encoder_fps(60), 60);
        assert_eq!(
            normalized_encoder_fps(MAX_ENCODER_FPS + 1),
            DEFAULT_ENCODER_FPS
        );

        let config = EncoderCfg::VPX(VpxEncoderConfig {
            width: 1920,
            height: 1080,
            quality: 1.0,
            fps: 60,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval: None,
        });
        assert_eq!(config.fps(), 60);
    }

    #[cfg(feature = "hwcodec")]
    #[test]
    fn high_quality_videotoolbox_backend_label_is_explicit() {
        let config = EncoderCfg::HWRAM(HwRamEncoderConfig {
            name: "hevc_videotoolbox".to_owned(),
            mc_name: None,
            width: 1920,
            height: 1080,
            quality: 1.0,
            fps: DEFAULT_ENCODER_FPS,
            keyframe_interval: Some(30),
            profile: HwEncoderProfile::HighQuality,
        });

        assert_eq!(
            Encoder::backend_label(&config),
            "Hardware VideoToolbox HQ via FFmpeg"
        );
    }

    fn all_usable_codecs() -> UsableCodecs {
        UsableCodecs {
            vp8: true,
            vp9: true,
            av1: true,
            h264: true,
            h265: true,
        }
    }

    fn decoding(prefer: PreferCodec) -> SupportedDecoding {
        SupportedDecoding {
            ability_vp8: 1,
            ability_vp9: 1,
            ability_av1: 1,
            ability_h264: 1,
            ability_h265: 1,
            prefer: prefer.into(),
            ..Default::default()
        }
    }

    fn decodings(preferences: &[PreferCodec]) -> HashMap<i32, SupportedDecoding> {
        preferences
            .iter()
            .enumerate()
            .map(|(index, preference)| (index as i32, decoding(*preference)))
            .collect()
    }

    #[test]
    fn shared_policy_viewer_preference_is_selected_after_all_peer_intersection() {
        let peers = decodings(&[PreferCodec::H264, PreferCodec::AV1]);
        assert_eq!(
            preferred_codec_for_shared_viewer(
                &peers,
                all_usable_codecs(),
                PreferCodec::Auto,
                ResourceMode::Normal,
                Some(1),
                true,
                true,
            ),
            PreferCodec::AV1
        );
        assert_eq!(
            preferred_codec_for_shared_viewer(
                &peers,
                all_usable_codecs(),
                PreferCodec::Auto,
                ResourceMode::Normal,
                Some(0),
                true,
                true,
            ),
            PreferCodec::H264
        );
    }

    #[test]
    fn shared_policy_auto_uses_host_default_instead_of_another_viewers_request() {
        let peers = decodings(&[PreferCodec::H264, PreferCodec::Auto]);
        assert_eq!(
            available_encoding_profile(
                preferred_codec_for_shared_viewer(
                    &peers,
                    all_usable_codecs(),
                    PreferCodec::VP9,
                    ResourceMode::Normal,
                    Some(1),
                    true,
                    true,
                ),
                true,
                true,
            ),
            PreferCodec::VP9
        );
    }

    #[test]
    fn shared_policy_preserves_common_high_quality_request() {
        let peers = decodings(&[PreferCodec::H264_HQ, PreferCodec::Auto]);
        assert_eq!(
            available_encoding_profile(
                preferred_codec_for_shared_viewer(
                    &peers,
                    all_usable_codecs(),
                    PreferCodec::Auto,
                    ResourceMode::Normal,
                    Some(0),
                    true,
                    true,
                ),
                true,
                true,
            ),
            PreferCodec::H264_HQ
        );
    }

    #[test]
    fn shared_policy_viewer_falls_back_when_its_codec_is_not_common() {
        let peers = decodings(&[PreferCodec::H264, PreferCodec::AV1]);
        let only_av1 = UsableCodecs {
            vp8: false,
            vp9: false,
            av1: true,
            h264: false,
            h265: false,
        };
        assert_eq!(
            preferred_codec_for_shared_viewer(
                &peers,
                only_av1,
                PreferCodec::H264,
                ResourceMode::Normal,
                Some(0),
                false,
                false,
            ),
            PreferCodec::Auto
        );
        assert_eq!(
            preferred_codec_for_shared_viewer(
                &peers,
                all_usable_codecs(),
                PreferCodec::H264,
                ResourceMode::MinimizeGpu,
                Some(1),
                true,
                true,
            ),
            PreferCodec::VP8
        );
    }

    #[test]
    fn shared_policy_text_request_restores_previous_owner() {
        let peers = decodings(&[PreferCodec::Auto, PreferCodec::Auto]);
        let text = HashSet::from([1]);
        assert!(!text_profile_for_shared_viewer(&peers, &text, None));
        assert!(text_profile_for_shared_viewer(&peers, &text, Some(1)));
        assert!(!text_profile_for_shared_viewer(&peers, &text, Some(0)));
        assert!(!text_profile_for_shared_viewer(&peers, &text, Some(99)));
    }

    #[test]
    fn minimize_gpu_admits_software_only_and_orders_vp8_before_vp9() {
        assert_eq!(
            decoder_backend_order_for_resource_mode(true, 0, ResourceMode::MinimizeGpu),
            [false, false]
        );
        assert_eq!(
            decoder_backend_order_for_resource_mode(true, 0, ResourceMode::LowPower),
            [true, false]
        );

        let vp8_and_vp9 = HashMap::from([(1, decoding(PreferCodec::Auto))]);
        assert_eq!(
            min_gpu_codec_for_decodings(&vp8_and_vp9),
            CodecFormat::VP8
        );
        assert_eq!(
            auto_codec_for_resource_mode(all_usable_codecs(), ResourceMode::MinimizeGpu),
            CodecFormat::VP8
        );
        let software_config = minimize_gpu_encoder_config(EncoderCfg::AOM(AomEncoderConfig {
            width: 320,
            height: 240,
            quality: 1.0,
            fps: 30,
            keyframe_interval: None,
        }));
        assert!(matches!(
            software_config,
            Ok(EncoderCfg::VPX(VpxEncoderConfig {
                codec: VpxVideoCodecId::VP8,
                ..
            }))
        ));

        let hardware_only_peer = HashMap::from([(
            1,
            SupportedDecoding { ability_h264: 1, ..Default::default() },
        )]);
        assert_eq!(min_gpu_codec_for_decodings(&hardware_only_peer), CodecFormat::Unknown);
        let no_software = UsableCodecs {
            vp8: false, vp9: false, av1: false, h264: true, h265: false,
        };
        assert_eq!(
            auto_codec_for_resource_mode(no_software, ResourceMode::MinimizeGpu),
            CodecFormat::Unknown,
        );
        assert_eq!(
            preferred_codec_for_resource_mode(
                &hardware_only_peer, no_software, PreferCodec::H264, ResourceMode::MinimizeGpu,
            ),
            PreferCodec::Auto,
        );

        let vp9_only = HashMap::from([(
            1,
            SupportedDecoding {
                ability_vp8: 0,
                ability_vp9: 1,
                ..decoding(PreferCodec::AV1)
            },
        )]);
        assert_eq!(min_gpu_codec_for_decodings(&vp9_only), CodecFormat::VP9);
        assert_eq!(
            runtime_software_fallback_codec_for_resource_mode(
                &vp9_only,
                ResourceMode::MinimizeGpu
            ),
            Some(CodecFormat::VP9)
        );
    }

    #[test]
    fn minimize_gpu_decoder_advertises_the_software_profile() {
        let capabilities = software_decoder_capabilities();
        let advertised = Decoder::supported_decodings_with_resource_mode(
            None,
            false,
            None,
            ResourceMode::MinimizeGpu,
        );
        assert_eq!(advertised.ability_vp8, i32::from(capabilities["vp8"]));
        assert_eq!(advertised.ability_vp9, i32::from(capabilities["vp9"]));
        assert_eq!(advertised.ability_av1, i32::from(capabilities["av1"]));
        assert_eq!(advertised.ability_h264, i32::from(capabilities["h264Sw"]));
        assert_eq!(advertised.ability_h265, i32::from(capabilities["h265Sw"]));
        for key in ["av1Hw", "h264Hw", "h265Hw"] {
            assert!(!capabilities[key]);
        }
        assert_eq!(advertised.i444.vp9, capabilities["vp9"]);
        assert_eq!(advertised.i444.av1, capabilities["av1"]);
        assert_eq!(
            advertised.prefer.enum_value_or(PreferCodec::Auto),
            PreferCodec::Auto
        );

        let decoder = Decoder::new_with_resource_mode(
            CodecFormat::VP8,
            None,
            None,
            0,
            0,
            DecoderPreference::Auto,
            ResourceMode::MinimizeGpu,
        );
        assert!(decoder.valid());
        assert_eq!(decoder.backend(), "Software libvpx");
    }

    #[test]
    fn minimize_gpu_normalizes_incompatible_software_preferences() {
        let capabilities = HashMap::from([
            ("vp8", true),
            ("vp9", true),
            ("av1", true),
            ("h264Sw", false),
            ("h265Sw", true),
        ]);
        for preference in [PreferCodec::AV1_HW, PreferCodec::AV1_SW] {
            let normalized = normalize_software_decoder_preference(preference, &capabilities);
            assert_eq!(normalized, PreferCodec::AV1);
            assert_ne!(normalized, PreferCodec::AV1_SW);
            assert_eq!(
                preferred_codec(&decodings(&[normalized]), all_usable_codecs(), PreferCodec::H264),
                PreferCodec::AV1
            );
        }
        assert_eq!(
            normalize_software_decoder_preference(PreferCodec::H264, &capabilities),
            PreferCodec::Auto
        );
        assert_eq!(
            normalize_software_decoder_preference(PreferCodec::H265_HQ, &capabilities),
            PreferCodec::H265_HQ
        );

        let av1_disabled = HashMap::from([
            ("vp8", true),
            ("vp9", true),
            ("av1", false),
            ("h264Sw", true),
            ("h265Sw", true),
        ]);
        for preference in [PreferCodec::AV1_HW, PreferCodec::AV1_SW] {
            assert_eq!(
                normalize_software_decoder_preference(preference, &av1_disabled),
                PreferCodec::Auto
            );
        }

        let no_i444 = HashMap::from([
            ("vp9", false),
            ("av1", false),
        ]);
        assert_eq!(
            normalize_software_decoder_chroma(Chroma::I444, &no_i444),
            Chroma::I420
        );
    }

    #[test]
    fn resource_mode_change_recomputes_codec_and_disables_i444() {
        let _state_guard = CODEC_STATE_TEST_LOCK.lock().unwrap();
        let previous_mode = *REQUESTED_RESOURCE_MODE.lock().unwrap();
        let previous_text_profile = Encoder::text_profile_active();
        let configured_mode =
            ResourceMode::from_config(&Config::get_option(OPTION_HOST_RESOURCE_MODE));
        let av1_allowed = !disable_av1();
        let previous_decodings = PEER_DECODINGS.lock().unwrap().clone();
        let previous_format = *ENCODE_CODEC_FORMAT.lock().unwrap();
        let previous_preference = *ENCODE_CODEC_PREFERENCE.lock().unwrap();
        let previous_usable = USABLE_ENCODING.lock().unwrap().clone();

        {
            let mut decodings = PEER_DECODINGS.lock().unwrap();
            decodings.clear();
            decodings.insert(
                1,
                SupportedDecoding {
                    ability_vp8: 1,
                    ability_vp9: 1,
                    ability_av1: i32::from(av1_allowed),
                    i444: Some(CodecAbility {
                        vp9: true,
                        av1: av1_allowed,
                        ..Default::default()
                    })
                    .into(),
                    prefer_chroma: Chroma::I444.into(),
                    ..Default::default()
                },
            );
        }
        *ENCODE_CODEC_FORMAT.lock().unwrap() = CodecFormat::VP9;
        let vp9_config = EncoderCfg::VPX(VpxEncoderConfig {
            width: 320,
            height: 240,
            quality: 1.0,
            fps: 30,
            codec: VpxVideoCodecId::VP9,
            keyframe_interval: None,
        });

        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Encoder::set_resource_mode(ResourceMode::MinimizeGpu);
            assert_eq!(Encoder::negotiated_codec(), CodecFormat::VP8);
            assert!(!Encoder::usable_encoding().unwrap().av1);
            assert!(!Encoder::use_i444(&vp9_config));

            // The capability advertisement must recover each time the host
            // leaves Minimize GPU. This is the state the connection sends to
            // a viewer after the resource-mode switch.
            for mode in [
                ResourceMode::LowPower,
                ResourceMode::Normal,
                ResourceMode::MinimizeGpu,
                ResourceMode::Normal,
            ] {
                Encoder::set_resource_mode(mode);
                let usable = Encoder::usable_encoding().unwrap();
                let effective_mode = configured_mode.strongest(mode);
                assert_eq!(
                    usable.av1,
                    av1_allowed && effective_mode != ResourceMode::MinimizeGpu
                );
                assert_eq!(
                    Encoder::use_i444(&vp9_config),
                    effective_mode != ResourceMode::MinimizeGpu
                );
            }
        }));

        *REQUESTED_RESOURCE_MODE.lock().unwrap() = previous_mode;
        TEXT_PROFILE_ACTIVE.store(previous_text_profile, Ordering::Relaxed);
        *PEER_DECODINGS.lock().unwrap() = previous_decodings;
        *ENCODE_CODEC_FORMAT.lock().unwrap() = previous_format;
        *ENCODE_CODEC_PREFERENCE.lock().unwrap() = previous_preference;
        *USABLE_ENCODING.lock().unwrap() = previous_usable;

        if let Err(panic) = result {
            std::panic::resume_unwind(panic);
        }
    }

    #[test]
    fn codec_preference_explicit_av1_wins_over_auto() {
        let decodings = decodings(&[PreferCodec::Auto, PreferCodec::AV1]);
        let preference = preferred_explicit_codec(&decodings, all_usable_codecs());

        assert_eq!(preference, Some(PreferCodec::AV1));
        assert_eq!(
            codec_for_preference(preference.unwrap(), CodecFormat::H265),
            CodecFormat::AV1
        );
    }

    #[test]
    fn decoder_backend_is_local_and_hq_is_an_independent_wire_request() {
        for (option, format, hardware) in [
            ("av1-hw", PreferCodec::AV1, true),
            ("av1-sw", PreferCodec::AV1, false),
            ("h264", PreferCodec::H264, true),
            ("h264-hq", PreferCodec::H264_HQ, true),
            ("h264-hq-sw", PreferCodec::H264_HQ, false),
            ("h264-hw", PreferCodec::H264, true),
            ("h264-sw", PreferCodec::H264, false),
            ("h265", PreferCodec::H265, true),
            ("h265-hq", PreferCodec::H265_HQ, true),
            ("h265-hq-sw", PreferCodec::H265_HQ, false),
            ("h265-hw", PreferCodec::H265, true),
            ("h265-sw", PreferCodec::H265, false),
        ] {
            assert_eq!(preference_from_codec_option(option), format);
            for global_preference in [true, false] {
                assert_eq!(
                    DecoderPreference::from_option(option).use_hardware(global_preference),
                    hardware
                );
            }
        }
        for option in ["auto", "av1"] {
            assert_eq!(
                DecoderPreference::from_option(option),
                DecoderPreference::Auto
            );
            assert!(DecoderPreference::from_option(option).use_hardware(true));
            assert!(!DecoderPreference::from_option(option).use_hardware(false));
        }
    }

    #[test]
    fn viewer_format_overrides_host_default_but_auto_uses_it() {
        let usable = all_usable_codecs();
        assert_eq!(
            preferred_codec(&decodings(&[PreferCodec::AV1]), usable, PreferCodec::H264),
            PreferCodec::AV1
        );
        assert_eq!(
            preferred_codec(&decodings(&[PreferCodec::Auto]), usable, PreferCodec::H264),
            PreferCodec::H264
        );
        assert_eq!(
            preferred_codec(
                &decodings(&[PreferCodec::Auto]),
                UsableCodecs {
                    h264: false,
                    ..usable
                },
                PreferCodec::H264
            ),
            PreferCodec::Auto
        );
    }

    #[test]
    fn toolbar_capabilities_do_not_pair_encoder_and_decoder_backends() {
        let local = HashMap::from([
            ("vp9", true),
            ("av1", true),
            ("av1Hw", true),
            ("av1Sw", true),
            ("h264", true),
            ("h264Hw", true),
            ("h264Sw", false),
            ("h265", true),
            ("h265Hw", false),
            ("h265Sw", true),
        ]);
        let software_av1_host = SupportedEncoding {
            av1: true,
            h264: true,
            h265: true,
            ..Default::default()
        };
        let caps = decoders_for_remote_encoding(local.clone(), &software_av1_host);
        assert!(caps["av1Hw"]);
        assert!(caps["h265Sw"]);
        assert!(!caps["h264Sw"]);
        assert!(!caps["h265Hw"]);
        let caps = decoders_for_remote_encoding(
            local.clone(),
            &SupportedEncoding {
                av1_hw: true,
                ..Default::default()
            },
        );
        assert!(caps["av1Sw"]);
        assert!(caps["av1Hw"]);
        assert!(!caps["h264Hw"]);
        let caps = decoders_for_remote_encoding(local, &SupportedEncoding::default());
        assert!(!caps["av1Hw"]);
        assert!(!caps["av1Sw"]);
        assert!(caps["vp9"]);
    }

    #[test]
    fn software_av1_preference_uses_libaom_when_available() {
        let decoder = Decoder::new_with_preference(
            CodecFormat::AV1,
            None,
            None,
            0,
            0,
            DecoderPreference::Software,
        );
        assert!(decoder.valid());
        assert_eq!(decoder.backend(), "Software libaom");
    }

    #[test]
    fn codec_preference_explicit_av1_software_wins_over_auto() {
        let decodings = decodings(&[PreferCodec::Auto, PreferCodec::AV1_SW]);
        let preference = preferred_explicit_codec(&decodings, all_usable_codecs());

        assert_eq!(preference, Some(PreferCodec::AV1));
        assert_eq!(
            codec_for_preference(preference.unwrap(), CodecFormat::H265),
            CodecFormat::AV1
        );
    }

    #[test]
    fn codec_preference_av1_software_does_not_require_hardware() {
        let decodings = decodings(&[PreferCodec::AV1_SW]);
        let usable = all_usable_codecs();

        assert_eq!(
            preferred_explicit_codec(&decodings, usable),
            Some(PreferCodec::AV1)
        );
    }

    #[test]
    fn legacy_av1_hardware_request_accepts_software_encoder() {
        let decodings = decodings(&[PreferCodec::AV1_HW]);
        let usable = all_usable_codecs();

        assert_eq!(
            preferred_explicit_codec(&decodings, usable),
            Some(PreferCodec::AV1)
        );
    }

    #[test]
    fn legacy_av1_backends_aggregate_as_one_format() {
        let decodings = decodings(&[PreferCodec::AV1_SW, PreferCodec::AV1_HW]);

        assert_eq!(
            preferred_explicit_codec(&decodings, all_usable_codecs()),
            Some(PreferCodec::AV1)
        );
    }

    #[test]
    fn hq_request_preserves_profile_without_changing_stream_format() {
        let decodings = decodings(&[PreferCodec::H264_HQ]);
        let usable = all_usable_codecs();

        assert_eq!(
            preferred_explicit_codec(&decodings, usable),
            Some(PreferCodec::H264_HQ)
        );
        assert_eq!(
            codec_for_preference(PreferCodec::H264_HQ, CodecFormat::VP9),
            CodecFormat::H264
        );
    }

    #[test]
    fn codec_option_preserves_high_quality_requests() {
        assert_eq!(preference_from_codec_option("h264-hq"), PreferCodec::H264_HQ);
        assert_eq!(preference_from_codec_option("h265-hq"), PreferCodec::H265_HQ);
    }

    #[test]
    fn hq_aliases_share_decoder_but_request_the_host_profile() {
        for (normal, hq, format, request) in [
            ("h264", "h264-hq", CodecFormat::H264, PreferCodec::H264_HQ),
            (
                "h264-sw",
                "h264-hq-sw",
                CodecFormat::H264,
                PreferCodec::H264_HQ,
            ),
            ("h265", "h265-hq", CodecFormat::H265, PreferCodec::H265_HQ),
            (
                "h265-sw",
                "h265-hq-sw",
                CodecFormat::H265,
                PreferCodec::H265_HQ,
            ),
        ] {
            assert_eq!(
                DecoderPreference::from_option(normal),
                DecoderPreference::from_option(hq)
            );
            assert_eq!(preference_from_codec_option(hq), request);
            assert_eq!(codec_for_preference(request, CodecFormat::AV1), format);
        }
    }

    #[test]
    fn hq_and_normal_requests_aggregate_by_format_with_viewer_priority() {
        let usable = all_usable_codecs();
        assert_eq!(
            preferred_codec(
                &decodings(&[PreferCodec::H264_HQ, PreferCodec::H264, PreferCodec::AV1]),
                usable,
                PreferCodec::Auto
            ),
            PreferCodec::H264_HQ,
        );
        for (viewer, host, expected) in [
            (
                PreferCodec::H264_HQ,
                PreferCodec::H265,
                PreferCodec::H264_HQ,
            ),
            (
                PreferCodec::H265_HQ,
                PreferCodec::H264_HQ,
                PreferCodec::H265_HQ,
            ),
            (PreferCodec::H264, PreferCodec::H264_HQ, PreferCodec::H264),
            (PreferCodec::H265, PreferCodec::H265_HQ, PreferCodec::H265),
            (
                PreferCodec::Auto,
                PreferCodec::H264_HQ,
                PreferCodec::H264_HQ,
            ),
            (
                PreferCodec::Auto,
                PreferCodec::H265_HQ,
                PreferCodec::H265_HQ,
            ),
        ] {
            assert_eq!(
                preferred_codec(&decodings(&[viewer]), usable, host),
                expected
            );
        }
    }

    #[test]
    fn unsupported_hq_falls_back_to_the_same_normal_format() {
        for (hq, normal) in [
            (PreferCodec::H264_HQ, PreferCodec::H264),
            (PreferCodec::H265_HQ, PreferCodec::H265),
        ] {
            assert_eq!(available_encoding_profile(hq, false, false), normal);
            assert_eq!(available_encoding_profile(hq, true, true), hq);
            assert_eq!(available_encoding_profile(normal, true, true), normal);
        }
        assert_eq!(
            available_encoding_profile(PreferCodec::H264_HQ, false, true),
            PreferCodec::H264
        );
        assert_eq!(
            available_encoding_profile(PreferCodec::H265_HQ, true, false),
            PreferCodec::H265
        );
    }

    #[test]
    fn hq_capability_is_remote_and_software_visibility_is_local() {
        let local = HashMap::from([
            ("h264", true),
            ("h264Hw", false),
            ("h264Sw", true),
            ("h265", true),
            ("h265Hw", true),
            ("h265Sw", false),
        ]);
        let caps = decoders_for_remote_encoding(
            local.clone(),
            &SupportedEncoding {
                h264: true,
                h264_hq: true,
                h265: true,
                h265_hq: false,
                ..Default::default()
            },
        );
        assert!(caps["h264Sw"]);
        assert!(!caps["h264Hw"]);
        assert!(caps["requestH264Hq"]);
        assert!(!caps["requestH265Hq"]);
        let caps = decoders_for_remote_encoding(local, &SupportedEncoding::default());
        assert!(!caps["h264Sw"]);
        assert!(caps["local-h264Sw"]);
        assert!(!caps["requestH264Hq"]);
    }

    #[cfg(feature = "hwcodec")]
    #[test]
    fn encoder_config_reports_its_actual_profile() {
        for name in ["h264_videotoolbox", "hevc_nvenc"] {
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
                assert_eq!(
                    config.is_high_quality(),
                    profile == HwEncoderProfile::HighQuality
                );
            }
        }
    }

    #[test]
    fn same_codec_recreation_preserves_high_quality_preference() {
        let mut codec = CodecFormat::H265;
        let mut preference = PreferCodec::H265_HQ;

        assert!(!apply_codec_fallback(
            &mut codec,
            &mut preference,
            CodecFormat::H265
        ));
        assert_eq!(codec, CodecFormat::H265);
        assert_eq!(preference, PreferCodec::H265_HQ);
    }

    #[test]
    fn real_codec_fallback_clears_high_quality_preference() {
        let mut codec = CodecFormat::H265;
        let mut preference = PreferCodec::H265_HQ;

        assert!(apply_codec_fallback(
            &mut codec,
            &mut preference,
            CodecFormat::VP9
        ));
        assert_eq!(codec, CodecFormat::VP9);
        assert_eq!(preference, PreferCodec::Auto);
    }

    #[test]
    fn codec_preference_ignores_unusable_explicit_codec() {
        let decodings = decodings(&[PreferCodec::H265]);
        let usable = UsableCodecs {
            h265: false,
            ..all_usable_codecs()
        };

        assert_eq!(preferred_explicit_codec(&decodings, usable), None);
    }

    #[test]
    fn codec_preference_tie_uses_stable_order() {
        let decodings = decodings(&[PreferCodec::VP9, PreferCodec::H264]);

        assert_eq!(
            preferred_explicit_codec(&decodings, all_usable_codecs()),
            Some(PreferCodec::H264)
        );
    }

    #[test]
    fn codec_preference_most_frequent_explicit_wins() {
        let decodings = decodings(&[PreferCodec::H265, PreferCodec::AV1, PreferCodec::H265]);

        assert_eq!(
            preferred_explicit_codec(&decodings, all_usable_codecs()),
            Some(PreferCodec::H265)
        );
    }

    #[test]
    fn codec_preference_auto_keeps_auto_codec() {
        assert_eq!(
            codec_for_preference(PreferCodec::Auto, CodecFormat::H265),
            CodecFormat::H265
        );
    }

    #[test]
    fn auto_codec_selects_av1_before_h26x_regardless_of_backend() {
        assert_eq!(auto_codec_for_usable(all_usable_codecs()), CodecFormat::AV1);
    }

    #[test]
    fn auto_codec_falls_back_only_when_format_is_unavailable() {
        let mut usable = all_usable_codecs();
        usable.av1 = false;
        assert_eq!(auto_codec_for_usable(usable), CodecFormat::H265);
        usable.h265 = false;
        assert_eq!(auto_codec_for_usable(usable), CodecFormat::H264);
        usable.h264 = false;
        assert_eq!(auto_codec_for_usable(usable), CodecFormat::VP9);
        usable.vp9 = false;
        assert_eq!(auto_codec_for_usable(usable), CodecFormat::VP8);
    }

    #[test]
    fn host_and_viewer_format_preferences_resolve_before_backend_selection() {
        let usable = all_usable_codecs();
        for (viewer, host, expected) in [
            (PreferCodec::Auto, PreferCodec::Auto, CodecFormat::AV1),
            (PreferCodec::Auto, PreferCodec::H265, CodecFormat::H265),
            (PreferCodec::H264, PreferCodec::Auto, CodecFormat::H264),
            (PreferCodec::AV1, PreferCodec::AV1, CodecFormat::AV1),
            (PreferCodec::AV1, PreferCodec::H265, CodecFormat::AV1),
        ] {
            let preference = preferred_codec(&decodings(&[viewer]), usable, host);
            assert_eq!(
                codec_for_preference(preference, auto_codec_for_usable(usable)),
                expected,
                "viewer={viewer:?}, host={host:?}",
            );
        }
        let usable = UsableCodecs {
            av1: false,
            ..usable
        };
        let preference =
            preferred_codec(&decodings(&[PreferCodec::AV1]), usable, PreferCodec::Auto);
        assert_eq!(
            codec_for_preference(preference, auto_codec_for_usable(usable)),
            CodecFormat::H265,
        );
    }

    #[test]
    fn explicit_encoder_backends_override_auto_preference_only_for_their_format() {
        for prefer_hardware in [false, true] {
            for (option, format, hardware) in [
                ("av1-hw", CodecFormat::AV1, true),
                ("av1-sw", CodecFormat::AV1, false),
                ("h264", CodecFormat::H264, true),
                ("h264-hw", CodecFormat::H264, true),
                ("h264-hq", CodecFormat::H264, true),
                ("h264-sw", CodecFormat::H264, false),
                ("h265", CodecFormat::H265, true),
                ("h265-hq", CodecFormat::H265, true),
                ("h265-sw", CodecFormat::H265, false),
            ] {
                assert_eq!(
                    encoder_backend_preference(option, format, prefer_hardware),
                    hardware
                );
                assert_eq!(
                    encoder_backend_preference(option, CodecFormat::VP9, prefer_hardware),
                    prefer_hardware
                );
            }
            for option in ["", "auto", "av1", "invalid"] {
                assert_eq!(
                    encoder_backend_preference(option, CodecFormat::AV1, prefer_hardware),
                    prefer_hardware
                );
            }
        }
    }

    #[test]
    fn advertised_encoding_formats_are_unions_of_local_backends() {
        let _state_guard = CODEC_STATE_TEST_LOCK.lock().unwrap();
        let caps = encoder_capabilities();
        let encoding = Encoder::supported_encoding();
        for (format, hardware, software, advertised) in [
            ("encAv1", "encAv1Hw", "encAv1Sw", encoding.av1),
            ("encH264", "encH264Hw", "encH264Sw", encoding.h264),
            ("encH265", "encH265Hw", "encH265Sw", encoding.h265),
        ] {
            assert_eq!(caps[format], caps[hardware] || caps[software]);
            assert_eq!(advertised, caps[format]);
        }
    }

    #[test]
    fn decoder_preferences_try_both_backends_and_recovery_reverses_order() {
        for prefer_hardware in [true, false] {
            for fallback in [0, 1, 2, usize::MAX] {
                let first = prefer_hardware ^ (fallback % 2 != 0);
                assert_eq!(
                    decoder_backend_order(prefer_hardware, fallback),
                    [first, !first],
                );
            }
        }
    }

    #[test]
    fn explicit_h26x_accepts_validated_optional_software_encoder() {
        let usable = UsableCodecs {
            h264: true,
            h265: true,
            ..all_usable_codecs()
        };

        assert_eq!(auto_codec_for_usable(usable), CodecFormat::AV1);
        assert_eq!(
            preferred_explicit_codec(&decodings(&[PreferCodec::H264]), usable),
            Some(PreferCodec::H264)
        );
        assert_eq!(
            preferred_explicit_codec(&decodings(&[PreferCodec::H265]), usable),
            Some(PreferCodec::H265)
        );
    }

    #[test]
    fn odd_picture_size_is_named_as_the_reason_a_hardware_encoder_is_not_used() {
        assert_eq!(odd_size_reason(1920, 1080), None);
        assert_eq!(odd_size_reason(1366, 768), None);
        assert!(odd_size_reason(1365, 768).is_some_and(|reason| reason.contains("1365x768")));
        assert!(odd_size_reason(1366, 767).is_some_and(|reason| reason.contains("1366x767")));
    }

    #[test]
    fn runtime_software_fallback_requires_a_mutual_vpx_codec() {
        assert_eq!(
            runtime_software_fallback_codec(&decodings(&[PreferCodec::Auto])),
            Some(CodecFormat::VP9)
        );

        let mut legacy = decoding(PreferCodec::H264);
        legacy.ability_vp9 = 0;
        legacy.ability_vp8 = 1;
        assert_eq!(
            runtime_software_fallback_codec(&HashMap::from([(1, legacy.clone())])),
            Some(CodecFormat::VP8)
        );

        legacy.ability_vp8 = 0;
        assert_eq!(
            runtime_software_fallback_codec(&HashMap::from([(1, legacy)])),
            None
        );
        assert_eq!(runtime_software_fallback_codec(&HashMap::new()), None);
    }

    #[test]
    fn explicit_format_keeps_other_formats_available() {
        let decodings = decodings(&[PreferCodec::VP9]);
        let usable = all_usable_codecs();
        let preference = preferred_explicit_codec(&decodings, usable).unwrap_or(PreferCodec::Auto);

        assert_eq!(
            codec_for_preference(preference, CodecFormat::AV1),
            CodecFormat::VP9
        );
        assert!(usable.av1);
        assert!(usable.h265);
        assert!(usable.h264);
    }

    #[test]
    fn codec_fallback_keeps_usable_hardware_codecs_advertised() {
        let _state_guard = CODEC_STATE_TEST_LOCK.lock().unwrap();
        *USABLE_ENCODING.lock().unwrap() = Some(SupportedEncoding {
            h264: true,
            h265: true,
            h264_hq: true,
            h265_hq: true,
            ..Default::default()
        });
        *ENCODE_CODEC_FORMAT.lock().unwrap() = CodecFormat::H265;

        Encoder::set_fallback_codec(CodecFormat::VP9);

        assert_eq!(Encoder::negotiated_codec(), CodecFormat::VP9);
        let usable = Encoder::usable_encoding().unwrap();
        assert!(usable.h264);
        assert!(usable.h265);
        assert!(usable.h264_hq);
        assert!(usable.h265_hq);
    }
}

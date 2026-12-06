use crate::{
    codec::{
        base_bitrate, codec_thread_num, enable_hwcodec_option, normalized_encoder_fps, EncoderApi,
        EncoderCfg, DEFAULT_ENCODER_FPS,
    },
    convert::*,
    CodecFormat, EncodeInput, ImageFormat, ImageRgb, Pixfmt, HW_STRIDE_ALIGN,
};
use hbb_common::{
    anyhow::{anyhow, bail, Context},
    bytes::Bytes,
    log,
    message_proto::{EncodedVideoFrame, EncodedVideoFrames, VideoFrame},
    serde_derive::{Deserialize, Serialize},
    serde_json, ResultType,
};
use hwcodec::{
    common::{
        DataFormat, HwcodecErrno,
        Quality::{self, *},
        RateControl::{self, *},
    },
    ffmpeg::{AVHWDeviceType, AVPixelFormat},
    ffmpeg_ram::{
        decode::{DecodeContext, DecodeFrame, Decoder},
        encode::{EncodeContext, EncodeFrame, Encoder},
        ffmpeg_linesize_offset_length, CodecInfo,
    },
};
#[cfg(not(target_os = "android"))]
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex, OnceLock,
};

const DEFAULT_PIXFMT: AVPixelFormat = AVPixelFormat::AV_PIX_FMT_NV12;
// This version gates the complete codec capability result, including encoder
// high-quality probe bits carried by CodecInfo.
const DECODER_PROBE_VERSION: u32 = 4;
pub const DEFAULT_FPS: i32 = DEFAULT_ENCODER_FPS as i32;
const DEFAULT_GOP: i32 = i32::MAX;
const DEFAULT_HW_QUALITY: Quality = Quality_Default;
pub const ERR_HEVC_POC: i32 = HwcodecErrno::HWCODEC_ERR_HEVC_COULD_NOT_FIND_POC as i32;
pub const ERR_NO_PACKET: i32 = HwcodecErrno::HWCODEC_ERR_NO_PACKET as i32;

crate::generate_call_macro!(call_yuv, false);

#[cfg(not(target_os = "android"))]
lazy_static::lazy_static! {
    static ref CONFIG_STATE: std::sync::Arc<std::sync::Mutex<HwCodecState>> = Default::default();
}

#[cfg(not(target_os = "android"))]
static CAPABILITY_GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(not(target_os = "android"))]
#[derive(Debug, Default)]
struct HwCodecState {
    config: Option<HwCodecConfig>,
    set_by_ipc: bool,
    local_verified: bool,
}

#[cfg(not(target_os = "android"))]
const LOCAL_PROBE_ATTEMPTS: usize = 3;
#[cfg(not(target_os = "android"))]
const LOCAL_PROBE_ATTEMPT_BACKOFF_SECONDS: [u64; 2] = [1, 3];
#[cfg(not(target_os = "android"))]
const LOCAL_PROBE_RETRY_BACKOFF_SECONDS: [u64; 3] = [15, 60, 300];

#[cfg(not(target_os = "android"))]
#[derive(Debug, Default)]
struct LocalProbeSchedule {
    in_flight: bool,
    generation: u64,
    pending_force: bool,
    failures: usize,
    retry_at: Option<std::time::Instant>,
}

#[cfg(not(target_os = "android"))]
impl LocalProbeSchedule {
    fn admit(&mut self, now: std::time::Instant, force: bool) -> Option<u64> {
        if self.in_flight {
            self.pending_force |= force;
            return None;
        }
        if !force && self.retry_at.is_some_and(|retry_at| now < retry_at) {
            return None;
        }
        self.in_flight = true;
        Some(self.generation)
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        if self.in_flight {
            self.pending_force = true;
        } else {
            self.pending_force = false;
            self.failures = 0;
            self.retry_at = None;
        }
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    fn finish(&mut self, generation: u64, now: std::time::Instant, success: bool) -> bool {
        self.in_flight = false;
        if generation == self.generation && success {
            self.failures = 0;
            self.retry_at = None;
        } else if generation == self.generation {
            self.failures = self.failures.saturating_add(1);
            let index = self
                .failures
                .saturating_sub(1)
                .min(LOCAL_PROBE_RETRY_BACKOFF_SECONDS.len() - 1);
            self.retry_at = Some(
                now + std::time::Duration::from_secs(LOCAL_PROBE_RETRY_BACKOFF_SECONDS[index]),
            );
        } else {
            // A reset invalidated this result. Do not apply its failure or
            // success to the new generation; the pending force rerun owns it.
            self.failures = 0;
            self.retry_at = None;
        }
        std::mem::take(&mut self.pending_force)
    }

    fn abort(&mut self, generation: u64, now: std::time::Instant) {
        if generation != self.generation {
            self.in_flight = false;
            self.pending_force = false;
            self.failures = 0;
            self.retry_at = None;
            return;
        }
        self.in_flight = false;
        self.pending_force = false;
        self.failures = self.failures.saturating_add(1);
        let index = self
            .failures
            .saturating_sub(1)
            .min(LOCAL_PROBE_RETRY_BACKOFF_SECONDS.len() - 1);
        self.retry_at =
            Some(now + std::time::Duration::from_secs(LOCAL_PROBE_RETRY_BACKOFF_SECONDS[index]));
    }
}

#[cfg(not(target_os = "android"))]
static LOCAL_PROBE_SCHEDULE: OnceLock<Mutex<LocalProbeSchedule>> = OnceLock::new();

#[cfg(not(target_os = "android"))]
fn local_probe_schedule() -> &'static Mutex<LocalProbeSchedule> {
    LOCAL_PROBE_SCHEDULE.get_or_init(|| Mutex::new(LocalProbeSchedule::default()))
}

#[cfg(not(target_os = "android"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProbeConfigDisposition {
    Accept,
    Retryable,
    Reject,
}

#[cfg(not(target_os = "android"))]
fn gpu_signature_is_suspect(windows: bool, signature: u64) -> bool {
    windows && (signature == 0 || signature == u64::MAX)
}

#[cfg(not(target_os = "android"))]
fn service_config_disposition(
    windows: bool,
    config_signature: u64,
    current_signature: u64,
    local_verified: bool,
    has_capabilities: bool,
) -> ProbeConfigDisposition {
    if local_verified || !has_capabilities {
        return ProbeConfigDisposition::Reject;
    }
    if gpu_signature_is_suspect(windows, config_signature)
        || gpu_signature_is_suspect(windows, current_signature)
    {
        return ProbeConfigDisposition::Reject;
    }
    if config_signature == current_signature {
        ProbeConfigDisposition::Accept
    } else {
        ProbeConfigDisposition::Reject
    }
}

#[cfg(not(target_os = "android"))]
fn local_config_disposition(
    windows: bool,
    config_signature: u64,
    current_signature: u64,
) -> ProbeConfigDisposition {
    if gpu_signature_is_suspect(windows, config_signature)
        || gpu_signature_is_suspect(windows, current_signature)
    {
        return ProbeConfigDisposition::Retryable;
    }
    if config_signature != current_signature {
        return ProbeConfigDisposition::Reject;
    }
    // A transient encoder/backend failure does not invalidate hardware that
    // was enumerated for the current GPU. Keep those capabilities in memory;
    // the transient bit still prevents persistence and schedules a retry.
    ProbeConfigDisposition::Accept
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HwEncoderProfile {
    Default,
    HighQuality,
}

impl Default for HwEncoderProfile {
    fn default() -> Self {
        Self::Default
    }
}

#[derive(Debug, Clone)]
pub struct HwRamEncoderConfig {
    pub name: String,
    pub mc_name: Option<String>,
    pub width: usize,
    pub height: usize,
    pub quality: f32,
    pub fps: u32,
    pub keyframe_interval: Option<usize>,
    pub profile: HwEncoderProfile,
}

pub struct HwRamEncoder {
    encoder: Encoder,
    pub format: DataFormat,
    pub pixfmt: AVPixelFormat,
    bitrate: u32, //kbs
    config: HwRamEncoderConfig,
    force_keyframe: bool,
}

impl EncoderApi for HwRamEncoder {
    fn new(cfg: EncoderCfg, _i444: bool) -> ResultType<Self>
    where
        Self: Sized,
    {
        match cfg {
            EncoderCfg::HWRAM(config) => {
                // Personal builds may link optional software encoders. Unknown
                // implementations still fail closed; FFmpeg validates presence.
                if !CodecInfo::is_supported_encoder_name(&config.name) {
                    bail!(
                        "software or unreviewed FFmpeg encoder is disabled by distribution policy: {}",
                        config.name
                    );
                }
                let rc = Self::rate_control(&config);
                let hw_quality = Self::encoder_quality(&config)?;
                let pixfmt = if CodecInfo::is_software_encoder_name(&config.name) {
                    AVPixelFormat::AV_PIX_FMT_YUV420P
                } else {
                    DEFAULT_PIXFMT
                };
                let mut bitrate =
                    Self::bitrate(&config.name, config.width, config.height, config.quality);
                bitrate = Self::check_bitrate_range(&config, bitrate);
                let gop = config.keyframe_interval.unwrap_or(DEFAULT_GOP as _) as i32;
                let ctx = EncodeContext {
                    name: config.name.clone(),
                    mc_name: config.mc_name.clone(),
                    width: config.width as _,
                    height: config.height as _,
                    pixfmt,
                    align: HW_STRIDE_ALIGN as _,
                    kbs: bitrate as i32,
                    fps: normalized_encoder_fps(config.fps) as i32,
                    gop,
                    quality: hw_quality,
                    rc,
                    q: -1,
                    thread_count: codec_thread_num(16) as _, // ffmpeg's thread_count is used for cpu
                };
                let format = match Encoder::format_from_name(config.name.clone()) {
                    Ok(format) => format,
                    Err(_) => {
                        return Err(anyhow!(format!(
                            "failed to get format from name:{}",
                            config.name
                        )))
                    }
                };
                match Encoder::new(ctx.clone()) {
                    Ok(encoder) => Ok(HwRamEncoder {
                        encoder,
                        format,
                        pixfmt: ctx.pixfmt,
                        bitrate,
                        config,
                        force_keyframe: false,
                    }),
                    Err(_) => Err(anyhow!(format!("Failed to create encoder"))),
                }
            }
            _ => Err(anyhow!("encoder type mismatch")),
        }
    }

    fn encode_to_message(&mut self, input: EncodeInput, ms: i64) -> ResultType<VideoFrame> {
        let mut vf = VideoFrame::new();
        let mut frames = Vec::new();
        let force_keyframe = self.force_keyframe;
        for frame in self
            .encode(input.yuv()?, ms, force_keyframe)
            .with_context(|| "Failed to encode")?
        {
            if force_keyframe && frame.key == 1 {
                self.force_keyframe = false;
            }
            frames.push(EncodedVideoFrame {
                data: Bytes::from(frame.data),
                pts: frame.pts,
                key: frame.key == 1,
                ..Default::default()
            });
        }
        if frames.len() > 0 {
            let frames = EncodedVideoFrames {
                frames: frames.into(),
                ..Default::default()
            };
            set_encoded_video_frames(self.format, &mut vf, frames)?;
            Ok(vf)
        } else {
            Err(anyhow!("no valid frame"))
        }
    }

    fn yuvfmt(&self) -> crate::EncodeYuvFormat {
        let pixfmt = if self.pixfmt == AVPixelFormat::AV_PIX_FMT_NV12 {
            Pixfmt::NV12
        } else {
            Pixfmt::I420
        };
        let stride = self
            .encoder
            .linesize
            .clone()
            .drain(..)
            .map(|i| i as usize)
            .collect();
        crate::EncodeYuvFormat {
            pixfmt,
            w: self.encoder.ctx.width as _,
            h: self.encoder.ctx.height as _,
            stride,
            u: self.encoder.offset[0] as _,
            v: if pixfmt == Pixfmt::NV12 {
                0
            } else {
                self.encoder.offset[1] as _
            },
        }
    }

    #[cfg(feature = "vram")]
    fn input_texture(&self) -> bool {
        false
    }

    fn set_quality(&mut self, ratio: f32) -> ResultType<()> {
        if self.is_software_encoder() {
            bail!("software FFmpeg encoders require recreation for bitrate changes");
        }
        let mut bitrate = Self::bitrate(
            &self.config.name,
            self.config.width,
            self.config.height,
            ratio,
        );
        if bitrate > 0 {
            bitrate = Self::check_bitrate_range(&self.config, bitrate);
            self.encoder.set_bitrate(bitrate as _).ok();
            self.bitrate = bitrate;
        }
        self.config.quality = ratio;
        Ok(())
    }

    fn request_keyframe(&mut self) -> bool {
        if !Self::supports_in_place_keyframe(&self.config.name) {
            return false;
        }
        self.force_keyframe = true;
        true
    }

    fn bitrate(&self) -> u32 {
        self.bitrate
    }

    fn support_changing_quality(&self) -> bool {
        !self.is_software_encoder() && ["vaapi"].iter().all(|&x| !self.config.name.contains(x))
    }

    fn latency_free(&self) -> bool {
        ["mediacodec", "videotoolbox"]
            .iter()
            .all(|&x| !self.config.name.contains(x))
    }

    fn is_hardware(&self) -> bool {
        !self.is_software_encoder()
    }
}

fn set_encoded_video_frames(
    format: DataFormat,
    vf: &mut VideoFrame,
    frames: EncodedVideoFrames,
) -> ResultType<()> {
    match format {
        DataFormat::H264 => vf.set_h264s(frames),
        DataFormat::H265 => vf.set_h265s(frames),
        DataFormat::AV1 => vf.set_av1s(frames),
        _ => bail!("unsupported format: {:?}", format),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbb_common::message_proto::video_frame;
    use std::sync::OnceLock;

    #[test]
    fn decoder_capability_requires_a_probed_result() {
        for format in [CodecFormat::H264, CodecFormat::H265, CodecFormat::AV1] {
            assert!(HwRamDecoder::select_probed(format.clone(), vec![], true).is_none());
            assert!(HwRamDecoder::select_probed(format, vec![], false).is_none());
        }
    }

    #[test]
    fn decoder_capability_respects_hardware_option_and_probed_software() {
        let hw = CodecInfo {
            name: "h264_cuvid".to_owned(),
            format: DataFormat::H264,
            hwdevice: AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            priority: 1,
            ..Default::default()
        };
        assert!(HwRamDecoder::select_probed(CodecFormat::H264, vec![hw.clone()], false).is_none());
        let soft = CodecInfo::soft().h264.unwrap();
        let candidates = vec![hw, soft];
        assert_eq!(
            HwRamDecoder::select_probed(CodecFormat::H264, candidates.clone(), true)
                .unwrap()
                .name,
            "h264_cuvid"
        );
        assert_eq!(
            HwRamDecoder::select_probed(CodecFormat::H264, candidates, false)
                .unwrap()
                .name,
            "h264"
        );
    }

    #[test]
    fn only_current_probe_results_can_replace_capabilities() {
        for json in ["", "null", "{}", "{broken", "{\"decoder_probe_version\":2}"] {
            assert!(HwCodecConfig::verified(json).is_err());
        }
        let current = HwCodecConfig {
            decoder_probe_version: DECODER_PROBE_VERSION,
            ram_decode: decoder_candidates(),
            ..Default::default()
        };
        let json = serde_json::to_string(&current).unwrap();
        let restored = HwCodecConfig::verified(&json).unwrap();
        assert!(!restored.needs_decoder_probe());
        assert_eq!(restored.ram_decode.len(), current.ram_decode.len());
        // A completed probe can legitimately find no supported decoders.
        let empty = HwCodecConfig {
            ram_decode: vec![],
            ..current
        };
        assert!(HwCodecConfig::verified(&serde_json::to_string(&empty).unwrap()).is_ok());
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn cache_readiness_does_not_depend_on_the_ipc_flag() {
        let cached = HwCodecConfig {
            decoder_probe_version: DECODER_PROBE_VERSION,
            ..Default::default()
        };
        assert!(HwCodecConfig::is_config_ready(Some(&cached)));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn local_probe_recovers_after_a_retryable_gpu_enumeration_result() {
        assert!(gpu_signature_is_suspect(true, 0));
        assert!(gpu_signature_is_suspect(true, u64::MAX));
        assert!(!gpu_signature_is_suspect(false, 0));
        assert!(!gpu_signature_is_suspect(false, u64::MAX));
        assert_eq!(
            local_config_disposition(true, 0, 0),
            ProbeConfigDisposition::Retryable
        );
        assert_eq!(
            local_config_disposition(true, 77, 77),
            ProbeConfigDisposition::Accept
        );
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn service_result_yields_to_local_verification_and_empty_context() {
        assert_eq!(
            service_config_disposition(true, 77, 77, true, true),
            ProbeConfigDisposition::Reject
        );
        assert_eq!(
            service_config_disposition(true, 77, 77, false, false),
            ProbeConfigDisposition::Reject
        );
        assert_eq!(
            service_config_disposition(true, 77, 77, false, true),
            ProbeConfigDisposition::Accept
        );
        assert_eq!(
            service_config_disposition(true, 0, 0, false, true),
            ProbeConfigDisposition::Reject
        );
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn local_probe_schedule_deduplicates_backoff_and_allows_recovery() {
        let start = std::time::Instant::now();
        let mut schedule = LocalProbeSchedule::default();
        let generation = schedule.admit(start, false).unwrap();
        assert!(schedule.admit(start, false).is_none());
        assert!(!schedule.finish(generation, start, false));
        assert!(schedule
            .admit(start + std::time::Duration::from_secs(14), false)
            .is_none());
        let generation = schedule
            .admit(start + std::time::Duration::from_secs(15), false)
            .unwrap();
        assert!(!schedule.finish(
            generation,
            start + std::time::Duration::from_secs(15),
            false
        ));
        assert!(schedule
            .admit(start + std::time::Duration::from_secs(74), false)
            .is_none());
        let generation = schedule
            .admit(start + std::time::Duration::from_secs(75), false)
            .unwrap();
        assert!(!schedule.finish(
            generation,
            start + std::time::Duration::from_secs(75),
            false
        ));
        assert!(schedule
            .admit(start + std::time::Duration::from_secs(374), false)
            .is_none());
        let generation = schedule
            .admit(start + std::time::Duration::from_secs(375), false)
            .unwrap();
        assert!(!schedule.finish(
            generation,
            start + std::time::Duration::from_secs(375),
            true
        ));
        assert!(schedule
            .admit(start + std::time::Duration::from_secs(375), false)
            .is_some());
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn local_probe_reset_invalidates_result_and_queues_one_force_retry() {
        let start = std::time::Instant::now();
        let mut schedule = LocalProbeSchedule::default();
        let generation = schedule.admit(start, false).unwrap();
        schedule.invalidate();
        assert!(!schedule.is_current(generation));
        assert!(schedule.admit(start, true).is_none());
        assert!(schedule.finish(generation, start, true));
        let retry_generation = schedule.admit(start, true).unwrap();
        assert_ne!(generation, retry_generation);
        assert!(!schedule.finish(retry_generation, start, true));
    }

    #[test]
    fn decoder_capability_rejects_legacy_cache_without_discarding_encoders() {
        let mut config = HwCodecConfig {
            ram_decode: vec![CodecInfo::soft().h264.unwrap()],
            ram_encode: vec![CodecInfo {
                name: "h264_nvenc".to_owned(),
                high_quality: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        config.discard_unverified_decoders();
        assert!(config.needs_decoder_probe());
        assert!(config.ram_decode.is_empty());
        assert_eq!(config.ram_encode.len(), 1);
        assert!(!config.ram_encode[0].high_quality);
        config.decoder_probe_version = DECODER_PROBE_VERSION;
        assert!(!config.needs_decoder_probe());
        config.ram_decode = vec![CodecInfo::soft().h264.unwrap()];
        config.discard_unverified_decoders();
        assert_eq!(config.ram_decode.len(), 1);
        config.decoder_probe_version = DECODER_PROBE_VERSION - 1;
        config.discard_unverified_decoders();
        assert!(config.ram_decode.is_empty());
        assert_eq!(config.ram_encode.len(), 1);
    }

    #[test]
    fn av1_decoder_selection_requires_a_probed_enabled_backend() {
        let av1 = CodecInfo {
            name: "av1".into(),
            format: DataFormat::AV1,
            hwdevice: AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
            ..Default::default()
        };
        assert!(HwRamDecoder::select_probed(CodecFormat::AV1, vec![], true).is_none());
        assert!(HwRamDecoder::select_probed(CodecFormat::AV1, vec![av1.clone()], false).is_none());
        assert_eq!(
            HwRamDecoder::select_probed(CodecFormat::AV1, vec![av1], true)
                .unwrap()
                .hwdevice,
            AVHWDeviceType::AV_HWDEVICE_TYPE_VIDEOTOOLBOX,
        );
    }

    fn decoder_candidates() -> Vec<CodecInfo> {
        vec![
            CodecInfo {
                name: "h264".into(),
                format: DataFormat::H264,
                hwdevice: AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA,
                priority: 0,
                ..Default::default()
            },
            CodecInfo {
                name: "h264_cuvid".into(),
                format: DataFormat::H264,
                hwdevice: AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                priority: 1,
                ..Default::default()
            },
            CodecInfo {
                name: "hevc_cuvid".into(),
                format: DataFormat::H265,
                hwdevice: AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
                priority: 1,
                ..Default::default()
            },
        ]
    }

    #[test]
    fn decoder_creation_tries_another_probed_backend_without_losing_capabilities() {
        let capabilities = decoder_candidates();
        let mut tried = Vec::new();
        let (_, chosen) =
            HwRamDecoder::create_probed(CodecFormat::H264, capabilities.clone(), true, 0, |info| {
                tried.push(info.name.clone());
                if info.hwdevice == AVHWDeviceType::AV_HWDEVICE_TYPE_D3D11VA {
                    bail!("injected transient device failure");
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(tried, ["h264", "h264_cuvid"]);
        assert_eq!(chosen.name, "h264_cuvid");
        assert_eq!(capabilities, decoder_candidates());
        assert!(HwRamDecoder::select_probed(CodecFormat::H265, capabilities, true).is_some());
    }

    #[test]
    fn decoder_creation_failure_does_not_remove_another_format_or_display() {
        let capabilities = decoder_candidates();
        let failed = HwRamDecoder::create_probed::<()>(
            CodecFormat::H264,
            capabilities.clone(),
            true,
            0,
            |_| bail!("injected allocation failure"),
        );
        assert!(failed.is_err());
        for format in [CodecFormat::H264, CodecFormat::H265] {
            let healthy =
                HwRamDecoder::create_probed(format, capabilities.clone(), true, 0, |_| Ok(()));
            assert!(
                healthy.is_ok(),
                "the other display must retain {:?}",
                format
            );
        }
        assert_eq!(capabilities, decoder_candidates());
    }

    #[test]
    fn decoder_recovery_rotates_validated_backends_and_wraps() {
        for (fallback, expected) in [(0, "h264"), (1, "h264_cuvid"), (2, "h264")] {
            let (_, chosen) = HwRamDecoder::create_probed(
                CodecFormat::H264,
                decoder_candidates(),
                true,
                fallback,
                |_| Ok(()),
            )
            .unwrap();
            assert_eq!(chosen.name, expected);
        }
    }

    #[test]
    fn decoder_creation_respects_hardware_preference_and_probed_software() {
        let candidates = decoder_candidates();
        assert!(HwRamDecoder::create_probed::<()>(
            CodecFormat::H264,
            candidates.clone(),
            false,
            0,
            |_| { panic!("hardware creation must not be attempted when disabled") }
        )
        .is_err());
        let mut with_software = candidates;
        with_software.push(CodecInfo::soft().h264.unwrap());
        let (_, chosen) = HwRamDecoder::create_probed(
            CodecFormat::H264,
            with_software,
            false,
            usize::MAX,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(chosen.hwdevice, AVHWDeviceType::AV_HWDEVICE_TYPE_NONE);
    }

    #[test]
    fn set_encoded_video_frames_routes_av1_to_av1_union() {
        let mut vf = VideoFrame::new();

        set_encoded_video_frames(DataFormat::AV1, &mut vf, EncodedVideoFrames::default())
            .expect("AV1 HWRAM packets should be supported");

        assert!(matches!(vf.union, Some(video_frame::Union::Av1s(_))));
    }

    fn encoder_config(name: &str, profile: HwEncoderProfile) -> HwRamEncoderConfig {
        HwRamEncoderConfig {
            name: name.to_owned(),
            mc_name: None,
            width: 1920,
            height: 1080,
            quality: 1.0,
            fps: DEFAULT_ENCODER_FPS,
            keyframe_interval: None,
            profile,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a VA-API AMD VCN 4 encoder that pads 1080p AV1"]
    fn av1_vaapi_rejects_padded_1080p_output() {
        let config = encoder_config("av1_vaapi", HwEncoderProfile::Default);
        let error = HwRamEncoder::verify_av1_dimensions(&config).unwrap_err();
        assert!(error.to_string().contains("1920x1082"), "{error}");
    }

    #[test]
    fn encoder_backend_preference_ranks_candidates_without_disabling_either_kind() {
        for (format, data_format, hw_name, sw_name) in [
            (CodecFormat::H264, DataFormat::H264, "h264_nvenc", "libx264"),
            (CodecFormat::H265, DataFormat::H265, "hevc_nvenc", "libx265"),
        ] {
            let hw = CodecInfo {
                name: hw_name.into(),
                format: data_format,
                priority: 1,
                ..Default::default()
            };
            let sw = CodecInfo {
                name: sw_name.into(),
                format: data_format,
                priority: 0,
                ..Default::default()
            };
            for prefer_hardware in [true, false] {
                let selected = HwRamEncoder::select_preferred(
                    vec![sw.clone(), hw.clone()],
                    format,
                    prefer_hardware,
                )
                .unwrap();
                assert_eq!(
                    selected.name,
                    if prefer_hardware { hw_name } else { sw_name }
                );
                for only in [&hw, &sw] {
                    assert_eq!(
                        HwRamEncoder::select_preferred(vec![only.clone()], format, prefer_hardware)
                            .unwrap()
                            .name,
                        only.name,
                    );
                }
                assert!(HwRamEncoder::select_preferred(
                    vec![sw.clone(), hw.clone()],
                    CodecFormat::AV1,
                    prefer_hardware,
                )
                .is_none());
            }
        }
    }

    #[test]
    fn decoder_hardware_preference_takes_priority_over_software_probe_rank() {
        let hw = decoder_candidates()[1].clone();
        let mut sw = CodecInfo::soft().h264.unwrap();
        sw.priority = 0;
        let (_, chosen) =
            HwRamDecoder::create_probed(CodecFormat::H264, vec![sw, hw.clone()], true, 0, |_| {
                Ok(())
            })
            .unwrap();
        assert_eq!(chosen, hw);
    }

    #[test]
    fn decoder_software_first_can_fall_back_to_a_hardware_only_build() {
        let candidates = decoder_candidates();
        let selected = super::super::codec::decoder_backend_order(false, 0)
            .iter()
            .copied()
            .find_map(|hardware| {
                HwRamDecoder::create_probed(
                    CodecFormat::H264,
                    candidates.clone(),
                    hardware,
                    0,
                    |_| Ok(()),
                )
                .ok()
            })
            .unwrap();
        assert_ne!(selected.1.hwdevice, AVHWDeviceType::AV_HWDEVICE_TYPE_NONE);
        assert_eq!(candidates, decoder_candidates());
    }

    #[test]
    fn default_profile_preserves_encoder_defaults() {
        let config = encoder_config("h264_nvenc", HwEncoderProfile::Default);
        assert_eq!(
            HwRamEncoder::encoder_quality(&config).expect("default quality"),
            Quality_Default
        );
    }

    #[test]
    fn high_quality_profile_is_supported_for_nvenc_and_videotoolbox_h26x() {
        for name in [
            "h264_nvenc",
            "hevc_nvenc",
            "h264_videotoolbox",
            "hevc_videotoolbox",
        ] {
            let config = encoder_config(name, HwEncoderProfile::HighQuality);
            assert_eq!(
                HwRamEncoder::encoder_quality(&config).expect("supported high quality"),
                Quality_High
            );
        }

        for name in ["h264_amf", "hevc_qsv", "av1_nvenc", "av1_videotoolbox"] {
            let config = encoder_config(name, HwEncoderProfile::HighQuality);
            assert!(HwRamEncoder::encoder_quality(&config).is_err());
        }
    }

    #[test]
    fn unknown_encoders_are_rejected_before_ffi() {
        for name in ["libopenh264", "h264", "libx264_fake"] {
            let result = HwRamEncoder::new(
                EncoderCfg::HWRAM(encoder_config(name, HwEncoderProfile::Default)),
                false,
            );
            let Err(error) = result else {
                panic!("{name} unexpectedly passed the encoder allowlist");
            };
            assert!(
                error.to_string().contains("distribution policy"),
                "{name}: {error}"
            );
        }
    }

    #[test]
    fn high_quality_selection_uses_matching_nvenc_encoder() {
        let encoder = HwRamEncoder::select_high_quality_encoder(
            vec![
                CodecInfo {
                    name: "h264_qsv".to_owned(),
                    format: DataFormat::H264,
                    priority: 0,
                    ..Default::default()
                },
                CodecInfo {
                    name: "h264_nvenc".to_owned(),
                    format: DataFormat::H264,
                    priority: 1,
                    high_quality: true,
                    ..Default::default()
                },
                CodecInfo {
                    name: "hevc_nvenc".to_owned(),
                    format: DataFormat::H265,
                    priority: 0,
                    ..Default::default()
                },
            ],
            CodecFormat::H264,
        )
        .expect("H264 NVENC should be selected");

        assert_eq!(encoder.name, "h264_nvenc");
    }

    #[test]
    fn high_quality_selection_uses_matching_videotoolbox_encoder() {
        let encoder = HwRamEncoder::select_high_quality_encoder(
            vec![
                CodecInfo {
                    name: "h264_videotoolbox".to_owned(),
                    format: DataFormat::H264,
                    priority: 0,
                    ..Default::default()
                },
                CodecInfo {
                    name: "hevc_videotoolbox".to_owned(),
                    format: DataFormat::H265,
                    priority: 0,
                    high_quality: true,
                    ..Default::default()
                },
            ],
            CodecFormat::H265,
        )
        .expect("HEVC VideoToolbox should be selected");

        assert_eq!(encoder.name, "hevc_videotoolbox");
    }

    #[test]
    fn high_quality_selection_rejects_name_only_capability() {
        let encoder = CodecInfo {
            name: "h264_nvenc".to_owned(),
            format: DataFormat::H264,
            ..Default::default()
        };

        assert!(!encoder.high_quality);
        assert!(
            HwRamEncoder::select_high_quality_encoder(vec![encoder], CodecFormat::H264,).is_none()
        );
    }

    #[test]
    fn legacy_cache_defaults_hq_to_false_and_requires_reprobe() {
        let mut legacy_codec = serde_json::to_value(CodecInfo {
            name: "h264_nvenc".to_owned(),
            format: DataFormat::H264,
            ..Default::default()
        })
        .expect("codec capability should serialize");
        legacy_codec
            .as_object_mut()
            .expect("codec capability should be an object")
            .remove("high_quality");
        let legacy_codec: CodecInfo =
            serde_json::from_value(legacy_codec).expect("legacy codec should deserialize");
        assert!(!legacy_codec.high_quality);

        let legacy = HwCodecConfig {
            decoder_probe_version: DECODER_PROBE_VERSION - 1,
            ram_encode: vec![legacy_codec.clone()],
            ..Default::default()
        };
        assert!(legacy.needs_probe());
        assert!(HwCodecConfig::verified(
            &serde_json::to_string(&legacy).expect("legacy config should serialize")
        )
        .is_err());
        assert!(
            HwRamEncoder::select_high_quality_encoder(vec![legacy_codec], CodecFormat::H264,)
                .is_none()
        );
    }

    fn probed_hwcodec_config() -> &'static HwCodecConfig {
        static CONFIG: OnceLock<HwCodecConfig> = OnceLock::new();
        CONFIG.get_or_init(|| {
            let json = check_available_hwcodec();
            serde_json::from_str(&json).expect("hardware codec probe must return valid JSON")
        })
    }

    fn fill_nv12_frame(
        frame: &mut [u8],
        linesize: &[i32],
        offset: &[i32],
        width: usize,
        height: usize,
        frame_index: usize,
    ) {
        let y_stride = linesize[0] as usize;
        for y in 0..height {
            let row = &mut frame[y * y_stride..y * y_stride + width];
            for (x, pixel) in row.iter_mut().enumerate() {
                *pixel = 16 + ((x + y + frame_index * 7) % 220) as u8;
            }
        }

        let uv_stride = linesize[1] as usize;
        let uv_offset = offset[0] as usize;
        for y in 0..height / 2 {
            let row = &mut frame[uv_offset + y * uv_stride..uv_offset + y * uv_stride + width];
            for x in (0..width).step_by(2) {
                row[x] = 96 + ((frame_index + y) % 48) as u8;
                row[x + 1] = 112 + ((frame_index * 3 + x / 2) % 32) as u8;
            }
        }
    }

    fn run_nvenc_high_quality_encode_decode_smoke(format: CodecFormat) -> bool {
        const WIDTH: usize = 640;
        const HEIGHT: usize = 360;
        const FRAME_COUNT: usize = 12;

        let Some(info) = HwRamEncoder::select_high_quality_encoder(
            probed_hwcodec_config().ram_encode.clone(),
            format,
        ) else {
            eprintln!(
                "SKIPPED: no {:?} NVENC encoder was confirmed by the probe",
                format
            );
            return false;
        };

        let config = HwRamEncoderConfig {
            name: info.name.clone(),
            mc_name: info.mc_name.clone(),
            width: WIDTH,
            height: HEIGHT,
            quality: 1.0,
            fps: DEFAULT_ENCODER_FPS,
            keyframe_interval: Some(30),
            profile: HwEncoderProfile::HighQuality,
        };
        let mut encoder = HwRamEncoder::new(EncoderCfg::HWRAM(config), false)
            .unwrap_or_else(|err| panic!("failed to open {} with NVENC p5: {err}", info.name));
        assert_eq!(encoder.format, info.format);

        let (linesize, offset, length) =
            ffmpeg_linesize_offset_length(DEFAULT_PIXFMT, WIDTH, HEIGHT, HW_STRIDE_ALIGN)
                .expect("failed to calculate aligned NV12 layout");
        let mut yuv = vec![0; length as usize];
        let mut packets = Vec::with_capacity(FRAME_COUNT);
        let mut saw_keyframe = false;

        for frame_index in 0..FRAME_COUNT {
            fill_nv12_frame(&mut yuv, &linesize, &offset, WIDTH, HEIGHT, frame_index);
            let frames = encoder
                .encode(
                    &yuv,
                    (frame_index * 1_000 / DEFAULT_FPS as usize) as i64,
                    false,
                )
                .unwrap_or_else(|err| {
                    panic!(
                        "{} did not produce low-delay output for frame {frame_index}: {err}",
                        info.name
                    )
                });
            for frame in frames {
                saw_keyframe |= frame.key == 1;
                packets.push(frame.data);
            }
        }

        assert!(!packets.is_empty(), "{} produced no packets", info.name);
        assert!(saw_keyframe, "{} produced no keyframe", info.name);

        let decoder_name = match format {
            CodecFormat::H264 => "h264",
            CodecFormat::H265 => "hevc",
            _ => unreachable!("HQ smoke test only supports H264 and H265"),
        };
        let mut decoder = Decoder::new(DecodeContext {
            name: decoder_name.to_owned(),
            device_type: hwcodec::ffmpeg::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE,
            thread_count: 4,
        })
        .unwrap_or_else(|_| panic!("failed to open software {} decoder", decoder_name));
        let mut decoded_frames = 0;
        for packet in packets {
            let frames = decoder.decode(&packet).unwrap_or_else(|err| {
                panic!(
                    "software {} decoder rejected NVENC output: {}",
                    decoder_name, err
                )
            });
            for frame in frames {
                assert_eq!(frame.width, WIDTH as i32);
                assert_eq!(frame.height, HEIGHT as i32);
                decoded_frames += 1;
            }
        }
        assert_eq!(
            decoded_frames, FRAME_COUNT,
            "software decoder did not reproduce every encoded frame"
        );
        eprintln!(
            "PASSED: {} NVENC p5 produced and decoded {decoded_frames} frames",
            info.name
        );
        true
    }

    #[test]
    #[ignore = "requires a locally available NVIDIA NVENC H264 encoder"]
    fn nvenc_high_quality_h264_encode_decode_smoke() {
        run_nvenc_high_quality_encode_decode_smoke(CodecFormat::H264);
    }

    #[test]
    #[ignore = "requires a locally available NVIDIA NVENC HEVC encoder"]
    fn nvenc_high_quality_h265_encode_decode_smoke() {
        run_nvenc_high_quality_encode_decode_smoke(CodecFormat::H265);
    }

    #[test]
    #[ignore = "requires NVIDIA NVENC and intentionally churns HEVC encoder sessions"]
    #[cfg(any(windows, target_os = "linux"))]
    fn nvenc_hevc_delivery_recovery_recreate_stress() {
        const WIDTH: usize = 2560;
        const HEIGHT: usize = 1440;
        const DEFAULT_RECREATIONS: usize = 64;
        const DEFAULT_FRAMES_PER_GENERATION: usize = 4;

        let Some(info) = HwRamEncoder::select_high_quality_encoder(
            probed_hwcodec_config().ram_encode.clone(),
            CodecFormat::H265,
        ) else {
            eprintln!("SKIPPED: no HEVC NVENC encoder was confirmed by the probe");
            return;
        };
        let recreations = std::env::var("RUSTADMIN_NVENC_RECREATE_ITERATIONS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_RECREATIONS)
            .clamp(1, 1_000);
        let frames_per_generation = std::env::var("RUSTADMIN_NVENC_FRAMES_PER_GENERATION")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(DEFAULT_FRAMES_PER_GENERATION)
            .clamp(1, 60);
        let mut config = HwRamEncoderConfig {
            name: info.name.clone(),
            mc_name: info.mc_name.clone(),
            width: WIDTH,
            height: HEIGHT,
            quality: 0.25,
            fps: DEFAULT_ENCODER_FPS,
            keyframe_interval: None,
            profile: HwEncoderProfile::Default,
        };
        let mut encoder = HwRamEncoder::new(EncoderCfg::HWRAM(config.clone()), false)
            .unwrap_or_else(|err| panic!("failed to open initial {} encoder: {err}", info.name));
        let mut bgra = vec![0; WIDTH * HEIGHT * 4];
        let mut yuv = Vec::new();
        let mut mid_data = Vec::new();

        for generation in 0..=recreations {
            if generation > 0 {
                if generation == 1 {
                    encoder
                        .set_quality(0.67)
                        .expect("failed to apply the production QoS bitrate increase");
                }
                config.quality = 0.67;
                let replacement = HwRamEncoder::new(EncoderCfg::HWRAM(config.clone()), false)
                    .unwrap_or_else(|err| {
                        panic!(
                            "failed to recreate {} encoder at generation {generation}: {err}",
                            info.name
                        )
                    });
                encoder = replacement;
            }

            for frame_in_generation in 0..frames_per_generation {
                let frame_index = generation * frames_per_generation + frame_in_generation;
                let pixel_offset = (frame_index * 4) % bgra.len();
                bgra[pixel_offset] = frame_index as u8;
                bgra[pixel_offset + 1] = frame_index.wrapping_mul(3) as u8;
                bgra[pixel_offset + 2] = frame_index.wrapping_mul(7) as u8;
                bgra[pixel_offset + 3] = u8::MAX;
                let frame = crate::Frame::PixelBuffer(crate::PixelBuffer::new(
                    &bgra,
                    Pixfmt::BGRA,
                    WIDTH,
                    HEIGHT,
                ));
                let input = frame
                    .to(encoder.yuvfmt(), &mut yuv, &mut mid_data)
                    .expect("failed to convert the captured BGRA frame to encoder NV12");
                let frames = encoder
                    .encode(
                        input.yuv().expect("converted frame was not CPU YUV"),
                        (frame_index * 1_000 / DEFAULT_FPS as usize) as i64,
                        false,
                    )
                    .unwrap_or_else(|err| {
                        panic!(
                            "{} failed after delivery-recovery recreation {generation}, frame {frame_in_generation}: {err}",
                            info.name
                        )
                    });
                assert_eq!(
                    frames.len(),
                    1,
                    "{} recreation {generation}, frame {frame_in_generation} did not produce one low-delay frame",
                    info.name
                );
                if frame_in_generation == 0 {
                    assert_eq!(
                        frames[0].key, 1,
                        "{} recreation {generation} did not start with a keyframe",
                        info.name
                    );
                }
            }
            if generation % 8 == 0 || generation == recreations {
                eprintln!(
                    "{} delivery-recovery recreation {generation}/{recreations} passed",
                    info.name
                );
            }
        }
    }

    #[cfg(target_os = "macos")]
    struct VideoToolboxProfileResult {
        encoded_fps: f64,
        encoded_bytes: usize,
        luma_psnr: f64,
    }

    #[cfg(target_os = "macos")]
    fn videotoolbox_encoder(format: CodecFormat) -> Option<CodecInfo> {
        let data_format = match format {
            CodecFormat::H264 => DataFormat::H264,
            CodecFormat::H265 => DataFormat::H265,
            _ => return None,
        };
        probed_hwcodec_config()
            .ram_encode
            .iter()
            .find(|encoder| encoder.format == data_format && encoder.name.contains("videotoolbox"))
            .cloned()
    }

    #[cfg(target_os = "macos")]
    fn decoded_luma_error(
        frame: &DecodeFrame,
        frame_index: usize,
        width: usize,
        height: usize,
    ) -> (f64, usize) {
        let stride = frame.linesize[0] as usize;
        let luma = &frame.data[0];
        let mut squared_error = 0.0;
        for y in 0..height {
            let row = &luma[y * stride..y * stride + width];
            for (x, pixel) in row.iter().enumerate() {
                let expected = 16 + ((x + y + frame_index * 7) % 220) as i32;
                let error = *pixel as i32 - expected;
                squared_error += (error * error) as f64;
            }
        }
        (squared_error, width * height)
    }

    #[cfg(target_os = "macos")]
    fn run_videotoolbox_profile(
        info: &CodecInfo,
        format: CodecFormat,
        quality: Quality,
        profile_name: &str,
    ) -> VideoToolboxProfileResult {
        const WIDTH: usize = 1280;
        const HEIGHT: usize = 720;
        const FRAME_COUNT: usize = 30;
        const BITRATE_KBPS: i32 = 4_000;

        let ctx = EncodeContext {
            name: info.name.clone(),
            mc_name: info.mc_name.clone(),
            width: WIDTH as i32,
            height: HEIGHT as i32,
            pixfmt: DEFAULT_PIXFMT,
            align: HW_STRIDE_ALIGN as i32,
            kbs: BITRATE_KBPS,
            fps: DEFAULT_FPS,
            gop: 30,
            quality,
            rc: RC_CBR,
            q: -1,
            thread_count: 4,
        };
        let mut encoder = Encoder::new(ctx).unwrap_or_else(|_| {
            panic!(
                "failed to open {} VideoToolbox {} profile",
                info.name, profile_name
            )
        });
        let (linesize, offset, length) =
            ffmpeg_linesize_offset_length(DEFAULT_PIXFMT, WIDTH, HEIGHT, HW_STRIDE_ALIGN)
                .expect("failed to calculate aligned NV12 layout");
        let mut yuv = vec![0; length as usize];
        let mut packets = Vec::with_capacity(FRAME_COUNT);
        let mut first_packet_frame = None;
        let mut saw_keyframe = false;
        let mut encode_time = std::time::Duration::ZERO;

        for frame_index in 0..FRAME_COUNT {
            fill_nv12_frame(&mut yuv, &linesize, &offset, WIDTH, HEIGHT, frame_index);
            let started = std::time::Instant::now();
            let encoded = encoder.encode(
                &yuv,
                (frame_index * 1_000 / DEFAULT_FPS as usize) as i64,
                false,
            );
            encode_time += started.elapsed();
            match encoded {
                Ok(frames) => {
                    if !frames.is_empty() && first_packet_frame.is_none() {
                        first_packet_frame = Some(frame_index);
                    }
                    for frame in frames {
                        saw_keyframe |= frame.key == 1;
                        packets.push(frame.data.clone());
                    }
                }
                Err(ERR_NO_PACKET) => {}
                Err(err) => panic!(
                    "{} VideoToolbox {} encode failed on frame {}: {}",
                    info.name, profile_name, frame_index, err
                ),
            }
        }

        assert_eq!(
            first_packet_frame,
            Some(0),
            "{} VideoToolbox {} added frame buffering",
            info.name,
            profile_name
        );
        assert!(
            saw_keyframe,
            "{} VideoToolbox {} produced no keyframe",
            info.name, profile_name
        );
        let encoded_bytes = packets.iter().map(Vec::len).sum();

        let decoder_name = match format {
            CodecFormat::H264 => "h264",
            CodecFormat::H265 => "hevc",
            _ => unreachable!("VideoToolbox HQ smoke test only supports H264 and H265"),
        };
        let mut decoder = Decoder::new(DecodeContext {
            name: decoder_name.to_owned(),
            device_type: hwcodec::ffmpeg::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE,
            thread_count: 4,
        })
        .unwrap_or_else(|_| panic!("failed to open software {} decoder", decoder_name));
        let mut decoded_frames = 0;
        let mut squared_error = 0.0;
        let mut sample_count = 0;
        for packet in packets {
            let frames = decoder.decode(&packet).unwrap_or_else(|err| {
                panic!(
                    "software {} decoder rejected {} VideoToolbox output: {}",
                    decoder_name, profile_name, err
                )
            });
            for frame in frames {
                assert_eq!(frame.width, WIDTH as i32);
                assert_eq!(frame.height, HEIGHT as i32);
                let (frame_error, frame_samples) =
                    decoded_luma_error(frame, decoded_frames, WIDTH, HEIGHT);
                squared_error += frame_error;
                sample_count += frame_samples;
                decoded_frames += 1;
            }
        }
        assert_eq!(
            decoded_frames, FRAME_COUNT,
            "{} VideoToolbox {} did not reproduce every encoded frame",
            info.name, profile_name
        );

        let encoded_fps = FRAME_COUNT as f64 / encode_time.as_secs_f64();
        assert!(
            encoded_fps >= DEFAULT_FPS as f64,
            "{} VideoToolbox {} encoded only {:.1} FPS",
            info.name,
            profile_name,
            encoded_fps
        );
        let mean_squared_error = squared_error / sample_count as f64;
        let luma_psnr = if mean_squared_error == 0.0 {
            f64::INFINITY
        } else {
            10.0 * (255.0 * 255.0 / mean_squared_error).log10()
        };

        VideoToolboxProfileResult {
            encoded_fps,
            encoded_bytes,
            luma_psnr,
        }
    }

    #[cfg(target_os = "macos")]
    fn compare_videotoolbox_profiles(format: CodecFormat) {
        let Some(info) = videotoolbox_encoder(format) else {
            eprintln!(
                "SKIPPED: no {:?} VideoToolbox encoder was confirmed by the probe",
                format
            );
            return;
        };
        let baseline = run_videotoolbox_profile(&info, format, Quality_Default, "baseline");
        let high_quality = run_videotoolbox_profile(&info, format, Quality_High, "high-quality");

        eprintln!(
            "RESULT: {} baseline fps={:.1} bytes={} y_psnr={:.3}dB",
            info.name, baseline.encoded_fps, baseline.encoded_bytes, baseline.luma_psnr
        );
        eprintln!(
            "RESULT: {} high-quality fps={:.1} bytes={} y_psnr={:.3}dB",
            info.name, high_quality.encoded_fps, high_quality.encoded_bytes, high_quality.luma_psnr
        );
        assert!(
            high_quality.luma_psnr + 0.25 >= baseline.luma_psnr,
            "{} VideoToolbox high-quality profile reduced luma PSNR by more than 0.25dB",
            info.name
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a locally available VideoToolbox H264 encoder"]
    fn videotoolbox_high_quality_h264_profile_smoke() {
        compare_videotoolbox_profiles(CodecFormat::H264);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a locally available VideoToolbox HEVC encoder"]
    fn videotoolbox_high_quality_h265_profile_smoke() {
        compare_videotoolbox_profiles(CodecFormat::H265);
    }

    #[test]
    fn in_place_keyframes_are_limited_to_reviewed_ffmpeg_hardware_backends() {
        for name in ["h264_nvenc", "hevc_nvenc", "h264_amf", "hevc_qsv"] {
            assert!(HwRamEncoder::supports_in_place_keyframe(name), "{name}");
        }
        for name in [
            "h264_mediacodec",
            "hevc_vaapi",
            "h264_videotoolbox",
            "h264_mf",
        ] {
            assert!(!HwRamEncoder::supports_in_place_keyframe(name), "{name}");
        }
    }
}

impl HwRamEncoder {
    pub fn verify_av1_dimensions(config: &HwRamEncoderConfig) -> ResultType<()> {
        // Older AMD VCN encoders can write aligned dimensions into the AV1
        // sequence header. Probe the actual encoder at potentially padded sizes.
        if config.name != "av1_vaapi" || (config.width % 64 == 0 && config.height % 16 == 0) {
            return Ok(());
        }
        let mut probe = Self::new(EncoderCfg::HWRAM(config.clone()), false)?;
        let length = probe.encoder.length;
        if length <= 0 {
            bail!("{} returned an invalid input layout", config.name);
        }
        let yuv = vec![128; length as usize];
        let fps = i64::from(normalized_encoder_fps(config.fps));
        for frame in 0..4 {
            let packets = match probe.encoder.encode(&yuv, frame * 1000 / fps, false) {
                Ok(packets) => packets,
                Err(ERR_NO_PACKET) => continue,
                Err(error) => bail!("{} size probe failed: {error}", config.name),
            };
            if let Some(keyframe) = packets.iter().find(|packet| packet.key == 1) {
                let (width, height) = crate::aom::AomDecoder::stream_dimensions(&keyframe.data)?;
                if (width, height) != (config.width, config.height) {
                    bail!(
                        "{} encoded {}x{} as {width}x{height}",
                        config.name,
                        config.width,
                        config.height,
                    );
                }
                return Ok(());
            }
        }
        bail!("{} returned no keyframe for the size probe", config.name)
    }

    fn supports_in_place_keyframe(name: &str) -> bool {
        ["nvenc", "_amf", "_qsv"]
            .iter()
            .any(|backend| name.contains(backend))
    }

    fn is_software_encoder(&self) -> bool {
        CodecInfo::is_software_encoder_name(&self.config.name)
    }

    pub fn supports_high_quality_profile(name: &str) -> bool {
        CodecInfo::supports_high_quality_profile(name)
    }

    fn encoder_quality(config: &HwRamEncoderConfig) -> ResultType<Quality> {
        match config.profile {
            HwEncoderProfile::Default => Ok(DEFAULT_HW_QUALITY),
            HwEncoderProfile::HighQuality if Self::supports_high_quality_profile(&config.name) => {
                Ok(Quality_High)
            }
            HwEncoderProfile::HighQuality => {
                bail!("high-quality profile is unsupported for {}", config.name)
            }
        }
    }

    pub fn try_get(format: CodecFormat) -> Option<CodecInfo> {
        let mut info = None;
        let best = CodecInfo::prioritized(HwCodecConfig::get().ram_encode);
        match format {
            CodecFormat::H264 => {
                if let Some(v) = best.h264 {
                    info = Some(v);
                }
            }
            CodecFormat::H265 => {
                if let Some(v) = best.h265 {
                    info = Some(v);
                }
            }
            CodecFormat::AV1 => {
                if let Some(v) = best.av1 {
                    info = Some(v);
                }
            }
            _ => {}
        }
        info
    }

    pub fn try_get_hardware(format: CodecFormat) -> Option<CodecInfo> {
        let encoders = HwCodecConfig::get()
            .ram_encode
            .into_iter()
            .filter(|encoder| !encoder.is_software_encoder())
            .collect();
        let best = CodecInfo::prioritized(encoders);
        match format {
            CodecFormat::H264 => best.h264,
            CodecFormat::H265 => best.h265,
            CodecFormat::AV1 => best.av1,
            _ => None,
        }
    }

    pub fn try_get_software(format: CodecFormat) -> Option<CodecInfo> {
        let encoders = HwCodecConfig::get()
            .ram_encode
            .into_iter()
            .filter(|encoder| encoder.is_software_encoder())
            .collect();
        let best = CodecInfo::prioritized(encoders);
        match format {
            CodecFormat::H264 => best.h264,
            CodecFormat::H265 => best.h265,
            CodecFormat::AV1 => best.av1,
            _ => None,
        }
    }

    pub fn preferred(format: CodecFormat) -> Option<CodecInfo> {
        Self::select_preferred(
            HwCodecConfig::get().ram_encode,
            format,
            crate::codec::encoder_prefers_hardware(format),
        )
    }

    fn select_preferred(
        encoders: Vec<CodecInfo>,
        format: CodecFormat,
        prefer_hardware: bool,
    ) -> Option<CodecInfo> {
        encoders
            .into_iter()
            .filter(|encoder| {
                matches!(
                    (format, encoder.format),
                    (CodecFormat::H264, DataFormat::H264)
                        | (CodecFormat::H265, DataFormat::H265)
                        | (CodecFormat::AV1, DataFormat::AV1)
                )
            })
            .min_by_key(|encoder| {
                (
                    encoder.is_hardware_encoder() != prefer_hardware,
                    encoder.priority,
                )
            })
    }

    pub fn try_get_high_quality(format: CodecFormat) -> Option<CodecInfo> {
        Self::select_high_quality_encoder(HwCodecConfig::get().ram_encode, format)
    }

    fn select_high_quality_encoder(
        encoders: Vec<CodecInfo>,
        format: CodecFormat,
    ) -> Option<CodecInfo> {
        let data_format = match format {
            CodecFormat::H264 => DataFormat::H264,
            CodecFormat::H265 => DataFormat::H265,
            _ => return None,
        };
        encoders
            .into_iter()
            .filter(|encoder| {
                encoder.format == data_format
                    && encoder.high_quality
                    && Self::supports_high_quality_profile(&encoder.name)
            })
            .min_by_key(|encoder| encoder.priority)
    }

    pub fn encode(
        &mut self,
        yuv: &[u8],
        ms: i64,
        force_keyframe: bool,
    ) -> ResultType<Vec<EncodeFrame>> {
        match self.encoder.encode(yuv, ms, force_keyframe) {
            Ok(v) => {
                let mut data = Vec::<EncodeFrame>::new();
                data.append(v);
                Ok(data)
            }
            Err(ERR_NO_PACKET) => Err(anyhow!("no valid frame")),
            Err(err) => Err(anyhow!("hw encoder failed: {err}")),
        }
    }

    fn rate_control(_config: &HwRamEncoderConfig) -> RateControl {
        #[cfg(target_os = "android")]
        if _config.name.contains("mediacodec") {
            return RC_VBR;
        }
        RC_CBR
    }

    pub fn bitrate(name: &str, width: usize, height: usize, ratio: f32) -> u32 {
        Self::calc_bitrate(
            width,
            height,
            ratio,
            name.contains("h264") || name.contains("x264"),
        )
    }

    pub fn calc_bitrate(width: usize, height: usize, ratio: f32, h264: bool) -> u32 {
        let base = base_bitrate(width as _, height as _) as f32 * ratio;
        let threshold = 2000.0;
        let decay_rate = 0.001; // 1000 * 0.001 = 1
        let factor: f32 = if cfg!(target_os = "android") {
            // https://stackoverflow.com/questions/26110337/what-are-valid-bit-rates-to-set-for-mediacodec?rq=3
            if base > threshold {
                1.0 + 4.0 / (1.0 + (base - threshold) * decay_rate)
            } else {
                5.0
            }
        } else if h264 {
            if base > threshold {
                1.0 + 1.0 / (1.0 + (base - threshold) * decay_rate)
            } else {
                2.0
            }
        } else {
            if base > threshold {
                1.0 + 0.5 / (1.0 + (base - threshold) * decay_rate)
            } else {
                1.5
            }
        };
        (base * factor) as u32
    }

    pub fn check_bitrate_range(_config: &HwRamEncoderConfig, bitrate: u32) -> u32 {
        #[cfg(target_os = "android")]
        if _config.name.contains("mediacodec") {
            let info = crate::android::ffi::get_codec_info();
            if let Some(info) = info {
                if let Some(codec) = info
                    .codecs
                    .iter()
                    .find(|c| Some(c.name.clone()) == _config.mc_name && c.is_encoder)
                {
                    if codec.max_bitrate > codec.min_bitrate {
                        if bitrate > codec.max_bitrate {
                            return codec.max_bitrate;
                        }
                        if bitrate < codec.min_bitrate {
                            return codec.min_bitrate;
                        }
                    }
                }
            }
        }
        bitrate
    }
}

pub struct HwRamDecoder {
    decoder: Decoder,
    pub info: CodecInfo,
}

impl HwRamDecoder {
    pub fn supports(format: CodecFormat, hardware: bool) -> bool {
        let mut candidates = HwCodecConfig::get().ram_decode;
        if !hardware {
            candidates.extend(Decoder::available_software_decoders());
        }
        candidates.into_iter().any(|codec| {
            (codec.hwdevice != AVHWDeviceType::AV_HWDEVICE_TYPE_NONE) == hardware
                && matches!(
                    (format, codec.format),
                    (CodecFormat::H264, DataFormat::H264)
                        | (CodecFormat::H265, DataFormat::H265)
                        | (CodecFormat::AV1, DataFormat::AV1)
                )
        })
    }

    pub fn try_get(format: CodecFormat) -> Option<CodecInfo> {
        Self::select_probed(
            format,
            HwCodecConfig::get().ram_decode,
            enable_hwcodec_option(),
        )
        .or_else(|| Self::select_probed(format, Decoder::available_software_decoders(), false))
        .or_else(|| Self::select_probed(format, HwCodecConfig::get().ram_decode, true))
    }

    fn select_probed(
        format: CodecFormat,
        mut codecs: Vec<CodecInfo>,
        hardware: bool,
    ) -> Option<CodecInfo> {
        if !hardware {
            codecs.retain(|c| c.hwdevice == AVHWDeviceType::AV_HWDEVICE_TYPE_NONE);
        }
        let best = CodecInfo::prioritized(codecs);
        match format {
            CodecFormat::H264 => best.h264,
            CodecFormat::H265 => best.h265,
            CodecFormat::AV1 => best.av1,
            _ => None,
        }
    }

    pub fn new(format: CodecFormat) -> ResultType<Self> {
        Self::new_with_fallback(format, 0)
    }

    pub fn new_with_fallback(format: CodecFormat, fallback: usize) -> ResultType<Self> {
        let [first, second] =
            super::codec::decoder_backend_order(enable_hwcodec_option(), fallback);
        Self::new_with_preference(format, fallback, first)
            .or_else(|_| Self::new_with_preference(format, fallback, second))
    }

    pub fn new_with_preference(
        format: CodecFormat,
        fallback: usize,
        hardware: bool,
    ) -> ResultType<Self> {
        let mut candidates = HwCodecConfig::get().ram_decode;
        if matches!(format, CodecFormat::H264 | CodecFormat::H265) {
            for software in Decoder::available_software_decoders() {
                if !candidates
                    .iter()
                    .any(|c| c.name == software.name && c.hwdevice == software.hwdevice)
                {
                    candidates.push(software);
                }
            }
        }
        let (decoder, info) =
            Self::create_probed(format, candidates, hardware, fallback, |info| {
                let ctx = DecodeContext {
                    name: info.name.clone(),
                    device_type: info.hwdevice,
                    thread_count: codec_thread_num(16) as _,
                };
                Decoder::new(ctx).map_err(|_| anyhow!("Failed to create decoder {}", info.name))
            },
        )?;
        Ok(Self { decoder, info })
    }

    fn create_probed<T>(
        format: CodecFormat,
        mut candidates: Vec<CodecInfo>,
        hardware: bool,
        fallback: usize,
        mut create: impl FnMut(&CodecInfo) -> ResultType<T>,
    ) -> ResultType<(T, CodecInfo)> {
        candidates.retain(|c| {
            (hardware || c.hwdevice == AVHWDeviceType::AV_HWDEVICE_TYPE_NONE)
                && matches!(
                    (format, c.format),
                    (CodecFormat::H264, DataFormat::H264)
                        | (CodecFormat::H265, DataFormat::H265)
                        | (CodecFormat::AV1, DataFormat::AV1)
                )
        });
        // Backend preference takes priority over the probe's implementation rank.
        candidates.sort_by_key(|c| {
            (c.hwdevice == AVHWDeviceType::AV_HWDEVICE_TYPE_NONE, c.priority)
        });
        if candidates.is_empty() {
            bail!("unsupported format: {format:?}");
        }
        let offset = fallback % candidates.len();
        candidates.rotate_left(offset);
        let mut last_error = anyhow!("Failed to create {format:?} decoder");
        for info in candidates {
            log::info!("try create {info:?} ram decoder");
            match create(&info) {
                Ok(decoder) => return Ok((decoder, info)),
                Err(error) => {
                    // An instance failure says nothing about other displays,
                    // formats, or the machine's independently probed capabilities.
                    log::warn!("ram decoder {} creation failed: {error}", info.name);
                    last_error = error;
                }
            }
        }
        Err(last_error)
    }
    pub fn decode<'a>(&'a mut self, data: &[u8]) -> ResultType<Vec<HwRamDecoderImage<'a>>> {
        match self.decoder.decode(data) {
            Ok(v) => Ok(v.iter().map(|f| HwRamDecoderImage { frame: f }).collect()),
            Err(e) => Err(anyhow!(e)),
        }
    }
}

pub struct HwRamDecoderImage<'a> {
    frame: &'a DecodeFrame,
}

impl HwRamDecoderImage<'_> {
    // rgb [in/out] fmt and stride must be set in ImageRgb
    pub fn to_fmt(&self, rgb: &mut ImageRgb, i420: &mut Vec<u8>) -> ResultType<()> {
        let frame = self.frame;
        let width = frame.width;
        let height = frame.height;
        // libyuv reads `height` luma rows and (height + 1) / 2 chroma rows;
        // refuse planes that are shorter instead of reading past them.
        let plane_count = match frame.pixfmt {
            AVPixelFormat::AV_PIX_FMT_NV12 => 2,
            AVPixelFormat::AV_PIX_FMT_YUV420P => 3,
        };
        let planes: Vec<(i32, usize)> = frame
            .linesize
            .iter()
            .copied()
            .zip(frame.data.iter().map(Vec::len))
            .take(plane_count)
            .collect();
        if width <= 0
            || planes.len() != plane_count
            || !crate::codec::yuv420_planes_complete(height, &planes)
        {
            bail!(
                "incomplete decoded {:?} frame: {}x{}, planes={:?}",
                frame.pixfmt,
                width,
                height,
                planes
            );
        }
        rgb.w = width as _;
        rgb.h = height as _;
        let dst_align = rgb.align();
        let bytes_per_row = (rgb.w * 4 + dst_align - 1) & !(dst_align - 1);
        rgb.raw.resize(rgb.h * bytes_per_row, 0);
        match frame.pixfmt {
            AVPixelFormat::AV_PIX_FMT_NV12 => {
                // I420ToARGB is much faster than NV12ToARGB in tests on Windows
                if cfg!(windows) {
                    let Ok((linesize_i420, offset_i420, len_i420)) = ffmpeg_linesize_offset_length(
                        AVPixelFormat::AV_PIX_FMT_YUV420P,
                        width as _,
                        height as _,
                        HW_STRIDE_ALIGN,
                    ) else {
                        bail!("failed to get i420 linesize, offset, length");
                    };
                    i420.resize(len_i420 as _, 0);
                    let i420_offset_y = unsafe { i420.as_ptr().add(0) as _ };
                    let i420_offset_u = unsafe { i420.as_ptr().add(offset_i420[0] as _) as _ };
                    let i420_offset_v = unsafe { i420.as_ptr().add(offset_i420[1] as _) as _ };
                    call_yuv!(NV12ToI420(
                        frame.data[0].as_ptr(),
                        frame.linesize[0],
                        frame.data[1].as_ptr(),
                        frame.linesize[1],
                        i420_offset_y,
                        linesize_i420[0],
                        i420_offset_u,
                        linesize_i420[1],
                        i420_offset_v,
                        linesize_i420[2],
                        width,
                        height,
                    ));
                    let f = match rgb.fmt() {
                        ImageFormat::ARGB => I420ToARGB,
                        ImageFormat::ABGR => I420ToABGR,
                        _ => bail!("unsupported format: {:?} -> {:?}", frame.pixfmt, rgb.fmt()),
                    };
                    call_yuv!(f(
                        i420_offset_y,
                        linesize_i420[0],
                        i420_offset_u,
                        linesize_i420[1],
                        i420_offset_v,
                        linesize_i420[2],
                        rgb.raw.as_mut_ptr(),
                        bytes_per_row as _,
                        width,
                        height,
                    ));
                } else {
                    let f = match rgb.fmt() {
                        ImageFormat::ARGB => NV12ToARGB,
                        ImageFormat::ABGR => NV12ToABGR,
                        _ => bail!("unsupported format: {:?} -> {:?}", frame.pixfmt, rgb.fmt()),
                    };
                    call_yuv!(f(
                        frame.data[0].as_ptr(),
                        frame.linesize[0],
                        frame.data[1].as_ptr(),
                        frame.linesize[1],
                        rgb.raw.as_mut_ptr(),
                        bytes_per_row as _,
                        width,
                        height,
                    ));
                }
            }
            AVPixelFormat::AV_PIX_FMT_YUV420P => {
                let f = match rgb.fmt() {
                    ImageFormat::ARGB => I420ToARGB,
                    ImageFormat::ABGR => I420ToABGR,
                    _ => bail!("unsupported format: {:?} -> {:?}", frame.pixfmt, rgb.fmt()),
                };
                call_yuv!(f(
                    frame.data[0].as_ptr(),
                    frame.linesize[0],
                    frame.data[1].as_ptr(),
                    frame.linesize[1],
                    frame.data[2].as_ptr(),
                    frame.linesize[2],
                    rgb.raw.as_mut_ptr(),
                    bytes_per_row as _,
                    width,
                    height,
                ));
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "android")]
fn get_mime_type(codec: DataFormat) -> &'static str {
    match codec {
        DataFormat::VP8 => "video/x-vnd.on2.vp8",
        DataFormat::VP9 => "video/x-vnd.on2.vp9",
        DataFormat::AV1 => "video/av01",
        DataFormat::H264 => "video/avc",
        DataFormat::H265 => "video/hevc",
    }
}

#[derive(Debug, Default, Serialize, Deserialize, Clone, PartialEq, Eq)]
pub struct HwCodecConfig {
    #[serde(default)]
    pub decoder_probe_version: u32,
    #[serde(default)]
    pub signature: u64,
    #[serde(default)]
    pub ram_encode: Vec<CodecInfo>,
    #[serde(default)]
    pub transient_probe_failure: bool,
    #[serde(default)]
    pub ram_decode: Vec<CodecInfo>,
    #[cfg(feature = "vram")]
    #[serde(default)]
    pub vram_encode: Vec<hwcodec::vram::FeatureContext>,
    #[cfg(feature = "vram")]
    #[serde(default)]
    pub vram_decode: Vec<hwcodec::vram::DecodeContext>,
}

// HwCodecConfig2 is used to store the config in json format,
// confy can't serde HwCodecConfig successfully if the non-first struct Vec is empty due to old toml version.
// struct T { a: Vec<A>, b: Vec<String>} will fail if b is empty, but struct T { a: Vec<String>, b: Vec<String>} is ok.
#[derive(Debug, Default, Serialize, Deserialize, Clone)]
struct HwCodecConfig2 {
    #[serde(default)]
    pub config: String,
}

// Processes may share compatible probe results through IPC. A package-launched
// client must also be able to probe its own binary when an older service runs.
impl HwCodecConfig {
    fn needs_decoder_probe(&self) -> bool {
        self.decoder_probe_version != DECODER_PROBE_VERSION
    }

    fn needs_probe(&self) -> bool {
        self.needs_decoder_probe() || self.transient_probe_failure
    }

    #[cfg(not(target_os = "android"))]
    fn is_config_ready(config: Option<&Self>) -> bool {
        config.is_some_and(|config| !config.needs_probe())
    }

    fn has_capabilities(&self) -> bool {
        if !self.ram_encode.is_empty() || !self.ram_decode.is_empty() {
            return true;
        }
        #[cfg(feature = "vram")]
        if !self.vram_encode.is_empty() || !self.vram_decode.is_empty() {
            return true;
        }
        false
    }

    fn retain_software_capabilities(&mut self) {
        self.ram_encode.retain(|codec| !codec.is_hardware_encoder());
        self.ram_decode
            .retain(|codec| codec.hwdevice == AVHWDeviceType::AV_HWDEVICE_TYPE_NONE);
        #[cfg(feature = "vram")]
        {
            self.vram_encode.clear();
            self.vram_decode.clear();
        }
    }

    fn verified(config: &str) -> ResultType<Self> {
        let config: Self = serde_json::from_str(config)?;
        if config.needs_decoder_probe() {
            bail!(
                "incompatible decoder probe version: {} (expected {})",
                config.decoder_probe_version,
                DECODER_PROBE_VERSION
            );
        }
        Ok(config)
    }

    fn discard_unverified_decoders(&mut self) {
        if self.needs_decoder_probe() {
            self.ram_decode.clear();
            for codec in &mut self.ram_encode {
                codec.high_quality = false;
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    fn for_current_gpu(mut config: Self) -> Option<Self> {
        config.discard_unverified_decoders();
        let current_signature = hwcodec::common::get_gpu_signature();
        if !gpu_signature_is_suspect(cfg!(windows), config.signature)
            && !gpu_signature_is_suspect(cfg!(windows), current_signature)
            && config.signature == current_signature
        {
            return Some(config);
        }

        #[cfg(windows)]
        if gpu_signature_is_suspect(true, config.signature)
            && gpu_signature_is_suspect(true, current_signature)
        {
            // A Windows service can run without the interactive GPU session.
            // Keep only software facts until a later probe can identify the
            // current adapter; hardware entries are not safe to advertise.
            config.retain_software_capabilities();
            config.signature = current_signature;
            config.transient_probe_failure = true;
            return Some(config);
        }
        None
    }

    #[cfg(not(target_os = "android"))]
    fn apply_locked(state: &mut HwCodecState, config: HwCodecConfig, local_verified: bool) {
        log::info!("set hwcodec config");
        log::debug!("{config:?}");
        #[cfg(any(windows, target_os = "macos"))]
        {
            if config.transient_probe_failure {
                log::warn!(
                    "hwcodec probe had transient failures; keeping config in memory without updating cached _hwcodec"
                );
            } else {
                hbb_common::config::common_store(
                    &HwCodecConfig2 {
                        config: serde_json::to_string_pretty(&config).unwrap_or_default(),
                    },
                    "_hwcodec",
                );
            }
        }
        state.config = Some(config);
        state.set_by_ipc = !local_verified;
        state.local_verified = local_verified;
        CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
    }

    #[cfg(not(target_os = "android"))]
    pub fn set(config: String) -> bool {
        Self::set_from_service(config)
    }

    #[cfg(not(target_os = "android"))]
    pub fn set_from_service(config: String) -> bool {
        let config = match Self::verified(&config) {
            Ok(config) => config,
            Err(error) => {
                log::warn!("ignoring hwcodec config: {error}");
                return false;
            }
        };
        let current_signature = hwcodec::common::get_gpu_signature();
        let mut state = CONFIG_STATE.lock().unwrap();
        if service_config_disposition(
            cfg!(windows),
            config.signature,
            current_signature,
            state.local_verified,
            config.has_capabilities(),
        ) == ProbeConfigDisposition::Accept
        {
            Self::apply_locked(&mut state, config, false);
            true
        } else {
            log::warn!(
                "ignoring service hwcodec config: signature={}, current_signature={}, local_verified={}, capabilities={}",
                config.signature,
                current_signature,
                state.local_verified,
                config.has_capabilities()
            );
            false
        }
    }

    #[cfg(not(target_os = "android"))]
    pub fn set_from_local_probe(config: String) -> bool {
        Self::set_from_local_probe_value(config, None)
    }

    #[cfg(not(target_os = "android"))]
    fn set_from_local_probe_at(config: String, generation: u64) -> bool {
        let schedule = local_probe_schedule().lock().unwrap();
        if !schedule.is_current(generation) {
            return false;
        }
        // Keep the schedule lock held while the config/provenance state is
        // applied. reset() takes these locks in the same order, so an old
        // subprocess result cannot land after a reset.
        Self::set_from_local_probe_value(config, Some(&*schedule))
    }

    #[cfg(not(target_os = "android"))]
    fn set_from_local_probe_value(
        config: String,
        _probe_schedule: Option<&LocalProbeSchedule>,
    ) -> bool {
        let mut config = match Self::verified(&config) {
            Ok(config) => config,
            Err(error) => {
                log::warn!("ignoring local hwcodec config: {error}");
                return false;
            }
        };
        let current_signature = hwcodec::common::get_gpu_signature();
        match local_config_disposition(cfg!(windows), config.signature, current_signature) {
            ProbeConfigDisposition::Accept => {}
            ProbeConfigDisposition::Retryable => {
                config.retain_software_capabilities();
                config.signature = current_signature;
                config.transient_probe_failure = true;
            }
            ProbeConfigDisposition::Reject => {
                log::warn!(
                    "ignoring local hwcodec config for a different GPU: signature={}, current_signature={}",
                    config.signature,
                    current_signature
                );
                return false;
            }
        }
        let mut state = CONFIG_STATE.lock().unwrap();
        Self::apply_locked(&mut state, config, true);
        true
    }

    pub fn get() -> HwCodecConfig {
        #[cfg(target_os = "android")]
        {
            let info = crate::android::ffi::get_codec_info();
            log::info!("all codec info: {info:?}");
            struct T {
                name_prefix: &'static str,
                data_format: DataFormat,
            }
            let ts = vec![
                T {
                    name_prefix: "h264",
                    data_format: DataFormat::H264,
                },
                T {
                    name_prefix: "hevc",
                    data_format: DataFormat::H265,
                },
            ];
            let mut e = vec![];
            if let Some(info) = info {
                ts.iter().for_each(|t| {
                    let codecs: Vec<_> = info
                        .codecs
                        .iter()
                        .filter(|c| {
                            c.is_encoder
                                && c.mime_type.as_str() == get_mime_type(t.data_format)
                                && c.nv12
                                && c.hw == Some(true) //only use hardware codec
                        })
                        .collect();
                    let screen_wh = std::cmp::max(info.w, info.h);
                    let mut best = None;
                    if let Some(codec) = codecs
                        .iter()
                        .find(|c| c.max_width >= screen_wh && c.max_height >= screen_wh)
                    {
                        best = Some(codec.name.clone());
                    } else {
                        // find the max resolution
                        let mut max_area = 0;
                        for codec in codecs.iter() {
                            if codec.max_width * codec.max_height > max_area {
                                best = Some(codec.name.clone());
                                max_area = codec.max_width * codec.max_height;
                            }
                        }
                    }
                    if let Some(best) = best {
                        e.push(CodecInfo {
                            name: format!("{}_mediacodec", t.name_prefix),
                            mc_name: Some(best),
                            format: t.data_format,
                            hwdevice: hwcodec::ffmpeg::AVHWDeviceType::AV_HWDEVICE_TYPE_NONE,
                            priority: 0,
                            high_quality: false,
                        });
                    }
                });
            }
            log::debug!("e: {e:?}");
            HwCodecConfig {
                ram_encode: e,
                ..Default::default()
            }
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            let mut state = CONFIG_STATE.lock().unwrap();
            let config = state.config.clone();
            match config {
                Some(c) => match Self::for_current_gpu(c) {
                    Some(c) => {
                        if state.config.as_ref() != Some(&c) {
                            state.config = Some(c.clone());
                            CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
                        }
                        c
                    }
                    None => {
                        log::warn!("discarding hwcodec config for an unavailable GPU");
                        let invalidated = state.config.take().is_some()
                            || state.set_by_ipc
                            || state.local_verified;
                        state.set_by_ipc = false;
                        state.local_verified = false;
                        if invalidated {
                            CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
                        }
                        HwCodecConfig::default()
                    }
                },
                None => {
                    log::info!("try load cached hwcodec config");
                    let c = hbb_common::config::common_load::<HwCodecConfig2>("_hwcodec");
                    let c: HwCodecConfig = serde_json::from_str(&c.config).unwrap_or_default();
                    if let Some(c) = Self::for_current_gpu(c) {
                        log::debug!("load cached hwcodec config: {c:?}");
                        state.config = Some(c.clone());
                        state.set_by_ipc = false;
                        state.local_verified = false;
                        CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
                        c
                    } else {
                        log::info!("cached hwcodec config does not match the current GPU");
                        let invalidated = state.set_by_ipc || state.local_verified;
                        state.set_by_ipc = false;
                        state.local_verified = false;
                        if invalidated {
                            CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
                        }
                        HwCodecConfig::default()
                    }
                }
            }
        }
        #[cfg(target_os = "linux")]
        {
            let mut state = CONFIG_STATE.lock().unwrap();
            if let Some(stored) = state.config.clone() {
                let mut config = stored.clone();
                config.discard_unverified_decoders();
                if config != stored {
                    state.config = Some(config.clone());
                    CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
                }
                config
            } else {
                HwCodecConfig::default()
            }
        }
        #[cfg(target_os = "ios")]
        {
            let mut state = CONFIG_STATE.lock().unwrap();
            if let Some(stored) = state.config.clone() {
                let mut config = stored.clone();
                config.discard_unverified_decoders();
                if config != stored {
                    state.config = Some(config.clone());
                    CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
                }
                config
            } else {
                HwCodecConfig::default()
            }
        }
    }

    #[cfg(not(target_os = "android"))]
    pub fn get_set_value() -> Option<HwCodecConfig> {
        Self::is_ready().then(Self::get)
    }

    #[cfg(not(target_os = "android"))]
    pub fn already_set() -> bool {
        CONFIG_STATE.lock().unwrap().set_by_ipc
    }

    #[cfg(not(target_os = "android"))]
    pub fn is_ready() -> bool {
        let _ = Self::get();
        let state = CONFIG_STATE.lock().unwrap();
        Self::is_config_ready(state.config.as_ref())
    }

    #[cfg(not(target_os = "android"))]
    pub fn needs_local_probe() -> bool {
        let _ = Self::get();
        let state = CONFIG_STATE.lock().unwrap();
        !state.local_verified || !Self::is_config_ready(state.config.as_ref())
    }

    #[cfg(not(target_os = "android"))]
    pub fn local_probe_verified() -> bool {
        CONFIG_STATE.lock().unwrap().local_verified
    }

    #[cfg(not(target_os = "android"))]
    pub fn capability_generation() -> u64 {
        CAPABILITY_GENERATION.load(Ordering::Acquire)
    }

    #[cfg(not(target_os = "android"))]
    pub fn reset() {
        log::info!("reset hwcodec config");
        let mut schedule = local_probe_schedule().lock().unwrap();
        schedule.invalidate();
        let mut state = CONFIG_STATE.lock().unwrap();
        state.config = None;
        state.set_by_ipc = false;
        state.local_verified = false;
        CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
    }

    pub fn clear(vram: bool, encode: bool) {
        log::info!("clear hwcodec config, vram: {vram}, encode: {encode}");
        #[cfg(target_os = "android")]
        crate::android::ffi::clear_codec_info();
        #[cfg(not(target_os = "android"))]
        {
            let mut state = CONFIG_STATE.lock().unwrap();
            let mut changed = false;
            if let Some(c) = state.config.as_mut() {
                if vram {
                    #[cfg(feature = "vram")]
                    if encode {
                        changed = !c.vram_encode.is_empty();
                        c.vram_encode = vec![];
                    } else {
                        changed = !c.vram_decode.is_empty();
                        c.vram_decode = vec![];
                    }
                } else {
                    if encode {
                        changed = !c.ram_encode.is_empty();
                        c.ram_encode = vec![];
                    } else {
                        changed = !c.ram_decode.is_empty();
                        c.ram_decode = vec![];
                    }
                }
            }
            if changed {
                CAPABILITY_GENERATION.fetch_add(1, Ordering::AcqRel);
            }
        }
        crate::codec::Encoder::update(crate::codec::EncodingUpdate::Check);
    }
}

#[cfg(not(target_os = "android"))]
pub fn ensure_local_hwcodec_config() {
    if HwCodecConfig::needs_local_probe() {
        start_check_process();
    }
}

pub fn check_available_hwcodec() -> String {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    hwcodec::common::setup_parent_death_signal();
    let ctx = EncodeContext {
        name: String::from(""),
        mc_name: None,
        width: 1280,
        height: 720,
        pixfmt: DEFAULT_PIXFMT,
        align: HW_STRIDE_ALIGN as _,
        kbs: 1000,
        fps: DEFAULT_FPS,
        gop: DEFAULT_GOP,
        quality: DEFAULT_HW_QUALITY,
        rc: RC_CBR,
        q: -1,
        thread_count: 4,
    };
    #[cfg(feature = "vram")]
    let vram = crate::vram::check_available_vram();
    #[cfg(feature = "vram")]
    let vram_string = vram.2;
    #[cfg(not(feature = "vram"))]
    let vram_string = "".to_owned();
    let ram_encode = Encoder::available_encoders_with_probe_report(ctx, Some(vram_string));
    let signature = hwcodec::common::get_gpu_signature();
    #[cfg(windows)]
    let suspect_gpu_signature = signature == 0 || signature == u64::MAX;
    #[cfg(not(windows))]
    let suspect_gpu_signature = false;
    let c = HwCodecConfig {
        decoder_probe_version: DECODER_PROBE_VERSION,
        ram_encode: ram_encode.codecs,
        transient_probe_failure: ram_encode.transient_failure || suspect_gpu_signature,
        ram_decode: Decoder::available_decoders(),
        #[cfg(feature = "vram")]
        vram_encode: vram.0,
        #[cfg(feature = "vram")]
        vram_decode: vram.1,
        signature,
    };
    log::debug!("{c:?}");
    serde_json::to_string(&c).unwrap_or_default()
}

#[cfg(not(target_os = "android"))]
pub fn start_check_process() {
    start_check_process_inner(false);
}

#[cfg(not(target_os = "android"))]
pub fn recheck_hwcodec() {
    HwCodecConfig::reset();
    start_check_process_inner(true);
}

#[cfg(not(target_os = "android"))]
fn start_check_process_inner(force: bool) {
    if !force && !HwCodecConfig::needs_local_probe() {
        return;
    }
    let generation = local_probe_schedule()
        .lock()
        .unwrap()
        .admit(std::time::Instant::now(), force);
    if let Some(generation) = generation {
        let spawn_result = std::thread::Builder::new()
            .name("hwcodec-probe".to_owned())
            .spawn(move || run_check_process(generation));
        if let Err(error) = spawn_result {
            log::error!("failed to spawn local hwcodec probe: {error}");
            local_probe_schedule()
                .lock()
                .unwrap()
                .abort(generation, std::time::Instant::now());
        }
    }
}

#[cfg(not(target_os = "android"))]
fn run_check_process(generation: u64) {
    let mut success = false;
    for attempt in 0..LOCAL_PROBE_ATTEMPTS {
        if !local_probe_schedule()
            .lock()
            .unwrap()
            .is_current(generation)
        {
            break;
        }
        if attempt > 0 {
            let delay_index = (attempt - 1).min(LOCAL_PROBE_ATTEMPT_BACKOFF_SECONDS.len() - 1);
            std::thread::sleep(std::time::Duration::from_secs(
                LOCAL_PROBE_ATTEMPT_BACKOFF_SECONDS[delay_index],
            ));
        }
        if !local_probe_schedule()
            .lock()
            .unwrap()
            .is_current(generation)
        {
            break;
        }
        match run_local_probe() {
            Ok(config) => {
                if HwCodecConfig::set_from_local_probe_at(config, generation) {
                    if HwCodecConfig::local_probe_verified() && HwCodecConfig::is_ready() {
                        success = true;
                        break;
                    }
                    log::warn!(
                        "local hwcodec probe attempt {}/{} returned transient capabilities",
                        attempt + 1,
                        LOCAL_PROBE_ATTEMPTS
                    );
                } else if !local_probe_schedule()
                    .lock()
                    .unwrap()
                    .is_current(generation)
                {
                    break;
                } else {
                    log::warn!(
                        "local hwcodec probe attempt {}/{} returned incompatible data",
                        attempt + 1,
                        LOCAL_PROBE_ATTEMPTS
                    );
                }
            }
            Err(error) => log::warn!(
                "local hwcodec probe attempt {}/{} failed; retaining safe capabilities: {}",
                attempt + 1,
                LOCAL_PROBE_ATTEMPTS,
                error
            ),
        }
    }
    let rerun = local_probe_schedule().lock().unwrap().finish(
        generation,
        std::time::Instant::now(),
        success,
    );
    if rerun {
        start_check_process_inner(true);
    }
}

#[cfg(target_os = "ios")]
fn run_local_probe() -> ResultType<String> {
    Ok(check_available_hwcodec())
}

#[cfg(not(any(target_os = "android", target_os = "ios")))]
fn run_local_probe() -> ResultType<String> {
    use std::{
        io::Read,
        process::{Command, Stdio},
        time::{Duration, Instant},
    };

    // Read this binary's result directly: an installed service may be a
    // different revision or linked against different codec libraries.
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--probe-hwcodec-config")
        .stdout(Stdio::piped())
        .spawn()?;
    // Closing the job ends the probe: it is kept until the probe has exited.
    #[cfg(windows)]
    let _job = hwcodec::common::child_exit_when_parent_exit(child.id());
    let Some(stdout) = child.stdout.take() else {
        child.kill().ok();
        child.wait().ok();
        bail!("missing codec probe stdout");
    };
    // Drain concurrently so a full pipe cannot block the isolated probe.
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        stdout.take(4 * 1024 * 1024).read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    });
    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Ok(status),
            Ok(None) if started.elapsed() < Duration::from_secs(30) => {
                std::thread::sleep(Duration::from_millis(100));
            }
            result => {
                child.kill().ok();
                child.wait().ok();
                break Err(anyhow!("codec probe did not complete: {result:?}"));
            }
        }
    };
    let bytes = reader
        .join()
        .map_err(|_| anyhow!("codec probe reader failed"))??;
    if !status?.success() {
        bail!("codec probe exited unsuccessfully");
    }
    Ok(String::from_utf8(bytes)?)
}

#[cfg(all(test, windows))]
mod job_handle_tests {
    /// Handles the process has open.
    fn open_handles() -> u32 {
        extern "system" {
            fn GetCurrentProcess() -> *mut std::ffi::c_void;
            fn GetProcessHandleCount(process: *mut std::ffi::c_void, count: *mut u32) -> i32;
        }
        let mut count = 0u32;
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
        count
    }

    /// The codec probe runs as a child that is put into a job object, so that it ends with
    /// the parent. The handle of that job was never closed: one more open handle for every
    /// probe, for as long as the parent runs.
    #[test]
    fn job_of_a_finished_child_leaves_no_handle_open() {
        let run = || {
            let mut child = std::process::Command::new("cmd")
                .args(["/c", "exit", "0"])
                .spawn()
                .unwrap();
            let _job = hwcodec::common::child_exit_when_parent_exit(child.id());
            child.wait().unwrap();
        };
        // The first runs open what stays open anyway.
        for _ in 0..5 {
            run();
        }
        let before = open_handles();
        for _ in 0..20 {
            run();
        }
        let after = open_handles();
        assert!(
            after <= before + 3,
            "{} handles more after 20 children",
            after.saturating_sub(before)
        );
    }
}

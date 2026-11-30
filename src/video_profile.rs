use hbb_common::{
    message_proto::option_message::VideoProfile as WireVideoProfile, protobuf::EnumOrUnknown,
};

pub(crate) const MOVIE_DEFAULT_TARGET_FPS: u32 = 60;
pub(crate) const MOVIE_PLAYOUT_DELAY_MS: u32 = 50;

/// Text profile: the bitrate target when the viewer sends none, and its bounds (kbit/s).
pub(crate) const TEXT_DEFAULT_BITRATE_KBPS: u32 = 1000;
pub(crate) const TEXT_MIN_BITRATE_KBPS: u32 = 200;
pub(crate) const TEXT_MAX_BITRATE_KBPS: u32 = 4000;
/// Text profile: frames a second at most. A still screen sends none.
pub(crate) const TEXT_MAX_FPS: u32 = 10;

/// The Text profile's bitrate target for a requested value: 0 is the default.
pub(crate) fn text_bitrate_kbps(requested: u32) -> u32 {
    if requested == 0 {
        TEXT_DEFAULT_BITRATE_KBPS
    } else {
        requested.clamp(TEXT_MIN_BITRATE_KBPS, TEXT_MAX_BITRATE_KBPS)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum VideoProfile {
    #[default]
    Standard,
    Movie,
    /// Reading and writing text at the lowest traffic: software AV1 tuned for screen
    /// content, a fixed bitrate target, at most `TEXT_MAX_FPS`, optionally grayscale.
    Text,
}

impl VideoProfile {
    pub(crate) fn from_config(value: &str) -> Self {
        match value.trim().to_ascii_lowercase().as_str() {
            "movie" => Self::Movie,
            "text" => Self::Text,
            _ => Self::Standard,
        }
    }

    pub(crate) fn config_value(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Movie => "movie",
            Self::Text => "text",
        }
    }

    pub(crate) fn wire_value(self) -> WireVideoProfile {
        match self {
            Self::Standard => WireVideoProfile::VideoProfileStandard,
            Self::Movie => WireVideoProfile::VideoProfileMovie,
            Self::Text => WireVideoProfile::VideoProfileText,
        }
    }

    pub(crate) fn from_wire_update(value: EnumOrUnknown<WireVideoProfile>) -> Option<Self> {
        match value.enum_value() {
            Ok(WireVideoProfile::VideoProfileNotSet) => None,
            Ok(WireVideoProfile::VideoProfileStandard) => Some(Self::Standard),
            Ok(WireVideoProfile::VideoProfileMovie) => Some(Self::Movie),
            Ok(WireVideoProfile::VideoProfileText) => Some(Self::Text),
            Err(_) => Some(Self::Standard),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum EffectiveMovieMode {
    #[default]
    Off,
    Full,
    ViewerOnly,
    CompatibilityTransport,
    MixedSubscribers,
    UnsupportedPeer,
    ResourceLimited,
}

impl EffectiveMovieMode {
    pub(crate) fn for_request(profile: VideoProfile, full_supported: bool) -> Self {
        match (profile, full_supported) {
            (VideoProfile::Standard | VideoProfile::Text, _) => Self::Off,
            (VideoProfile::Movie, true) => Self::Full,
            (VideoProfile::Movie, false) => Self::UnsupportedPeer,
        }
    }

    pub(crate) fn for_viewer(
        profile: VideoProfile,
        host_supported: bool,
        full_transport: bool,
    ) -> Self {
        match (profile, host_supported, full_transport) {
            (VideoProfile::Standard | VideoProfile::Text, _, _) => Self::Off,
            (VideoProfile::Movie, false, _) => Self::UnsupportedPeer,
            (VideoProfile::Movie, true, true) => Self::Full,
            (VideoProfile::Movie, true, false) => Self::CompatibilityTransport,
        }
    }

    pub(crate) fn profile_label(self) -> &'static str {
        match self {
            Self::Off => "standard",
            Self::Full => "movie-full",
            Self::ViewerOnly => "movie-viewer-only",
            Self::CompatibilityTransport => "movie-compatibility-transport",
            Self::MixedSubscribers => "standard",
            Self::UnsupportedPeer => "standard",
            Self::ResourceLimited => "standard",
        }
    }

    /// The profile the host applies for a viewer, for the quality monitor. The Text profile
    /// applies when the selected viewer requests it and AV1 can be used.
    pub(crate) fn effective_profile_label(
        self,
        requested: VideoProfile,
        text_profile_active: bool,
    ) -> &'static str {
        match requested {
            VideoProfile::Text if text_profile_active => "text",
            VideoProfile::Text => "standard",
            _ => self.profile_label(),
        }
    }

    pub(crate) fn fallback_reason(self) -> &'static str {
        match self {
            Self::Off | Self::Full => "none",
            Self::ViewerOnly => "host-pacing-unavailable",
            Self::CompatibilityTransport => "transport-unsupported",
            Self::MixedSubscribers => "mixed-subscribers",
            Self::UnsupportedPeer => "host-unsupported",
            Self::ResourceLimited => "resource-mode",
        }
    }
}

pub(crate) fn viewer_full_movie_mode(
    profile: VideoProfile,
    host_supported: bool,
    full_transport: bool,
) -> bool {
    EffectiveMovieMode::for_viewer(profile, host_supported, full_transport)
        == EffectiveMovieMode::Full
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_and_wire_profiles_normalize_safely() {
        assert_eq!(VideoProfile::from_config("movie"), VideoProfile::Movie);
        assert_eq!(
            VideoProfile::from_config("unsupported"),
            VideoProfile::Standard
        );
        assert_eq!(
            VideoProfile::from_wire_update(WireVideoProfile::VideoProfileNotSet.into()),
            None
        );
        assert_eq!(
            VideoProfile::from_wire_update(WireVideoProfile::VideoProfileStandard.into()),
            Some(VideoProfile::Standard)
        );
        assert_eq!(
            VideoProfile::from_wire_update(WireVideoProfile::VideoProfileMovie.into()),
            Some(VideoProfile::Movie)
        );
        assert_eq!(
            VideoProfile::from_wire_update(EnumOrUnknown::from_i32(99)),
            Some(VideoProfile::Standard)
        );
    }

    #[test]
    fn effective_mode_reports_truthful_fallbacks() {
        assert_eq!(
            EffectiveMovieMode::for_request(VideoProfile::Standard, true),
            EffectiveMovieMode::Off
        );
        assert_eq!(
            EffectiveMovieMode::for_request(VideoProfile::Movie, false),
            EffectiveMovieMode::UnsupportedPeer
        );
        assert_eq!(
            EffectiveMovieMode::for_request(VideoProfile::Movie, true),
            EffectiveMovieMode::Full
        );
        assert_eq!(
            EffectiveMovieMode::for_viewer(VideoProfile::Movie, true, false),
            EffectiveMovieMode::CompatibilityTransport
        );
        assert_eq!(
            EffectiveMovieMode::UnsupportedPeer.fallback_reason(),
            "host-unsupported"
        );
        assert_eq!(
            EffectiveMovieMode::ViewerOnly.profile_label(),
            "movie-viewer-only"
        );
        assert_eq!(
            EffectiveMovieMode::CompatibilityTransport.fallback_reason(),
            "transport-unsupported"
        );
        assert_eq!(
            EffectiveMovieMode::MixedSubscribers.fallback_reason(),
            "mixed-subscribers"
        );
        assert!(!viewer_full_movie_mode(VideoProfile::Movie, false, true));
        assert!(!viewer_full_movie_mode(VideoProfile::Movie, true, false));
        assert!(viewer_full_movie_mode(VideoProfile::Movie, true, true));
    }

    #[test]
    fn the_quality_monitor_names_the_text_profile_only_while_it_applies() {
        let off = EffectiveMovieMode::Off;
        assert_eq!(
            off.effective_profile_label(VideoProfile::Text, true),
            "text"
        );
        assert_eq!(
            off.effective_profile_label(VideoProfile::Text, false),
            "standard"
        );
        assert_eq!(
            off.effective_profile_label(VideoProfile::Standard, true),
            "standard"
        );
        assert_eq!(
            EffectiveMovieMode::Full.effective_profile_label(VideoProfile::Movie, true),
            "movie-full"
        );
    }

    #[test]
    fn text_profile_round_trips_and_is_not_movie() {
        assert_eq!(VideoProfile::from_config("text"), VideoProfile::Text);
        assert_eq!(VideoProfile::Text.config_value(), "text");
        assert_eq!(
            VideoProfile::from_wire_update(VideoProfile::Text.wire_value().into()),
            Some(VideoProfile::Text)
        );
        assert_eq!(
            EffectiveMovieMode::for_request(VideoProfile::Text, true),
            EffectiveMovieMode::Off
        );
        assert_eq!(
            EffectiveMovieMode::for_viewer(VideoProfile::Text, true, true),
            EffectiveMovieMode::Off
        );
    }

    #[test]
    fn text_bitrate_has_a_default_and_bounds() {
        assert_eq!(text_bitrate_kbps(0), TEXT_DEFAULT_BITRATE_KBPS);
        assert_eq!(text_bitrate_kbps(800), 800);
        assert_eq!(text_bitrate_kbps(50), TEXT_MIN_BITRATE_KBPS);
        assert_eq!(text_bitrate_kbps(90_000), TEXT_MAX_BITRATE_KBPS);
    }
}

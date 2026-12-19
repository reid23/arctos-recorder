//! What the examples share.

/// Default settings, with any in `SETTINGS` (key=value,...) replaced.
pub fn settings_from_environment() -> scene_codec::Settings {
    let mut settings = scene_codec::Settings::default();
    for pair in std::env::var("SETTINGS").unwrap_or_default().split(',').filter(|p| !p.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap();
        let value: f32 = value.parse().unwrap();
        match key {
            "quality_scale" => settings.quality_scale = value,
            "noise_threshold" => settings.noise_threshold = value,
            "refresh_threshold" => settings.refresh_threshold = value,
            "skip_error" => settings.skip_error = value,
            "skip_noise" => settings.skip_noise = value,
            "smoothing" => settings.smoothing = value,
            "offset_hysteresis" => settings.offset_hysteresis = value,
            "follow_sway" => settings.follow_sway = value != 0.0,
            _ => panic!("unknown setting {key}"),
        }
    }
    settings
}

/// Frames from one keyframe to the next: `KEYFRAME_INTERVAL`, or a second's worth.
pub fn keyframe_interval() -> usize {
    std::env::var("KEYFRAME_INTERVAL").map_or(56, |value| value.parse().unwrap())
}

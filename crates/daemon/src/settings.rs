use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use platform_superbird::{BRIGHTNESS_PERCENT_RANGE, write_private_file};
use prelude_wireless::access_point::{ChannelWidth, is_supported_channel};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::{CarPlayDock, DaemonConfig, PRESET_COUNT, PresetAction};

const SETTINGS_FILE: &str = "settings.toml";
const MAXIMUM_SETTINGS_BYTES: u64 = 2048;

#[derive(Debug, Error)]
pub enum SettingsError {
    #[error("reading settings failed: {0}")]
    Read(#[source] std::io::Error),
    #[error("writing settings failed: {0}")]
    Write(#[source] std::io::Error),
    #[error("decoding settings failed: {0}")]
    Decode(#[source] toml::de::Error),
    #[error("encoding settings failed: {0}")]
    Encode(#[source] toml::ser::Error),
    #[error("reported DPI is outside the Android Auto range {minimum}..={maximum}")]
    InvalidDpi { minimum: u32, maximum: u32 },
    #[error("brightness {0}% is outside 1..=100%")]
    InvalidBrightness(u8),
    #[error("Wi-Fi channel {0} is not a supported 2.4 GHz or non-DFS 5 GHz channel")]
    InvalidWifiChannel(u8),
    #[error("Wi-Fi channel width {0} MHz is not 20, 40, or 80")]
    InvalidWifiWidth(u16),
    #[error("invalid equalizer settings: {0}")]
    InvalidEqualizer(#[source] prelude_media::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeSettings {
    pub auto_brightness: bool,
    pub brightness_percent: u8,
    pub auto_night_mode: bool,
    pub reported_dpi: u32,
    #[serde(default = "default_original_dpi")]
    pub original_dpi: u32,
    pub dpi_customized: bool,
    pub phone_audio: bool,
    pub carplay_phone_audio: Option<bool>,
    pub carplay_dock: CarPlayDock,
    pub presets: [PresetAction; PRESET_COUNT],
    pub presets_enabled: bool,
    pub equalizer: prelude_media::EqualizerSettings,
    pub wifi_channel: Option<u8>,
    pub wifi_channel_width_mhz: Option<u16>,
}

impl Default for RuntimeSettings {
    fn default() -> Self {
        Self {
            auto_brightness: true,
            brightness_percent: platform_superbird::DEFAULT_BRIGHTNESS_PERCENT,
            auto_night_mode: true,
            reported_dpi: prelude_android_auto_protocol::DEFAULT_VIDEO_DENSITY_DPI,
            original_dpi: prelude_android_auto_protocol::DEFAULT_VIDEO_DENSITY_DPI,
            dpi_customized: false,
            phone_audio: false,
            carplay_phone_audio: None,
            carplay_dock: CarPlayDock::Left,
            presets: PresetAction::DEFAULTS,
            presets_enabled: true,
            equalizer: Default::default(),
            wifi_channel: None,
            wifi_channel_width_mhz: None,
        }
    }
}

fn default_original_dpi() -> u32 {
    prelude_android_auto_protocol::DEFAULT_VIDEO_DENSITY_DPI
}

impl RuntimeSettings {
    pub fn from_config(config: &DaemonConfig) -> Self {
        Self {
            auto_brightness: config.platform.ambient_light.automatic_brightness,
            brightness_percent: config.platform.ambient_light.brightness_percent,
            auto_night_mode: config.platform.ambient_light.automatic_night_mode,
            reported_dpi: config.android_auto.ui_density_dpi,
            original_dpi: config.android_auto.ui_density_dpi,
            dpi_customized: false,
            phone_audio: config.android_auto.disable_audio_output,
            carplay_phone_audio: (config.airplay.disable_audio_output
                != config.android_auto.disable_audio_output)
                .then_some(config.airplay.disable_audio_output),
            carplay_dock: config.airplay.dock,
            presets: config.platform.presets.actions(),
            presets_enabled: config.platform.presets.enabled(),
            equalizer: config.media.equalizer.settings(),
            wifi_channel: Some(config.wireless.channel),
            wifi_channel_width_mhz: Some(config.wireless.channel_width_mhz),
        }
    }

    pub fn wifi_radio(self) -> Option<(u8, ChannelWidth)> {
        Some((
            self.wifi_channel?,
            ChannelWidth::from_mhz(self.wifi_channel_width_mhz?)?,
        ))
    }

    pub fn validate(self) -> Result<Self, SettingsError> {
        self.equalizer
            .validate()
            .map_err(SettingsError::InvalidEqualizer)?;
        if !(prelude_android_auto_protocol::MIN_VIDEO_DENSITY_DPI
            ..=prelude_android_auto_protocol::MAX_VIDEO_DENSITY_DPI)
            .contains(&self.reported_dpi)
            || !(prelude_android_auto_protocol::MIN_VIDEO_DENSITY_DPI
                ..=prelude_android_auto_protocol::MAX_VIDEO_DENSITY_DPI)
                .contains(&self.original_dpi)
        {
            return Err(SettingsError::InvalidDpi {
                minimum: prelude_android_auto_protocol::MIN_VIDEO_DENSITY_DPI,
                maximum: prelude_android_auto_protocol::MAX_VIDEO_DENSITY_DPI,
            });
        }
        if !BRIGHTNESS_PERCENT_RANGE.contains(&self.brightness_percent) {
            return Err(SettingsError::InvalidBrightness(self.brightness_percent));
        }
        if let Some(channel) = self
            .wifi_channel
            .filter(|&channel| !is_supported_channel(channel))
        {
            return Err(SettingsError::InvalidWifiChannel(channel));
        }
        if let Some(width) = self
            .wifi_channel_width_mhz
            .filter(|&width| ChannelWidth::from_mhz(width).is_none())
        {
            return Err(SettingsError::InvalidWifiWidth(width));
        }
        Ok(self)
    }

    pub fn apply_to_config(self, config: &mut DaemonConfig) -> Result<(), SettingsError> {
        let settings = self.validate()?;
        config
            .media
            .equalizer
            .set(settings.equalizer)
            .map_err(SettingsError::InvalidEqualizer)?;
        config.platform.presets.set(settings.presets);
        config
            .platform
            .presets
            .set_enabled(settings.presets_enabled);
        settings.apply_to_config_preserving_live_edits(config)
    }

    pub fn share_phone_audio(&mut self, phone_audio: bool) {
        self.phone_audio = phone_audio;
        self.carplay_phone_audio = None;
    }

    pub fn apply_to_config_preserving_live_edits(
        self,
        config: &mut DaemonConfig,
    ) -> Result<(), SettingsError> {
        let settings = self.validate()?;
        config.platform.ambient_light.automatic_brightness = settings.auto_brightness;
        config.platform.ambient_light.brightness_percent = settings.brightness_percent;
        config.platform.ambient_light.automatic_night_mode = settings.auto_night_mode;
        config.android_auto.ui_density_dpi = settings.reported_dpi;
        config.airplay.disable_audio_output =
            settings.carplay_phone_audio.unwrap_or(settings.phone_audio);
        config.android_auto.disable_audio_output = settings.phone_audio;
        config.airplay.dock = settings.carplay_dock;
        if let Some(channel) = settings.wifi_channel {
            config.wireless.channel = channel;
        }
        if let Some(width) = settings.wifi_channel_width_mhz {
            config.wireless.channel_width_mhz = width;
        }
        let dpi_customized =
            settings.dpi_customized || settings.reported_dpi != settings.original_dpi;
        if dpi_customized {
            config.airplay.display_width_physical_mm =
                pixels_to_millimeters(800, settings.reported_dpi);
            config.airplay.display_height_physical_mm =
                pixels_to_millimeters(480, settings.reported_dpi);
        }
        Ok(())
    }

    pub fn load(state_dir: &Path, defaults: Self) -> Result<Self, SettingsError> {
        let path = state_dir.join(SETTINGS_FILE);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return defaults.validate();
            }
            Err(error) => return Err(SettingsError::Read(error)),
        };
        if !metadata.file_type().is_file()
            || metadata.file_type().is_symlink()
            || metadata.len() > MAXIMUM_SETTINGS_BYTES
            || metadata.permissions().mode() & 0o077 != 0
        {
            return defaults.validate();
        }
        let input = fs::read_to_string(path).map_err(SettingsError::Read)?;
        let mut settings = toml::from_str::<Self>(&input).map_err(SettingsError::Decode)?;
        settings.wifi_channel = settings.wifi_channel.or(defaults.wifi_channel);
        settings.wifi_channel_width_mhz = settings
            .wifi_channel_width_mhz
            .or(defaults.wifi_channel_width_mhz);
        settings.validate()
    }

    pub fn persist(self, state_dir: &Path) -> Result<(), SettingsError> {
        let settings = self.validate()?;
        fs::create_dir_all(state_dir).map_err(SettingsError::Write)?;
        let mut contents = toml::to_string(&settings).map_err(SettingsError::Encode)?;
        contents.push('\n');
        write_private_file(&state_dir.join(SETTINGS_FILE), contents.as_bytes())
            .map_err(SettingsError::Write)
    }
}

fn pixels_to_millimeters(pixels: u32, dpi: u32) -> u16 {
    ((f64::from(pixels) * 25.4 / f64::from(dpi))
        .round()
        .clamp(1.0, 2_000.0)) as u16
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt, symlink};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn settings_round_trip_atomically_and_privately() {
        let directory = TempDir::new().expect("state directory");
        let settings = RuntimeSettings {
            auto_brightness: false,
            brightness_percent: 35,
            auto_night_mode: true,
            reported_dpi: 220,
            original_dpi: 170,
            dpi_customized: true,
            phone_audio: true,
            carplay_phone_audio: Some(false),
            carplay_dock: CarPlayDock::Bottom,
            presets: [
                PresetAction::VoiceAssistant,
                PresetAction::AnswerCall,
                PresetAction::EndCall,
                PresetAction::None,
            ],
            presets_enabled: false,
            equalizer: prelude_media::EqualizerSettings {
                enabled: true,
                bands_half_db: [24; 10],
                preamp_half_db: -48,
            },
            wifi_channel: Some(149),
            wifi_channel_width_mhz: Some(40),
        };
        settings.persist(directory.path()).expect("persist");
        assert_eq!(
            RuntimeSettings::load(directory.path(), RuntimeSettings::default()).expect("load"),
            settings
        );
        assert_eq!(
            fs::metadata(directory.path().join(SETTINGS_FILE))
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn equalizer_legacy_validation_and_maximum_file_size() {
        let legacy: RuntimeSettings = toml::from_str("reported_dpi = 200\n").expect("legacy");
        assert_eq!(
            legacy.equalizer,
            prelude_media::EqualizerSettings::default()
        );
        let mut settings = RuntimeSettings {
            reported_dpi: prelude_android_auto_protocol::MAX_VIDEO_DENSITY_DPI,
            original_dpi: prelude_android_auto_protocol::MAX_VIDEO_DENSITY_DPI,
            equalizer: prelude_media::EqualizerSettings {
                enabled: true,
                bands_half_db: [-24; 10],
                preamp_half_db: -48,
            },
            wifi_channel: Some(149),
            wifi_channel_width_mhz: Some(80),
            ..Default::default()
        };
        assert!(
            toml::to_string(&settings).expect("encode").len() < MAXIMUM_SETTINGS_BYTES as usize
        );
        settings.equalizer.preamp_half_db = 25;
        assert!(matches!(
            settings.validate(),
            Err(SettingsError::InvalidEqualizer(_))
        ));
    }

    #[test]
    fn disabled_equalizer_roundtrips_the_saved_curve_and_shared_config_keeps_latest() {
        let directory = TempDir::new().expect("directory");
        let saved = prelude_media::EqualizerSettings {
            enabled: false,
            bands_half_db: [-24, 24, 0, 1, 2, 3, 4, 5, 6, 7],
            preamp_half_db: -48,
        };
        let settings = RuntimeSettings {
            equalizer: saved,
            ..Default::default()
        };
        settings.persist(directory.path()).expect("save");
        let loaded = RuntimeSettings::load(directory.path(), Default::default()).expect("load");
        assert_eq!(loaded.equalizer, saved);
        let mut config = DaemonConfig::default();
        let before_session = config.media.clone();
        loaded.apply_to_config(&mut config).expect("apply");
        assert_eq!(before_session.equalizer.settings(), saved);
        let mut next = loaded;
        next.equalizer.enabled = true;
        next.apply_to_config(&mut config).expect("rebuild");
        assert!(before_session.equalizer.settings().enabled);
        assert_eq!(
            config.media.clone().equalizer.settings().bands_half_db,
            saved.bands_half_db
        );
    }

    #[test]
    fn stale_restart_snapshot_does_not_revert_a_later_live_equalizer_edit() {
        let mut config = DaemonConfig::default();
        let snapshot = RuntimeSettings {
            phone_audio: true,
            ..Default::default()
        };
        let latest = prelude_media::EqualizerSettings {
            enabled: true,
            bands_half_db: [7; 10],
            preamp_half_db: -20,
        };
        let existing_session = config.media.clone();
        config
            .media
            .equalizer
            .set(latest)
            .expect("live edit after event queued");
        let live_presets = config.platform.presets.clone();
        live_presets.set([PresetAction::Home; PRESET_COUNT]);
        live_presets.set_enabled(false);
        snapshot
            .apply_to_config_preserving_live_edits(&mut config)
            .expect("runtime rebuild");
        assert_eq!(live_presets.actions(), [PresetAction::Home; PRESET_COUNT]);
        assert!(!live_presets.enabled());
        snapshot.apply_to_config(&mut config).expect("startup");
        assert_eq!(live_presets.actions(), snapshot.presets);
        assert!(live_presets.enabled());
        config.media.equalizer.set(latest).expect("latest curve");
        assert!(config.airplay.disable_audio_output);
        assert_eq!(config.media.equalizer.settings(), latest);
        assert_eq!(existing_session.equalizer.settings(), latest);
    }

    #[test]
    fn missing_or_unsafe_settings_use_defaults() {
        let directory = TempDir::new().expect("state directory");
        let defaults = RuntimeSettings {
            auto_brightness: false,
            ..RuntimeSettings::default()
        };
        assert_eq!(
            RuntimeSettings::load(directory.path(), defaults).expect("missing"),
            defaults
        );

        fs::write(directory.path().join("target"), "reported_dpi = 240\n").expect("target");
        symlink(
            directory.path().join("target"),
            directory.path().join(SETTINGS_FILE),
        )
        .expect("symlink");
        assert_eq!(
            RuntimeSettings::load(directory.path(), defaults).expect("unsafe"),
            defaults
        );
    }

    #[test]
    fn out_of_range_dpi_is_rejected() {
        let settings = RuntimeSettings {
            reported_dpi: prelude_android_auto_protocol::MAX_VIDEO_DENSITY_DPI + 1,
            ..RuntimeSettings::default()
        };
        assert!(matches!(
            settings.validate(),
            Err(SettingsError::InvalidDpi { .. })
        ));
    }

    #[test]
    fn customized_dpi_updates_both_projection_protocols() {
        let mut config = DaemonConfig::default();
        RuntimeSettings {
            reported_dpi: 170,
            dpi_customized: true,
            ..RuntimeSettings::default()
        }
        .apply_to_config(&mut config)
        .expect("apply settings");
        assert_eq!(config.android_auto.ui_density_dpi, 170);
        assert_eq!(config.airplay.display_width_physical_mm, 120);
        assert_eq!(config.airplay.display_height_physical_mm, 72);
    }

    #[test]
    fn phone_audio_disables_audio_output_for_both_projection_protocols() {
        let mut config = DaemonConfig::default();
        RuntimeSettings {
            phone_audio: true,
            ..RuntimeSettings::default()
        }
        .apply_to_config(&mut config)
        .expect("apply settings");
        assert!(config.airplay.disable_audio_output);
        assert!(config.android_auto.disable_audio_output);

        RuntimeSettings::default()
            .apply_to_config(&mut config)
            .expect("apply settings");
        assert!(!config.airplay.disable_audio_output);
        assert!(!config.android_auto.disable_audio_output);
    }

    #[test]
    fn carplay_dock_is_applied_and_defaults_to_left_for_legacy_settings() {
        let legacy: RuntimeSettings = toml::from_str("reported_dpi = 200\n").expect("legacy");
        assert_eq!(legacy.carplay_dock, CarPlayDock::Left);
        let decoded: RuntimeSettings =
            toml::from_str("carplay_dock = \"right\"\n").expect("decode");
        assert_eq!(decoded.carplay_dock, CarPlayDock::Right);
        let mut config = DaemonConfig::default();
        for dock in CarPlayDock::ALL {
            RuntimeSettings {
                carplay_dock: dock,
                ..RuntimeSettings::default()
            }
            .apply_to_config(&mut config)
            .expect("apply settings");
            assert_eq!(config.airplay.dock, dock);
        }
    }

    #[test]
    fn presets_are_applied_live_and_default_to_the_legacy_layout() {
        let legacy: RuntimeSettings = toml::from_str("reported_dpi = 200\n").expect("legacy");
        assert_eq!(legacy.presets, PresetAction::DEFAULTS);
        let decoded: RuntimeSettings =
            toml::from_str("presets = [\"home\", \"back\", \"voice_assistant\", \"end_call\"]\n")
                .expect("decode");
        let mut config = DaemonConfig::default();
        let shared = config.platform.presets.clone();
        decoded
            .apply_to_config(&mut config)
            .expect("apply settings");
        assert_eq!(shared.actions(), decoded.presets);
        assert!(shared.enabled());
        assert!(toml::from_str::<RuntimeSettings>("presets = [\"home\"]\n").is_err());
        assert!(
            toml::from_str::<RuntimeSettings>("presets = [\"x\", \"x\", \"x\", \"x\"]\n").is_err()
        );
    }

    #[test]
    fn disabled_presets_are_applied_live_and_default_to_enabled() {
        let legacy: RuntimeSettings = toml::from_str("reported_dpi = 200\n").expect("legacy");
        assert!(legacy.presets_enabled);
        let mut config = DaemonConfig::default();
        let shared = config.platform.presets.clone();
        let settings: RuntimeSettings =
            toml::from_str("presets_enabled = false\n").expect("decode");
        settings.apply_to_config(&mut config).expect("apply");
        assert_eq!(
            shared.action(platform_superbird::LocalPreset::ONE),
            PresetAction::None
        );
        assert!(!RuntimeSettings::from_config(&config).presets_enabled);
        RuntimeSettings::default()
            .apply_to_config(&mut config)
            .expect("apply");
        assert_eq!(
            shared.action(platform_superbird::LocalPreset::ONE),
            PresetAction::PreviousTrack
        );
    }

    #[test]
    fn manual_brightness_is_validated_and_applied() {
        let legacy: RuntimeSettings = toml::from_str("auto_brightness = false\n").expect("legacy");
        assert_eq!(
            legacy.brightness_percent,
            platform_superbird::DEFAULT_BRIGHTNESS_PERCENT
        );
        for brightness_percent in [0, 101] {
            assert!(matches!(
                RuntimeSettings {
                    brightness_percent,
                    ..RuntimeSettings::default()
                }
                .validate(),
                Err(SettingsError::InvalidBrightness(_))
            ));
        }
        let mut config = DaemonConfig::default();
        RuntimeSettings {
            auto_brightness: false,
            brightness_percent: 40,
            ..RuntimeSettings::default()
        }
        .apply_to_config(&mut config)
        .expect("apply settings");
        assert!(!config.platform.ambient_light.automatic_brightness);
        assert_eq!(config.platform.ambient_light.brightness_percent, 40);
    }

    #[test]
    fn settings_with_retired_options_keep_every_current_choice() {
        let directory = TempDir::new().expect("state directory");
        let path = directory.path().join(SETTINGS_FILE);
        fs::write(
            &path,
            "phone_audio = true\nlow_latency_music = true\ncarplay_dock = \"bottom\"\n\
             presets = [\"home\", \"back\", \"voice_assistant\", \"end_call\"]\n",
        )
        .expect("settings from an older build");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("permissions");
        let settings =
            RuntimeSettings::load(directory.path(), RuntimeSettings::default()).expect("load");
        assert!(settings.phone_audio);
        assert_eq!(settings.carplay_dock, CarPlayDock::Bottom);
        assert_eq!(settings.presets[2], PresetAction::VoiceAssistant);
        settings.persist(directory.path()).expect("persist");
        assert!(
            !fs::read_to_string(&path)
                .expect("rewritten settings")
                .contains("low_latency_music")
        );
    }

    #[test]
    fn settings_without_phone_audio_keep_the_usb_dac() {
        let settings: RuntimeSettings = toml::from_str("reported_dpi = 200\n").expect("decode");
        assert!(!settings.phone_audio);
    }

    #[test]
    fn legacy_settings_keep_the_configured_wifi_radio() {
        let directory = TempDir::new().expect("state directory");
        let path = directory.path().join(SETTINGS_FILE);
        fs::write(&path, "reported_dpi = 200\n").expect("legacy settings");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("permissions");
        let mut config = DaemonConfig::default();
        config.wireless.channel = 44;
        let settings =
            RuntimeSettings::load(directory.path(), RuntimeSettings::from_config(&config))
                .expect("load");
        assert_eq!(settings.reported_dpi, 200);
        assert_eq!(settings.wifi_radio(), Some((44, ChannelWidth::Mhz20)));
    }

    #[test]
    fn wifi_radio_is_validated_and_applied() {
        for settings in [
            RuntimeSettings {
                wifi_channel: Some(52),
                ..RuntimeSettings::default()
            },
            RuntimeSettings {
                wifi_channel_width_mhz: Some(160),
                ..RuntimeSettings::default()
            },
        ] {
            assert!(settings.validate().is_err(), "{settings:?}");
        }
        let mut config = DaemonConfig::default();
        RuntimeSettings {
            wifi_channel: Some(11),
            wifi_channel_width_mhz: Some(40),
            ..RuntimeSettings::default()
        }
        .apply_to_config(&mut config)
        .expect("apply settings");
        assert_eq!(config.wireless.channel, 11);
        assert_eq!(config.wireless.channel_width_mhz, 40);
    }

    #[test]
    fn changed_dpi_updates_carplay_for_legacy_settings_without_customized_flag() {
        let mut config = DaemonConfig::default();
        RuntimeSettings {
            reported_dpi: 220,
            original_dpi: 170,
            dpi_customized: false,
            ..RuntimeSettings::default()
        }
        .apply_to_config(&mut config)
        .expect("apply settings");

        assert_eq!(config.android_auto.ui_density_dpi, 220);
        assert_eq!(config.airplay.display_width_physical_mm, 92);
        assert_eq!(config.airplay.display_height_physical_mm, 55);
    }

    #[test]
    fn different_audio_defaults_survive_until_the_shared_toggle_is_used() {
        for (carplay, android_auto) in [(true, false), (false, true)] {
            let mut base = DaemonConfig::default();
            base.airplay.disable_audio_output = carplay;
            base.android_auto.disable_audio_output = android_auto;
            let directory = TempDir::new().expect("state directory");
            let defaults = RuntimeSettings::from_config(&base);
            assert_eq!(defaults.phone_audio, android_auto);

            RuntimeSettings {
                brightness_percent: 40,
                ..defaults
            }
            .persist(directory.path())
            .expect("unrelated save");
            let mut loaded = RuntimeSettings::load(directory.path(), defaults).expect("load");
            let mut config = base.clone();
            loaded.apply_to_config(&mut config).expect("apply");
            assert_eq!(config.airplay.disable_audio_output, carplay);
            assert_eq!(config.android_auto.disable_audio_output, android_auto);

            loaded.share_phone_audio(false);
            loaded.persist(directory.path()).expect("shared choice");
            RuntimeSettings::load(directory.path(), defaults)
                .expect("reload")
                .apply_to_config(&mut config)
                .expect("apply shared");
            assert!(!config.airplay.disable_audio_output);
            assert!(!config.android_auto.disable_audio_output);
        }
    }
}

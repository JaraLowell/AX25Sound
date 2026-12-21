use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Speed {
    // Keep legacy mode names for compatibility with older releases.
    #[serde(rename = "Hf300", alias = "Afsk300")]
    Afsk300,
    Afsk600,
    #[default]
    #[serde(rename = "Vhf1200", alias = "Afsk1200")]
    Afsk1200,
    Afsk2400,
}

impl Speed {
    pub fn baud(self) -> u32 {
        match self {
            Self::Afsk300 => 300,
            Self::Afsk600 => 600,
            Self::Afsk1200 => 1200,
            Self::Afsk2400 => 2400,
        }
    }

    pub fn tones(self) -> (f64, f64) {
        match self {
            Self::Afsk300 => (1600.0, 1800.0),
            Self::Afsk600 => (1475.0, 1925.0),
            Self::Afsk1200 => (1200.0, 2200.0),
            Self::Afsk2400 => (797.5, 2602.5),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Afsk300 => "AFSK 300bps",
            Self::Afsk600 => "AFSK 600bps",
            Self::Afsk1200 => "AFSK 1200bps",
            Self::Afsk2400 => "AFSK 2400bps",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum PttLine {
    #[default]
    Rts,
    Dtr,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxFormat {
    #[default]
    Ax25,
    Il2pCrc,
}

impl TxFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ax25 => "AX.25",
            Self::Il2pCrc => "IL2P+CRC",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CustomFilter {
    pub low_hz: u32,
    pub high_hz: u32,
    pub sharp: bool,
}

impl CustomFilter {
    pub fn validate(self) -> Result<()> {
        if self.low_hz < 1 || self.low_hz >= self.high_hz || self.high_hz > 20_000 {
            bail!("Custom filter requires 1 <= low < high <= 20000 Hz");
        }
        Ok(())
    }

    pub fn validate_rate(self, input_rate: u32) -> Result<()> {
        self.validate()?;
        if u64::from(self.high_hz) * 2 >= u64::from(input_rate) {
            bail!("Custom filter high cutoff must be below half the input sample rate");
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomFilters {
    #[serde(rename = "hf300", alias = "afsk300")]
    pub afsk300: CustomFilter,
    pub afsk600: CustomFilter,
    #[serde(rename = "vhf1200", alias = "afsk1200")]
    pub afsk1200: CustomFilter,
    pub afsk2400: CustomFilter,
}

impl Default for CustomFilters {
    fn default() -> Self {
        Self {
            afsk300: CustomFilter {
                low_hz: 1200,
                high_hz: 2200,
                sharp: false,
            },
            afsk600: CustomFilter {
                low_hz: 1200,
                high_hz: 2200,
                sharp: false,
            },
            afsk1200: CustomFilter {
                low_hz: 500,
                high_hz: 3000,
                sharp: false,
            },
            afsk2400: CustomFilter {
                low_hz: 150,
                high_hz: 6000,
                sharp: false,
            },
        }
    }
}

impl CustomFilters {
    pub fn get(&self, speed: Speed) -> CustomFilter {
        match speed {
            Speed::Afsk300 => self.afsk300,
            Speed::Afsk600 => self.afsk600,
            Speed::Afsk1200 => self.afsk1200,
            Speed::Afsk2400 => self.afsk2400,
        }
    }

    pub fn set(&mut self, speed: Speed, filter: CustomFilter) {
        match speed {
            Speed::Afsk300 => self.afsk300 = filter,
            Speed::Afsk600 => self.afsk600 = filter,
            Speed::Afsk1200 => self.afsk1200 = filter,
            Speed::Afsk2400 => self.afsk2400 = filter,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum RxFilter {
    #[default]
    Off,
    Bandpass,
    Sharp,
    Custom(CustomFilter),
}

impl RxFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Bandpass => "Band-pass",
            Self::Sharp => "Sharper band-pass",
            Self::Custom(_) => "Custom band-pass",
        }
    }
}

impl<'de> Deserialize<'de> for RxFilter {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Stored {
            Legacy(bool),
            Current(Current),
        }
        #[derive(Deserialize)]
        enum Current {
            Off,
            Bandpass,
            Sharp,
            Custom(CustomFilter),
        }
        Ok(match Stored::deserialize(deserializer)? {
            Stored::Legacy(false) | Stored::Current(Current::Off) => Self::Off,
            Stored::Legacy(true) | Stored::Current(Current::Bandpass) => Self::Bandpass,
            Stored::Current(Current::Sharp) => Self::Sharp,
            Stored::Current(Current::Custom(filter)) => Self::Custom(filter),
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub kiss_port: u16,
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub input_channel: usize,
    pub output_channel: usize,
    pub speed: Speed,
    pub tx_format: TxFormat,
    pub receive_only: bool,
    pub repair_ax25: bool,
    pub rx_bandpass: RxFilter,
    pub custom_filters: CustomFilters,
    pub waterfall_refresh_ms: u64,
    pub waterfall_enabled: bool,
    pub serial_port: Option<String>,
    pub ptt_line: PttLine,
    pub ptt_inverted: bool,
    pub tx_level: f32,
    pub tx_delay_ms: u32,
    pub tx_tail_ms: u32,
    pub persistence: u8,
    pub slot_ms: u32,
    pub dcd_threshold: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            kiss_port: 8001,
            input_device: None,
            output_device: None,
            input_channel: 0,
            output_channel: 0,
            speed: Speed::Afsk1200,
            tx_format: TxFormat::Ax25,
            receive_only: false,
            repair_ax25: true,
            rx_bandpass: RxFilter::Off,
            custom_filters: CustomFilters::default(),
            waterfall_refresh_ms: 75,
            waterfall_enabled: true,
            serial_port: None,
            ptt_line: PttLine::Rts,
            ptt_inverted: false,
            tx_level: 0.35,
            tx_delay_ms: 300,
            tx_tail_ms: 100,
            persistence: 63,
            slot_ms: 100,
            dcd_threshold: 30,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        if self.kiss_port == 0 {
            bail!("KISS TCP port must be between 1 and 65535");
        }
        for speed in [
            Speed::Afsk300,
            Speed::Afsk600,
            Speed::Afsk1200,
            Speed::Afsk2400,
        ] {
            self.custom_filters.get(speed).validate()?;
        }
        if let RxFilter::Custom(filter) = self.rx_bandpass {
            filter.validate()?;
            if filter != self.custom_filters.get(self.speed) {
                bail!("Selected custom filter does not match the saved filter for this mode");
            }
        }
        if !self.tx_level.is_finite() || !(0.0..=1.0).contains(&self.tx_level) {
            bail!("TX level must be between 0 and 1");
        }
        if !(5..=95).contains(&self.dcd_threshold) {
            bail!("DCD threshold must be between 5 and 95 percent");
        }
        if ![75, 150, 250].contains(&self.waterfall_refresh_ms) {
            bail!("Waterfall refresh must be 75, 150 or 250 ms");
        }
        if self.tx_delay_ms > 10_000 || self.tx_tail_ms > 10_000 {
            bail!("TX delay and tail must be at most 10000 ms");
        }
        if !(10..=2550).contains(&self.slot_ms) {
            bail!("Slot time must be between 10 and 2550 ms");
        }
        Ok(())
    }

    pub fn validate_audio_rates(&self, input_rate: u32, output_rate: u32) -> Result<()> {
        if let RxFilter::Custom(filter) = self.rx_bandpass {
            filter.validate_rate(input_rate)?;
        }
        if self.speed == Speed::Afsk2400
            && (input_rate < 22_050 || (!self.receive_only && output_rate < 22_050))
        {
            bail!("2400 baud AFSK requires audio sample rates of at least 22050 Hz");
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self> {
        match std::fs::read(path) {
            Ok(data) => {
                let settings: Self = serde_json::from_slice(&data)
                    .with_context(|| format!("Invalid settings in {}", path.display()))?;
                settings.validate()?;
                Ok(settings)
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error).context("Cannot read settings"),
        }
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let parent = path
            .parent()
            .context("Settings path must have a parent directory")?;
        std::fs::create_dir_all(parent).context("Cannot create settings directory")?;
        let data = serde_json::to_vec_pretty(self)?;
        let mut temporary = tempfile::NamedTempFile::new_in(parent)
            .context("Cannot create temporary settings file")?;
        temporary
            .write_all(&data)
            .context("Cannot write settings")?;
        temporary
            .as_file()
            .sync_all()
            .context("Cannot flush settings")?;
        temporary
            .persist(path)
            .context("Cannot replace settings file")?;
        Ok(())
    }
}

pub fn settings_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("org", "AX25Sound", "AX25Sound")
        .context("Cannot locate the user configuration directory")?;
    Ok(dirs.config_dir().join("settings.json"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kiss_port_defaults_for_old_settings_and_round_trips() {
        let mut settings: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!(settings.kiss_port, 8001);
        settings.kiss_port = 65535;
        let restored: Settings =
            serde_json::from_str(&serde_json::to_string(&settings).unwrap()).unwrap();
        assert_eq!(restored.kiss_port, 65535);
        assert!(restored.validate().is_ok());
        settings.kiss_port = 0;
        assert!(settings.validate().is_err());
    }

    #[test]
    fn custom_filters_round_trip_per_mode_and_validate_sample_rate() {
        let mut settings = Settings::default();
        let filter = CustomFilter {
            low_hz: 600,
            high_hz: 2800,
            sharp: true,
        };
        settings.custom_filters.set(Speed::Afsk1200, filter);
        settings.rx_bandpass = RxFilter::Custom(filter);
        let json = serde_json::to_string(&settings).unwrap();
        let decoded: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded, settings);
        assert_ne!(decoded.custom_filters.get(Speed::Afsk300), filter);
        assert!(decoded.validate_audio_rates(8000, 8000).is_ok());
        assert!(decoded.validate_audio_rates(5600, 8000).is_err());
        assert!(
            CustomFilter {
                low_hz: 3000,
                high_hz: 3000,
                sharp: false
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn old_settings_keep_their_filter_and_get_custom_defaults() {
        for (json, expected) in [
            (r#"{"rx_bandpass":true}"#, RxFilter::Bandpass),
            (r#"{"rx_bandpass":"Sharp"}"#, RxFilter::Sharp),
        ] {
            let settings: Settings = serde_json::from_str(json).unwrap();
            assert_eq!(settings.rx_bandpass, expected);
            assert_eq!(settings.custom_filters, CustomFilters::default());
            settings.validate().unwrap();
        }
    }

    #[test]
    fn renamed_afsk_modes_preserve_old_settings_and_custom_filters() {
        let filter = CustomFilter {
            low_hz: 700,
            high_hz: 2800,
            sharp: true,
        };
        for (old_mode, new_mode, old_key, new_key, speed) in [
            ("Hf300", "Afsk300", "hf300", "afsk300", Speed::Afsk300),
            (
                "Vhf1200",
                "Afsk1200",
                "vhf1200",
                "afsk1200",
                Speed::Afsk1200,
            ),
        ] {
            for (mode, key) in [(old_mode, old_key), (new_mode, new_key)] {
                let mut custom = serde_json::Map::new();
                custom.insert(key.into(), serde_json::to_value(filter).unwrap());
                let saved = serde_json::json!({
                    "speed": mode,
                    "rx_bandpass": { "Custom": filter },
                    "custom_filters": custom,
                });
                let settings: Settings = serde_json::from_value(saved).unwrap();
                settings.validate().unwrap();
                assert_eq!(settings.speed, speed);
                assert_eq!(settings.custom_filters.get(speed), filter);
                let output = serde_json::to_value(&settings).unwrap();
                assert_eq!(output["speed"], old_mode);
                assert_eq!(
                    output["custom_filters"][old_key],
                    serde_json::to_value(filter).unwrap()
                );
                assert!(output["custom_filters"].get(new_key).is_none());
            }
        }
    }

    #[test]
    fn afsk_2400_rejects_low_audio_rates() {
        let mut settings = Settings {
            speed: Speed::Afsk2400,
            ..Settings::default()
        };
        assert!(settings.validate_audio_rates(22_050, 48_000).is_ok());
        assert!(settings.validate_audio_rates(16_000, 48_000).is_err());
        assert!(settings.validate_audio_rates(48_000, 16_000).is_err());
        settings.receive_only = true;
        assert!(settings.validate_audio_rates(48_000, 16_000).is_ok());
    }
}

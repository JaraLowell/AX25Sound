use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::{
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum Speed {
    Hf300,
    #[default]
    Vhf1200,
}

impl Speed {
    pub fn baud(self) -> u32 {
        match self {
            Self::Hf300 => 300,
            Self::Vhf1200 => 1200,
        }
    }

    pub fn tones(self) -> (f64, f64) {
        match self {
            Self::Hf300 => (1600.0, 1800.0),
            Self::Vhf1200 => (1200.0, 2200.0),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Hf300 => "300 baud (HF)",
            Self::Vhf1200 => "1200 baud (VHF/UHF)",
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub enum RxFilter {
    #[default]
    Off,
    Bandpass,
    Sharp,
}

impl RxFilter {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Bandpass => "Band-pass",
            Self::Sharp => "Sharper band-pass",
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
        }
        Ok(match Stored::deserialize(deserializer)? {
            Stored::Legacy(false) | Stored::Current(Current::Off) => Self::Off,
            Stored::Legacy(true) | Stored::Current(Current::Bandpass) => Self::Bandpass,
            Stored::Current(Current::Sharp) => Self::Sharp,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub input_device: Option<String>,
    pub output_device: Option<String>,
    pub input_channel: usize,
    pub output_channel: usize,
    pub speed: Speed,
    pub tx_format: TxFormat,
    pub receive_only: bool,
    pub repair_ax25: bool,
    pub rx_bandpass: RxFilter,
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
            input_device: None,
            output_device: None,
            input_channel: 0,
            output_channel: 0,
            speed: Speed::Vhf1200,
            tx_format: TxFormat::Ax25,
            receive_only: false,
            repair_ax25: true,
            rx_bandpass: RxFilter::Off,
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
    fn rejects_invalid_persisted_settings() {
        let mut settings = Settings {
            tx_level: f32::NAN,
            ..Settings::default()
        };
        assert!(settings.validate().is_err());
        settings.tx_level = 0.4;
        settings.slot_ms = 0;
        assert!(settings.validate().is_err());
        settings.slot_ms = 100;
        for threshold in [0, 4, 96, 255] {
            settings.dcd_threshold = threshold;
            assert!(settings.validate().is_err());
        }
        settings.dcd_threshold = 30;
        for refresh in [0, 74, 76, 151, 251] {
            settings.waterfall_refresh_ms = refresh;
            assert!(settings.validate().is_err());
        }
    }

    #[test]
    fn saves_replaces_and_reloads_device_settings_without_clobbering_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config").join("settings.json");
        assert_eq!(Settings::load(&path).unwrap(), Settings::default());
        let mut settings = Settings {
            input_device: Some("USB radio input".into()),
            serial_port: Some("COM5".into()),
            speed: Speed::Hf300,
            tx_format: TxFormat::Il2pCrc,
            receive_only: true,
            repair_ax25: false,
            rx_bandpass: RxFilter::Sharp,
            waterfall_refresh_ms: 250,
            dcd_threshold: 42,
            ..Settings::default()
        };
        for refresh in [75, 150, 250] {
            settings.waterfall_refresh_ms = refresh;
            settings.save(&path).unwrap();
            assert_eq!(Settings::load(&path).unwrap(), settings);
        }
        settings.waterfall_enabled = false;
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), settings);
        settings.ptt_inverted = true;
        settings.save(&path).unwrap();
        assert_eq!(Settings::load(&path).unwrap(), settings);
        let valid = std::fs::read(&path).unwrap();
        let mut legacy: serde_json::Value = serde_json::from_slice(&valid).unwrap();
        legacy.as_object_mut().unwrap().remove("repair_ax25");
        legacy.as_object_mut().unwrap().remove("rx_bandpass");
        legacy.as_object_mut().unwrap().remove("dcd_threshold");
        legacy
            .as_object_mut()
            .unwrap()
            .remove("waterfall_refresh_ms");
        legacy.as_object_mut().unwrap().remove("waterfall_enabled");
        legacy["squelch_db"] = serde_json::json!(-16.0);
        std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let migrated = Settings::load(&path).unwrap();
        assert!(migrated.repair_ax25);
        assert_eq!(migrated.rx_bandpass, RxFilter::Off);
        assert_eq!(migrated.dcd_threshold, 30);
        assert_eq!(migrated.waterfall_refresh_ms, 75);
        assert!(migrated.waterfall_enabled);
        assert_eq!(migrated.input_device, settings.input_device);
        assert_eq!(migrated.speed, settings.speed);
        for (legacy_filter, expected) in [(false, RxFilter::Off), (true, RxFilter::Bandpass)] {
            legacy["rx_bandpass"] = serde_json::json!(legacy_filter);
            std::fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
            assert_eq!(Settings::load(&path).unwrap().rx_bandpass, expected);
        }
        std::fs::write(&path, &valid).unwrap();
        settings.slot_ms = 0;
        assert!(settings.save(&path).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), valid);
        std::fs::write(&path, b"not JSON").unwrap();
        assert!(Settings::load(&path).is_err());
    }
}

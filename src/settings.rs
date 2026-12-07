//! Persistent user preferences saved as tiny JSON in `%APPDATA%\ScreenRecorder\settings.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::util::default_videos_dir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    High,
    Balanced,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum CaptureResolution {
    #[default]
    P1080,
    P1440,
    Native,
}

impl CaptureResolution {
    pub fn max_height(self) -> Option<i32> {
        match self {
            Self::P1080 => Some(1080),
            Self::P1440 => Some(1440),
            Self::Native => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::Native => "Native",
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::P1080 => Self::P1440,
            Self::P1440 => Self::Native,
            Self::Native => Self::P1080,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub monitor_index: usize,
    pub fps: u32,
    pub quality: QualityPreset,
    #[serde(default)]
    pub resolution: CaptureResolution,
    pub capture_system_audio: bool,
    pub capture_mic: bool,
    pub auto_cut_alt_tab: bool,
    pub hide_from_capture: bool,
    pub auto_copy_discord: bool,
    pub save_dir: PathBuf,
    #[serde(default)]
    pub cached_encoder: Option<String>,
    /// Whether Intel Quick Sync worked in the last encoder probe (enables 60 fps GPU capture).
    #[serde(default)]
    pub cached_qsv: Option<bool>,
    /// The close button hides the window to the tray instead of quitting.
    #[serde(default)]
    pub minimize_to_tray: bool,
    /// Launch with only the tray icon showing.
    #[serde(default)]
    pub start_minimized: bool,
    /// The one-time "still running in the tray" notification was shown.
    #[serde(default)]
    pub tray_hint_shown: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            monitor_index: 0,
            fps: 60,
            quality: QualityPreset::High,
            resolution: CaptureResolution::P1080,
            capture_system_audio: true,
            capture_mic: false,
            auto_cut_alt_tab: true,
            hide_from_capture: true,
            auto_copy_discord: true,
            save_dir: default_videos_dir(),
            cached_encoder: None,
            cached_qsv: None,
            minimize_to_tray: false,
            start_minimized: false,
            tray_hint_shown: false,
        }
    }
}

impl Settings {
    fn config_path() -> PathBuf {
        let base = std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir());
        let dir = base.join("ScreenRecorder");
        let _ = std::fs::create_dir_all(&dir);
        dir.join("settings.json")
    }

    pub fn load() -> Self {
        let path = Self::config_path();
        let mut s = std::fs::read_to_string(&path)
            .map(|data| Self::from_json_lenient(&data))
            .unwrap_or_default();
        if !s.save_dir.exists() {
            let _ = std::fs::create_dir_all(&s.save_dir);
        }
        if s.fps != 30 && s.fps != 60 {
            s.fps = 60;
        }
        s
    }

    /// Parse settings, keeping every field that's valid: a bad or missing field falls back to
    /// its default instead of resetting everything.
    pub fn from_json_lenient(data: &str) -> Self {
        // Notepad and PowerShell 5 save UTF-8 with a BOM, which serde_json rejects.
        let data = data.strip_prefix('\u{feff}').unwrap_or(data);
        if let Ok(s) = serde_json::from_str::<Settings>(data) {
            return s;
        }
        let defaults = Settings::default();
        let Ok(serde_json::Value::Object(file)) = serde_json::from_str::<serde_json::Value>(data) else {
            return defaults;
        };
        let Ok(serde_json::Value::Object(mut merged)) = serde_json::to_value(&defaults) else {
            return defaults;
        };
        for (key, value) in file {
            if !merged.contains_key(&key) {
                continue;
            }
            let previous = merged.insert(key.clone(), value);
            let still_ok = serde_json::from_value::<Settings>(serde_json::Value::Object(merged.clone())).is_ok();
            if !still_ok {
                if let Some(p) = previous {
                    merged.insert(key, p);
                }
            }
        }
        serde_json::from_value(serde_json::Value::Object(merged)).unwrap_or(defaults)
    }

    /// Write to a temp file, then swap it in, so a crash mid-save can't leave a half-written
    /// settings file.
    pub fn save(&self) {
        let path = Self::config_path();
        let tmp = path.with_extension("json.tmp");
        if let Ok(json) = serde_json::to_string_pretty(self) {
            if std::fs::write(&tmp, json).is_ok() && std::fs::rename(&tmp, &path).is_err() {
                let _ = std::fs::remove_file(&tmp);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_bad_field_keeps_the_others() {
        let s = Settings::from_json_lenient(r#"{"fps": 30, "quality": "Nonsense", "capture_mic": true}"#);
        assert_eq!(s.fps, 30);
        assert!(s.capture_mic);
        assert_eq!(s.quality, QualityPreset::High);
    }

    #[test]
    fn old_settings_file_gets_tray_defaults() {
        let s = Settings::from_json_lenient(r#"{"fps": 30}"#);
        assert!(!s.minimize_to_tray && !s.start_minimized && !s.tray_hint_shown);
    }

    #[test]
    fn bom_is_ignored() {
        let s = Settings::from_json_lenient("\u{feff}{\"fps\": 30}");
        assert_eq!(s.fps, 30);
    }

    #[test]
    fn garbage_gives_defaults() {
        let s = Settings::from_json_lenient("not json");
        assert_eq!(s.fps, 60);
        assert_eq!(s.resolution, CaptureResolution::P1080);
    }
}

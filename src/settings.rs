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
        if let Ok(data) = std::fs::read_to_string(&path) {
            if let Ok(mut s) = serde_json::from_str::<Settings>(&data) {
                if !s.save_dir.exists() {
                    let _ = std::fs::create_dir_all(&s.save_dir);
                }
                if s.fps != 30 && s.fps != 60 {
                    s.fps = 60;
                }
                return s;
            }
        }
        Self::default()
    }

    pub fn save(&self) {
        let path = Self::config_path();
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

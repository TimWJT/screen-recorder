//! Persistent user preferences saved as tiny JSON in `%APPDATA%\ScreenRecorder\settings.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::util::default_videos_dir;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QualityPreset {
    High,
    Balanced,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    pub monitor_index: usize,
    pub fps: u32,
    pub quality: QualityPreset,
    pub capture_system_audio: bool,
    pub capture_mic: bool,
    pub auto_cut_alt_tab: bool,
    pub hide_from_capture: bool,
    pub auto_copy_discord: bool,
    pub save_dir: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            monitor_index: 0,
            fps: 60,
            quality: QualityPreset::High,
            capture_system_audio: true,
            capture_mic: false,
            auto_cut_alt_tab: true,
            hide_from_capture: true,
            auto_copy_discord: true,
            save_dir: default_videos_dir(),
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

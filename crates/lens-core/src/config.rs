//! config.json and data locations.

use crate::platform::Limits;
use crate::privacy::PrivacyConfig;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// The "capture" section of config.json. Missing keys keep their defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CaptureSettings {
    /// Fallback poll interval in seconds; events normally trigger captures first.
    pub poll_interval: f64,
    /// Delay after an app/window/focus event before reading, so the UI settles.
    pub event_debounce: f64,
    /// Delay after a text value change (typing) before re-reading the window.
    pub value_debounce: f64,
    pub max_depth: usize,
    pub max_nodes: usize,
    pub max_chars: usize,
    /// Hard time budget for one tree walk, in milliseconds.
    pub walk_budget_ms: f64,
    /// Seconds without input after which the person counts as gone: polling pauses and viewing time
    /// ends at the last input. Long enough to read or watch something without touching the Mac.
    pub idle_seconds: f64,
    /// Max gap between observations that still counts as continuous viewing.
    pub continuity_gap: f64,
    /// Seconds without typing after which an edit session closes.
    pub edit_idle_gap: f64,
    /// Ask Chromium browsers and Electron apps (Slack) to expose their accessibility tree.
    pub enable_web_accessibility: bool,
}

impl Default for CaptureSettings {
    fn default() -> Self {
        CaptureSettings {
            poll_interval: 1.5,
            event_debounce: 0.15,
            value_debounce: 1.0,
            max_depth: 80, // Electron and React apps (Claude, Slack) nest message text deeper than 40
            max_nodes: 6000,
            max_chars: 60_000,
            walk_budget_ms: 800.0,
            idle_seconds: 600.0,
            continuity_gap: 10.0,
            edit_idle_gap: 30.0,
            enable_web_accessibility: true,
        }
    }
}

impl CaptureSettings {
    pub fn limits(&self) -> Limits {
        Limits { max_depth: self.max_depth, max_nodes: self.max_nodes, max_chars: self.max_chars, budget_ms: self.walk_budget_ms }
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub privacy: PrivacyConfig,
    pub capture: CaptureSettings,
    pub fill: crate::fill::FillSettings,
    pub mcp: McpSettings,
    pub dashboard: DashboardSettings,
}

/// The local dashboard (http://127.0.0.1:<port>/): never behind the tunnel.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DashboardSettings {
    pub enabled: bool,
    pub port: u16,
    /// Hour summaries in the dashboard, written when a day is opened. Each
    /// sends up to ~12k characters of that hour's already redacted text to OpenAI.
    pub summaries: bool,
    /// Write each finished hour's summary (and the day's) in the background, so assistants can
    /// rely on them through MCP. Off: only days opened in the window are summarized.
    pub background_summaries: bool,
    /// Model for summaries; None uses SUMMARY_MODEL.
    pub summary_model: Option<String>,
}

/// Summaries run every hour, so they use a small model; a fill is one short text the user waits for.
pub const SUMMARY_MODEL: &str = "gpt-6-luna";

impl Default for DashboardSettings {
    fn default() -> Self {
        DashboardSettings { enabled: true, port: 47471, summaries: true, background_summaries: true, summary_model: None }
    }
}

/// The daemon serves MCP over HTTP on localhost so Claude, ChatGPT or Viktor can always query it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct McpSettings {
    pub serve: bool,
    pub port: u16,
    /// "ngrok" or "cloudflare": the daemon starts this tunnel at launch if it is not already up.
    pub tunnel: Option<String>,
}

impl Default for McpSettings {
    fn default() -> Self {
        McpSettings { serve: true, port: 47470, tunnel: None }
    }
}

impl AppConfig {
    /// Loads config.json, writing the defaults there first if it does not exist.
    pub fn load_or_create(path: &Path) -> Result<AppConfig, String> {
        if !path.exists() {
            let json = serde_json::to_string_pretty(&AppConfig::default()).map_err(|e| e.to_string())?;
            std::fs::write(path, json + "\n").map_err(|e| format!("write {}: {e}", path.display()))?;
        }
        let text = std::fs::read_to_string(path).map_err(|e| format!("read {}: {e}", path.display()))?;
        serde_json::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
    }
}

/// Runtime files. Override the folder with LENS_HOME (the app bundle uses the default).
pub struct Paths;

impl Paths {
    pub fn home() -> PathBuf {
        if let Some(h) = std::env::var_os("LENS_HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(h);
        }
        let base = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        if cfg!(target_os = "macos") {
            base.join("Library/Application Support/Lens")
        } else {
            std::env::var_os("XDG_DATA_HOME").map(PathBuf::from).unwrap_or_else(|| base.join(".local/share")).join("lens")
        }
    }
    pub fn database() -> PathBuf {
        Self::home().join("lens.db")
    }
    pub fn config() -> PathBuf {
        Self::home().join("config.json")
    }
    pub fn log() -> PathBuf {
        Self::home().join("daemon.log")
    }
    pub fn pid_file() -> PathBuf {
        Self::home().join("daemon.pid")
    }
    pub fn inspect_file() -> PathBuf {
        Self::home().join("inspect.txt")
    }
    pub fn inspect_request() -> PathBuf {
        Self::home().join("inspect.request")
    }

    pub fn ensure_home() -> std::io::Result<()> {
        let h = Self::home();
        std::fs::create_dir_all(&h)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&h, std::fs::Permissions::from_mode(0o700))?;
        }
        Ok(())
    }
}

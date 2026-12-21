//! Allow/deny rules applied before anything is read deeply or stored.

use serde::{Deserialize, Serialize};

/// What is known about the window in front, before any text is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SurfaceInfo {
    pub bundle_id: String,
    pub app_name: String,
    pub window_title: String,
    pub url: Option<String>,
    pub is_browser: bool,
    pub is_private_window: bool,
}

impl SurfaceInfo {
    /// Lowercased host of `url`, if any.
    pub fn host(&self) -> Option<String> {
        let url = self.url.as_deref()?;
        let after_scheme = url.split_once("://").map(|(_, r)| r)?;
        let host_port = after_scheme.split(['/', '?', '#']).next()?;
        let host = host_port.rsplit_once('@').map(|(_, h)| h).unwrap_or(host_port);
        let host = host.split(':').next()?;
        (!host.is_empty()).then(|| host.to_lowercase())
    }
}

pub const BROWSERS: &[&str] = &[
    "com.apple.Safari", "com.apple.SafariTechnologyPreview", "com.google.Chrome", "com.google.Chrome.canary",
    "com.google.Chrome.beta", "company.thebrowser.Browser", "com.brave.Browser", "com.microsoft.edgemac",
    "org.mozilla.firefox", "com.vivaldi.Vivaldi", "com.operasoftware.Opera",
];

/// Chromium-based apps expose their web content tree only when asked.
pub const CHROMIUM: &[&str] = &[
    "com.google.Chrome", "com.google.Chrome.canary", "com.google.Chrome.beta", "company.thebrowser.Browser",
    "com.brave.Browser", "com.microsoft.edgemac", "com.vivaldi.Vivaldi", "com.operasoftware.Opera",
];

/// Terminals whose one text area is the whole screen: its value changes with every line of output,
/// so it is window text, never typing.
const TERMINALS: &[&str] = &["com.apple.Terminal", "com.googlecode.iterm2", "com.mitchellh.ghostty", "net.kovidgoyal.kitty",
    "org.alacritty", "com.github.wez.wezterm"];

pub fn is_terminal(bundle_id: &str) -> bool {
    TERMINALS.contains(&bundle_id)
}

pub fn is_browser(bundle_id: &str) -> bool {
    BROWSERS.contains(&bundle_id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    Allowlist,
    Denylist,
}

/// The "privacy" section of config.json. Missing keys keep their defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct PrivacyConfig {
    /// allowlist: only `allow_apps` are captured. denylist: everything except `deny_apps`.
    pub app_mode: Mode,
    pub allow_apps: Vec<String>,
    pub deny_apps: Vec<String>,
    /// Browser windows only. allowlist: only `allow_domains`. denylist: all but `deny_domains`.
    pub domain_mode: Mode,
    pub allow_domains: Vec<String>,
    pub deny_domains: Vec<String>,
    /// Case-insensitive substrings of window titles that are never captured.
    pub deny_title_patterns: Vec<String>,
    pub skip_private_windows: bool,
    pub redact_secrets: bool,
}

fn strings(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

impl Default for PrivacyConfig {
    /// Every app, like Goldfish, except password managers, system security surfaces and Lens itself.
    /// Switch `appMode` to "allowlist" to capture only `allowApps`.
    fn default() -> Self {
        PrivacyConfig {
            app_mode: Mode::Denylist,
            allow_apps: strings(&["com.apple.Safari", "com.google.Chrome", "com.tinyspeck.slackmacgap", "com.apple.Notes", "com.apple.mail"]),
            deny_apps: strings(&[
                "com.1password.1password", "com.agilebits.onepassword7", "com.bitwarden.desktop", "com.lastpass.LastPass",
                "com.dashlane.dashlanephonefinal", "org.keepassxc.keepassxc", "com.apple.keychainaccess", "com.apple.Passwords",
                "com.apple.systempreferences", "local.koi.capture",
                // Lock screen, screen saver, password and Touch ID prompts.
                "com.apple.loginwindow", "com.apple.ScreenSaver.Engine", "com.apple.SecurityAgent",
                "com.apple.LocalAuthentication.UIAgent", "com.apple.coreautha", "com.apple.CoreAuthUI",
            ]),
            domain_mode: Mode::Denylist,
            allow_domains: vec![],
            deny_domains: strings(&[
                "accounts.google.com", "1password.com", "bitwarden.com", "lastpass.com", "login.microsoftonline.com",
                "appleid.apple.com", "account.apple.com",
            ]),
            deny_title_patterns: strings(&["Private Browsing", "Incognito", "InPrivate"]),
            skip_private_windows: true,
            redact_secrets: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Skip(&'static str),
}

pub struct PrivacyFilter {
    pub config: PrivacyConfig,
}

impl PrivacyFilter {
    pub fn new(config: PrivacyConfig) -> Self {
        PrivacyFilter { config }
    }

    /// Cheap check on the app alone, so denied apps are never even read or observed.
    pub fn decide_app(&self, bundle_id: &str) -> Decision {
        if self.config.deny_apps.iter().any(|a| a == bundle_id) {
            return Decision::Skip("app denied");
        }
        if self.config.app_mode == Mode::Allowlist && !self.config.allow_apps.iter().any(|a| a == bundle_id) {
            return Decision::Skip("app not in allowlist");
        }
        Decision::Allow
    }

    pub fn decide(&self, s: &SurfaceInfo) -> Decision {
        let app = self.decide_app(&s.bundle_id);
        if app != Decision::Allow {
            return app;
        }
        let title = s.window_title.to_lowercase();
        if self.config.deny_title_patterns.iter().any(|p| !p.is_empty() && title.contains(&p.to_lowercase())) {
            return Decision::Skip("title matches denied pattern");
        }
        if self.config.skip_private_windows && s.is_private_window {
            return Decision::Skip("private window");
        }
        match s.host() {
            Some(host) => {
                if self.config.deny_domains.iter().any(|d| host_matches(&host, d)) {
                    return Decision::Skip("domain denied");
                }
                if s.is_browser
                    && self.config.domain_mode == Mode::Allowlist
                    && !self.config.allow_domains.iter().any(|d| host_matches(&host, d))
                {
                    return Decision::Skip("domain not in allowlist");
                }
            }
            None if s.is_browser && self.config.domain_mode == Mode::Allowlist => {
                return Decision::Skip("browser URL unknown under domain allowlist");
            }
            None => {}
        }
        Decision::Allow
    }

    /// Only plain text inputs are tracked for edits; password fields never are, nor fields whose
    /// name says they take a one-time code, PIN, card number or sign-in name.
    pub fn allows_field(&self, role: &str, subrole: Option<&str>, name: Option<&str>) -> bool {
        if role == "AXSecureTextField" || subrole == Some("AXSecureTextField") || name.is_some_and(is_secret_field_name) {
            return false;
        }
        EDITABLE_ROLES.contains(&role)
    }
}

/// Field names that mark a one-time code, PIN, card or similar secret (English and Polish).
const SECRET_FIELD_WORDS: &[&str] = &[
    "one-time", "one time", "otp", "verification code", "security code", "confirmation code", "auth code",
    "authentication code", "sms code", "2fa", "passcode", "pin code", "cvv", "cvc", "card number", "credit card",
    "kod sms", "kod weryfikacyjny", "kod autoryzacyjny", "kod jednorazowy", "kod potwierdzający", "numer karty", "hasło",
    // Sign-in names: never a message, and half of a login.
    "username", "user name", "nazwa użytkownika",
];

pub fn is_secret_field_name(name: &str) -> bool {
    let n = name.to_lowercase();
    SECRET_FIELD_WORDS.iter().any(|w| n.contains(w)) || n.split(|c: char| !c.is_alphanumeric()).any(|w| w == "pin")
}

pub const EDITABLE_ROLES: &[&str] = &["AXTextField", "AXTextArea", "AXComboBox", "AXSearchField"];

/// "bank.com" and "*.bank.com" match bank.com and any subdomain, never "notbank.com".
pub fn host_matches(host: &str, pattern: &str) -> bool {
    let p = pattern.trim().to_lowercase();
    let p = p.strip_prefix("*.").unwrap_or(&p);
    if p.is_empty() {
        return false;
    }
    let h = host.to_lowercase();
    h == p || h.ends_with(&format!(".{p}"))
}

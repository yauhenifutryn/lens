use lens_core::privacy::{Decision, Mode, PrivacyConfig, PrivacyFilter, SurfaceInfo};

fn surface(bundle: &str, title: &str, url: Option<&str>, browser: bool, private: bool) -> SurfaceInfo {
    SurfaceInfo {
        bundle_id: bundle.into(),
        app_name: bundle.into(),
        window_title: title.into(),
        url: url.map(Into::into),
        is_browser: browser,
        is_private_window: private,
    }
}
fn app(bundle: &str) -> SurfaceInfo {
    surface(bundle, "Win", None, false, false)
}
fn page(url: Option<&str>) -> SurfaceInfo {
    surface("com.apple.Safari", "Win", url, true, false)
}
fn denylist() -> PrivacyConfig {
    PrivacyConfig { app_mode: Mode::Denylist, ..Default::default() }
}

#[test]
fn allowlist_mode_skips_apps_not_listed() {
    let c = PrivacyConfig { app_mode: Mode::Allowlist, allow_apps: vec!["com.apple.Notes".into()], ..Default::default() };
    let f = PrivacyFilter::new(c);
    assert_eq!(f.decide(&app("com.apple.Notes")), Decision::Allow);
    assert_ne!(f.decide(&app("com.apple.Terminal")), Decision::Allow);
}

#[test]
fn deny_apps_win_in_both_modes() {
    let mut c = denylist();
    c.deny_apps = vec!["com.1password.1password".into()];
    let f = PrivacyFilter::new(c.clone());
    assert_ne!(f.decide(&app("com.1password.1password")), Decision::Allow);
    assert_eq!(f.decide(&app("com.apple.TextEdit")), Decision::Allow);
    c.app_mode = Mode::Allowlist;
    c.allow_apps = vec!["com.1password.1password".into()];
    assert_ne!(PrivacyFilter::new(c).decide(&app("com.1password.1password")), Decision::Allow);
}

#[test]
fn denied_domains_include_subdomains_but_not_lookalikes() {
    let mut c = denylist();
    c.deny_domains = vec!["bank.com".into(), "*.1password.com".into()];
    let f = PrivacyFilter::new(c);
    assert_ne!(f.decide(&page(Some("https://bank.com/login"))), Decision::Allow);
    assert_ne!(f.decide(&page(Some("https://online.bank.com/x"))), Decision::Allow);
    assert_ne!(f.decide(&page(Some("https://my.1password.com/"))), Decision::Allow);
    assert_eq!(f.decide(&page(Some("https://notbank.com/"))), Decision::Allow);
    assert_ne!(f.decide(&page(Some("https://user@BANK.com:443/x"))), Decision::Allow);
}

#[test]
fn domain_allowlist_needs_a_known_url_in_browsers() {
    let mut c = denylist();
    c.domain_mode = Mode::Allowlist;
    c.allow_domains = vec!["slack.com".into()];
    let f = PrivacyFilter::new(c);
    assert_eq!(f.decide(&page(Some("https://app.slack.com/client/T1"))), Decision::Allow);
    assert_ne!(f.decide(&page(Some("https://news.ycombinator.com"))), Decision::Allow);
    assert_ne!(f.decide(&page(None)), Decision::Allow);
    assert_eq!(f.decide(&app("com.apple.Notes")), Decision::Allow);
}

#[test]
fn private_windows_are_skipped_unless_disabled() {
    let s = surface("com.apple.Safari", "Win", Some("https://a.com"), true, true);
    assert_ne!(PrivacyFilter::new(denylist()).decide(&s), Decision::Allow);
    let c = PrivacyConfig { skip_private_windows: false, ..denylist() };
    assert_eq!(PrivacyFilter::new(c).decide(&s), Decision::Allow);
}

#[test]
fn denied_title_patterns_are_case_insensitive() {
    let c = PrivacyConfig { deny_title_patterns: vec!["incognito".into()], ..denylist() };
    let s = surface("com.google.Chrome", "New Tab - INCOGNITO", None, false, false);
    assert_ne!(PrivacyFilter::new(c).decide(&s), Decision::Allow);
}

#[test]
fn password_fields_are_never_tracked() {
    let f = PrivacyFilter::new(PrivacyConfig::default());
    assert!(!f.allows_field("AXTextField", Some("AXSecureTextField"), None));
    assert!(!f.allows_field("AXSecureTextField", None, None));
    assert!(f.allows_field("AXTextArea", None, Some("Message to Anna")));
    assert!(f.allows_field("AXTextField", Some("AXSearchField"), None));
    assert!(!f.allows_field("AXButton", None, None));
}

#[test]
fn config_json_with_missing_keys_keeps_defaults() {
    let c: PrivacyConfig = serde_json::from_str(r#"{"appMode":"allowlist","allowApps":["com.apple.Notes"]}"#).unwrap();
    assert_eq!(c.app_mode, Mode::Allowlist);
    assert_eq!(c.allow_apps, vec!["com.apple.Notes".to_string()]);
    assert!(c.skip_private_windows && c.redact_secrets);
    assert!(!c.deny_apps.is_empty());
}

#[test]
fn one_time_code_pin_and_card_fields_are_never_tracked() {
    let f = PrivacyFilter::new(PrivacyConfig::default());
    for name in ["Kod SMS z 15.12.2026", "Enter verification code", "One-time code", "PIN", "Card number", "CVC", "Username", "Nazwa użytkownika lub adres e-mail"] {
        assert!(!f.allows_field("AXTextField", None, Some(name)), "{name}");
    }
    for name in ["Message to Pinecone team", "Search", "Subject", "Ask anything"] {
        assert!(f.allows_field("AXTextField", None, Some(name)), "{name}");
    }
}

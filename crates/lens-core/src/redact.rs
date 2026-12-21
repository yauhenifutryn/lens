//! Replaces obvious secrets before anything is stored. Patterns are deliberately specific:
//! a false positive costs a few words of context, a false negative leaks a credential.

use regex::{Captures, Regex};
use std::cell::Cell;

struct Rule {
    kind: &'static str,
    regex: Regex,
    /// Capture groups kept in front of the marker, e.g. "password = ".
    keep_groups: &'static [usize],
    validate: Option<fn(&str) -> bool>,
    /// Group holding the secret value; if it already looks redacted the match is left alone.
    value_group: Option<usize>,
}

pub struct Redactor {
    rules: Vec<Rule>,
}

impl Default for Redactor {
    fn default() -> Self {
        Self::new()
    }
}

/// Query parameters whose values are credentials.
const SENSITIVE_PARAMS: &[&str] = &[
    "code", "token", "access_token", "id_token", "refresh_token", "key", "api_key", "apikey", "secret",
    "client_secret", "password", "pwd", "sig", "signature", "auth", "session", "sessionid", "session_id",
    "otp", "x-amz-signature", "x-amz-credential", "jwt",
];

/// Names of one-time codes (English and Polish). Not "passcode": that is a meeting's, wanted later.
const CODE_WORDS: &str = "verification code|security code|confirmation code|authentication code|sign-in code|login code|\
    one-time code|one-time password|sms code|2fa code|kod sms|kod weryfikacyjny|kod autoryzacyjny|kod jednorazowy|kod logowania";

impl Redactor {
    pub fn new() -> Self {
        let rx = |p: &str| Regex::new(p).expect("redaction pattern compiles");
        let simple = |kind, p: &str| Rule { kind, regex: rx(p), keep_groups: &[], validate: None, value_group: None };
        let rules = vec![
            simple("private_key", r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----"),
            simple("anthropic_key", r"sk-ant-[A-Za-z0-9_\-]{20,}"),
            simple("openai_key", r"sk-(?:proj-|svcacct-|admin-)?[A-Za-z0-9_\-]{20,}"),
            simple("aws_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b"),
            simple("github_token", r"\bgh[pousr]_[A-Za-z0-9]{36,}\b"),
            simple("github_token", r"\bgithub_pat_[A-Za-z0-9_]{22,}\b"),
            simple("slack_token", r"\bxox[abposr]-[A-Za-z0-9\-]{10,}"),
            simple("stripe_key", r"\b(?:sk|rk|pk)_(?:live|test)_[A-Za-z0-9]{16,}\b"),
            simple("google_key", r"\bAIza[0-9A-Za-z_\-]{35,}"),
            simple("jwt", r"\beyJ[A-Za-z0-9_\-]{8,}\.eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}"),
            Rule { kind: "bearer", regex: rx(r"(?i)(bearer\s+)[A-Za-z0-9._~+/\-]{20,}=*"), keep_groups: &[1], validate: None, value_group: None },
            Rule {
                kind: "secret",
                regex: rx(r#"(?i)\b(api[_-]?key|secret|token|password|passwd|pwd|access[_-]?key|client[_-]?secret)(\s*[:=]\s*)(["']?)([^\s"']{8,})"#),
                keep_groups: &[1, 2, 3],
                validate: None,
                value_group: Some(4),
            },
            Rule { kind: "card", regex: rx(r"\b(?:\d[ \-]?){12,18}\d\b"), keep_groups: &[], validate: Some(luhn_valid), value_group: None },
            // "Kod SMS z 21.12.2026, godzina 14:37:05\n12345678", "Your verification code: 123 456".
            Rule {
                kind: "code",
                regex: rx(&format!(r"(?i)\b((?:{CODE_WORDS})\b(?:\d{{1,2}}[:.]\d{{1,2}}(?:[:.]\d{{2,4}})?|[^\n\d]){{0,40}}\n?)(\d{{3}}[ -]\d{{3}}|\d{{4,8}})\b")),
                keep_groups: &[1],
                validate: Some(not_a_year),
                value_group: Some(2),
            },
            Rule {
                kind: "code",
                regex: rx(&format!(r"(?i)\b(?:G-)?(?:\d{{3}}[ -]\d{{3}}|\d{{4,8}})\b( (?:is|to) [^\n\d]{{0,40}}?(?:{CODE_WORDS})\b)")),
                keep_groups: &[1],
                validate: None,
                value_group: None,
            },
            Rule { kind: "national_id", regex: rx(r"\b\d{11}\b"), keep_groups: &[], validate: Some(pesel_valid), value_group: None },
        ];
        Redactor { rules }
    }

    /// Returns the redacted text and how many secrets were replaced.
    pub fn redact(&self, input: &str) -> (String, usize) {
        let mut text = input.to_string();
        let count = Cell::new(0usize);
        for rule in &self.rules {
            if !rule.regex.is_match(&text) {
                continue;
            }
            text = rule
                .regex
                .replace_all(&text, |c: &Captures| {
                    let whole = c.get(0).map(|m| m.as_str()).unwrap_or("");
                    if let Some(v) = rule.validate
                        && !v(whole) {
                            return whole.to_string();
                        }
                    if let Some(g) = rule.value_group {
                        let val = c.get(g).map(|m| m.as_str()).unwrap_or("");
                        if val.starts_with("REDACTED") || val.starts_with("[REDACTED") {
                            return whole.to_string();
                        }
                    }
                    let mut kept = String::new();
                    for &g in rule.keep_groups {
                        if let Some(m) = c.get(g) {
                            kept.push_str(m.as_str());
                        }
                    }
                    count.set(count.get() + 1);
                    format!("{kept}[REDACTED:{}]", rule.kind)
                })
                .into_owned();
        }
        (text, count.get())
    }

    /// Redacts sensitive query values in a URL, then applies the text rules to the rest.
    pub fn redact_url(&self, url: &str) -> (String, usize) {
        let mut count = 0;
        let mut result = url.to_string();
        if let Some(q) = url.find('?') {
            let (base, rest) = (&url[..q], &url[q + 1..]);
            let (query, fragment) = match rest.find('#') {
                Some(h) => (&rest[..h], &rest[h..]),
                None => (rest, ""),
            };
            let parts: Vec<String> = query
                .split('&')
                .map(|part| match part.split_once('=') {
                    Some((name, value)) if !value.is_empty() && SENSITIVE_PARAMS.contains(&name.to_lowercase().as_str()) => {
                        count += 1;
                        format!("{name}=REDACTED")
                    }
                    _ => part.to_string(),
                })
                .collect();
            result = format!("{base}?{}{fragment}", parts.join("&"));
        }
        let (text, n) = self.redact(&result);
        (text, count + n)
    }
}

/// The number a match ends with is not a year ("verification code sent on 21.12.2026").
fn not_a_year(s: &str) -> bool {
    let tail = s.rsplit(|c: char| !c.is_ascii_digit()).next().unwrap_or("");
    tail.len() != 4 || !(tail.starts_with("19") || tail.starts_with("20"))
}

/// A Polish national ID (PESEL): a real birth date in front and a correct check digit.
pub fn pesel_valid(s: &str) -> bool {
    let d: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
    if d.len() != 11 {
        return false;
    }
    let (month, day) = ((d[2] * 10 + d[3]) % 20, d[4] * 10 + d[5]);
    let sum: u32 = d.iter().zip([1, 3, 7, 9, 1, 3, 7, 9, 1, 3]).map(|(a, w)| a * w).sum();
    (1..=12).contains(&month) && (1..=31).contains(&day) && (10 - sum % 10) % 10 == d[10]
}

pub fn luhn_valid(s: &str) -> bool {
    let digits: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&digits.len()) {
        return false;
    }
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(i, &d)| if i % 2 == 1 { let x = d * 2; if x > 9 { x - 9 } else { x } } else { d })
        .sum();
    sum.is_multiple_of(10)
}

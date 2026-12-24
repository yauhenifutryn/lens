//! Content identity: what counts as "the same text" and "the same place".

use regex::Regex;
use sha2::{Digest, Sha256};
use std::sync::LazyLock;

// Whole lines that change by themselves while the content stays the same.
static VOLATILE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:\d+\s*(?:s|sec|secs|seconds?|m|min|mins|minutes?|h|hr|hrs|hours?|d|days?)\s+ago|just now|now|today|yesterday|\d{1,2}:\d{2}(?::\d{2})?\s*(?:[ap]\.?m\.?)?)$").unwrap()
});
// Relative times inside a line ("edited 3 minutes ago").
static VOLATILE_INLINE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b\d+\s*(?:seconds?|secs?|minutes?|mins?|hours?|hrs?)\s+ago\b").unwrap());
static UNREAD_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(?:\(\d+\+?\)\s*|\*\s+|•\s*)").unwrap());

/// Trims lines, drops empty ones and immediate repeats (a link title followed by its own text).
pub fn clean_lines<S: AsRef<str>>(lines: &[S]) -> String {
    let mut out: Vec<&str> = Vec::new();
    for raw in lines {
        let line = raw.as_ref().trim();
        if line.is_empty() || out.last() == Some(&line) {
            continue;
        }
        out.push(line);
    }
    out.join("\n")
}

/// Text reduced to what identifies the content: whitespace collapsed, clocks and "x min ago" removed.
pub fn normalize(text: &str) -> String {
    let mut lines = Vec::new();
    for raw in text.lines() {
        let line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
        if VOLATILE_LINE.is_match(&line) {
            continue;
        }
        let line = VOLATILE_INLINE.replace_all(&line, "").into_owned();
        if !line.is_empty() {
            lines.push(line);
        }
    }
    lines.join("\n")
}

pub fn stable_hash(text: &str) -> String {
    sha(&normalize(text))
}

pub fn sha(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    d[..16].iter().map(|b| format!("{b:02x}")).collect()
}

/// An unread count inside a title: " - 1 new item -" (Slack in a browser).
static UNREAD_INNER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\s+-\s+\d+\+?\s+new\s+items?(\s+-\s+)").unwrap());

/// A line that only says when or how many: "3 minutes ago", "15:01", "12", "(4)".
pub fn is_volatile_line(line: &str) -> bool {
    static CLOCK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\(\[]?\d{1,2}([:.]\d{2}){1,2}\s*(am|pm)?[\)\]]?$|^[\(\[]?\d+[\)\]]?$").unwrap());
    let l = line.trim().to_lowercase();
    CLOCK.is_match(&l) || VOLATILE_INLINE.find(&l).is_some_and(|m| m.as_str().len() + 4 >= l.len())
}

/// Drops invisible direction and zero-width marks some apps put in their names ("\u{200e}WhatsApp").
pub fn strip_invisible(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' | '\u{feff}')).collect()
}

pub fn normalize_title(title: &str) -> String {
    let title = strip_invisible(title);
    let t = UNREAD_PREFIX.replace(title.trim(), "");
    UNREAD_INNER.replace_all(&t, "$1").into_owned()
}

/// Drops the fragment and lowercases scheme and host.
pub fn normalize_url(url: Option<&str>) -> String {
    let Some(u) = url.filter(|u| !u.is_empty()) else { return String::new() };
    let u = u.split('#').next().unwrap_or(u);
    match u.split_once("://") {
        Some((scheme, rest)) => {
            let split = rest.find(['/', '?']).unwrap_or(rest.len());
            format!("{}://{}{}", scheme.to_lowercase(), rest[..split].to_lowercase(), &rest[split..])
        }
        None => u.to_string(),
    }
}

/// Query parameters that track clicks or describe the screen, never which page it is.
const NOISE_PARAMS: &[&str] = &[
    "fbclid", "gclid", "dclid", "msclkid", "mc_cid", "mc_eid", "igshid", "_ga", "_gl", "spm", "ref_src", "si",
    // Google search plumbing: the query itself is `q`.
    "ved", "ei", "sxsrf", "sca_esv", "biw", "bih", "dpr", "ie", "oe", "fbs", "hs", "sa", "oq", "gs_lcrp", "gs_lp",
    "sourceid", "client", "rlz", "uact", "sclient", "iflsig",
];

fn is_noise(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("utm_") || NOISE_PARAMS.contains(&n.as_str())
}

/// A URL as (scheme://host/path, meaningful query parameters sorted, route fragment).
fn url_parts(url: &str) -> (String, Vec<(String, String)>, Option<String>) {
    let (main, frag) = match url.split_once('#') {
        Some((m, f)) => (m, Some(f)),
        None => (url, None),
    };
    let (base, query) = main.split_once('?').unwrap_or((main, ""));
    let mut params: Vec<(String, String)> = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| p.split_once('=').map(|(k, v)| (k.to_string(), v.to_string())).unwrap_or((p.to_string(), String::new())))
        .filter(|(k, _)| !is_noise(k))
        .collect();
    params.sort();
    let route = frag.filter(|f| f.contains('/')).map(String::from);
    (normalize_url(Some(base)), params, route)
}

/// The page a URL names: scheme and host lowercased, tracking parameters dropped, the rest
/// sorted, and the fragment kept only when it is an app route (Gmail's `#inbox/FMfcg...`,
/// `#/settings`), since single-page apps put the place there.
pub fn place(url: &str) -> String {
    let (mut out, params, route) = url_parts(url);
    if !params.is_empty() {
        out.push('?');
        out.push_str(&params.iter().map(|(k, v)| if v.is_empty() { k.clone() } else { format!("{k}={v}") }).collect::<Vec<_>>().join("&"));
    }
    if let Some(r) = route {
        out.push('#');
        out.push_str(&r);
    }
    out
}

/// True when `new` is the page `old` named with its query only grown or shrunk: typing or
/// deleting in a search box that mirrors into the URL (`?search=cus` -> `?search=custom`) or a
/// flag appearing (`?connected=true`). A different value (`q=cats` -> `q=dogs`) is a new place.
pub fn query_evolved(old: &str, new: &str) -> bool {
    let (b1, p1, r1) = url_parts(old);
    let (b2, p2, r2) = url_parts(new);
    if b1 != b2 || r1 != r2 {
        return false;
    }
    let m1: std::collections::HashMap<_, _> = p1.into_iter().collect();
    let m2: std::collections::HashMap<_, _> = p2.into_iter().collect();
    m1.keys().chain(m2.keys()).all(|k| {
        let a = m1.get(k).map(String::as_str).unwrap_or("");
        let b = m2.get(k).map(String::as_str).unwrap_or("");
        a.starts_with(b) || b.starts_with(a)
    })
}

/// What tells one place from another: the page a URL names, or the window title. The title of a web
/// page is ignored, because browsers update it after the address (the first frame of a new page
/// carries the old title) and a page keeps its identity when its title changes. A desktop app built
/// on web technology shows one address of its own whatever is open (`app://-/index.html`), so there
/// the title decides.
pub fn identity(bundle_id: &str, window_title: &str, url: Option<&str>) -> (Option<String>, String) {
    let title = normalize_title(window_title);
    match url.filter(|u| !u.is_empty()) {
        Some(u) if title.is_empty() || u.starts_with("http") || crate::privacy::is_browser(bundle_id) => (Some(place(u)), String::new()),
        _ => (None, title),
    }
}

/// "The same place" (see `identity`) as a key.
pub fn surface_key(bundle_id: &str, window_title: &str, url: Option<&str>) -> String {
    match identity(bundle_id, window_title, url) {
        (Some(place), _) => sha(&format!("{bundle_id}|url|{place}")),
        (None, title) => sha(&format!("{bundle_id}|{title}|")),
    }
}

/// Whether a window title only repeats the app's name.
pub fn is_generic_title(app: &str, title: &str) -> bool {
    let t = normalize_title(title);
    t.is_empty() || t.eq_ignore_ascii_case(strip_invisible(app).trim())
}

/// The name to file a window under: its title, or the title of the page in it when the window only
/// says the app's name (every Claude window is called "Claude"). With `page_first` the page's title
/// wins whenever it says more than the app's name: in a desktop app that shows web pages it changes
/// together with the address, while the window may already carry the name of the next page.
pub fn window_name(app: &str, window_title: &str, page_title: Option<&str>, page_first: bool) -> String {
    match page_title.map(str::trim).filter(|p| !p.is_empty()) {
        Some(p) if is_generic_title(app, window_title) || (page_first && !is_generic_title(app, p)) => p.to_string(),
        _ => window_title.to_string(),
    }
}

/// The chat open in an app whose window is only ever called after the app (WhatsApp): the call button
/// in the chat's header says whom it calls. English labels only; otherwise the app's name stays.
pub fn open_chat(lines: &[String]) -> Option<String> {
    const CALL: &[&str] = &["Start video call with ", "Start voice call with ", "Open call dropdown menu with "];
    lines.iter().rev().find_map(|l| {
        let l = strip_invisible(l);
        CALL.iter().find_map(|c| l.trim().strip_prefix(c)).map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
    })
}

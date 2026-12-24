//! Local memory in SQLite.
//!
//! - `surfaces`: places (app + window title + URL), with total dwell time.
//! - `snapshots`: deduplicated window text per surface, with sightings and viewing time.
//! - `edits`: typing sessions (before, after, typed-then-deleted).
//! - `events`: append-only log of what happened, in order (app switch, surface enter with dwell,
//!   text focus, typing start/end, new snapshot, paused).
//! - `snapshots_fts`, `edits_fts`: FTS5 indexes whose rowid equals the source row id. They hold no
//!   copy of the text (contentless), so `snippet()` and column reads do not work on them.

use crate::edits::EditSession;
use crate::normalize::surface_key;
use crate::privacy::SurfaceInfo;
use crate::sighting::{SightingStats, SightingTracker};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Row};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

pub type Result<T> = std::result::Result<T, rusqlite::Error>;

pub const SCHEMA_VERSION: i64 = 1;

/// One observation of a window, already filtered and redacted.
#[derive(Debug, Clone)]
pub struct SnapshotInput {
    pub surface: SurfaceInfo,
    pub text: String,
    /// Hash of the content without the focused editable field, so typing does not mint new rows.
    pub stable_hash: String,
    pub focused_role: Option<String>,
    pub focused_name: Option<String>,
    pub focused_path: Option<String>,
    /// What caused the capture (see `debounce::Trigger`).
    pub trigger: String,
    /// When the triggering event arrived (epoch seconds); used for latency.
    pub trigger_at: f64,
    /// Time spent reading the accessibility tree.
    pub capture_ms: f64,
    pub redactions: i64,
    /// The lines of `text` that sit in a message box (empty for a long document): gone from the box,
    /// they were deleted or sent, not scrolled away.
    pub typed: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
pub struct RecordResult {
    pub snapshot_id: i64,
    pub surface_id: i64,
    pub is_new: bool,
    pub text_changed: bool,
    pub stats: SightingStats,
}

#[derive(Debug, Clone)]
pub struct NewEvent {
    pub at: f64,
    pub kind: String,
    pub bundle_id: Option<String>,
    pub app_name: Option<String>,
    pub surface_id: Option<i64>,
    pub snapshot_id: Option<i64>,
    pub edit_id: Option<i64>,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SnapshotRow {
    pub id: i64,
    pub app_name: String,
    pub bundle_id: String,
    pub window_title: String,
    pub url: Option<String>,
    pub text: String,
    pub first_seen: f64,
    pub last_seen: f64,
    pub duration: f64,
    pub sightings: i64,
    pub focused_role: Option<String>,
    pub focused_name: Option<String>,
    pub focused_path: Option<String>,
    pub trigger: String,
    pub latency_ms: f64,
}

/// One period's summary bullets and when they were written.
#[derive(Debug, Clone)]
pub struct Digest {
    pub bullets: Vec<String>,
    pub model: String,
    pub cached: crate::digest::Cached,
}

#[derive(Debug, Clone, Serialize)]
pub struct EditRow {
    pub id: i64,
    /// The field's name (the last part of its key), e.g. "Message to Anna" or "smart search field".
    pub field_name: Option<String>,
    /// Typed into a search or address box rather than a message or document.
    pub is_search: bool,
    /// "bundle|title|path|name" of the field.
    pub field_key: String,
    pub app_name: String,
    pub window_title: String,
    pub url: Option<String>,
    pub field_role: Option<String>,
    pub before: String,
    pub after: String,
    pub deleted_fragments: Vec<String>,
    pub edit_count: i64,
    pub outcome: String,
    pub started_at: f64,
    pub updated_at: f64,
}

impl EditRow {
    /// The last go that carried this unsent text on in the same field, among `rows`: the message as
    /// it ended up, sent or not. None for a send, and for a text nothing carried on.
    pub fn last_go<'a>(&self, rows: &'a [EditRow]) -> Option<&'a EditRow> {
        const SOON: f64 = 900.0;
        const LONGEST: f64 = 86_400.0;
        let mut later: Vec<&EditRow> = rows.iter().filter(|l| l.field_key == self.field_key && l.started_at > self.started_at).collect();
        later.sort_by(|a, b| a.started_at.total_cmp(&b.started_at));
        let mut last: Option<&'a EditRow> = None;
        for l in later {
            let cur = last.unwrap_or(self);
            let gap = l.started_at - cur.updated_at;
            if cur.outcome == "cleared" || gap > LONGEST {
                break;
            }
            // Later than SOON, only when the box still held the text.
            let text = cur.after.trim();
            if (gap <= SOON && crate::edits::same_message(text, &l.before, &l.after))
                || (l.before.contains(text) && text.split_whitespace().nth(2).is_some())
            {
                last = Some(l);
            }
        }
        last
    }

    /// The longest passage (six words or more) typed and then taken out before the text was left.
    pub fn removed(&self) -> Option<&str> {
        let after = crate::edits::words(&self.after);
        self.deleted_fragments.iter().map(|f| f.trim())
            .filter(|f| { let w = crate::edits::words(f); w.split(' ').count() >= 6 && !after.contains(&w) })
            .max_by_key(|f| f.chars().count())
    }
}

/// What became of Lens's own drafts over a period.
#[derive(Debug, Clone, Serialize, Default)]
pub struct DraftStats {
    pub lens_drafts: i64,
    pub sent_as_is: i64,
    pub edited_sent: i64,
    pub not_sent: i64,
    /// Mean share of words changed in drafts that were sent (0 when none).
    pub mean_edit_ratio: f64,
}

/// A draft the user did not type (Lens's own fill, or a block pasted from elsewhere) paired with
/// what they finally left in the field: the raw material for learning their voice.
#[derive(Debug, Clone, Serialize)]
pub struct DraftPair {
    pub edit_id: i64,
    pub app_name: String,
    pub window_title: String,
    pub url: Option<String>,
    pub field_key: String,
    pub at: f64,
    /// "lens" (Lens's own fill) or "pasted".
    pub source: String,
    /// The hint the user typed before asking Lens (empty when none, or for pastes).
    pub hint: String,
    pub draft: String,
    pub final_text: String,
    /// sent, not sent, search or form, as for typing.
    pub status: String,
    /// The user changed the draft before leaving or sending it.
    pub edited: bool,
}

/// A draft and the message to a person the user sent instead.
#[derive(Debug, Clone, Serialize)]
pub struct Correction {
    pub at: f64,
    pub app_name: String,
    pub url: Option<String>,
    pub draft: String,
    pub sent: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct EventRow {
    pub id: i64,
    pub at: f64,
    pub kind: String,
    pub bundle_id: Option<String>,
    pub app_name: Option<String>,
    pub surface_id: Option<i64>,
    pub window_title: Option<String>,
    pub url: Option<String>,
    pub snapshot_id: Option<i64>,
    pub edit_id: Option<i64>,
    pub dwell_s: Option<f64>,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct DwellRow {
    pub app_name: String,
    pub window_title: String,
    pub url: Option<String>,
    pub seconds: f64,
}

#[derive(Serialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum HitKind {
    Snapshot,
    Edit,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub kind: HitKind,
    pub id: i64,
    pub app_name: String,
    pub window_title: String,
    pub url: Option<String>,
    pub last_seen: f64,
    /// When the text was first on screen (snapshots) or typing began (edits).
    pub first_seen: f64,
    pub snippet: String,
    pub rank: f64,
    /// Typing hits: the text typed (clipped) and the session outcome.
    pub text: Option<String>,
    pub outcome: Option<String>,
    /// How the words matched: "exact" (every word), "word_forms" (every word, some in another
    /// form) or "some_words" (most of the words).
    pub matched: String,
    /// Snapshots of this page that match (one hit stands for all of them; first/last seen span them).
    pub versions: i64,
    #[serde(skip)]
    pub surface_id: Option<i64>,
    /// Pages: the best-matching snapshot when the hit points at a later version of the page.
    pub earlier_id: Option<i64>,
}

/// Narrows `Store::search_with`. App names match in any case.
#[derive(Debug, Clone, Default)]
pub struct SearchFilter {
    pub app: Option<String>,
    pub since: Option<f64>,
    pub until: Option<f64>,
    /// Newest first instead of best match first.
    pub newest_first: bool,
    /// Only pages on this site or its subdomains (e.g. "viktor.com").
    pub domain: Option<String>,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct StoreStatus {
    pub snapshot_count: i64,
    pub edit_count: i64,
    pub event_count: i64,
    pub surface_count: i64,
    pub last_snapshot_at: Option<f64>,
    pub last_edit_at: Option<f64>,
    pub meta: BTreeMap<String, String>,
}

/// Turns free text into a safe FTS5 query: each word becomes a quoted term (implicit AND);
/// a trailing * keeps prefix search. Operators and punctuation lose their FTS meaning.
pub fn fts_query(input: &str) -> Option<String> {
    let cleaned: String = input.chars().map(|c| if c.is_alphanumeric() || c == '*' { c } else { ' ' }).collect();
    let terms: Vec<String> = cleaned
        .split_whitespace()
        .filter_map(|raw| {
            let word = raw.replace('*', "");
            (!word.is_empty()).then(|| format!("\"{word}\"{}", if raw.ends_with('*') { "*" } else { "" }))
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// The FTS queries to try in turn for free text, with what each match means: every word as typed;
/// every word in any form (long words cut to a stem, so Polish endings and plurals match); and for
/// three or more content words, most of them in any form.
pub fn fts_query_tiers(input: &str) -> Vec<(&'static str, String)> {
    let Some(exact) = fts_query(input) else { return vec![] };
    let mut tiers = vec![("exact", exact.clone())];
    let words: Vec<String> = input.split(|c: char| !(c.is_alphanumeric() || c == '*')).filter(|w| !w.replace('*', "").is_empty()).map(str::to_string).collect();
    let form = |w: &str| -> String {
        let bare = w.replace('*', "");
        let lower = bare.to_lowercase();
        let k = crate::visits::stem_len(&lower);
        if w.ends_with('*') || k < lower.chars().count() {
            format!("\"{}\"*", lower.chars().take(k).collect::<String>())
        } else {
            format!("\"{bare}\"")
        }
    };
    let forms = words.iter().map(|w| form(w)).collect::<Vec<_>>().join(" ");
    if forms != exact {
        tiers.push(("word_forms", forms));
    }
    let mut content: Vec<&String> = words.iter()
        .filter(|w| w.chars().count() >= 3 && !crate::visits::STOPWORDS.contains(&w.to_lowercase().as_str())).collect();
    if content.len() >= 3 {
        // At most 8 words (the longest), any 60% of them.
        content.sort_by_key(|w| std::cmp::Reverse(w.chars().count()));
        content.truncate(8);
        let n = content.len();
        let k = (n * 3).div_ceil(5);
        let mut groups = Vec::new();
        for mask in 0u32..(1 << n) {
            if mask.count_ones() as usize == k {
                let g: Vec<String> = (0..n).filter(|i| mask & (1 << i) != 0).map(|i| form(content[i])).collect();
                groups.push(format!("({})", g.join(" ")));
            }
        }
        tiers.push(("some_words", groups.join(" OR ")));
    }
    tiers
}

/// Two snapshot hits are the same page: one surface, or the same app, title and address.
fn same_page(a: &SearchHit, b: &SearchHit) -> bool {
    a.surface_id == b.surface_id || (a.app_name == b.app_name && a.window_title == b.window_title && a.url == b.url)
}

/// Merges page hits and typing hits by their place among their own kind: first page, first typed
/// text, second page, and so on.
fn by_place(mut hits: Vec<SearchHit>) -> Vec<SearchHit> {
    hits.sort_by(|a, b| a.rank.total_cmp(&b.rank));
    let (mut pages, mut typed) = (0, 0);
    let mut placed: Vec<(usize, SearchHit)> = hits.into_iter().map(|h| {
        let n = if h.kind == HitKind::Snapshot { &mut pages } else { &mut typed };
        *n += 1;
        (*n, h)
    }).collect();
    // Stable: at the same place the better score stays first.
    placed.sort_by_key(|(n, _)| *n);
    placed.into_iter().map(|(_, h)| h).collect()
}

/// Whether `url` is on `domain` or one of its subdomains.
pub fn on_domain(url: Option<&str>, domain: &str) -> bool {
    let d = domain.trim().trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.").trim_end_matches('/').to_lowercase();
    url.and_then(crate::visits::domain).is_some_and(|h| { let h = h.to_lowercase(); h == d || h.ends_with(&format!(".{d}")) })
}

/// Largest text one snapshot row grows to while its page keeps changing.
const MERGED_MAX: usize = 60_000;

pub struct Store {
    conn: Connection,
    tracker: SightingTracker,
    /// The surface of the last snapshot: (id, bundle id, url, when). A URL whose query only
    /// evolved from it within the continuity gap stays on that surface.
    last_surface: Option<(i64, String, String, f64)>,
    /// Per snapshot, the lines of its stored text that sat in a message box (see SnapshotInput::typed).
    typed: HashMap<i64, Vec<String>>,
}

const SCHEMA: &str = r#"
PRAGMA journal_mode=WAL;
PRAGMA synchronous=NORMAL;
PRAGMA foreign_keys=ON;
CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS surfaces(
    id INTEGER PRIMARY KEY,
    surface_key TEXT NOT NULL UNIQUE,
    bundle_id TEXT NOT NULL,
    app_name TEXT NOT NULL,
    window_title TEXT NOT NULL,
    url TEXT,
    is_browser INTEGER NOT NULL DEFAULT 0,
    first_seen_at REAL NOT NULL,
    last_seen_at REAL NOT NULL,
    total_dwell_s REAL NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS snapshots(
    id INTEGER PRIMARY KEY,
    surface_id INTEGER NOT NULL REFERENCES surfaces(id),
    stable_hash TEXT NOT NULL,
    text TEXT NOT NULL,
    char_count INTEGER NOT NULL,
    focused_role TEXT,
    focused_name TEXT,
    focused_path TEXT,
    first_seen_at REAL NOT NULL,
    last_seen_at REAL NOT NULL,
    duration_s REAL NOT NULL DEFAULT 0,
    sighting_count INTEGER NOT NULL DEFAULT 1,
    trigger TEXT NOT NULL,
    trigger_at REAL NOT NULL,
    stored_at REAL NOT NULL,
    capture_ms REAL NOT NULL,
    redactions INTEGER NOT NULL DEFAULT 0,
    UNIQUE(surface_id, stable_hash)
);
CREATE INDEX IF NOT EXISTS snapshots_last_seen ON snapshots(last_seen_at);
-- Everything a search needs about a hit without reading past its long text.
CREATE INDEX IF NOT EXISTS snapshots_times ON snapshots(id, surface_id, first_seen_at, last_seen_at, duration_s);
CREATE VIRTUAL TABLE IF NOT EXISTS snapshots_fts USING fts5(
    text, window_title, app_name, url, content='', contentless_delete=1, tokenize='unicode61 remove_diacritics 2');
CREATE TABLE IF NOT EXISTS edits(
    id INTEGER PRIMARY KEY,
    session_id TEXT NOT NULL UNIQUE,
    surface_id INTEGER NOT NULL REFERENCES surfaces(id),
    field_key TEXT NOT NULL,
    field_role TEXT,
    before_text TEXT NOT NULL,
    after_text TEXT NOT NULL,
    net_deleted TEXT NOT NULL,
    net_inserted TEXT NOT NULL,
    deleted_fragments TEXT NOT NULL,
    edit_count INTEGER NOT NULL,
    outcome TEXT NOT NULL,
    started_at REAL NOT NULL,
    updated_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS edits_updated ON edits(updated_at);
CREATE VIRTUAL TABLE IF NOT EXISTS edits_fts USING fts5(
    after_text, deleted, window_title, app_name, content='', contentless_delete=1, tokenize='unicode61 remove_diacritics 2');
CREATE TABLE IF NOT EXISTS events(
    id INTEGER PRIMARY KEY,
    at REAL NOT NULL,
    kind TEXT NOT NULL,
    bundle_id TEXT,
    app_name TEXT,
    surface_id INTEGER REFERENCES surfaces(id),
    snapshot_id INTEGER REFERENCES snapshots(id),
    edit_id INTEGER REFERENCES edits(id),
    dwell_s REAL,
    detail TEXT NOT NULL DEFAULT '{}'
);
CREATE INDEX IF NOT EXISTS events_at ON events(at);
CREATE TABLE IF NOT EXISTS digests(
    period TEXT PRIMARY KEY,
    bullets TEXT NOT NULL,
    model TEXT NOT NULL,
    created_at REAL NOT NULL,
    size INTEGER NOT NULL
);
"#;

const SNAPSHOT_COLUMNS: &str = "n.id, s.app_name, s.bundle_id, s.window_title, s.url, n.text, n.first_seen_at, n.last_seen_at, \
     n.duration_s, n.sighting_count, n.focused_role, n.focused_name, n.focused_path, n.trigger, \
     (n.stored_at - n.trigger_at) * 1000.0";

const EVENT_COLUMNS: &str = "e.id, e.at, e.kind, e.bundle_id, e.app_name, e.surface_id, s.window_title, s.url, \
     e.snapshot_id, e.edit_id, e.dwell_s, e.detail";

fn snapshot_row(r: &Row) -> rusqlite::Result<SnapshotRow> {
    Ok(SnapshotRow {
        id: r.get(0)?,
        app_name: r.get(1)?,
        bundle_id: r.get(2)?,
        window_title: r.get(3)?,
        url: r.get(4)?,
        text: r.get(5)?,
        first_seen: r.get(6)?,
        last_seen: r.get(7)?,
        duration: r.get(8)?,
        sightings: r.get(9)?,
        focused_role: r.get(10)?,
        focused_name: r.get(11)?,
        focused_path: r.get(12)?,
        trigger: r.get(13)?,
        latency_ms: r.get(14)?,
    })
}

fn event_row(r: &Row) -> rusqlite::Result<EventRow> {
    let detail: String = r.get(11)?;
    Ok(EventRow {
        id: r.get(0)?,
        at: r.get(1)?,
        kind: r.get(2)?,
        bundle_id: r.get(3)?,
        app_name: r.get(4)?,
        surface_id: r.get(5)?,
        window_title: r.get(6)?,
        url: r.get(7)?,
        snapshot_id: r.get(8)?,
        edit_id: r.get(9)?,
        dwell_s: r.get(10)?,
        detail: serde_json::from_str(&detail).unwrap_or(serde_json::Value::Null),
    })
}

fn secret_key(field_key: &str) -> bool {
    field_key.rsplit('|').next().is_some_and(crate::privacy::is_secret_field_name)
}

const MARK_SENT: &str = "UPDATE events SET detail=json_set(detail, '$.outcome', 'cleared', '$.chars', (SELECT length(after_text) FROM edits WHERE id=?1)) WHERE edit_id=?1 AND kind='typing_end'";

impl Store {
    /// Opens (creating if needed) the database for writing. Used by the daemon.
    pub fn open(path: &Path) -> Result<Store> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(3))?;
        conn.execute_batch(SCHEMA)?;
        conn.execute(
            "INSERT INTO meta(key, value) VALUES('schema_version', ?1) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            [SCHEMA_VERSION.to_string()],
        )?;
        // Columns added after the first release (additive; older databases get them here).
        let has_pasted: i64 = conn.query_row("SELECT count(*) FROM pragma_table_info('edits') WHERE name='pasted'", [], |r| r.get(0))?;
        if has_pasted == 0 {
            conn.execute_batch("ALTER TABLE edits ADD COLUMN pasted TEXT NOT NULL DEFAULT ''")?;
        }
        let store = Store { conn, tracker: SightingTracker::new(10.0), last_surface: None, typed: HashMap::new() };
        store.rebuild_old_index()?;
        store.repair_newline_sends()?;
        Ok(store)
    }

    /// Databases from before 2026-12-22 kept a second copy of all text inside the search index, and
    /// every screen a terminal ever showed as deleted text. Both go, once; then the file shrinks.
    fn rebuild_old_index(&self) -> Result<()> {
        let sql: String = self.conn.query_row("SELECT sql FROM sqlite_master WHERE name='snapshots_fts'", [], |r| r.get(0))?;
        if sql.contains("contentless_delete") {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute_batch("DROP TABLE snapshots_fts; DROP TABLE edits_fts;")?;
        tx.execute_batch(SCHEMA.split("PRAGMA foreign_keys=ON;").nth(1).unwrap_or_default())?;
        tx.execute_batch(
            "INSERT INTO snapshots_fts(rowid, text, window_title, app_name, url)
               SELECT n.id, n.text, s.window_title, s.app_name, coalesce(s.url, '') FROM snapshots n JOIN surfaces s ON s.id=n.surface_id;")?;
        let mut st = tx.prepare("SELECT e.id, e.after_text, e.deleted_fragments, s.window_title, s.app_name FROM edits e JOIN surfaces s ON s.id=e.surface_id")?;
        let mut rows = st.query([])?;
        while let Some(r) = rows.next()? {
            let (id, after, stored, title, app): (i64, String, String, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
            let frags: Vec<String> = serde_json::from_str(&stored).unwrap_or_default();
            let kept = crate::edits::compact_fragments(&frags);
            if kept != frags {
                tx.execute("UPDATE edits SET deleted_fragments=?2 WHERE id=?1", params![id, serde_json::to_string(&kept).unwrap_or_else(|_| "[]".into())])?;
            }
            tx.execute("INSERT INTO edits_fts(rowid, after_text, deleted, window_title, app_name) VALUES(?1,?2,?3,?4,?5)",
                       params![id, after, kept.join("\n"), title, app])?;
        }
        drop(rows);
        drop(st);
        tx.commit()?;
        // Best effort: another reader may hold the file; the freed pages are reused either way.
        let _ = self.conn.execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);");
        Ok(())
    }

    /// One-time repair (2026-12-15): Claude and ChatGPT for Mac read an empty composer as "\n", and the
    /// tracker before then took a send for a deletion: the session kept "\n" as its text and the message
    /// as its last deleted fragment, and ended idle or blurred. Those rows become sent messages.
    fn repair_newline_sends(&self) -> Result<()> {
        // Sent events repaired by the first version kept the length of the "\n" they were filed with.
        let chars_done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key='repair_sent_chars_v1'", [], |r| r.get(0)).optional()?;
        if chars_done.is_none() {
            self.conn.execute_batch(
                "UPDATE events SET detail=json_set(detail, '$.chars', (SELECT length(after_text) FROM edits WHERE id=events.edit_id))
                   WHERE kind='typing_end' AND edit_id IS NOT NULL AND json_extract(detail, '$.outcome')='cleared';
                 INSERT INTO meta(key, value) VALUES('repair_sent_chars_v1', '1') ON CONFLICT(key) DO UPDATE SET value=excluded.value;")?;
        }
        self.repair_gmail_sends()?;
        self.repair_duplicate_sends()?;
        self.repair_superseded_seen()?;
        self.repair_fill_clears()?;
        self.repair_fill_pasted()?;
        self.repair_moved_drafts()?;
        self.repair_split_sends()?;
        self.repair_invisible_names()?;
        self.repair_app_windows()?;
        const KEY: &str = "repair_newline_sends_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT e.id, e.deleted_fragments, s.window_title, s.app_name FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.outcome IN ('idle','blurred') AND e.after_text <> '' AND trim(e.after_text, char(10,13,8203,65279)) = ''",
        )?;
        let rows: Vec<(i64, String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_>>()?;
        drop(st);
        let tx = self.conn.unchecked_transaction()?;
        let mut fixed = 0;
        for (id, frags, title, app) in rows {
            let frags: Vec<String> = serde_json::from_str(&frags).unwrap_or_default();
            let Some(text) = frags.last().map(|f| f.trim().to_string()) else { continue };
            if text.chars().count() < 2 {
                continue;
            }
            let rest: Vec<&String> = frags[..frags.len() - 1].iter().collect();
            tx.execute("UPDATE edits SET after_text=?2, outcome='cleared', deleted_fragments=?3 WHERE id=?1",
                       params![id, text, serde_json::to_string(&rest).unwrap_or_else(|_| "[]".into())])?;
            tx.execute(MARK_SENT, [id])?;
            tx.execute("DELETE FROM edits_fts WHERE rowid=?1", [id])?;
            tx.execute("INSERT INTO edits_fts(rowid, after_text, deleted, window_title, app_name) VALUES(?1,?2,?3,?4,?5)",
                       params![id, text, rest.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n"), title, app])?;
            fixed += 1;
        }
        // Older typing_end events do not say whether the field was a search or address box.
        let mut st = tx.prepare("SELECT ev.id, e.field_key FROM events ev JOIN edits e ON e.id=ev.edit_id WHERE ev.kind='typing_end'")?;
        let keyed: Vec<(i64, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_>>()?;
        drop(st);
        for (ev, key) in keyed {
            if crate::edits::is_search_field(&key) {
                tx.execute("UPDATE events SET detail=json_set(detail, '$.search', json('true')) WHERE id=?1", [ev])?;
            }
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                   params![KEY, fixed.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time repair (2026-12-16): Gmail closes the reply box on send instead of emptying it, so
    /// sends there were filed as drafts. One whose text then shows in the thread as a message (under
    /// "Show details") within 15 minutes was sent; an earlier go at the same text is not a send.
    fn repair_gmail_sends(&self) -> Result<()> {
        const KEY: &str = "repair_gmail_sends_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT e.id, e.field_key, e.after_text, e.started_at, e.updated_at, s.bundle_id FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.outcome IN ('idle','blurred') AND (s.window_title LIKE '%- Gmail' OR s.url LIKE '%mail.google.com%')
               AND e.field_key LIKE '%|Message Body' ORDER BY e.started_at",
        )?;
        let rows: Vec<(i64, String, String, f64, f64, String)> =
            st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_>>()?;
        drop(st);
        let mut snaps = self.conn.prepare(
            "SELECT n.text FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE s.bundle_id=?1 AND n.last_seen_at >= ?2 AND n.first_seen_at <= ?2 + 900",
        )?;
        let mut sent: Vec<usize> = Vec::new();
        for (i, (_, _, text, _, updated, bundle)) in rows.iter().enumerate() {
            let texts: Vec<String> = snaps.query_map(params![bundle, updated], |r| r.get(0))?.collect::<Result<_>>()?;
            if texts.iter().any(|t| crate::edits::gmail_thread_shows(t, text)) {
                sent.push(i);
            }
        }
        drop(snaps);
        let tx = self.conn.unchecked_transaction()?;
        let mut fixed = 0;
        for &i in &sent {
            let (id, key, text, started, _, _) = &rows[i];
            let carried_on = rows.iter().any(|(_, k, t, s, _, _)| k == key && s > started && *s - *started <= 900.0
                && crate::edits::continues(text, t));
            if carried_on {
                continue;
            }
            tx.execute("UPDATE edits SET outcome='cleared' WHERE id=?1", [id])?;
            tx.execute(MARK_SENT, [id])?;
            fixed += 1;
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                   params![KEY, fixed.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// Whether this exact text was sent in this app since `since` by another typing session.
    pub fn sent_recently(&self, bundle_id: &str, text: &str, since: f64, not_session: &str) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT count(*) FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.outcome='cleared' AND s.bundle_id=?1 AND e.after_text=?2 AND e.updated_at >= ?3 AND e.session_id <> ?4",
            params![bundle_id, text, since, not_session], |r| r.get::<_, i64>(0))? > 0)
    }

    /// Removes a typing session that was a misread (and its events): it never happened.
    pub fn drop_edit(&self, session_id: &str) -> Result<()> {
        let id: Option<i64> = self.conn.query_row("SELECT id FROM edits WHERE session_id=?1", [session_id], |r| r.get(0)).optional()?;
        if let Some(id) = id {
            Self::drop_edit_id(&self.conn, id)?;
        }
        Ok(())
    }

    fn drop_edit_id(conn: &Connection, id: i64) -> Result<()> {
        conn.execute("DELETE FROM events WHERE edit_id=?1", [id])?;
        conn.execute("DELETE FROM edits_fts WHERE rowid=?1", [id])?;
        conn.execute("DELETE FROM edits WHERE id=?1", [id])?;
        Ok(())
    }

    /// One-time repair (2026-12-16): a box read again with text already sent from it (another tab's
    /// title, so another field key) was stored as a second send with no typing of its own.
    fn repair_duplicate_sends(&self) -> Result<()> {
        const KEY: &str = "repair_duplicate_sends_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT e.id FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.outcome='cleared' AND e.before_text=e.after_text AND e.edit_count <= 1 AND EXISTS (
               SELECT 1 FROM edits e2 JOIN surfaces s2 ON s2.id=e2.surface_id WHERE e2.outcome='cleared'
                 AND s2.bundle_id=s.bundle_id AND e2.after_text=e.after_text AND e2.id <> e.id
                 AND e2.updated_at BETWEEN e.updated_at - 600 AND e.updated_at)",
        )?;
        let ids: Vec<i64> = st.query_map([], |r| r.get(0))?.collect::<Result<_>>()?;
        drop(st);
        let tx = self.conn.unchecked_transaction()?;
        for &id in &ids {
            Self::drop_edit_id(&tx, id)?;
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                   params![KEY, ids.len().to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time repair (2026-12-16): a go left unsent and then sent unchanged from the same box was
    /// also marked sent when the chat showed the text. The box still held its text, so it was not.
    fn repair_superseded_seen(&self) -> Result<()> {
        const KEY: &str = "repair_superseded_seen_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT e.id, e.after_text, l.before_text, l.after_text FROM edits e JOIN edits l
               ON l.field_key=e.field_key AND l.outcome='cleared' AND l.started_at > e.started_at
              AND l.started_at - e.updated_at <= 900
             WHERE e.outcome='cleared' AND EXISTS (SELECT 1 FROM events v WHERE v.edit_id=e.id AND v.kind='typing_sent_seen')",
        )?;
        let pairs: Vec<(i64, String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_>>()?;
        drop(st);
        let mut ids: Vec<i64> = pairs.into_iter().filter(|(_, a, lb, la)| crate::edits::same_message(a, lb, la)).map(|p| p.0).collect();
        ids.dedup();
        let tx = self.conn.unchecked_transaction()?;
        for &id in &ids {
            tx.execute("UPDATE edits SET outcome='blurred' WHERE id=?1", [id])?;
            tx.execute("DELETE FROM events WHERE edit_id=?1 AND kind='typing_sent_seen'", [id])?;
            tx.execute("UPDATE events SET detail=json_set(detail, '$.outcome', 'blurred') WHERE edit_id=?1 AND kind='typing_end'", [id])?;
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                   params![KEY, ids.len().to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time repair (2026-12-19): around Lens's own fill, an emptied box was stored as a send when
    /// it was the hint the fill replaced, or a draft deleted from a Gmail body (Gmail closes the box
    /// on send instead). Neither was sent.
    fn repair_fill_clears(&self) -> Result<()> {
        const KEY: &str = "repair_fill_clears_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT e.id, e.after_text, s.window_title, s.url,
                    coalesce(json_extract(f.detail, '$.field_before'), ''), coalesce(json_extract(f.detail, '$.draft'), '')
             FROM edits e JOIN surfaces s ON s.id=e.surface_id JOIN events f
               ON f.kind='fill' AND f.bundle_id=s.bundle_id
              AND e.updated_at BETWEEN f.at - coalesce(json_extract(f.detail, '$.ms'), 0) / 1000.0 - 1 AND f.at + ?1
             WHERE e.outcome='cleared'
               AND NOT EXISTS (SELECT 1 FROM events v WHERE v.edit_id=e.id AND v.kind='typing_sent_seen')",
        )?;
        let rows: Vec<(i64, String, String, Option<String>, String, String)> = st
            .query_map([crate::fill::FILL_SETTLE_S], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?
            .collect::<Result<_>>()?;
        drop(st);
        let w = crate::edits::words;
        let mut ids: Vec<i64> = rows.into_iter().filter(|(_, after, title, url, hint, draft)| {
            let a = w(after);
            !a.is_empty() && (a == w(hint) || (crate::edits::is_gmail(title, url.as_deref()) && a == w(draft)))
        }).map(|r| r.0).collect();
        ids.sort_unstable();
        ids.dedup();
        let tx = self.conn.unchecked_transaction()?;
        for &id in &ids {
            tx.execute("UPDATE edits SET outcome='blurred' WHERE id=?1", [id])?;
            tx.execute("UPDATE events SET detail=json_set(detail, '$.outcome', 'blurred') WHERE edit_id=?1 AND kind='typing_end'", [id])?;
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                   params![KEY, ids.len().to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time backfill (2026-12-19): typing sessions that received a Lens fill before pastes were
    /// recorded get the fill's draft as their pasted block, so earlier drafts count for the voice.
    fn repair_fill_pasted(&self) -> Result<()> {
        const KEY: &str = "repair_fill_pasted_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT f.at, f.bundle_id, json_extract(f.detail, '$.draft') FROM events f
             WHERE f.kind='fill' AND json_extract(f.detail, '$.ok')=1 AND length(coalesce(json_extract(f.detail, '$.draft'), '')) > 0",
        )?;
        let fills: Vec<(f64, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_>>()?;
        drop(st);
        let w = crate::edits::words;
        let mut n = 0;
        let tx = self.conn.unchecked_transaction()?;
        for (at, bundle, draft) in fills {
            let d = w(&draft);
            let head: String = d.split(' ').take(6).collect::<Vec<_>>().join(" ");
            let mut st = tx.prepare(
                "SELECT e.id, e.before_text, e.after_text, e.deleted_fragments FROM edits e JOIN surfaces s ON s.id=e.surface_id
                 WHERE s.bundle_id=?1 AND e.pasted='' AND e.updated_at >= ?2 - 5 AND e.started_at <= ?2 + 600 ORDER BY e.started_at",
            )?;
            let cands: Vec<(i64, String, String, String)> = st.query_map(params![bundle, at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_>>()?;
            drop(st);
            if let Some((id, ..)) = cands.into_iter().find(|(_, b, a, f)| w(&format!("{b}\n{a}\n{f}")).contains(&head)) {
                tx.execute("UPDATE edits SET pasted=?1 WHERE id=?2", params![draft, id])?;
                n += 1;
            }
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                   params![KEY, n.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time repair (2026-12-19, again 2026-12-22 for moved drafts and form fields): sends that a
    /// later one replaces (see supersede_sends) and form fields that emptied, applied to the rows
    /// stored before those rules, oldest first.
    fn repair_split_sends(&self) -> Result<()> {
        const KEY: &str = "repair_split_sends_v2";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        type Row = (i64, String, String, String, f64, Option<String>);
        let mut st = self.conn.prepare("SELECT id, field_key, before_text, after_text, updated_at, field_role FROM edits WHERE outcome='cleared' ORDER BY updated_at")?;
        let rows: Vec<Row> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)))?.collect::<Result<_>>()?;
        drop(st);
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        for (id, key, before, after, at, role) in rows {
            if crate::edits::is_search_field(&key) {
                continue;
            }
            if !crate::edits::is_message_field(role.as_deref(), key.rsplit('|').next()) {
                self.mark_unsent(id)?;
                n += 1;
            } else {
                n += self.supersede_sends(&key, &before, &after, at, id)?;
            }
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![KEY, n.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time repair (2026-12-19): app names and titles stored with invisible direction marks
    /// ("\u{200e}WhatsApp") did not match an app filter; field keys get the same cleaning.
    fn repair_invisible_names(&self) -> Result<()> {
        const KEY: &str = "repair_invisible_names_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let clean = crate::normalize::strip_invisible;
        let tx = self.conn.unchecked_transaction()?;
        let mut n = 0;
        let surfaces: Vec<(i64, String, String)> = tx.prepare("SELECT id, app_name, window_title FROM surfaces")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<_>>()?;
        for (id, app, title) in surfaces {
            if clean(&app) != app || clean(&title) != title {
                n += tx.execute("UPDATE surfaces SET app_name=?1, window_title=?2 WHERE id=?3", params![clean(&app), clean(&title), id])?;
            }
        }
        let keys: Vec<(i64, String)> = tx.prepare("SELECT id, field_key FROM edits")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_>>()?;
        for (id, key) in keys {
            if clean(&key) != key {
                n += tx.execute("UPDATE edits SET field_key=?1 WHERE id=?2", params![clean(&key), id])?;
            }
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![KEY, n.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time repair (2026-12-22): an app that shows one address whatever is open (ChatGPT for Mac)
    /// had all its chats on one row, under the name of the last one; and Claude's pages were called
    /// "Claude". Each chat gets its own row, named by what the window said at the time.
    fn repair_app_windows(&self) -> Result<()> {
        use crate::normalize::{identity, is_generic_title, normalize_title};
        const KEY: &str = "repair_app_windows_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let tx = self.conn.unchecked_transaction()?;
        let surfaces: Vec<(i64, SurfaceInfo)> = tx.prepare("SELECT id, bundle_id, app_name, window_title, url FROM surfaces WHERE is_browser=0 AND url IS NOT NULL")?
            .query_map([], |r| Ok((r.get(0)?, SurfaceInfo { bundle_id: r.get(1)?, app_name: r.get(2)?, window_title: r.get(3)?, url: r.get(4)?,
                is_browser: false, is_private_window: false })))?.collect::<Result<_>>()?;
        let (mut moved, mut renamed) = (Vec::new(), Vec::new());
        for (id, s) in surfaces {
            let snaps: Vec<(i64, String)> = tx.prepare("SELECT id, text FROM snapshots WHERE surface_id=?1 ORDER BY last_seen_at DESC")?
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<_>>()?;
            // A page at a web address stays one row; it only lacks its name. The page's own title is
            // its first line that ends in the app's name ("Trip plan - Claude Code").
            if identity(&s.bundle_id, "x", s.url.as_deref()).0.is_some() {
                let named = |l: &&str| {
                    let short = crate::digest::clean_title(&s.app_name, l);
                    !short.is_empty() && short.chars().count() < l.trim().chars().count() && l.trim().starts_with(&short)
                };
                if is_generic_title(&s.app_name, &s.window_title)
                    && let Some(name) = snaps.iter().find_map(|(_, t)| t.lines().take(1).find(named)) {
                    tx.execute("UPDATE surfaces SET window_title=?2 WHERE id=?1", params![id, name.trim()])?;
                    renamed.push(id);
                }
                continue;
            }
            // The names this window is known to have had, by event and by typing session.
            type Ev = (i64, String, Option<i64>, Option<i64>, Option<String>);
            let events: Vec<Ev> = tx.prepare(
                "SELECT id, kind, snapshot_id, edit_id, json_extract(detail, '$.title') FROM events WHERE surface_id=?1 ORDER BY at, id")?
                .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_>>()?;
            let edits: std::collections::HashMap<i64, String> = tx.prepare("SELECT id, field_key FROM edits WHERE surface_id=?1")?
                .query_map([id], |r| Ok((r.get(0)?, r.get::<_, String>(1)?)))?.collect::<Result<Vec<_>>>()?.into_iter()
                .filter_map(|(e, k)| k.split('|').nth(1).map(|t| (e, t.to_string()))).collect();
            let mut names: std::collections::HashSet<String> = edits.values().cloned().collect();
            names.extend(events.iter().filter_map(|e| e.4.as_deref()).map(normalize_title));
            let own = normalize_title(&s.window_title);
            names.insert(own.clone());
            names.remove("");
            // A window that never said its name stays as it is.
            let snaps: std::collections::HashMap<i64, String> = snaps.into_iter().filter_map(|(n, text)| {
                text.lines().map(normalize_title).find(|l| names.contains(l)).map(|t| (n, t))
            }).collect();
            let mut rows: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
            let mut row = |title: &str| -> Result<i64> {
                if let Some(&r) = rows.get(title) {
                    return Ok(r);
                }
                let key = surface_key(&s.bundle_id, title, s.url.as_deref());
                let known: Option<i64> = tx.query_row("SELECT id FROM surfaces WHERE surface_key=?1", [&key], |r| r.get(0)).optional()?;
                let r = match known {
                    Some(r) => r,
                    None if title == own => {
                        tx.execute("UPDATE surfaces SET surface_key=?2 WHERE id=?1", params![id, key])?;
                        id
                    }
                    None => {
                        tx.execute("INSERT INTO surfaces(surface_key, bundle_id, app_name, window_title, url, is_browser, first_seen_at, last_seen_at)
                                    SELECT ?2, bundle_id, app_name, ?3, url, 0, first_seen_at, last_seen_at FROM surfaces WHERE id=?1", params![id, key, title])?;
                        tx.last_insert_rowid()
                    }
                };
                rows.insert(title.to_string(), r);
                Ok(r)
            };
            let home = row(&own)?;
            for (n, t) in &snaps {
                let to = row(t)?;
                if to != id {
                    // Two rows of one text, from two addresses of the same chat: both stay.
                    tx.execute("UPDATE snapshots SET surface_id=?2, stable_hash=CASE WHEN EXISTS(SELECT 1 FROM snapshots o WHERE o.surface_id=?2
                                  AND o.stable_hash=snapshots.stable_hash) THEN stable_hash || '#' || id ELSE stable_hash END WHERE id=?1", params![n, to])?;
                }
            }
            for (e, t) in &edits {
                tx.execute("UPDATE edits SET surface_id=?2 WHERE id=?1", params![e, row(t)?])?;
            }
            let mut now = home;
            for (e, kind, snap, edit, title) in events {
                let name = snap.and_then(|n| snaps.get(&n).cloned()).or_else(|| edit.and_then(|n| edits.get(&n).cloned()))
                    .or_else(|| title.filter(|_| kind == "surface_enter").map(|t| normalize_title(&t)));
                if let Some(t) = name.filter(|t| !t.is_empty()) {
                    now = row(&t)?;
                }
                tx.execute("UPDATE events SET surface_id=?2 WHERE id=?1", params![e, now])?;
            }
            moved.extend(rows.into_values());
            if home != id {
                // Its chat already has a row (another address of the same app): nothing stays here.
                tx.execute("UPDATE snapshots SET surface_id=?2, stable_hash=stable_hash || '#' || id WHERE surface_id=?1", params![id, home])?;
                tx.execute("DELETE FROM surfaces WHERE id=?1", [id])?;
            }
        }
        moved.sort_unstable();
        moved.dedup();
        for id in &moved {
            tx.execute(
                "UPDATE surfaces SET total_dwell_s=(SELECT coalesce(sum(dwell_s), 0) FROM events WHERE surface_id=?1),
                   first_seen_at=coalesce((SELECT min(at) FROM events WHERE surface_id=?1), first_seen_at),
                   last_seen_at=max(coalesce((SELECT max(at) FROM events WHERE surface_id=?1), 0), coalesce((SELECT max(last_seen_at) FROM snapshots WHERE surface_id=?1), 0))
                 WHERE id=?1", [id])?;
        }
        for id in moved.iter().chain(&renamed) {
            tx.execute("DELETE FROM snapshots_fts WHERE rowid IN (SELECT id FROM snapshots WHERE surface_id=?1)", [id])?;
            tx.execute("INSERT INTO snapshots_fts(rowid, text, window_title, app_name, url)
                          SELECT n.id, n.text, s.window_title, s.app_name, coalesce(s.url, '') FROM snapshots n JOIN surfaces s ON s.id=n.surface_id WHERE s.id=?1", [id])?;
            tx.execute("DELETE FROM edits_fts WHERE rowid IN (SELECT id FROM edits WHERE surface_id=?1)", [id])?;
            tx.execute("INSERT INTO edits_fts(rowid, after_text, deleted, window_title, app_name)
                          SELECT e.id, e.after_text, (SELECT coalesce(group_concat(value, char(10)), '') FROM json_each(e.deleted_fragments)), s.window_title, s.app_name
                          FROM edits e JOIN surfaces s ON s.id=e.surface_id WHERE s.id=?1", [id])?;
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                   params![KEY, format!("{} split, {} named", moved.len(), renamed.len())])?;
        tx.commit()?;
        Ok(())
    }

    /// One-time repair (2026-12-19): a half draft emptied right after its full version was sent from
    /// another conversation of the same app (see sent_elsewhere_containing) was stored as a send.
    fn repair_moved_drafts(&self) -> Result<()> {
        const KEY: &str = "repair_moved_drafts_v1";
        let done: Option<String> = self.conn.query_row("SELECT value FROM meta WHERE key=?1", [KEY], |r| r.get(0)).optional()?;
        if done.is_some() {
            return Ok(());
        }
        let mut st = self.conn.prepare(
            "SELECT e.id, s.bundle_id, e.field_key, e.after_text, e.updated_at FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.outcome='cleared' AND NOT EXISTS (SELECT 1 FROM events v WHERE v.edit_id=e.id AND v.kind='typing_sent_seen')",
        )?;
        let rows: Vec<(i64, String, String, String, f64)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_>>()?;
        drop(st);
        let mut ids = Vec::new();
        for (id, bundle, key, after, at) in rows {
            if !crate::edits::is_search_field(&key) && self.sent_elsewhere_containing(&bundle, &key, &after, at)? {
                ids.push(id);
            }
        }
        let tx = self.conn.unchecked_transaction()?;
        for &id in &ids {
            tx.execute("UPDATE edits SET outcome='blurred' WHERE id=?1", [id])?;
            tx.execute("UPDATE events SET detail=json_set(detail, '$.outcome', 'blurred') WHERE edit_id=?1 AND kind='typing_end'", [id])?;
        }
        tx.execute("INSERT INTO meta(key, value) VALUES(?1, ?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value", params![KEY, ids.len().to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// The emptied box turned out to be a discarded draft. False when the row is no longer a send
    /// (a later one replaced it).
    pub fn take_back_send(&self, edit_id: i64) -> Result<bool> {
        let n = self.conn.execute("UPDATE edits SET outcome='blurred' WHERE id=?1 AND outcome='cleared'", [edit_id])?;
        if n > 0 {
            self.conn.execute("UPDATE events SET detail=json_set(detail, '$.outcome', 'blurred') WHERE edit_id=?1 AND kind='typing_end'", [edit_id])?;
        }
        Ok(n > 0)
    }

    /// A typing session found to be sent after its typing_end was logged: the event says so too.
    pub fn mark_sent(&self, edit_id: i64) -> Result<()> {
        self.conn.execute(MARK_SENT, [edit_id])?;
        Ok(())
    }

    /// Opens an existing database read-only. Used by the CLI while the daemon writes.
    pub fn open_read_only(path: &Path) -> Result<Store> {
        let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        conn.busy_timeout(std::time::Duration::from_secs(3))?;
        Ok(Store { conn, tracker: SightingTracker::new(10.0), last_surface: None, typed: HashMap::new() })
    }

    pub fn set_continuity_gap(&mut self, seconds: f64) {
        self.tracker = SightingTracker::new(seconds);
    }

    pub fn break_continuity(&mut self) {
        self.tracker.break_continuity();
        self.last_surface = None;
    }

    fn upsert_surface(tx: &Connection, s: &SurfaceInfo, now: f64, last: &mut Option<(i64, String, String, f64)>,
                      gap: f64) -> Result<i64> {
        let clean = SurfaceInfo { app_name: crate::normalize::strip_invisible(&s.app_name),
            window_title: crate::normalize::strip_invisible(&s.window_title), ..s.clone() };
        let s = &clean;
        let key = surface_key(&s.bundle_id, &s.window_title, s.url.as_deref());
        let known: Option<i64> = tx.query_row("SELECT id FROM surfaces WHERE surface_key=?1", [&key], |r| r.get(0)).optional()?;
        // A search box that mirrors into the URL rewrites it on every keystroke: keep one surface.
        if known.is_none()
            && crate::normalize::identity(&s.bundle_id, &s.window_title, s.url.as_deref()).0.is_some()
            && let (Some(url), Some((id, bundle, last_url, at))) = (s.url.as_deref(), last.as_mut())
            && *bundle == s.bundle_id
            && now - *at <= gap
            && crate::normalize::query_evolved(last_url, url)
        {
            tx.execute("UPDATE surfaces SET window_title=?1, url=?2, last_seen_at=max(last_seen_at, ?3) WHERE id=?4",
                       params![s.window_title, url, now, *id])?;
            *last_url = url.to_string();
            *at = now;
            return Ok(*id);
        }
        let id: i64 = tx.query_row(
            "INSERT INTO surfaces(surface_key, bundle_id, app_name, window_title, url, is_browser, first_seen_at, last_seen_at)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?7)
             ON CONFLICT(surface_key) DO UPDATE SET window_title=CASE WHEN ?8 THEN window_title ELSE excluded.window_title END,
               url=excluded.url, app_name=excluded.app_name, last_seen_at=max(last_seen_at, excluded.last_seen_at)
             RETURNING id",
            // A page keeps its name when its window says only the app's for a moment.
            params![key, s.bundle_id, s.app_name, s.window_title, s.url, s.is_browser, now,
                    crate::normalize::is_generic_title(&s.app_name, &s.window_title)],
            |r| r.get(0),
        )?;
        *last = Some((id, s.bundle_id.clone(), s.url.clone().unwrap_or_default(), now));
        Ok(id)
    }

    /// Stores a snapshot, or updates the existing one when the same content was already seen on this surface.
    pub fn record_snapshot(&mut self, c: &SnapshotInput, now: f64) -> Result<RecordResult> {
        let tx = self.conn.transaction()?;
        let typed = &mut self.typed;
        let surface_id = Self::upsert_surface(&tx, &c.surface, now, &mut self.last_surface, self.tracker.max_gap)?;
        let existing: Option<(i64, f64, f64, f64, i64, String)> = tx
            .query_row(
                "SELECT id, first_seen_at, last_seen_at, duration_s, sighting_count, text FROM snapshots
                 WHERE surface_id=?1 AND stable_hash=?2",
                params![surface_id, c.stable_hash],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .optional()?;
        let key = format!("{surface_id}:{}", c.stable_hash);
        // A focused field that is the whole window (a terminal) keeps one stable hash for good. When
        // its row is full, that row is closed under its own hash and the screen starts a new one.
        let existing = match existing {
            Some((id, .., text)) if c.text.chars().count() <= MERGED_MAX / 2 && Self::merged_text(&text, &c.text, typed.get(&id)).is_none() => {
                tx.execute("UPDATE snapshots SET stable_hash=stable_hash || '#' || id WHERE id=?1", [id])?;
                None
            }
            e => e,
        };
        let result = if let Some((id, first, last, dur, n, text)) = existing {
            let prior = SightingStats { first_seen: first, last_seen: last, duration: dur, sightings: n };
            let stats = self.tracker.observe(&key, Some(prior), now);
            let merged = Self::merged_text(&text, &c.text, typed.get(&id)).unwrap_or_else(|| c.text.clone());
            let text_changed = text != merged;
            if text_changed {
                tx.execute(
                    "UPDATE snapshots SET last_seen_at=?1, duration_s=?2, sighting_count=?3, text=?4, char_count=?5,
                       focused_role=?6, focused_name=?7, focused_path=?8 WHERE id=?9",
                    params![stats.last_seen, stats.duration, stats.sightings, merged, merged.chars().count() as i64,
                            c.focused_role, c.focused_name, c.focused_path, id],
                )?;
                tx.execute("DELETE FROM snapshots_fts WHERE rowid=?1", [id])?;
                Self::insert_snapshot_fts(&tx, id, c, &merged)?;
            } else {
                tx.execute(
                    "UPDATE snapshots SET last_seen_at=?1, duration_s=?2, sighting_count=?3 WHERE id=?4",
                    params![stats.last_seen, stats.duration, stats.sightings, id],
                )?;
            }
            RecordResult { snapshot_id: id, surface_id, is_new: false, text_changed, stats }
        } else if let Some((id, first, last, dur, n, old_hash, merged)) = Self::evolving(&tx, surface_id, &c.text, now, self.tracker.max_gap)?
            .and_then(|(id, f, l, d, n, h)| {
                let old: String = tx.query_row("SELECT text FROM snapshots WHERE id=?1", [id], |r| r.get(0)).ok()?;
                Self::merged_text(&old, &c.text, typed.get(&id)).map(|m| (id, f, l, d, n, h, m))
            }) {
            // The page on screen kept changing (live transcript, chat, captions): update that row
            // instead of storing a near-copy every poll. Viewing time continues across the change.
            let prior = SightingStats { first_seen: first, last_seen: last, duration: dur, sightings: n };
            let stats = self.tracker.observe(&format!("{surface_id}:{old_hash}"), Some(prior), now);
            self.tracker.rekey(&key);
            tx.execute(
                "UPDATE snapshots SET stable_hash=?1, text=?2, char_count=?3, focused_role=?4, focused_name=?5,
                   focused_path=?6, last_seen_at=?7, duration_s=?8, sighting_count=?9 WHERE id=?10",
                params![c.stable_hash, merged, merged.chars().count() as i64, c.focused_role, c.focused_name,
                        c.focused_path, stats.last_seen, stats.duration, stats.sightings, id],
            )?;
            tx.execute("DELETE FROM snapshots_fts WHERE rowid=?1", [id])?;
            Self::insert_snapshot_fts(&tx, id, c, &merged)?;
            RecordResult { snapshot_id: id, surface_id, is_new: false, text_changed: true, stats }
        } else {
            let stats = self.tracker.observe(&key, None, now);
            tx.execute(
                "INSERT INTO snapshots(surface_id, stable_hash, text, char_count, focused_role, focused_name, focused_path,
                   first_seen_at, last_seen_at, duration_s, sighting_count, trigger, trigger_at, stored_at, capture_ms, redactions)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16)",
                params![surface_id, c.stable_hash, c.text, c.text.chars().count() as i64, c.focused_role, c.focused_name,
                        c.focused_path, stats.first_seen, stats.last_seen, stats.duration, stats.sightings, c.trigger,
                        c.trigger_at, crate::now(), c.capture_ms, c.redactions],
            )?;
            let id = tx.last_insert_rowid();
            Self::insert_snapshot_fts(&tx, id, c, &c.text)?;
            RecordResult { snapshot_id: id, surface_id, is_new: true, text_changed: true, stats }
        };
        tx.commit()?;
        if c.typed.is_empty() {
            typed.remove(&result.snapshot_id);
        } else {
            typed.insert(result.snapshot_id, c.typed.clone());
        }
        Ok(result)
    }

    /// The text to keep when a page is updated in place: the new text, with the meaningful lines
    /// that dropped out of the old one kept on top in their order (people who left a call, chat
    /// messages scrolled off the top, with who wrote them and when). Bare numbers, clock times and
    /// "N minutes ago" are not kept by themselves,
    /// nor what was in a message box (`typed`): it was deleted or sent, and a sent message shows in the chat.
    /// None when the result would grow past MERGED_MAX: then the old version stays its own row.
    fn merged_text(old: &str, new: &str, typed: Option<&Vec<String>>) -> Option<String> {
        let now: std::collections::HashSet<&str> = new.lines().map(str::trim).collect();
        let mut seen = std::collections::HashSet::new();
        // A line that is the start of a current one, or the reverse, was being typed or edited.
        let edited = |l: &str| now.iter().any(|n| n.chars().count() >= 3 && (n.starts_with(l) || l.starts_with(n)));
        let was: Vec<&str> = old.lines().map(str::trim).collect();
        let mut times: HashMap<&str, usize> = HashMap::new();
        was.iter().for_each(|l| *times.entry(l).or_default() += 1);
        let clock = |l: &str| crate::normalize::is_volatile_line(l);
        let mut keep = vec![false; was.len()];
        for (i, l) in was.iter().enumerate() {
            keep[i] = !now.contains(l) && l.split_whitespace().count() >= 2 && !clock(l)
                && !edited(l) && !typed.is_some_and(|t| t.iter().any(|x| x == l)) && seen.insert(*l);
            // Who wrote it and when stand above a chat message, and are still on screen for others.
            if keep[i] && i > 0 && !was[i - 1].is_empty() && (clock(was[i - 1]) || times[was[i - 1]] > 1) {
                keep[i - 1] = true;
                if i > 1 && clock(was[i - 1]) && !was[i - 2].is_empty() && !clock(was[i - 2]) && was[i - 2].split_whitespace().count() <= 6 {
                    keep[i - 2] = true;
                }
            }
        }
        let kept: Vec<&str> = was.iter().zip(&keep).filter(|(_, k)| **k).map(|(l, _)| *l).collect();
        if kept.is_empty() {
            return Some(new.to_string());
        }
        let merged = format!("{}\n{new}", kept.join("\n"));
        (merged.chars().count() <= MERGED_MAX).then_some(merged)
    }

    /// The surface's latest snapshot if it was on screen within `max_gap` seconds and the new text
    /// still holds most of its lines (at least 60%), i.e. the same page that kept changing.
    #[allow(clippy::type_complexity)]
    fn evolving(tx: &Connection, surface_id: i64, new_text: &str, now: f64, max_gap: f64)
        -> Result<Option<(i64, f64, f64, f64, i64, String)>> {
        let latest: Option<(i64, f64, f64, f64, i64, String, String)> = tx
            .query_row(
                "SELECT id, first_seen_at, last_seen_at, duration_s, sighting_count, text, stable_hash FROM snapshots
                 WHERE surface_id=?1 ORDER BY last_seen_at DESC LIMIT 1",
                [surface_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)),
            )
            .optional()?;
        let Some((id, first, last, dur, n, old_text, old_hash)) = latest else { return Ok(None) };
        if now < last || now - last > max_gap {
            return Ok(None);
        }
        let lines = |t: &str| t.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect::<std::collections::HashSet<_>>();
        let (old, new) = (lines(&old_text), lines(new_text));
        let kept = old.iter().filter(|l| new.contains(*l)).count();
        let same_page = old.len() >= 2 && kept * 10 >= old.len() * 6;
        Ok(same_page.then_some((id, first, last, dur, n, old_hash)))
    }

    fn insert_snapshot_fts(tx: &Connection, id: i64, c: &SnapshotInput, text: &str) -> Result<()> {
        tx.execute(
            "INSERT INTO snapshots_fts(rowid, text, window_title, app_name, url) VALUES(?1,?2,?3,?4,?5)",
            params![id, text, c.surface.window_title, c.surface.app_name, c.surface.url.clone().unwrap_or_default()],
        )?;
        Ok(())
    }

    /// Inserts or updates one typing session (keyed by its id). Returns the edit row id.
    pub fn record_edit(&mut self, e: &EditSession, surface: &SurfaceInfo, field_role: Option<&str>) -> Result<i64> {
        let tx = self.conn.transaction()?;
        let surface_id = Self::upsert_surface(&tx, surface, e.updated_at, &mut self.last_surface, self.tracker.max_gap)?;
        let net = e.net_hunk();
        let fragments = serde_json::to_string(&e.deleted_fragments).unwrap_or_else(|_| "[]".into());
        let id: i64 = tx.query_row(
            "INSERT INTO edits(session_id, surface_id, field_key, field_role, before_text, after_text, net_deleted,
               net_inserted, deleted_fragments, edit_count, outcome, started_at, updated_at, pasted)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14)
             ON CONFLICT(session_id) DO UPDATE SET after_text=excluded.after_text, net_deleted=excluded.net_deleted,
               net_inserted=excluded.net_inserted, deleted_fragments=excluded.deleted_fragments,
               edit_count=excluded.edit_count, outcome=excluded.outcome, updated_at=excluded.updated_at, pasted=excluded.pasted
             RETURNING id",
            params![e.id, surface_id, e.field_key, field_role, e.before, e.after,
                    net.as_ref().map(|h| h.deleted.clone()).unwrap_or_default(),
                    net.as_ref().map(|h| h.inserted.clone()).unwrap_or_default(),
                    fragments, e.edit_count, e.outcome.as_str(), e.started_at, e.updated_at, e.pasted],
            |r| r.get(0),
        )?;
        tx.execute("DELETE FROM edits_fts WHERE rowid=?1", [id])?;
        tx.execute(
            "INSERT INTO edits_fts(rowid, after_text, deleted, window_title, app_name) VALUES(?1,?2,?3,?4,?5)",
            params![id, e.after, e.deleted_fragments.join("\n"), surface.window_title, surface.app_name],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub fn log_event(&mut self, e: &NewEvent) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO events(at, kind, bundle_id, app_name, surface_id, snapshot_id, edit_id, detail)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![e.at, e.kind, e.bundle_id, e.app_name, e.surface_id, e.snapshot_id, e.edit_id, e.detail.to_string()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The person turns out to have left at `at`: what was on screen after that was not viewed.
    pub fn end_viewing(&mut self, at: f64) -> Result<()> {
        // Through the index: reaching the times in the table itself walks every page of text.
        self.conn.execute(
            "UPDATE snapshots SET duration_s=max(0, duration_s - (last_seen_at - ?1))
             WHERE duration_s > 0 AND id IN (SELECT id FROM snapshots INDEXED BY snapshots_times WHERE last_seen_at > ?1)",
            [at],
        )?;
        Ok(())
    }

    /// Records how long a surface stayed in front, on its `surface_enter` event and the surface total.
    pub fn close_dwell(&mut self, event_id: i64, surface_id: i64, dwell: f64) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("UPDATE events SET dwell_s=?1 WHERE id=?2", params![dwell, event_id])?;
        tx.execute("UPDATE surfaces SET total_dwell_s=total_dwell_s+?1 WHERE id=?2", params![dwell, surface_id])?;
        tx.commit()
    }

    /// Saves (or replaces) the digest of one period, for example "2026-12-07T09".
    pub fn put_digest(&self, period: &str, bullets: &[String], model: &str, created_at: f64, size: i64) -> Result<()> {
        self.conn.execute(
            "INSERT INTO digests(period, bullets, model, created_at, size) VALUES(?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(period) DO UPDATE SET bullets=excluded.bullets, model=excluded.model, \
             created_at=excluded.created_at, size=excluded.size",
            params![period, serde_json::to_string(bullets).unwrap_or_default(), model, created_at, size],
        )?;
        Ok(())
    }

    /// Digests whose period starts with `prefix` (a date gives that day's hours). Empty when the
    /// table does not exist yet (a database the daemon has not upgraded).
    pub fn digests(&self, prefix: &str) -> Result<std::collections::HashMap<String, Digest>> {
        let mut out = std::collections::HashMap::new();
        let Ok(mut st) = self.conn.prepare(
            "SELECT period, bullets, model, created_at, size FROM digests WHERE substr(period, 1, length(?1)) = ?1",
        ) else {
            return Ok(out);
        };
        let rows = st.query_map(params![prefix], |r| {
            let b: String = r.get(1)?;
            Ok((r.get::<_, String>(0)?, Digest {
                bullets: serde_json::from_str(&b).unwrap_or_default(),
                model: r.get(2)?,
                cached: crate::digest::Cached { created_at: r.get(3)?, size: r.get(4)? },
            }))
        })?;
        for row in rows {
            let (k, v) = row?;
            out.insert(k, v);
        }
        Ok(out)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO meta(key, value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    // ---- reads ----

    /// Snapshots last seen at or after `since`, newest first.
    pub fn recent(&self, since: f64, limit: i64) -> Result<Vec<SnapshotRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE n.last_seen_at >= ?1 ORDER BY n.last_seen_at DESC LIMIT ?2"
        ))?;
        st.query_map(params![since, limit], snapshot_row)?.collect()
    }

    /// Snapshots that first appeared in [from, to), oldest first (a day or an hour of the timeline).
    pub fn between(&self, from: f64, to: f64, limit: i64) -> Result<Vec<SnapshotRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE n.first_seen_at >= ?1 AND n.first_seen_at < ?2 ORDER BY n.first_seen_at ASC LIMIT ?3"
        ))?;
        st.query_map(params![from, to, limit], snapshot_row)?.collect()
    }

    /// Local dates that have snapshots, newest first, with how many snapshots each.
    pub fn days(&self) -> Result<Vec<(String, i64)>> {
        let mut st = self.conn.prepare(
            "SELECT date(first_seen_at, 'unixepoch', 'localtime') AS d, count(*) FROM snapshots GROUP BY d ORDER BY d DESC",
        )?;
        st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    /// One app's snapshots on screen during [from, to], oldest first: the contiguous record of a session.
    /// The app name matches case-insensitively, as tools report it ("slack", "Google Chrome").
    pub fn session(&self, app_name: &str, from: f64, to: f64, limit: i64) -> Result<Vec<SnapshotRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE lower(s.app_name)=lower(?1) AND n.last_seen_at >= ?2 AND n.first_seen_at <= ?3
             ORDER BY n.first_seen_at ASC LIMIT ?4"
        ))?;
        let rows: Vec<SnapshotRow> = st.query_map(params![app_name, from, to, limit], snapshot_row)?.collect::<Result<_>>()?;
        if !rows.is_empty() || app_name.trim().len() < 3 {
            return Ok(rows);
        }
        // A web app (Slack, Gmail, Notion in a browser): its windows by title or address.
        let mut st = self.conn.prepare(&format!(
            "SELECT {SNAPSHOT_COLUMNS} FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE (instr(lower(s.window_title), lower(?1)) > 0 OR instr(lower(coalesce(s.url, '')), lower(?1)) > 0)
               AND n.last_seen_at >= ?2 AND n.first_seen_at <= ?3
             ORDER BY n.first_seen_at ASC LIMIT ?4"
        ))?;
        st.query_map(params![app_name.trim(), from, to, limit], snapshot_row)?.collect()
    }

    /// Apps with snapshots in a time window, most snapshots first.
    pub fn apps_between(&self, from: f64, to: f64) -> Result<Vec<(String, i64)>> {
        let mut st = self.conn.prepare(
            "SELECT s.app_name, count(*) FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE n.last_seen_at >= ?1 AND n.first_seen_at <= ?2 GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT 12",
        )?;
        st.query_map(params![from, to], |r| Ok((r.get(0)?, r.get(1)?)))?.collect()
    }

    /// The app's chrome and list lines, learned from the latest text of its distinct windows.
    pub fn boilerplate_for(&self, app_name: &str) -> Result<crate::boilerplate::Boilerplate> {
        let mut st = self.conn.prepare(
            "SELECT n.text FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE s.app_name=?1 AND n.id IN (SELECT max(id) FROM snapshots GROUP BY surface_id)
             ORDER BY n.last_seen_at DESC LIMIT ?2",
        )?;
        let texts: Vec<String> = st.query_map(params![app_name, crate::boilerplate::LIST_SAMPLES as i64], |r| r.get(0))?.collect::<Result<_>>()?;
        let refs: Vec<&str> = texts.iter().map(String::as_str).collect();
        Ok(crate::boilerplate::Boilerplate::learn(&refs))
    }

    pub fn snapshot(&self, id: i64) -> Result<Option<SnapshotRow>> {
        self.conn
            .query_row(
                &format!("SELECT {SNAPSHOT_COLUMNS} FROM snapshots n JOIN surfaces s ON s.id=n.surface_id WHERE n.id=?1"),
                [id],
                snapshot_row,
            )
            .optional()
    }

    /// Every snapshot of the page `id` is on (its surface, or the same app, title and address), oldest
    /// first, at most `limit` (the newest kept).
    pub fn page_versions(&self, id: i64, limit: i64) -> Result<Vec<SnapshotRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT * FROM (SELECT {SNAPSHOT_COLUMNS} FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             JOIN (SELECT n0.surface_id AS sid, s0.app_name AS app, s0.window_title AS title, s0.url AS url
                   FROM snapshots n0 JOIN surfaces s0 ON s0.id=n0.surface_id WHERE n0.id=?1) p
               ON n.surface_id=p.sid OR (s.app_name=p.app AND s.window_title=p.title AND s.url IS p.url)
             ORDER BY n.first_seen_at DESC, n.id DESC LIMIT ?2) ORDER BY 7, 1"))?;
        let rows = st.query_map(params![id, limit], snapshot_row)?.collect::<Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn recent_edits(&self, since: f64, limit: i64) -> Result<Vec<EditRow>> {
        self.edits_between(since, f64::MAX, None, limit)
    }

    /// For a send (the box emptied): whether its text was on screen in that app within 30 minutes
    /// after. None when the app was not read again (or the text is too short to tell). Some(false)
    /// does not prove the message stayed unsent, but a real send usually shows up in the chat.
    pub fn seen_after_send(&self, id: i64) -> Result<Option<bool>> {
        let row: Option<(String, f64, String)> = self.conn.query_row(
            "SELECT e.after_text, e.updated_at, s.bundle_id FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.id=?1 AND e.outcome='cleared'", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
        let Some((text, at, bundle)) = row else { return Ok(None) };
        let words = crate::edits::words(&text);
        let key: Vec<&str> = words.split(' ').take(8).collect();
        if key.len() < 4 {
            return Ok(None);
        }
        let key = key.join(" ");
        let mut st = self.conn.prepare(
            "SELECT n.text FROM snapshots n JOIN surfaces s ON s.id=n.surface_id
             WHERE s.bundle_id=?1 AND n.last_seen_at > ?2 AND n.last_seen_at <= ?2 + 1800")?;
        let texts: Vec<String> = st.query_map(params![bundle, at], |r| r.get(0))?.collect::<Result<_>>()?;
        if texts.is_empty() {
            return Ok(None);
        }
        Ok(Some(texts.iter().any(|t| crate::edits::words(t).contains(&key))))
    }

    /// One typing session by id.
    pub fn edit(&self, id: i64) -> Result<Option<EditRow>> {
        Ok(self.edits_where("e.id = ?1", params![id], 1)?.pop())
    }

    /// Goes in the same field in the two days after `e`, for `EditRow::last_go`.
    pub fn later_goes(&self, e: &EditRow) -> Result<Vec<EditRow>> {
        if e.outcome == "cleared" {
            return Ok(vec![]);
        }
        self.edits_where("e.field_key = ?1 AND e.started_at > ?2 AND e.started_at <= ?3 + 172800", params![e.field_key, e.started_at, e.updated_at], 1000)
    }

    /// Half an hour or more without capture (locked, away, paused) that began within half an hour
    /// after `t`, as (from, to). What happened then, on this Mac or a phone, is not in Lens.
    pub fn gap_after(&self, t: f64) -> Result<Option<(f64, f64)>> {
        const LONG: f64 = 1800.0;
        let mut st = self.conn.prepare("SELECT at FROM events WHERE kind='paused' AND at >= ?1 AND at <= ?1 + ?2 ORDER BY at")?;
        let pauses: Vec<f64> = st.query_map(params![t, LONG], |r| r.get(0))?.collect::<Result<_>>()?;
        for p in pauses {
            let next: Option<f64> = self.conn.query_row("SELECT min(at) FROM events WHERE kind<>'paused' AND at > ?1", [p], |r| r.get(0))?;
            if let Some(n) = next && n - p >= LONG {
                return Ok(Some((p, n)));
            }
        }
        Ok(None)
    }

    /// Typing sessions last updated in `[from, to]`, newest first, optionally for one app (any case).
    pub fn edits_between(&self, from: f64, to: f64, app: Option<&str>, limit: i64) -> Result<Vec<EditRow>> {
        self.edits_where("e.updated_at >= ?1 AND e.updated_at <= ?2 AND (?3 IS NULL OR lower(s.app_name)=lower(?3))",
                         params![from, to, app], limit)
    }

    /// Drafts since `since` that the user corrected in a message to people, newest first: a draft or
    /// pasted text they edited before sending, or a Lens draft they threw away for their own version
    /// of the same message within five minutes.
    pub fn corrections(&self, since: f64, limit: usize) -> Result<Vec<Correction>> {
        use crate::fill::{audience, is_correction, own_part};
        let mut found: Vec<(i64, String)> = self.draft_pairs(since, f64::MAX, 1000)?.into_iter().filter(|p| p.status == "sent").map(|p| (p.edit_id, p.draft)).collect();
        let mut fills = self.conn.prepare(
            "SELECT at, bundle_id, coalesce(json_extract(detail, '$.title'), ''), json_extract(detail, '$.draft') FROM events
             WHERE kind='fill' AND at >= ?1 AND length(json_extract(detail, '$.draft')) > 0 ORDER BY at DESC LIMIT 1000",
        )?;
        let mut sends = self.conn.prepare(
            "SELECT e.id, s.window_title FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE s.bundle_id=?1 AND e.outcome='cleared' AND e.updated_at BETWEEN ?2 AND ?2+300 ORDER BY e.updated_at",
        )?;
        // The title at the fill is the raw one: invisible marks (WhatsApp) and counts (Slack) differ.
        let title = crate::normalize::normalize_title;
        let rows: Vec<(f64, String, String, String)> = fills.query_map(params![since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_>>()?;
        for (at, bundle, place, draft) in rows {
            let next = sends.query_map(params![bundle, at], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|x| x.ok()).find(|(_, t)| title(t) == title(&place));
            found.extend(next.map(|(id, _)| (id, draft)));
        }
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (id, draft) in found {
            let Some(e) = self.edit(id)? else { continue };
            let sent = own_part(&e.after).to_string();
            if audience(&e.app_name, e.url.as_deref()) == "people" && is_correction(&draft, &sent) && seen.insert((id, crate::edits::words(&draft))) {
                out.push(Correction { at: e.updated_at, app_name: e.app_name, url: e.url, draft, sent });
            }
        }
        out.sort_by(|a, b| b.at.total_cmp(&a.at));
        out.truncate(limit);
        Ok(out)
    }

    /// Drafts in `[from, to]` with what became of them, newest first (see DraftPair).
    pub fn draft_pairs(&self, from: f64, to: f64, limit: i64) -> Result<Vec<DraftPair>> {
        let mut st = self.conn.prepare(
            "SELECT e.id, e.pasted, e.updated_at, e.started_at, s.bundle_id FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE length(e.pasted) > 0 AND e.updated_at BETWEEN ?1 AND ?2 ORDER BY e.updated_at DESC LIMIT ?3",
        )?;
        let rows: Vec<(i64, String, f64, f64, String)> = st.query_map(params![from, to, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<Result<_>>()?;
        drop(st);
        let w = crate::edits::words;
        let mut fills = self.conn.prepare(
            "SELECT coalesce(json_extract(detail, '$.field_before'), ''), coalesce(json_extract(detail, '$.draft'), '') FROM events
             WHERE kind='fill' AND bundle_id=?1 AND at BETWEEN ?2 AND ?3 ORDER BY at DESC",
        )?;
        let mut out = Vec::new();
        for (id, pasted, updated, started, bundle) in rows {
            let Some(e) = self.edit(id)? else { continue };
            let p = w(&pasted);
            // Lens's own fill: a fill in this app shortly before, whose draft is the pasted block.
            let hint = fills.query_map(params![bundle, started - 30.0, updated + 5.0], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                .filter_map(|x| x.ok())
                .find(|(_, d)| { let d = w(d); !d.is_empty() && (d.contains(&p) || p.contains(&d)) })
                .map(|(h, _)| h);
            let final_text = e.after.clone();
            out.push(DraftPair {
                edit_id: id, app_name: e.app_name.clone(), window_title: e.window_title.clone(), url: e.url.clone(), field_key: e.field_key.clone(), at: updated,
                source: if hint.is_some() { "lens".into() } else { "pasted".into() },
                hint: hint.map(|h| h.trim().to_string()).unwrap_or_default(),
                edited: w(&final_text) != p,
                status: crate::edits::status(&e.outcome).to_string(),
                draft: pasted, final_text,
            });
        }
        Ok(out)
    }

    /// What became of Lens's own drafts finished since `since`.
    pub fn draft_stats(&self, since: f64) -> Result<DraftStats> {
        let pairs: Vec<DraftPair> = self.draft_pairs(since, f64::MAX, 100_000)?.into_iter().filter(|p| p.source == "lens").collect();
        let mut st = DraftStats { lens_drafts: pairs.len() as i64, ..Default::default() };
        let mut ratios = Vec::new();
        for p in &pairs {
            if p.status == "sent" {
                if p.edited { st.edited_sent += 1 } else { st.sent_as_is += 1 }
                ratios.push(crate::fill::edit_ratio(&p.draft, &p.final_text));
            } else {
                st.not_sent += 1;
            }
        }
        st.mean_edit_ratio = if ratios.is_empty() { 0.0 } else { ratios.iter().sum::<f64>() / ratios.len() as f64 };
        Ok(st)
    }

    fn edits_where(&self, cond: &str, args: &[&dyn rusqlite::ToSql], limit: i64) -> Result<Vec<EditRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT e.id, s.app_name, s.window_title, s.url, e.field_role, e.before_text, e.after_text,
               e.deleted_fragments, e.edit_count, e.outcome, e.started_at, e.updated_at, e.field_key
             FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE {cond} ORDER BY e.updated_at DESC LIMIT {limit}"))?;
        let rows: Vec<EditRow> = st.query_map(args, |r| {
            let frags: String = r.get(7)?;
            let key: String = r.get(12)?;
            Ok(EditRow {
                field_name: key.rsplit('|').next().filter(|n| !n.is_empty()).map(str::to_string),
                is_search: crate::edits::is_search_field(&key),
                field_key: key.clone(),
                id: r.get(0)?,
                app_name: r.get(1)?,
                window_title: r.get(2)?,
                url: r.get(3)?,
                field_role: r.get(4)?,
                before: r.get(5)?,
                after: r.get(6)?,
                deleted_fragments: serde_json::from_str(&frags).unwrap_or_default(),
                edit_count: r.get(8)?,
                outcome: r.get(9)?,
                started_at: r.get(10)?,
                updated_at: r.get(11)?,
            })
        })?
        .collect::<Result<_>>()?;
        // Typing in a code, PIN or card field recorded before such fields were refused is never shown.
        Ok(rows.into_iter().filter(|e| !secret_key(&e.field_key)).collect())
    }

    /// Messages the user sent since `since` (typing sessions that ended with the field cleared),
    /// newest first. The title is the window's when typed: it comes from the
    /// field key, saved at typing time: a surface's own title is overwritten by later visits, and
    /// apps whose URL is the same for every chat (ChatGPT) share one surface.
    pub fn sent_messages(&self, since: f64, limit: i64) -> Result<Vec<crate::fill::SentMessage>> {
        let mut st = self.conn.prepare(
            "SELECT s.app_name, s.window_title, e.field_key, s.url, e.updated_at, e.after_text
             FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.outcome='cleared' AND e.updated_at >= ?1 ORDER BY e.updated_at DESC LIMIT ?2",
        )?;
        let rows = st.query_map(params![since, limit * 3], |r| {
            let surface_title: String = r.get(1)?;
            let key: String = r.get(2)?;
            let title = key.split('|').nth(1).filter(|t| !t.is_empty()).map(str::to_string).unwrap_or(surface_title);
            Ok((key, crate::fill::SentMessage { app: r.get(0)?, title, url: r.get(3)?, at: r.get(4)?, text: r.get(5)? }))
        })?.collect::<Result<Vec<_>>>()?;
        // An address bar or search box empties on Enter too; that is a search, not a message.
        Ok(rows.into_iter().filter(|(k, _)| !crate::edits::is_search_field(k) && !secret_key(k)).map(|(_, m)| m).take(limit.max(0) as usize).collect())
    }

    /// Events with `since <= at <= until`, in the order they happened.
    pub fn events(&self, since: f64, until: f64, limit: i64) -> Result<Vec<EventRow>> {
        let mut st = self.conn.prepare(&format!(
            "SELECT * FROM (SELECT {EVENT_COLUMNS} FROM events e LEFT JOIN surfaces s ON s.id=e.surface_id
               WHERE e.at >= ?1 AND e.at <= ?2 ORDER BY e.at DESC, e.id DESC LIMIT ?3)
             ORDER BY 2, 1"
        ))?;
        st.query_map(params![since, until, limit], event_row)?.collect()
    }

    /// Events in the `seconds` before event `id` (excluding it), in order.
    pub fn events_before(&self, id: i64, seconds: f64) -> Result<Vec<EventRow>> {
        let Some(at) = self.conn.query_row("SELECT at FROM events WHERE id=?1", [id], |r| r.get::<_, f64>(0)).optional()? else {
            return Ok(vec![]);
        };
        let mut st = self.conn.prepare(&format!(
            "SELECT {EVENT_COLUMNS} FROM events e LEFT JOIN surfaces s ON s.id=e.surface_id
             WHERE e.at >= ?1 AND (e.at < ?2 OR (e.at = ?2 AND e.id < ?3)) ORDER BY e.at, e.id"
        ))?;
        st.query_map(params![at - seconds, at, id], event_row)?.collect()
    }

    /// Time in front per surface, from closed `surface_enter` events since `since`, longest first.
    pub fn dwell_by_surface(&self, since: f64) -> Result<Vec<DwellRow>> {
        let mut st = self.conn.prepare(
            "SELECT s.app_name, s.window_title, s.url, sum(e.dwell_s) AS secs
             FROM events e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.kind='surface_enter' AND e.dwell_s IS NOT NULL AND e.at >= ?1
             GROUP BY e.surface_id ORDER BY secs DESC",
        )?;
        st.query_map([since], |r| Ok(DwellRow { app_name: r.get(0)?, window_title: r.get(1)?, url: r.get(2)?, seconds: r.get(3)? }))?
            .collect()
    }

    /// Hits for any of `terms` (snapshots and typing) last seen since `since`, best first, with
    /// without snippets: the context the fill looks up for the people and topics in front.
    pub fn search_any(&self, terms: &[String], since: f64, limit: i64) -> Result<Vec<SearchHit>> {
        let q: Vec<String> = terms
            .iter()
            .map(|t| t.chars().filter(|c| c.is_alphanumeric()).collect::<String>())
            .filter(|t| !t.is_empty())
            .map(|t| format!("\"{t}\""))
            .collect();
        if q.is_empty() {
            return Ok(vec![]);
        }
        let q = q.join(" OR ");
        let hit = |kind: HitKind| {
            move |r: &Row| -> rusqlite::Result<SearchHit> {
                Ok(SearchHit { kind, id: r.get(0)?, app_name: r.get(1)?, window_title: r.get(2)?, url: r.get(3)?, last_seen: r.get(4)?, snippet: r.get(5)?, rank: r.get(6)?, text: None, outcome: None, first_seen: r.get(4)?, matched: "some_words".into(), versions: 1, surface_id: r.get(7)?, earlier_id: None })
            }
        };
        let mut st = self.conn.prepare(
            "SELECT n.id, s.app_name, s.window_title, s.url, n.last_seen_at,
               '', bm25(snapshots_fts, 1.0, 2.0, 1.0, 1.0) AS rank, n.surface_id
             FROM snapshots_fts JOIN snapshots n INDEXED BY snapshots_times ON n.id=snapshots_fts.rowid JOIN surfaces s ON s.id=n.surface_id
             WHERE snapshots_fts MATCH ?1 AND n.last_seen_at >= ?2 ORDER BY rank LIMIT ?3",
        )?;
        let mut hits: Vec<SearchHit> = st.query_map(params![q, since, limit], hit(HitKind::Snapshot))?.collect::<Result<_>>()?;
        let mut st = self.conn.prepare(
            "SELECT e.id, s.app_name, s.window_title, s.url, e.updated_at,
               '', bm25(edits_fts) AS rank, e.surface_id
             FROM edits_fts JOIN edits e ON e.id=edits_fts.rowid JOIN surfaces s ON s.id=e.surface_id
             WHERE edits_fts MATCH ?1 AND e.updated_at >= ?2 ORDER BY rank LIMIT ?3",
        )?;
        hits.extend(st.query_map(params![q, since, limit], hit(HitKind::Edit))?.collect::<Result<Vec<_>>>()?);
        hits.retain(|h| h.kind != HitKind::Edit || self.edit(h.id).ok().flatten().is_some());
        hits.sort_by(|a, b| a.rank.total_cmp(&b.rank));
        hits.truncate(limit.max(0) as usize);
        Ok(hits)
    }

    /// Sends this one replaces, so that one message counts once. Three cases:
    /// - the box emptied for a moment while typing (Slack): an earlier send from the same field in
    ///   the last 15 s whose words this one starts with;
    /// - an edit of a sent message (a field named like "Edit message"): an earlier send of the same
    ///   app in the last 10 minutes whose text the edit box started with;
    /// - a draft moved to another box: the very same text emptied from another field of the app at
    ///   most 5 s before it went into this empty one and was sent.
    ///   They are marked not sent; returns how many.
    pub fn supersede_sends(&self, field_key: &str, before: &str, after: &str, at: f64, own_id: i64) -> Result<usize> {
        let (b, a) = (crate::edits::words(before), crate::edits::words(after));
        let bundle = field_key.split('|').next().unwrap_or("");
        let is_edit = field_key.rsplit('|').next().unwrap_or("").to_lowercase().contains("edit");
        let mut st = self.conn.prepare(
            "SELECT e.id, e.field_key, e.after_text, e.updated_at FROM edits e
             WHERE e.outcome='cleared' AND e.id<>?1 AND e.field_key LIKE ?2 || '|%' AND e.updated_at BETWEEN ?3 - 600 AND ?3",
        )?;
        let rows: Vec<(i64, String, String, f64)> = st.query_map(params![own_id, bundle, at], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_>>()?;
        let same_field = |k: &str| crate::edits::same_field(k, field_key);
        let ids: Vec<i64> = rows.into_iter().filter(|(_, k, t, when)| {
            let w = crate::edits::words(t);
            let blip = same_field(k) && at - when <= 15.0 && w.split(' ').count() >= 3 && a.len() > w.len() && a.starts_with(&w);
            let edited = is_edit && !b.is_empty() && w == b && b != a;
            let moved = !same_field(k) && at - when <= 5.0 && b.is_empty() && w.split(' ').count() >= 3 && w == a;
            blip || edited || moved
        }).map(|r| r.0).collect();
        for &id in &ids {
            self.mark_unsent(id)?;
        }
        Ok(ids.len())
    }

    fn mark_unsent(&self, id: i64) -> Result<()> {
        self.conn.execute("UPDATE edits SET outcome='blurred' WHERE id=?1", [id])?;
        self.conn.execute("DELETE FROM events WHERE edit_id=?1 AND kind='typing_sent_seen'", [id])?;
        self.conn.execute("UPDATE events SET detail=json_set(detail, '$.outcome', 'blurred') WHERE edit_id=?1 AND kind='typing_end'", [id])?;
        Ok(())
    }

    /// Whether a longer message containing `text` was sent from another field of the same app in
    /// the two minutes before `at`: emptying `text` then is clearing a half draft that moved to the
    /// right conversation, not a second send.
    pub fn sent_elsewhere_containing(&self, bundle_id: &str, field_key: &str, text: &str, at: f64) -> Result<bool> {
        let w = crate::edits::words(text);
        if w.split(' ').count() < 3 {
            return Ok(false);
        }
        let mut st = self.conn.prepare(
            "SELECT e.after_text FROM edits e JOIN surfaces s ON s.id=e.surface_id
             WHERE e.outcome='cleared' AND s.bundle_id=?1 AND e.field_key<>?2 AND e.updated_at BETWEEN ?3 - 120 AND ?3",
        )?;
        let rows: Vec<String> = st.query_map(params![bundle_id, field_key, at], |r| r.get(0))?.collect::<Result<_>>()?;
        Ok(rows.iter().any(|t| { let o = crate::edits::words(t); o.len() > w.len() && format!(" {o} ").contains(&format!(" {w} ")) }))
    }

    /// Pages (surfaces) the user typed on since `since`: documents and chats they worked in.
    pub fn typed_surfaces(&self, since: f64) -> Result<std::collections::HashSet<i64>> {
        // Messages and document text only: three or more words, not in a search or address box.
        let mut st = self.conn.prepare("SELECT surface_id, field_key, after_text, deleted_fragments FROM edits WHERE updated_at >= ?1")?;
        let rows: Vec<(i64, String, String, String)> = st.query_map([since], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?.collect::<Result<_>>()?;
        Ok(rows.into_iter()
            .filter(|(_, key, after, frags)| !crate::edits::is_search_field(key) && !secret_key(key)
                && (after.split_whitespace().count() >= 3 || frags.split_whitespace().count() >= 3))
            .map(|r| r.0).collect())
    }

    /// Full-text search over window text and typing, best matches first.
    pub fn search(&self, query: &str, limit: i64) -> Result<Vec<SearchHit>> {
        self.search_with(query, &SearchFilter::default(), limit)
    }

    /// Full-text search over window text and typing, narrowed by app, site and time, best match or
    /// newest first. Tries every word as typed, then other word forms, then most of the words (see
    /// `fts_query_tiers`), until there are enough hits; each hit says how it matched. A page seen
    /// many times is one hit (its best snapshot) with `versions`. Typing hits carry the typed text and
    /// the outcome.
    pub fn search_with(&self, query: &str, f: &SearchFilter, limit: i64) -> Result<Vec<SearchHit>> {
        let limit = limit.max(0) as usize;
        let enough = limit.min(8);
        let mut out: Vec<SearchHit> = Vec::new();
        for (matched, q) in fts_query_tiers(query) {
            let before = out.len();
            for h in self.search_tier(&q, matched, f, limit)? {
                let dup = out.iter().any(|o| (o.kind == h.kind && o.id == h.id)
                    || (h.kind == HitKind::Snapshot && o.kind == HitKind::Snapshot && same_page(o, &h)));
                if !dup {
                    out.push(h);
                }
            }
            if out.len() >= enough || (f.newest_first && out.len() > before) {
                break;
            }
        }
        if f.newest_first {
            out.sort_by(|a, b| b.last_seen.total_cmp(&a.last_seen));
        }
        out.truncate(limit);
        for h in &mut out {
            h.snippet = match h.kind {
                HitKind::Snapshot => crate::visits::snippet(&self.snapshot(h.id)?.map(|x| x.text).unwrap_or_default(), query, 160),
                HitKind::Edit => {
                    let deleted = self.edit(h.id)?.map(|e| e.deleted_fragments.join("\n")).unwrap_or_default();
                    let after = h.text.clone().unwrap_or_default();
                    let from = if crate::visits::passage(&after, query, 160).is_none() && crate::visits::passage(&deleted, query, 160).is_some() { deleted } else { after };
                    crate::visits::snippet(&from, query, 160)
                }
            };
        }
        Ok(out)
    }

    fn search_tier(&self, q: &str, matched: &str, f: &SearchFilter, limit: usize) -> Result<Vec<SearchHit>> {
        let (since, until) = (f.since.unwrap_or(f64::MIN), f.until.unwrap_or(f64::MAX));
        // Fetch well past the limit: many snapshots fold into one page, and filters drop some.
        let filtered = f.app.is_some() || f.since.is_some() || f.until.is_some() || f.newest_first || f.domain.is_some();
        let fetch = (limit.max(1) * if filtered { 40 } else { 10 }).max(100) as i64;
        let hit = |kind: HitKind| {
            move |r: &Row| -> rusqlite::Result<SearchHit> {
                let text: Option<String> = r.get(7)?;
                Ok(SearchHit {
                    kind,
                    id: r.get(0)?,
                    app_name: r.get(1)?,
                    window_title: r.get(2)?,
                    url: r.get(3)?,
                    last_seen: r.get(4)?,
                    snippet: r.get(5)?,
                    rank: r.get(6)?,
                    text: text.map(|t| if t.chars().count() > 600 { format!("{}…", t.chars().take(600).collect::<String>()) } else { t }),
                    outcome: r.get(8)?,
                    first_seen: r.get(9)?,
                    matched: matched.to_string(),
                    versions: 1,
                    surface_id: r.get(10)?,
                    earlier_id: None,
                })
            }
        };
        let order = if f.newest_first { "n.last_seen_at DESC" } else { "rank" };
        // bm25 (lower is better) nudged by how long the page was in view: read pages over glimpses.
        let mut st = self.conn.prepare(&format!(
            "SELECT n.id, s.app_name, s.window_title, s.url, n.last_seen_at,
               '',
               bm25(snapshots_fts, 1.0, 2.0, 1.0, 1.0) * (1.0 + 0.2 * n.duration_s / (n.duration_s + 60.0)) AS rank,
               NULL, NULL, n.first_seen_at, n.surface_id
             FROM snapshots_fts JOIN snapshots n INDEXED BY snapshots_times ON n.id=snapshots_fts.rowid JOIN surfaces s ON s.id=n.surface_id
             WHERE snapshots_fts MATCH ?1 AND (?3 IS NULL OR lower(s.app_name)=lower(?3))
               AND n.last_seen_at >= ?4 AND n.first_seen_at <= ?5
             ORDER BY {order} LIMIT ?2"))?;
        let mut snaps: Vec<SearchHit> = st.query_map(params![q, fetch, f.app, since, until], hit(HitKind::Snapshot))?.collect::<Result<_>>()?;
        let order = if f.newest_first { "e.updated_at DESC" } else { "rank" };
        let mut st = self.conn.prepare(&format!(
            "SELECT e.id, s.app_name, s.window_title, s.url, e.updated_at,
               '', bm25(edits_fts, 1.0, 0.5, 0.2, 0.2) AS rank, e.after_text, e.outcome, e.started_at, e.surface_id
             FROM edits_fts JOIN edits e ON e.id=edits_fts.rowid JOIN surfaces s ON s.id=e.surface_id
             WHERE edits_fts MATCH ?1 AND (?3 IS NULL OR lower(s.app_name)=lower(?3))
               AND e.updated_at >= ?4 AND e.started_at <= ?5
             ORDER BY {order} LIMIT ?2"))?;
        let mut edits: Vec<SearchHit> = st.query_map(params![q, fetch, f.app, since, until], hit(HitKind::Edit))?.collect::<Result<_>>()?;
        edits.retain(|h| self.edit(h.id).ok().flatten().is_some());
        // A note or document typed in several sessions: text left in the field is replaced by the
        // field's later sessions, so a hit shows the latest version within the asked time range.
        // Sent messages (the box emptied) are each their own message and stay separate.
        let mut later = self.conn.prepare(
            "SELECT id, after_text, outcome, updated_at FROM edits
             WHERE field_key=?1 AND outcome<>'cleared' AND updated_at > ?2 AND started_at <= ?3 AND trim(after_text)<>''
             ORDER BY updated_at DESC LIMIT 50")?;
        // The words of each later session, worked out once: many hits share a field.
        let mut words_of: std::collections::HashMap<i64, std::collections::HashSet<String>> = std::collections::HashMap::new();
        for h in edits.iter_mut().filter(|h| h.outcome.as_deref() != Some("cleared")) {
            let Some(row) = self.edit(h.id)? else { continue };
            let rows: Vec<(i64, String, String, f64)> = later
                .query_map(params![row.field_key, row.updated_at, until], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<Result<_>>()?;
            // Only a later version of the same text (most of its words kept), not another draft in that box.
            let was = crate::edits::words(&row.after);
            let same: Vec<_> = rows.into_iter().filter(|(id, text, ..)| {
                let now = words_of.entry(*id).or_insert_with(|| crate::edits::words(text).split(' ').map(String::from).collect());
                was.split(' ').filter(|w| now.contains(*w)).count() * 10 >= was.split(' ').count() * 6
            }).collect();
            let versions = 1 + same.len() as i64;
            if let Some((id, text, outcome, at)) = same.into_iter().next() {
                h.id = id;
                h.text = Some(if text.chars().count() > 600 { format!("{}…", text.chars().take(600).collect::<String>()) } else { text });
                h.outcome = Some(outcome);
                h.last_seen = at;
                h.versions = versions;
            }
        }
        let mut shown = std::collections::HashSet::new();
        edits.retain(|h| shown.insert(h.id));
        if let Some(d) = &f.domain {
            snaps.retain(|h| on_domain(h.url.as_deref(), d));
            edits.retain(|h| on_domain(h.url.as_deref(), d));
        }
        // One hit per page, ranked by its best snapshot, spanning every matching snapshot of it.
        let mut pages: Vec<SearchHit> = Vec::new();
        for h in snaps {
            if !pages.iter().any(|p| same_page(p, &h)) {
                pages.push(h);
            }
            if pages.len() >= limit {
                break;
            }
        }
        let mut span = self.conn.prepare(
            "SELECT count(*), min(n.first_seen_at), max(n.last_seen_at)
             FROM snapshots_fts JOIN snapshots n INDEXED BY snapshots_times ON n.id=snapshots_fts.rowid JOIN surfaces s ON s.id=n.surface_id
             WHERE snapshots_fts MATCH ?1 AND (n.surface_id=?2 OR (s.app_name=?5 AND s.window_title=?6 AND s.url IS ?7))
               AND n.last_seen_at >= ?3 AND n.first_seen_at <= ?4",
        )?;
        let mut latest_match = self.conn.prepare(
            "SELECT n.id FROM snapshots_fts JOIN snapshots n INDEXED BY snapshots_times ON n.id=snapshots_fts.rowid JOIN surfaces s ON s.id=n.surface_id
             WHERE snapshots_fts MATCH ?1 AND (n.surface_id=?2 OR (s.app_name=?5 AND s.window_title=?6 AND s.url IS ?7))
               AND n.last_seen_at >= ?3 AND n.first_seen_at <= ?4
             ORDER BY n.last_seen_at DESC LIMIT 1",
        )?;
        for p in &mut pages {
            let (n, a, b): (i64, Option<f64>, Option<f64>) = span.query_row(
                params![q, p.surface_id, since, until, p.app_name, p.window_title, p.url], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            p.versions = n.max(1);
            p.first_seen = a.unwrap_or(p.first_seen);
            p.last_seen = b.unwrap_or(p.last_seen);
            // A page seen in several versions is shown by its latest version that still matches (a
            // chat that kept growing), and the best-matching one is kept as earlier_id (a page
            // revisited for days, whose detail of that day only an earlier version holds).
            if n > 1 {
                let latest: Option<i64> = latest_match.query_row(
                    params![q, p.surface_id, since, until, p.app_name, p.window_title, p.url], |r| r.get(0)).optional()?;
                if let Some(id) = latest.filter(|id| *id != p.id) {
                    p.earlier_id = Some(p.id);
                    p.id = id;
                }
            }
        }
        let mut hits = pages;
        hits.extend(edits);
        if f.newest_first {
            hits.sort_by(|a, b| b.last_seen.total_cmp(&a.last_seen));
        } else {
            // Scores from the two indexes do not compare: a typed line of ten words outscores any page.
            // So the lists are merged by place, the better page and the better typed text side by side.
            hits = by_place(hits);
        }
        Ok(hits)
    }

    pub fn status(&self) -> Result<StoreStatus> {
        let (snapshot_count, last_snapshot_at): (i64, Option<f64>) =
            self.conn.query_row("SELECT count(*), max(last_seen_at) FROM snapshots", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let (edit_count, last_edit_at): (i64, Option<f64>) =
            self.conn.query_row("SELECT count(*), max(updated_at) FROM edits", [], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let event_count = self.conn.query_row("SELECT count(*) FROM events", [], |r| r.get(0))?;
        let surface_count = self.conn.query_row("SELECT count(*) FROM surfaces", [], |r| r.get(0))?;
        let mut st = self.conn.prepare("SELECT key, value FROM meta")?;
        let meta = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect::<Result<BTreeMap<String, String>>>()?;
        Ok(StoreStatus { snapshot_count, edit_count, event_count, surface_count, last_snapshot_at, last_edit_at, meta })
    }

    /// (trigger, event-to-committed ms, tree-walk ms) for new snapshots since `since`.
    pub fn latencies(&self, since: f64, triggers: &[&str]) -> Result<Vec<(String, f64, f64)>> {
        let mut st = self.conn.prepare(
            "SELECT trigger, (stored_at - trigger_at) * 1000.0, capture_ms FROM snapshots
             WHERE first_seen_at >= ?1 ORDER BY id",
        )?;
        let rows = st.query_map([since], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?)))?.collect::<Result<Vec<_>>>()?;
        Ok(rows.into_iter().filter(|(t, _, _)| triggers.contains(&t.as_str())).collect())
    }
}

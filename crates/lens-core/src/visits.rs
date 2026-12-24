//! Visits: snapshots of the same page or window folded into one entry, the way a person would
//! describe it ("20 minutes on the pricing page, came back twice"), instead of a pile of near
//! copies. The order of actions lives in the timeline; this is the "where was I" view.

use crate::store::SnapshotRow;

/// A stay shorter than this, with this little text, is a transient (a page flashing past).
const TRANSIENT_SECONDS: f64 = 1.0;
const TRANSIENT_CHARS: usize = 300;

#[derive(Debug, Clone)]
pub struct Visit {
    pub app: String,
    pub bundle_id: String,
    pub title: String,
    pub url: Option<String>,
    pub domain: Option<String>,
    pub start: f64,
    pub end: f64,
    /// Seconds actually in front: the snapshots' dwell, not the span (a page seen at 9:00 and
    /// again at 9:40 was not necessarily read for 40 minutes).
    pub in_view: f64,
    /// Oldest first.
    pub snapshot_ids: Vec<i64>,
    pub latest_id: i64,
    /// The latest text seen during the visit.
    pub text: String,
    /// Separate stays: leaving the page and coming back counts again.
    pub visit_count: usize,
    pub focused_name: Option<String>,
    pub focused_role: Option<String>,
    pub focused_path: Option<String>,
}

impl Visit {
    /// The span from the first to the last sighting.
    pub fn seconds(&self) -> f64 {
        (self.end - self.start).max(0.0)
    }
}

/// The page identity, the same rule as the store's surfaces.
fn key(s: &SnapshotRow) -> (String, String) {
    let (place, title) = crate::normalize::identity(&s.bundle_id, &s.window_title, s.url.as_deref());
    (s.bundle_id.clone(), place.unwrap_or(title))
}

pub fn domain(url: &str) -> Option<String> {
    let rest = url.split_once("://").map(|(_, r)| r)?;
    let host = rest.split(['/', ':', '?', '#']).next()?.trim_start_matches("www.");
    (!host.is_empty()).then(|| host.to_string())
}

/// Folds snapshots (newest first, as `Store::recent` returns them) into one visit per page or
/// window, ordered by when each was last seen (newest first). Transients are dropped, except the
/// newest visit: that is where the person is now.
pub fn visits(rows: &[SnapshotRow]) -> Vec<Visit> {
    let mut out: Vec<Visit> = Vec::new();
    let mut index: std::collections::HashMap<(String, String), usize> = std::collections::HashMap::new();
    let mut previous: Option<(String, String)> = None;
    for s in rows.iter().rev() {
        let k = key(s);
        let came_back = previous.as_ref() != Some(&k);
        previous = Some(k.clone());
        if let Some(&i) = index.get(&k) {
            let v = &mut out[i];
            v.end = v.end.max(s.last_seen);
            v.in_view += s.duration;
            v.snapshot_ids.push(s.id);
            v.latest_id = s.id;
            v.title = s.window_title.clone();
            v.url = s.url.clone();
            v.text = s.text.clone();
            v.visit_count += usize::from(came_back);
            if s.focused_name.is_some() || s.focused_role.is_some() {
                v.focused_name = s.focused_name.clone();
                v.focused_role = s.focused_role.clone();
                v.focused_path = s.focused_path.clone();
            }
            continue;
        }
        index.insert(k, out.len());
        out.push(Visit {
            app: s.app_name.clone(),
            bundle_id: s.bundle_id.clone(),
            title: s.window_title.clone(),
            url: s.url.clone(),
            domain: s.url.as_deref().and_then(domain),
            start: s.first_seen,
            end: s.last_seen,
            in_view: s.duration,
            snapshot_ids: vec![s.id],
            latest_id: s.id,
            text: s.text.clone(),
            visit_count: 1,
            focused_name: s.focused_name.clone(),
            focused_role: s.focused_role.clone(),
            focused_path: s.focused_path.clone(),
        });
    }
    out.sort_by(|a, b| b.end.total_cmp(&a.end));
    out.into_iter()
        .enumerate()
        .filter(|(i, v)| *i == 0 || v.seconds() >= TRANSIENT_SECONDS || v.text.chars().count() >= TRANSIENT_CHARS)
        .map(|(_, v)| v)
        .collect()
}

/// The last lines of `text` that fit in `max` characters: chats and documents put the newest
/// content at the bottom. A single line longer than the budget keeps its end, marked with "…".
pub fn tail(text: &str, max: usize) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut used = 0;
    for line in text.lines().rev() {
        let add = line.chars().count() + usize::from(!lines.is_empty());
        if used + add > max {
            if lines.is_empty() {
                let n = line.chars().count();
                let end: String = line.chars().skip(n.saturating_sub(max)).collect();
                return format!("…{end}");
            }
            break;
        }
        used += add;
        lines.push(line);
    }
    lines.reverse();
    lines.join("\n")
}

/// The first lines that fit in `head` characters (title, headers) and the last that fit in `tail`
/// (the newest messages of a chat, the end of a document), joined by a "[…]" line. Text that fits
/// in both is returned whole. Unlike a plain cut, the newest content is never the part dropped.
pub fn head_tail(text: &str, head: usize, tail_max: usize) -> String {
    if text.chars().count() <= head + tail_max {
        return text.to_string();
    }
    let mut top = String::new();
    for line in text.lines() {
        if top.chars().count() + line.chars().count() + 1 > head {
            break;
        }
        top.push_str(line);
        top.push('\n');
    }
    format!("{top}[…]\n{}", tail(text, tail_max))
}

pub const STOPWORDS: &[&str] = &["the", "and", "for", "with", "that", "this", "from", "was", "are", "you", "what", "did", "not", "but", "has", "had", "have",
    "about", "when", "where", "which", "who", "how", "why", "into", "over", "there", "their", "they", "them", "were", "been", "its", "our", "your",
    "can", "will", "would", "should", "could", "any", "all", "some", "out", "who", "him", "her", "his", "she", "then", "than", "also", "just"];

/// Lowercase with common Latin diacritics removed (Polish, German, French...), for matching words
/// the way the search index does.
pub fn fold(s: &str) -> String {
    s.chars().flat_map(char::to_lowercase).map(|c| match c {
        'ą' | 'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'ć' | 'ç' | 'č' => 'c',
        'ę' | 'è' | 'é' | 'ê' | 'ë' | 'ě' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ł' => 'l',
        'ń' | 'ñ' | 'ň' => 'n',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'ø' => 'o',
        'ś' | 'š' => 's',
        'ù' | 'ú' | 'û' | 'ü' | 'ů' => 'u',
        'ý' | 'ÿ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        'ř' => 'r',
        c => c,
    }).collect()
}

/// How much of a word to keep so other forms of it still match (faktura, fakturę, fakturami;
/// invoice, invoices): short words and words with digits are kept whole.
pub fn stem_len(word: &str) -> usize {
    let n = word.chars().count();
    if word.chars().any(|c| c.is_ascii_digit()) {
        return n;
    }
    match n {
        0..=4 => n,
        5 => 4,
        6..=8 => 5,
        _ => n - 3,
    }
}

/// The query's words as (folded stem, is prefix): what a word in the text must start with (or equal).
pub fn query_stems(query: &str) -> Vec<(String, bool)> {
    let mut out: Vec<(String, bool)> = Vec::new();
    for w in query.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()) {
        let f = fold(w);
        let k = stem_len(&f);
        let stem: String = f.chars().take(k).collect();
        let item = (stem, k < f.chars().count());
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

/// The part of `text` (about `max` characters, on word boundaries, "…" where clipped) with the most
/// of the query's words close together; any form of a word counts. None when no word occurs.
pub fn passage(text: &str, query: &str, max: usize) -> Option<String> {
    let mut stems = query_stems(query);
    let content: Vec<(String, bool)> = stems.iter().filter(|(s, _)| s.chars().count() >= 3 && !STOPWORDS.contains(&s.as_str())).cloned().collect();
    if !content.is_empty() {
        stems = content;
    }
    if stems.is_empty() {
        return None;
    }
    let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<char> = flat.chars().collect();
    // Words as (start char, end char, which query word it matches).
    let mut words: Vec<(usize, usize, Option<usize>)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i].is_alphanumeric() {
            let a = i;
            while i < chars.len() && chars[i].is_alphanumeric() {
                i += 1;
            }
            let w = fold(&chars[a..i].iter().collect::<String>());
            let m = stems.iter().position(|(s, prefix)| if *prefix { w.starts_with(s.as_str()) } else { w == *s });
            words.push((a, i, m));
        } else {
            i += 1;
        }
    }
    let hits: Vec<&(usize, usize, Option<usize>)> = words.iter().filter(|w| w.2.is_some()).collect();
    if hits.is_empty() {
        return None;
    }
    // The best window: most distinct query words within `max` chars, then (three or more of them) the
    // words closest together, since that is the line meant, then most matches.
    let mut best = ((0usize, 0usize, 0usize), 0usize, 0usize); // (score, first start, last end)
    for (j, h) in hits.iter().enumerate() {
        let mut seen = vec![false; stems.len()];
        let (mut distinct, mut count, mut end, mut met) = (0, 0, h.1, h.1);
        for g in hits[j..].iter().take_while(|g| g.1 <= h.0 + max) {
            if !std::mem::replace(&mut seen[g.2.unwrap_or(0)], true) {
                distinct += 1;
                met = g.1; // the last new word: from here on only repeats
            }
            count += 1;
            end = g.1;
        }
        let close = if distinct >= 3 { max.saturating_sub(met - h.0) / 25 } else { 0 };
        if (distinct, close, count) > best.0 {
            best = ((distinct, close, count), h.0, if distinct >= 3 { met } else { end });
        }
    }
    // Centre the matched span in the window, then snap to word boundaries.
    let (_, first, last) = best;
    let span = last - first;
    let pad = max.saturating_sub(span) / 2;
    let mut a = first.saturating_sub(pad);
    let mut b = (a + max).min(chars.len());
    a = b.saturating_sub(max).min(a);
    if a > 0 {
        while a < first && chars[a - 1].is_alphanumeric() {
            a += 1;
        }
    }
    if b < chars.len() {
        while b > last && chars[b].is_alphanumeric() {
            b -= 1;
        }
    }
    let body: String = chars[a..b].iter().collect::<String>().trim().to_string();
    Some(format!("{}{}{}", if a > 0 { "…" } else { "" }, body, if b < chars.len() { "…" } else { "" }))
}

/// Longest block of lines an excerpt takes around a match.
const BLOCK: usize = 500;

/// About `max` characters of a page, in page order with "[…]" where lines are left out: its end (the
/// newest messages of a chat) and the blocks of lines with the most of the query's words. Among
/// equals the later block wins, since the newer line is the one that still holds. A page that fits is
/// returned whole.
pub fn excerpt(text: &str, query: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    // Lines, long ones in pieces. The flag says that the piece starts a line.
    let piece = (max / 4).clamp(40, 300);
    let mut parts: Vec<(String, bool)> = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut cur = String::new();
        let mut first = true;
        for w in line.split_whitespace() {
            if !cur.is_empty() && cur.chars().count() + w.chars().count() >= piece {
                parts.push((std::mem::take(&mut cur), first));
                first = false;
            }
            if !cur.is_empty() {
                cur.push(' ');
            }
            cur.extend(w.chars().take(piece));
        }
        parts.push((cur, first));
    }
    let size: Vec<usize> = parts.iter().map(|(p, _)| p.chars().count() + 1).collect();
    let mut stems = query_stems(query);
    stems.retain(|(s, _)| s.chars().count() >= 3 && !STOPWORDS.contains(&s.as_str()));
    let words: Vec<Vec<usize>> = parts.iter().map(|(p, _)| {
        let folded = fold(p);
        let ws: Vec<&str> = folded.split(|c: char| !c.is_alphanumeric()).collect();
        (0..stems.len()).filter(|&k| ws.iter().any(|w| if stems[k].1 { w.starts_with(stems[k].0.as_str()) } else { *w == stems[k].0 })).collect()
    }).collect();
    let mut keep = vec![false; parts.len()];
    let mut left = max;
    // The end first.
    let mut from = parts.len();
    while from > 0 && max - left + size[from - 1] <= max / 3 {
        from -= 1;
        left -= size[from];
        keep[from] = true;
    }
    // Then the best blocks: words not covered yet count first, then all words.
    let mut covered = vec![false; stems.len()];
    loop {
        let mut best: Option<((usize, usize), usize, usize)> = None;
        for i in (0..parts.len()).filter(|&i| !keep[i] && !words[i].is_empty()) {
            // The line before a match often says who spoke.
            let a = if i > 0 && !keep[i - 1] { i - 1 } else { i };
            let (mut b, mut used) = (a, 0);
            let mut found = std::collections::BTreeSet::<usize>::new();
            while b < parts.len() && !keep[b] && used + size[b] <= BLOCK.min(left) {
                used += size[b];
                found.extend(&words[b]);
                b += 1;
            }
            let score = (found.iter().filter(|k| !covered[**k]).count(), found.len());
            if score.1 > 0 && best.is_none_or(|(s, ..)| score >= s) {
                best = Some((score, a, b));
            }
        }
        let Some((_, a, b)) = best else { break };
        for i in a..b {
            keep[i] = true;
            left -= size[i];
            words[i].iter().for_each(|&k| covered[k] = true);
        }
    }
    // What is left goes to the lines before the end.
    for i in (0..parts.len()).rev() {
        if keep[i] {
            continue;
        }
        if size[i] > left {
            break;
        }
        left -= size[i];
        keep[i] = true;
    }
    let mut out = String::new();
    let mut prev: Option<usize> = None;
    for i in (0..parts.len()).filter(|&i| keep[i]) {
        match prev {
            Some(p) if p + 1 == i => out.push(if parts[i].1 { '\n' } else { ' ' }),
            None if i == 0 => {}
            _ => out.push_str(if out.is_empty() { "[…]\n" } else { "\n[…]\n" }),
        }
        out.push_str(&parts[i].0);
        prev = Some(i);
    }
    if prev.is_some_and(|p| p + 1 < parts.len()) {
        out.push_str("\n[…]");
    }
    out
}

/// How many of the query's own words (common ones left out) occur in `text`, in any form.
pub fn words_found(text: &str, query: &str) -> usize {
    let stems: Vec<(String, bool)> = query_stems(query).into_iter().filter(|(s, _)| s.chars().count() >= 3 && !STOPWORDS.contains(&s.as_str())).collect();
    let words: std::collections::HashSet<String> = fold(text).split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect();
    stems.iter().filter(|(s, prefix)| if *prefix { words.iter().any(|w| w.starts_with(s.as_str())) } else { words.contains(s) }).count()
}

/// The passage for `query` with its words in [brackets], or the start of the text when none occurs
/// (the match was in the title or address).
pub fn snippet(text: &str, query: &str, max: usize) -> String {
    let Some(p) = passage(text, query, max) else {
        let flat: Vec<&str> = text.split_whitespace().take(max / 4).collect();
        return flat.join(" ").chars().take(max).collect();
    };
    let stems = query_stems(query);
    let mut out = String::new();
    let mut word = String::new();
    for c in p.chars().chain(std::iter::once(' ')) {
        if c.is_alphanumeric() {
            word.push(c);
            continue;
        }
        if !word.is_empty() {
            let w = fold(&word);
            let hit = stems.iter().any(|(s, prefix)| if *prefix { w.starts_with(s.as_str()) } else { w == *s });
            out.push_str(&if hit { format!("[{word}]") } else { std::mem::take(&mut word) });
            word.clear();
        }
        out.push(c);
    }
    out.pop();
    out
}

/// The lines of `text` that contain `query` as a phrase or, when the phrase is not there, any of its
/// words (any case; words of 3+ letters, common words left out), each with `context` lines either
/// side; separate windows are joined by "…". None when nothing occurs.
pub fn around(text: &str, query: &str, context: usize) -> Option<String> {
    let phrase = query.trim().to_lowercase();
    let lines: Vec<&str> = text.lines().collect();
    let hits: Vec<usize> = if !phrase.is_empty() && text.to_lowercase().contains(&phrase) {
        lines.iter().enumerate().filter(|(_, l)| l.to_lowercase().contains(&phrase)).map(|(i, _)| i).collect()
    } else {
        // Any of the words, in any form (a line word starting with the word's stem).
        let stems: Vec<(String, bool)> = query_stems(query).into_iter()
            .filter(|(w, _)| w.chars().count() >= 3 && !STOPWORDS.contains(&w.as_str())).collect();
        if stems.is_empty() {
            return None;
        }
        lines.iter().enumerate().filter(|(_, l)| {
            fold(l).split(|c: char| !c.is_alphanumeric())
                .any(|w| stems.iter().any(|(s, prefix)| if *prefix { w.starts_with(s.as_str()) } else { w == s }))
        }).map(|(i, _)| i).collect()
    };
    if hits.is_empty() {
        return None;
    }
    // Merge overlapping or touching windows.
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for i in hits {
        let (a, b) = (i.saturating_sub(context), (i + context).min(lines.len() - 1));
        match windows.last_mut() {
            Some(w) if a <= w.1 + 1 => w.1 = w.1.max(b),
            _ => windows.push((a, b)),
        }
    }
    let mut out = Vec::new();
    for (a, b) in windows {
        if a > 0 && out.last() != Some(&"…") {
            out.push("…");
        }
        out.extend(&lines[a..=b]);
        if b + 1 < lines.len() {
            out.push("…");
        }
    }
    Some(out.join("\n"))
}

/// The lines of `next` that `prev` did not have: what changed on screen between two snapshots.
pub fn new_lines(prev: &str, next: &str) -> String {
    let seen: std::collections::HashSet<&str> = prev.lines().map(str::trim).collect();
    next.lines().filter(|l| !l.trim().is_empty() && !seen.contains(l.trim())).collect::<Vec<_>>().join("\n")
}

/// Fits several texts into one budget of characters: short ones stay whole, and the room they leave
/// goes to the long ones, each cut to its head and newest tail (see `head_tail`). Returns each text
/// with whether it was cut.
pub fn fit_texts(texts: &[&str], budget: usize) -> Vec<(String, bool)> {
    let lens: Vec<usize> = texts.iter().map(|t| t.chars().count()).collect();
    let mut alloc = vec![0usize; texts.len()];
    let mut order: Vec<usize> = (0..texts.len()).collect();
    order.sort_by_key(|&i| lens[i]);
    let mut left = budget;
    for (k, &i) in order.iter().enumerate() {
        let share = left / (texts.len() - k);
        alloc[i] = lens[i].min(share);
        left -= alloc[i];
    }
    texts.iter().enumerate().map(|(i, t)| {
        if lens[i] <= alloc[i] {
            (t.to_string(), false)
        } else {
            let room = alloc[i].saturating_sub(8);
            (head_tail(t, room * 3 / 10, room - room * 3 / 10), true)
        }
    }).collect()
}

/// Lines that earlier versions of a page had and `latest` no longer has (scrolled past, edited
/// away), each with when it was first and last seen, in order of first appearance.
pub fn earlier_lines(versions: &[(f64, &str)], latest: &str) -> Vec<(f64, f64, String)> {
    let now: std::collections::HashSet<&str> = latest.lines().map(str::trim).collect();
    let mut out: Vec<(f64, f64, String)> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    for (at, text) in versions {
        for line in text.lines().map(str::trim).filter(|l| !l.is_empty() && !now.contains(l)) {
            match index.get(line) {
                Some(&k) => out[k].1 = out[k].1.max(*at),
                None => {
                    index.insert(line.to_string(), out.len());
                    out.push((*at, *at, line.to_string()));
                }
            }
        }
    }
    out
}

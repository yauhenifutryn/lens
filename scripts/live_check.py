"""Read-only report of what Lens recorded since a time: capture health, and every typing session
with its status, to check send detection against what you actually did.

    python3 -I scripts/live_check.py                 # last 3 hours
    python3 -I scripts/live_check.py --since "2026-12-16 09:00"

Opens the database read-only; changes nothing. Texts are clipped.
"""
import argparse
import datetime as dt
import json
import os
import sqlite3

DB = os.path.expanduser("~/Library/Application Support/Lens/lens.db")
SECRET_WORDS = ("one-time", "otp", "verification code", "security code", "sms code", "kod sms", "passcode", "cvv", "cvc", "card number", "numer karty")


def status(outcome: str, field_key: str) -> str:
    path, name = (field_key.split("|") + ["", "", "", ""])[2:4]
    n = name.lower()
    if "AXToolbar" in path or path.endswith(("AXSearchField", "AXComboBox")) or any(w in n for w in ("search", "address", "find")):
        return "search"
    return {"cleared": "SENT", "open": "typing"}.get(outcome, "not sent")


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--since", help="local time 'YYYY-MM-DD HH:MM' (default: 3 hours ago)")
    a = ap.parse_args()
    since = dt.datetime.strptime(a.since, "%Y-%m-%d %H:%M") if a.since else dt.datetime.now() - dt.timedelta(hours=3)
    t0 = since.timestamp()
    con = sqlite3.connect(f"file:{DB}?mode=ro", uri=True)
    when = lambda t: dt.datetime.fromtimestamp(t).strftime("%m-%d %H:%M:%S")

    n, last = con.execute("SELECT count(*), max(last_seen_at) FROM snapshots WHERE last_seen_at >= ?", (t0,)).fetchone()
    print(f"since {since:%Y-%m-%d %H:%M}: {n} snapshots, last {when(last) if last else 'none'}")
    pauses = con.execute("SELECT json_extract(detail,'$.reason'), count(*) FROM events WHERE kind='paused' AND at >= ? GROUP BY 1", (t0,)).fetchall()
    print("pauses:", dict(pauses) or "none")
    apps = con.execute("SELECT s.app_name, count(*) FROM snapshots n JOIN surfaces s ON s.id=n.surface_id WHERE n.last_seen_at >= ? GROUP BY 1 ORDER BY 2 DESC", (t0,)).fetchall()
    print("apps seen:", ", ".join(f"{a} {c}" for a, c in apps) or "none")

    print("\ntyping (oldest first):")
    rows = con.execute(
        "SELECT e.id, s.app_name, s.window_title, e.field_key, e.outcome, e.after_text, e.updated_at FROM edits e JOIN surfaces s ON s.id=e.surface_id "
        "WHERE e.updated_at >= ? ORDER BY e.updated_at", (t0,)).fetchall()
    for eid, app, title, key, outcome, text, at in rows:
        field = key.split("|")[-1]
        flag = "  <-- SECRET FIELD RECORDED" if any(w in field.lower() for w in SECRET_WORDS) else ""
        print(f"  {when(at)}  {status(outcome, key):8}  {app:10.10}  {field[:22]:22}  {text.strip()[:70]!r}  (edit {eid}){flag}")
    if not rows:
        print("  none")

    seen = con.execute("SELECT count(*) FROM events WHERE kind='typing_sent_seen' AND at >= ?", (t0,)).fetchone()[0]
    ends = con.execute("SELECT count(*) FROM events WHERE kind='typing_end' AND at >= ? AND json_extract(detail,'$.outcome')='cleared' "
                       "AND coalesce(json_extract(detail,'$.search'),0)=0", (t0,)).fetchone()[0]
    sent = sum(1 for r in rows if status(r[4], r[3]) == "SENT")
    print(f"\nsends confirmed by seeing them on screen: {seen}; sent typing sessions: {sent}; sent typing_end events: {ends}"
          + ("" if sent == ends else "  <-- MISMATCH"))
    meta = dict(con.execute("SELECT key, value FROM meta WHERE key LIKE 'repair%'").fetchall())
    print("repairs:", json.dumps(meta))


if __name__ == "__main__":
    main()

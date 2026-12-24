# Lens reference

Every command, setting and measurement. The overview is in the [README](../README.md).

Formerly called Koi (renamed 2026-12-06). The internal app id stays `local.koi.capture` so the macOS Accessibility permission carries over.

Lens is a local memory of what you see and do on your Mac. It reads text through the macOS Accessibility API (no screenshots, no OCR) and makes it searchable within about a second. It also records the order of your actions (app switches, focus, typing, dwell time) and can remind you before meetings.

Everything stays in `~/Library/Application Support/Lens/` (mode 0700). Phase 1 makes no network calls. 

## Layout

| Crate | What it is |
|---|---|
| `crates/lens-core` | Platform-neutral logic: dedupe, redaction, privacy filter, typing sessions, debounce, event log, SQLite + FTS5 store, meeting-reminder planner. All tests live here. |
| `crates/lens-macos` | macOS adapter: Accessibility reader and observers, NSWorkspace signals, the fill hotkey, the menu bar. Uses the `objc2` crates. |
| `crates/lens` | The `lens` CLI and daemon. |

`lens-core` defines the traits a platform implements (`Reader`, `SignalSource`), so `lens-windows` and `lens-linux` can be added later without touching the core.

## Build

Requires Rust from Homebrew's rustup (rustup is not on the default PATH here):

```bash
export PATH="/opt/homebrew/opt/rustup/bin:$PATH"
```

```bash
cargo test --workspace
```

```bash
scripts/build-app.sh
```

`build-app.sh` builds a release binary and wraps it in `build/Lens.app` (bundle id `local.koi.capture`). It signs with your first Apple Development identity, so macOS permissions survive rebuilds. With no identity it signs ad hoc, and you have to grant Accessibility again after every rebuild.

## Permissions

You grant these yourself; Lens never changes system settings.

1. Accessibility (required): System Settings > Privacy & Security > Accessibility > Lens. Lens waits until it's granted. If `lens status` still says it's missing after you grant it, run `lens stop` and then `lens start`.

## Use

Run the CLI from the bundle (an alias helps: `alias lens=$PWD/build/Lens.app/Contents/MacOS/lens`).

| Command | What it does |
|---|---|
| `lens start` / `lens stop` | Start or stop the background daemon (Lens.app, no Dock icon, a lens aperture in the menu bar). It also serves MCP on 127.0.0.1:47470. |
| `lens status` | Daemon state, permission, counts, the reason capture is paused. |
| `lens recent --minutes 15` | Recent snapshots and dwell per surface (`--full` for the text). |
| `lens search "query"` | Full-text search over snapshots and typed text. |
| `lens timeline --minutes 10` | Ordered event log. `--before-send` shows what happened before the last message you sent. `--before <event id>` anchors on any event. |
| `lens show <id>` | One snapshot in full. |
| `lens latency --minutes 60` | Time from event to searchable row for recent snapshots. |
| `lens inspect --delay 5` | Dump the accessibility tree of the window in front after 5 s (for debugging capture). |
| `lens config` | Print the config path and contents. |
| `lens fill [--delay 3]` | Fill the focused field from what you were just doing (same as the hotkey). `--preview "text"` prints a draft instead of inserting it. |
| `lens mcp` | MCP server over stdio, for Claude Code and Claude Desktop. |
| `lens serve [--port 47470]` | Standalone MCP server over HTTP, only needed when the daemon is not running (the daemon serves the same thing). |
| `lens dashboard [--browser]` | Open the Lens window (or the page in the browser). |
| `lens autostart [on\|off\|status]` | Open Lens at login (a per-user LaunchAgent, no KeepAlive). |
| `lens tunnel [start\|stop\|status]` | Public HTTPS link to the local MCP server (ngrok static domain by default, `--provider cloudflare` for a quick tunnel), for ChatGPT, claude.ai, Codex or Viktor. |

## Menu bar

A lens aperture sits in the menu bar while Lens runs (a crossed-out eye while paused). Its menu shows whether Lens is capturing and offers **Pause capture** (nothing is read or stored until you resume; logged as `capture_paused` / `capture_resumed`), the fill shortcut, **Open dashboard** (the Lens window), **Copy MCP link** (the public tunnel link while the tunnel runs, else the local one) and **Quit Lens**. While a fill is being written the aperture blinks and a small "Lens is writing…" badge sits at the top right of the field.

## Dashboard

Menu bar > **Open dashboard** (or `lens dashboard`) opens the Lens window: a native window with a WebKit view of the local page at `http://127.0.0.1:47471/` (`lens dashboard --browser` opens it in the browser instead). While it is open Lens shows in the Dock; its menu has no Quit item, so ⌘Q cannot stop capture by accident.

- **Timeline:** one card per hour, newest first, grouped into night, morning, afternoon and evening. Each card has 2 to 5 plain summary bullets, the apps used (real icons), and a "Show windows" list of pages and windows with tidy titles and time in view; click one for its full text.
- **Summaries:** each hour gets bullets from its text, already redacted at capture and stripped of app chrome (up to about 12k characters, roughly 4k tokens, per hour sent to OpenAI); the day gets bullets made from its hours. They are cached in the `digests` table and only rewritten when what they cover has changed. The same summaries reach assistants through the `day_summary` MCP tool.
- **Background:** a minute after each hour ends, Lens writes that hour's summary and refreshes the day's (today and yesterday, checked every 5 minutes), so assistants always find them. `"dashboard": {"backgroundSummaries": false}` limits summaries to days you open; `"summaries": false` turns them off.
- **Model and cost:** `dashboard.summaryModel`, by default `gpt-6-luna`. At the listed $0.10 / $0.50 per million input / output tokens, an hour costs about $0.0006 and a full working day about $0.01. Every call logs its time and token counts in `daemon.log` (`digest 2026-12-07T10 ok 2672ms 3900 tokens in 380 out`).
- **Also:** Typed (everything you typed that day), Search, Time spent (per app and site), Health (capture state, counters, the last MCP calls).
- **Security:** loopback only, on its own port, so the MCP tunnel never exposes it. Requests whose Host is not `127.0.0.1` or `localhost` get 403, and summaries need a custom request header that other websites cannot send. Turn the whole dashboard off with `"dashboard": {"enabled": false}`.

## Query Lens from Claude, ChatGPT or Viktor (MCP)

There are eight read-only tools: `day_summary` (a written summary of a whole day plus each hour's bullets, top windows and snapshot ids), `current_context` (what's in front now plus the last minutes), `recent_activity` (one entry per page or window, newest first, with time in view, how often you came back, the focused field and the end of the latest text, where chats keep their newest messages), `read_session` (one app's full screen record over a time window), `attention` (where time and focus went over the last hours: per app, per site, top windows, longest focus, app switches, messages sent, fills), `search_memory`, `timeline` (including `before_last_send`) and `get_snapshot` (one or several ids).

- **Claude Code (local):** `claude mcp add lens -- /path/to/build/Lens.app/Contents/MacOS/lens mcp`
- **Local HTTP clients:** the daemon serves `http://127.0.0.1:47470/mcp/<token>` whenever Lens runs (turn off with `"mcp": {"serve": false}` in `config.json`).
- **Remote clients:** run `lens tunnel start` (ngrok by default: the account's free static domain, so the link never changes; `--provider cloudflare` gives a random quick-tunnel hostname instead). With `"mcp": {"tunnel": "ngrok"}` in `config.json` the daemon starts it at launch. Then use menu bar > **Copy MCP link** and paste it into the client as a connector URL. Clients that accept headers can use `/mcp` with `Authorization: Bearer <token>` instead. `lens tunnel stop [--provider ...]` closes one.
- **The token:** it lives in `mcp_token` in the data folder (0600). Without it the server answers 404. The local secret URL is in `mcp_connect.txt`, and the last public one in `mcp_public_url.txt`.
- **Discovery:** the server tells clients what Lens is for and when to use it (any question about the user's own recent or past activity, and always when the user names Lens), so a client picks it without being told. A client that also has Goldfish connected may still prefer Goldfish; keep one memory server connected per client.
- **Logs:** every tool call adds one line to `daemon.log` (`mcp recent_activity ok 19ms 37744 chars`), with no arguments or content, so you can see whether a client really used Lens.
- **Limits:** the Mac has to be awake and Lens running (`lens autostart on` opens it at login). ngrok's free plan shows a warning page to web browsers, not to MCP clients.

## Capture quality

- Pages that are still loading (the browser reports the web area as busy or not loaded) are not stored. Lens looks again every 0.4 s and stores the page once it has settled, or after 3 s for pages that never report done.
- A page that keeps growing (a chat, a feed) updates one row instead of piling up copies.
- Menus, sidebars and other chrome repeated across an app's windows are stripped from what assistants get; the stored text stays complete.

## Privacy

Edit `config.json` in the data folder, then run `lens stop` and `lens start`.

- Apps: every app, like Goldfish, except the denylist: password managers, Keychain, System Settings, the lock screen, screen saver, password and Touch ID prompts, and Lens itself. To capture only a short list instead, set `"appMode": "allowlist"` and fill `allowApps`.
- Calls: after 2 minutes without keyboard or mouse input Lens counts you as away, unless the microphone is in use (a call or a recording), so a window left open during a call keeps being captured. Lens reads only the mic's "in use" flag (the orange-dot signal): no audio, no microphone permission. `lens status` shows it.
- App chrome: menu and button labels that appear in most of an app's different windows ("Hide sidebar", "Back", "Send") are learned per app and left out of what goes to the model and to MCP clients (about 28% of Claude's captured text, 11% of Safari's). The stored text stays complete.
- Changing pages (live transcripts, chats, captions): while the same window keeps changing and still holds most of its earlier lines, Lens updates one snapshot in place instead of storing a copy every 1.5 s.
- Sites: sign-in and password-manager domains are skipped in browsers.
- Names: a window is filed under its title, a web page under its address. An app whose window only ever says its own name (WhatsApp) is filed under the open chat, read from the call button in its header (English labels only).
- Never stored: password fields. Private and Incognito windows are skipped, as are windows whose titles match denied patterns. A locked screen pauses capture.
- Redacted before storage: API keys and tokens (OpenAI, Anthropic, AWS, GitHub, Slack, Stripe, Google), JWTs, bearer headers, `secret=` assignments, private keys, Luhn-valid card numbers, and sensitive URL query values.
- The log (`daemon.log`) holds only metadata (app bundle ids, counts, timings), never captured text.

## Fill: one key, a draft from what you were just doing

Press **⌃⌥K** (Control+Option+K) with the cursor in a text field (Gmail, Slack, LinkedIn, Notes, anything).

- **The flow:** Lens reads the field and its current text, takes the window in front plus the last few pages you read and your recent typing, asks OpenAI (`gpt-6.2-sol`) for the text, and inserts it at the cursor. It never sends anything.
- **Sounds and badge:** a soft "bloop" (Bottle) as the "Lens is writing" badge rises and fades in at the field, its dots animating while the menu bar aperture blinks; a "bleep" (Tink) when the text is in, Basso on an error, all at low volume. If you switched fields while waiting, the draft is left on the clipboard and you hear Glass.
- **It guesses what you want to write.** In an empty field it drafts the most likely next message from the window in front, what you typed, and related memory: your work of the last 3 days with the people and topics in front, and pages of the last 90 days that hold the words of the newest message (so a question about something you read weeks ago can be answered). It only uses facts Lens saw, and neither confirms nor denies what it did not see; a single missing fact (a time, a yes or no) comes back as a short `[placeholder]`, never the whole message.
- **It does not repeat you.** Messages you already sent are marked as sent in the prompt; a draft that still repeats one is asked for again once. An empty answer (the model sometimes returns nothing for an empty field) is asked for again once too.
- **Hints (2026-12-08).** Type a few words in the field first, then press the hotkey: up to 500 characters in the field count as your hint (the start of the message, keywords, notes, or an instruction such as "say yes but ask for Friday" or "longer, mention the budget", in any language). The draft is the whole message, and it replaces the hint in the field (select all, then insert; if the field does not end up holding exactly the draft, Lens selects all again and pastes; if that fails too, the draft is left on the clipboard). A start of a sentence is kept word for word. Longer text in the field (a document you are writing) is continued at the cursor and never replaced.
- **Length follows the place.** A quick chat reply stays one or two sentences; an email, a document section, a detailed answer or a prompt to an AI assistant can run to several paragraphs when the context or your hint asks for it.
- **The thread in front comes first (2026-12-08).** By default the draft is your reply to the newest message at the end of the window in front; other windows you read are passed as background for facts, not as the topic. The window in front is sent as its first 1000 and last 5000 characters, so the newest messages of a long chat are never cut off.
- **It learns how you write (2026-12-23).** For messages to people (not AI assistants) the prompt includes up to 8 messages you sent in the same chat, app or site, how long your messages there usually are, and your last corrections: a draft or pasted text you edited before sending, or a Lens draft you threw away for your own version within 5 minutes. From 3 corrections on, a short voice note is distilled too (dashboard, editable). Lens's own drafts sent unchanged never count as your style.
- **Your name:** set `fill.userName` (for example "Yauheni (Jenya) Futrin") so drafts speak as you, never about you.
  - Field already has text: the draft continues after it.
  - Field holds an instruction ("reply yes but ask for Friday"): the draft follows it.
- **Inserting:** it tries accessibility first and falls back to paste. Your clipboard is restored afterwards, and the field is re-read to confirm the text landed.
- **Logging:** each fill adds a `fill` event (field text before, draft, method, timing) to the local log. Your edits after that are recorded as normal typing, which shows how good the draft was.
- **Privacy:** each press sends up to about 12k characters of already-filtered, redacted context to OpenAI. The fill refuses password fields and denylisted apps.
- **Settings:** under `fill` in `config.json`: `hotkey`, `model`, `serviceTier`, `keyFile` (default `~/.config/lens/openai_api_key`), `contextMinutes`, `maxContextChars`, `userName`, `enabled`.
- **Speed (2026-12-07):** guessing takes more model thinking: about 2.5 to 3.8 s on the Slack test case, up from 1 to 2.5 s.

**Model choice, updated 2026-12-23:** `gpt-6.2-sol` with low thinking on OpenAI's fast tier (`fill.serviceTier: "fast"`) is the default for fills. Timed on 22 real prompts (median / slowest): Sol fast 1.3 / 1.8 s, Sol standard 1.8 / 3.2 s, Terra 6.1 fast 1.3 / 2.0 s, Luna 6 standard 1.2 / 4.4 s, Luna 6 fast 1.3 / 2.8 s. A draft (about 5,800 tokens in) costs about $0.02 on Sol fast, $0.01 on Sol standard or Terra fast, $0.001 on Luna. Sol got who does what right where `gpt-6-luna` turned a reminder to others into "remind me", and used the names in the thread. Summaries stay on `gpt-6-luna`.

**Earlier benchmark (2026-12-07 on a reply task padded to a real 11.7k-character context, two runs each):** `gpt-6-luna` with `reasoningEffort: "low"` was the default then, at 1.9 s with every rule kept. Luna at its default thinking took 2.2 to 3.3 s for the same quality; with no thinking (`"none"`) it was 1.3 to 1.8 s but broke the rules. `gpt-6.2-sol` was no faster (1.7 to 2.6 s) and costs about 20 times more; `gpt-6.2-astra` took 2.8 to 3.0 s; `gpt-5.4-mini` took 1.0 s but committed on the user's behalf and invented a fact. Change `fill.model` or `fill.reasoningEffort` to switch.

Measured 2026-12-06: with `gpt-6-luna` about 2.3 to 3.3 s from key press to text in the field (model time dominates; Lens's own part is under 100 ms), in TextEdit, a Safari textarea and a Gmail-style rich editor.

## Measured (2026-12-06, M-series Mac)

- Event to searchable row: p50 about 170 ms, p90 about 400 to 500 ms. The tree walk itself takes p50 about 10 ms.
- Switching to a new Safari page until it's searchable: median 690 to 875 ms. This includes Safari activating and loading the page, and the slowest rounds were Safari loading. Rerun it with `scripts/latency_e2e.py` (it switches between Notes and Safari for about 30 s).

## Limitations

- Search folds most accents but not Polish `ł`: searching "zazolc" won't find "zażółć".
- Electron and Chromium apps expose their text only after Lens enables their accessibility tree, and a few apps expose little or nothing.
- Only macOS capture exists so far.

# Lens

Like Goldfish, but your own.

Lens runs on your Mac, reads the text on your screen, and hands it to AI assistants as context: what you're looking at right now, what you just read, what you typed, where your time went today.

## Why I built it

AI agents at work already know a lot. Hook one up to Slack, email, the CRM and the docs, and it knows the company. What it doesn't know is what *you* are doing right now. Which thread you're replying to, which doc you just read, what you're stuck on.

So every time you want something, you have to explain it first. Type out the context, or dictate it. For small stuff ("send her the numbers", "reply that Thursday works") explaining takes longer than doing it yourself, so you don't bother asking.

That's the gap. The agent knows the company, but not your attention. Lens fills it in: an agent that can ask Lens starts from the moment you're in, not from a blank prompt.

I've been using Goldfish, which does this really well. But I wanted my own: something I can change, extend, point at any model, and plug into whatever agent a team already uses. So I wrote Lens from scratch.

## What it does

- **Reads text, not pixels.** It uses the macOS Accessibility API, the same thing screen readers use. No screenshots, no OCR. A page is searchable about a second after you see it.
- **Remembers what you did, in order.** App switches, focus, typing, time on each window, messages you sent. So "what was I doing right before I sent that" has an answer.
- **Talks to any agent over MCP.** Eight read-only tools for Claude, ChatGPT, Codex, or any company agent that supports remote MCP. Locally, or through a private HTTPS link.
- **Writes the message you were about to write.** Press ⌃⌥K in any text field and Lens drafts it from what's on your screen. Type a couple of words first and it uses them as a hint.
- **Shows you your day.** An hourly timeline with short summaries, time per app and site, and everything you typed.

## How it works

1. **Read.** Lens listens for accessibility events (window changes, focus, edits) and reads the window. Pages that are still loading are skipped and read again once they settle. A chat that keeps growing updates one record instead of piling up copies.
2. **Filter.** Password, one-time code, PIN, card and username fields, private browser windows, password managers, system prompts and the Google, Microsoft and Apple sign-in pages are never read. API keys, tokens, private keys, card numbers, one-time codes and Polish national ID numbers (PESEL) are blanked out before anything is saved. Other sites, your bank included, are stored unless you add them to `denyDomains`.
3. **Store.** SQLite with full-text search, in a folder only your user can open. Menu and button labels that repeat across an app's windows are learned per app and left out of what agents get, so they get the content, not the UI.
4. **Serve.** An MCP server on your Mac, behind a token. Turn on the tunnel and a hosted agent can add Lens by URL.

## What an agent can ask

| Tool | What it gets |
|---|---|
| `current_context` | What's in front of you now, the windows just before it, and what you're typing. Small enough to ask on every request. |
| `recent_activity` | Every page or window, newest first: how long you looked, how often you came back, which field you were in, the newest text. |
| `day_summary` | A written summary of a day, with each hour's bullets and top windows. One hour in detail (every window, what you typed and sent, and what you read just before each send), or a whole week. |
| `attention` | Where your time and focus went: per app and site, longest focus, app switches, messages sent. |
| `typing` | Everything you typed in a time window, marked sent, not sent or search. |
| `timeline` | Everything you did, in order: before your last sent message, or up to a clock time. |
| `search_memory` | Search over everything you saw and typed, by app, site and time, best match or newest first. Forgiving: other word forms (plurals, Polish endings) and most-of-the-words matches count, and each hit says how it matched. One hit per page with a passage around the words, plus the hour, day or week summaries that mention them. Typed hits say whether they were sent. |
| `read_session` | One app's record over a stretch of time, without the app's own labels and showing only what changed. |
| `get_snapshot` | Captured pages (up to 20 at once, sharing about 36k characters): long ones keep their start and newest end; or only the lines around given words; or a document or chat across all its snapshots, with the lines that scrolled past or were edited away. Typing sessions in full. |

The server tells the agent what Lens is for, so it reaches for Lens on questions about your own recent work without being told. Every call is logged as one line without any content, so you can see which agent used it and when.

## The fill key

Cursor in a text field (Gmail, Slack, LinkedIn, Notes, anything), press ⌃⌥K.

- **Empty field:** Lens writes the most likely message. By default that's your reply to the newest message in the window in front. Other things you just read are background, used for facts. It only uses facts it actually saw. If one is missing (a time, a yes or no), you get a short `[placeholder]` instead of a guess.
- **A few words typed:** that's your hint. It can be the start of the message, a few keywords, or an instruction like "say yes but ask for Friday" or "longer, mention the budget", in any language. Lens writes the whole message and replaces your hint with it.
- **A long text:** if you're writing a document, it continues at the cursor and never replaces what you wrote.
- **Length fits the place.** A chat reply stays a sentence or two. An email, or a prompt to an AI assistant, can be a few paragraphs when the context calls for it.
- **It doesn't repeat you.** It knows which messages you already sent, and if a draft repeats one, it asks again. A draft of its own that you delete, and the hint it replaces, never count as sent.
- **It knows what you've been working on with them.** Replying to someone, it sees your recent work that shares their name, company or topic (what you wrote first) and any meeting with them on screen, and can mention it briefly. Unrelated work stays out.
- **It looks up what they ask for.** When the newest message asks about something you saw in the last 90 days, it finds that page and quotes the part that answers.
- **It writes like you.** For messages to people it looks at a few of your real messages from similar places, and at a short note on how you write that it learns from the drafts you edit before sending (never from your typos, and never from what you type to AI assistants). The note is in the dashboard under Health, where you can edit it.
- It never sends anything. Key press to text in the field takes about 2 to 4 seconds.

## Privacy

- Capture, storage and search all stay on your Mac. Three things send data out, and each can be switched off: hourly summaries and the fill key (redacted text to OpenAI, up to about 12k characters per fill), and the HTTPS tunnel.
- Capture pauses when the screen locks and when you step away. During a call it keeps going: Lens checks only the "mic in use" flag, never the audio.
- Pause it any time from the menu bar.
- Want only a few apps? Switch to allowlist mode and name them.
- The log keeps metadata only (app ids, counts, timings), never what was on screen.

## Numbers

- From something appearing on screen to searchable: about 170 ms median, 400 to 500 ms for the slow ones.
- Summaries cost about $0.01 for a full working day with a small model.

## Build it

Needs macOS and Rust.

```bash
cargo test --workspace
scripts/build-app.sh
```

Then allow Lens in System Settings > Privacy & Security > Accessibility, and run:

```bash
build/Lens.app/Contents/MacOS/lens start
```

Add it to Claude Code:

```bash
claude mcp add lens -- /path/to/build/Lens.app/Contents/MacOS/lens mcp
```

Every command, setting and measurement is in [docs/reference.md](docs/reference.md).

## What's where

| Crate | What it is |
|---|---|
| `crates/lens-core` | The logic that doesn't care about the OS: dedupe, redaction, privacy filter, typing sessions, storage, the fill prompt, summaries. All the tests are here. |
| `crates/lens-macos` | The Mac part: accessibility reader, the fill key, the menu bar. |
| `crates/lens` | The `lens` command, the background app, the MCP server and the dashboard. |

The core only talks to the OS through a couple of interfaces, so a Windows or Linux reader can be added without touching it.

## Limits

- Mac only for now.
- Electron and Chromium apps only show their text once Lens switches on their accessibility tree, and a few apps show almost nothing.
- Your Mac has to be awake, with Lens running, for a remote agent to reach it.

Lens borrows the idea and a lot of the feel from Goldfish. It's an independent implementation, written from scratch.

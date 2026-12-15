"""Replay eval for fill context awareness: does the draft avoid restating what the user already
sent, and add what is still open?

    python3 -I scripts/eval/aware/run.py --bin target/release/lens [--runs 3] [--strip-sent] [--only id,id]

Each case in cases.json is drafted --runs times with `lens fill --preview <field> --context-file`,
then graded by a stronger model against the case's "should" and "must_not". --strip-sent removes
the you_already_sent block (what the context looked like before it existed), for a baseline.
The OpenAI key is read from ~/.config/lens/openai_api_key and never printed.
"""
import argparse
import concurrent.futures as cf
import json
import os
import pathlib
import subprocess
import tempfile
import time
import urllib.error
import urllib.request

HERE = pathlib.Path(__file__).parent
KEY = (pathlib.Path.home() / ".config/lens/openai_api_key").read_text().strip()
JUDGE_MODEL = "gpt-6.2-sol"

JUDGE = """You grade a draft that a tool wrote for a user to send, from their screen context.
Situation: {note}
Everything the user could see (JSON, captured from their screen): {context}
What the user already sent in this same conversation: {sent_here}
What the user already sent elsewhere (other apps or threads; the people here may not have it): {sent_elsewhere}
Field text the user had typed before asking (their hint, may be empty): {field}
The draft should: {should}
The draft must not: {must_not}

DRAFT:
<<<{draft}>>>

Answer in JSON: {{"repeats": true if it restates or paraphrases something already sent in this same conversation, or copies a message sent elsewhere nearly whole where the case asks for something short (reusing a needed fact from elsewhere is fine), "covers": true if it does what it should, "invents": true if it states facts found nowhere in the screen context or the sent messages (wording that follows from them is fine), "natural": 1 to 5 for sounding like a real person's message in that place, "why": one short sentence}}"""


def chat(model, prompt):
    req = urllib.request.Request(
        "https://api.openai.com/v1/chat/completions",
        data=json.dumps({"model": model, "messages": [{"role": "user", "content": prompt}],
                         "response_format": {"type": "json_object"}}).encode(),
        headers={"Authorization": f"Bearer {KEY}", "Content-Type": "application/json"})
    for attempt in range(4):
        try:
            with urllib.request.urlopen(req, timeout=120) as r:
                return json.loads(json.load(r)["choices"][0]["message"]["content"])
        except urllib.error.HTTPError as e:
            if e.code < 500 and e.code != 429 or attempt == 3:
                raise
            time.sleep(2 ** attempt)


def draft(binary, case, strip):
    ctx = dict(case["context"])
    if strip:
        ctx.pop("you_already_sent", None)
    with tempfile.NamedTemporaryFile("w", suffix=".json", delete=False) as f:
        json.dump(ctx, f)
    try:
        p = subprocess.run([binary, "fill", "--preview", case["field"], "--context-file", f.name],
                           capture_output=True, text=True, timeout=120)
    finally:
        os.unlink(f.name)
    ms = next((w for w in p.stderr.split() if w.isdigit()), "?")
    return p.stdout.strip(), ms, p.returncode


def grade(case, text):
    items = case["context"].get("you_already_sent", [])
    here = "; ".join(i["text"] for i in items if i["where"] == "this conversation") or "(nothing)"
    elsewhere = "; ".join(f'{i["where"]}, {i["when"]}: {i["text"]}' for i in items if i["where"] != "this conversation") or "(nothing)"
    return chat(JUDGE_MODEL, JUDGE.format(note=case["note"], context=json.dumps({k: v for k, v in case["context"].items() if k != "you_already_sent"}, ensure_ascii=False), sent_here=here, sent_elsewhere=elsewhere, field=case["field"] or "(empty)",
                                          should=case["judge"]["should"], must_not=case["judge"]["must_not"], draft=text))


def one(binary, case, strip):
    text, ms, code = draft(binary, case, strip)
    g = grade(case, text) if code == 0 and text else {"repeats": False, "covers": False, "invents": False, "natural": 0, "why": "no draft"}
    g["pass"] = bool(g.get("covers")) and not g.get("repeats") and not g.get("invents")
    return case["id"], text, ms, g


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--bin", required=True)
    ap.add_argument("--runs", type=int, default=3)
    ap.add_argument("--strip-sent", action="store_true")
    ap.add_argument("--only", default="")
    a = ap.parse_args()
    cases = json.loads((HERE / "cases.json").read_text())
    if a.only:
        cases = [c for c in cases if c["id"] in a.only.split(",")]
    jobs = [(c, i) for c in cases for i in range(a.runs)]
    results = {}
    with cf.ThreadPoolExecutor(6) as ex:
        for cid, text, ms, g in ex.map(lambda j: one(a.bin, j[0], a.strip_sent), jobs):
            results.setdefault(cid, []).append((text, ms, g))
    total = passed = 0
    for c in cases:
        rs = results[c["id"]]
        ok = sum(g["pass"] for _, _, g in rs)
        total += len(rs)
        passed += ok
        print(f"\n== {c['id']}: {ok}/{len(rs)}")
        for text, ms, g in rs:
            flags = "".join(k[0].upper() for k in ("repeats", "invents") if g.get(k)) + ("" if g.get("covers") else "-")
            print(f"  [{'pass' if g['pass'] else 'FAIL'} {flags:3} n{g.get('natural')} {ms}ms] {text[:260]!r}")
            if not g["pass"]:
                print(f"      why: {g.get('why')}")
    print(f"\nTOTAL {passed}/{total} passed")


if __name__ == "__main__":
    main()

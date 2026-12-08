#!/usr/bin/env python3
"""End-to-end latency: switch to a Safari page with a unique token, then time until
`lens search <token>` finds it. Alternates with Notes so every round is a real app switch.

Usage: scripts/latency_e2e.py [rounds]   (the daemon must be running)
Measures wall clock from the `open` call to the row being searchable, so it includes
macOS activating Safari and Safari rendering the page; the daemon's own share is in `lens latency`.
"""
import json, os, statistics, subprocess, sys, tempfile, time, uuid

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
KOI = os.path.join(ROOT, "build/Lens.app/Contents/MacOS/lens")
rounds = int(sys.argv[1]) if len(sys.argv) > 1 else 15
pages = tempfile.mkdtemp(prefix="lens-latency-")
results = []

for i in range(rounds):
    token = "lenslat" + uuid.uuid4().hex[:10]
    path = os.path.join(pages, f"{token}.html")
    with open(path, "w") as f:
        f.write(f"<html><head><title>Latency probe {i}</title></head><body><h1>Probe {token}</h1>"
                f"<p>Lens end-to-end latency test page number {i}.</p></body></html>")
    subprocess.run(["open", "-a", "Notes"], check=True)
    time.sleep(1.2)
    t0 = time.time()
    subprocess.run(["open", "-a", "Safari", path], check=True)
    found = None
    while time.time() - t0 < 10:
        out = subprocess.run([KOI, "search", token, "--json"], capture_output=True, text=True).stdout
        try:
            if json.loads(out or "[]"):
                found = time.time() - t0
                break
        except json.JSONDecodeError:
            pass
        time.sleep(0.03)
    results.append(found)
    print(f"round {i + 1:2d}: " + (f"{found * 1000:.0f} ms" if found is not None else "not found within 10 s"), flush=True)
    time.sleep(0.5)

ok = sorted(r for r in results if r is not None)
if ok:
    p90 = ok[min(len(ok) - 1, round(0.9 * (len(ok) - 1)))]
    print(f"\nfound {len(ok)}/{rounds}; switch -> searchable: median {statistics.median(ok) * 1000:.0f} ms, "
          f"p90 {p90 * 1000:.0f} ms, min {ok[0] * 1000:.0f} ms, max {ok[-1] * 1000:.0f} ms")
print(f"(test pages in {pages}; Safari tabs can be closed)")

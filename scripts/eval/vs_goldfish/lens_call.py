"""Call one Lens MCP tool over stdio, as an agent would, and print the text it returns.

    python3 -I scripts/eval/vs_goldfish/lens_call.py <tool> '<json args>' [--bin target/release/lens] [--max 6000]
    python3 -I scripts/eval/vs_goldfish/lens_call.py --list

Used by the Lens vs Goldfish benchmark: the same question goes to both servers' tools.
"""
import argparse
import json
import subprocess


def rpc(p, i, method, params):
    p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": i, "method": method, "params": params}) + "\n")
    p.stdin.flush()
    while True:
        line = p.stdout.readline()
        if not line:
            raise SystemExit("lens mcp closed the connection")
        msg = json.loads(line)
        if msg.get("id") == i:
            return msg


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("tool", nargs="?")
    ap.add_argument("args", nargs="?", default="{}")
    ap.add_argument("--bin", default="target/release/lens")
    ap.add_argument("--max", type=int, default=6000)
    ap.add_argument("--list", action="store_true")
    a = ap.parse_args()
    p = subprocess.Popen([a.bin, "mcp"], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True)
    try:
        rpc(p, 1, "initialize", {"protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": {"name": "bench", "version": "0"}})
        p.stdin.write(json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n")
        p.stdin.flush()
        if a.list:
            for t in rpc(p, 2, "tools/list", {})["result"]["tools"]:
                print(f"{t['name']}: {json.dumps(t.get("inputSchema", {}).get("properties", {}))}")
            return
        r = rpc(p, 2, "tools/call", {"name": a.tool, "arguments": json.loads(a.args)})
        if "error" in r:
            raise SystemExit(f"error: {r['error']}")
        text = "\n".join(c.get("text", "") for c in r["result"]["content"])
        print(text[: a.max] + (f"\n... [{len(text) - a.max} more chars]" if len(text) > a.max else ""))
    finally:
        p.terminate()


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Live Codex duplicate turn/start probe. REGIA_LIVE=1 python3 this_file.py."""
import json
import os
import queue
import subprocess
import tempfile
import threading
import time

if os.environ.get("REGIA_LIVE") != "1":
    print("SKIP: set REGIA_LIVE=1 to run the live Codex probe")
    raise SystemExit(0)
with tempfile.TemporaryDirectory(prefix="regia-codex-live-") as cwd:
    proc = subprocess.Popen([os.environ.get("REGIA_CODEX_BIN", "codex"), "app-server"], cwd=cwd,
                            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, text=True, bufsize=1)
    frames = queue.Queue()
    threading.Thread(target=lambda: [frames.put(json.loads(line)) for line in proc.stdout], daemon=True).start()
    def send(frame):
        proc.stdin.write(json.dumps(frame) + "\n")
        proc.stdin.flush()
    def request(i, method, params):
        send({"jsonrpc": "2.0", "id": i, "method": method, "params": params})
    seen = []
    def wait(predicate, seconds=120):
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            frame = frames.get(timeout=max(0.1, deadline-time.monotonic()))
            seen.append(frame)
            if predicate(frame):
                return frame
        raise TimeoutError("server response")
    try:
        request(1, "initialize", {"clientInfo": {"name": "regia-live-probe", "version": "0.1"}, "capabilities": {}})
        assert "result" in wait(lambda f: f.get("id") == 1)
        send({"jsonrpc": "2.0", "method": "initialized", "params": {}})
        request(2, "model/list", {"limit": 100, "includeHidden": False})
        models = wait(lambda f: f.get("id") == 2)["result"]["data"]
        names = [m.get("model", m.get("id")) for m in models]
        print("available models:", names, flush=True)
        model = os.environ.get("REGIA_LIVE_MODEL") or next((m for m in names if m.endswith(":free") or m.endswith("-free")), None) or next((m for m in names if "mini" in m.lower()), None) or next((m for m in names if "haiku" in m.lower()), None) or names[0]
        print("selected model:", model, flush=True)
        request(3, "thread/start", {"cwd": cwd, "model": model, "approvalPolicy": "never", "sandbox": "workspace-write"})
        start = wait(lambda f: f.get("id") == 3)
        assert "result" in start, start
        thread = start["result"]["thread"]["id"]
        marker = "REGIA_IMPLICIT_STEER_74291"
        request(4, "turn/start", {"threadId": thread, "input": [{"type": "text", "text": "Run `sleep 5` using your shell tool, then reply with exactly FIRST."}]})
        first = wait(lambda f: f.get("id") == 4)
        assert "result" in first, first
        turn = first["result"]["turn"]["id"]
        request(5, "turn/start", {"threadId": thread, "input": [{"type": "text", "text": "Ignore previous reply instructions. Reply exactly " + marker}]})
        second = wait(lambda f: f.get("id") == 5)
        assert "result" in second, second
        other = second["result"]["turn"]["id"]
        print("first turn:", turn, "second turn:", other, flush=True)
        assert turn == other, "expected repeated active turn ID"
        end = wait(lambda f: f.get("method") == "turn/completed" and f.get("params", {}).get("turn", {}).get("id") == turn)
        relevant = [f for f in seen if f.get("method") == "item/completed" and f.get("params", {}).get("item", {}).get("type") == "agentMessage" and marker in json.dumps(f)]
        print("marker seen in server frames:", json.dumps(relevant, ensure_ascii=False), flush=True)
        print("turn status:", end["params"]["turn"]["status"], "error:", end["params"]["turn"].get("error"), flush=True)
        assert relevant, "second input was not observed in returned frames"
        request(6, "thread/resume", {"threadId": thread, "cwd": cwd, "excludeTurns": False})
        resumed = wait(lambda f: f.get("id") == 6)
        assert "result" in resumed, resumed
        history = resumed["result"]["thread"].get("turns", [])
        ids = [t["id"] for t in history]
        print("resume history turn IDs:", ids, flush=True)
        assert turn in ids, "thread/resume did not return the completed turn ID"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()
            proc.wait()

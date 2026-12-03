#!/usr/bin/env python3
"""Record Codex App Server traffic into a JSONL fixture.

The fixtures in this directory are raw recordings of `codex app-server` (0.169.0) driven
over stdio JSON-RPC. Each line is

    {"dir": "out"|"in", "frame": {...}}

where `out` is a frame this client wrote to the server's stdin and `in` is a frame the
server wrote to stdout. `tests/codex_fixtures.rs` replays only the `in` frames through
the offline mapper, so the tests never start a process or touch the network.

Usage (needs an installed, logged-in codex CLI):

    python3 record.py session.jsonl

Scrubbing (see `scrub`): every recorded frame is rewritten before it is written.

- account-identifying keys (`email`, `account`, `accountId`, `userId`, `authToken`,
  `token`) are dropped wherever they appear;
- anything that looks like an email address is replaced with `user@example.com`, even
  when it is embedded in a free-form diagnostic string (a dropped key only covers
  fields named like an identity, not values that mention one);
- machine-identifying fields (`installationId`, `machineId`, `environmentId`,
  `hostname`, `serverName`, `deviceId`) are replaced with fixed placeholders, so a
  recording of a `remoteControl/status/changed` frame never carries the real host;
- any absolute home directory (`/home/<user>/…`, `/root/…`) becomes `/home/user/…`;
- the local hostname and user name are replaced anywhere they still appear (for
  example inside a session path or a diagnostic string).

`tests/codex_fixtures.rs::fixtures_do_not_leak_host_identity` re-checks the committed
fixtures offline against the machine it runs on, so a missed field fails CI rather than
shipping. Nothing here reads or forwards credentials.
"""

import json
import re
import subprocess
import sys
import tempfile
import threading
import queue
import time

HOME_LIKE = re.compile(r"(/home/|/root/)[^/\"\s]+")
ROOT_LIKE = re.compile(r"/root(/[^\"\s]*)?")
# 只匹配「看起来像邮箱」的串：本地部分 + @ + 带点域名。
EMAIL_LIKE = re.compile(r"[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,}")
EMAIL_PLACEHOLDER = "user@example.com"

# Fields that can carry an account identity; dropped wherever they appear.
DROP_KEYS = {"email", "account", "accountId", "userId", "authToken", "token"}

# Fields that identify this machine; replaced by fixed placeholders (never the real value).
PLACEHOLDER_IDS = {
    "installationId": "00000000-0000-4000-8000-000000000000",
    "machineId": "00000000-0000-4000-8000-000000000000",
    "deviceId": "00000000-0000-4000-8000-000000000000",
    "environmentId": "local",
    "hostname": "host",
    "serverName": "host",
}


def local_identity():
    """Local hostname and user name, for last-resort textual replacement."""
    names = []
    for path in ("/proc/sys/kernel/hostname", "/etc/hostname"):
        try:
            with open(path, encoding="utf-8") as handle:
                name = handle.read().strip()
            if name:
                names.append(name)
                break
        except OSError:
            continue
    try:
        import getpass

        user = getpass.getuser()
        if user and user != "root":
            names.append(user)
    except Exception:  # noqa: BLE001 - best effort only
        pass
    try:
        import socket

        host = socket.gethostname()
        if host:
            names.append(host)
    except OSError:
        pass
    return sorted({name for name in names if len(name) >= 3})


IDENTITY = local_identity()


def scrub_text(text):
    """Rewrite identity-bearing substrings anywhere in a string.

    Host name and user name are replaced wholesale (`example-host` -> `host`,
    `example` -> `host`), then absolute home directories collapse to `/home/user`.
    Order matters: replacing the host name before the path patterns keeps a name that
    appears inside a path from surviving the path rewrite.

    Emails are rewritten **first**: an address may contain the local user name as its
    local part, and replacing the user name first would turn `alice@corp.example` into
    `host@corp.example`, which no longer looks like an email but still leaks the domain
    association. Dropping keys named like an identity is not enough either, because a
    diagnostic message can mention an address without being one.
    """
    text = EMAIL_LIKE.sub(EMAIL_PLACEHOLDER, text)
    for name in IDENTITY:
        text = text.replace(name, "host")
    text = ROOT_LIKE.sub("/home/user", text)
    text = HOME_LIKE.sub("/home/user", text)
    return text


def scrub(value):
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            if key in DROP_KEYS:
                continue
            if key in PLACEHOLDER_IDS and isinstance(item, str):
                out[key] = PLACEHOLDER_IDS[key]
                continue
            out[key] = scrub(item)
        return out
    if isinstance(value, list):
        return [scrub(item) for item in value]
    if isinstance(value, str):
        return scrub_text(value)
    return value


class Recorder:
    def __init__(self, cwd, sink):
        self.sink = sink
        self.child = subprocess.Popen(
            ["codex", "app-server"],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            cwd=cwd,
            text=True,
            bufsize=1,
        )
        self.inbox = queue.Queue()
        self.next_id = 0
        threading.Thread(target=self._read, daemon=True).start()

    def _read(self):
        for line in self.child.stdout:
            line = line.strip()
            if not line:
                continue
            try:
                frame = json.loads(line)
            except json.JSONDecodeError:
                continue
            self._record("in", frame)
            self.inbox.put(frame)

    def _record(self, direction, frame):
        cleaned = scrub(frame)
        self.sink.write(json.dumps({"dir": direction, "frame": cleaned}) + "\n")
        self.sink.flush()

    def request(self, method, params, timeout=180):
        self.next_id += 1
        request_id = self.next_id
        self.send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params})
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                frame = self.inbox.get(timeout=0.5)
            except queue.Empty:
                continue
            if frame.get("id") == request_id and ("result" in frame or "error" in frame):
                return frame
        raise TimeoutError(method)

    def send(self, frame):
        self._record("out", frame)
        self.child.stdin.write(json.dumps(frame) + "\n")
        self.child.stdin.flush()

    def wait_for(self, predicate, timeout):
        deadline = time.time() + timeout
        while time.time() < deadline:
            try:
                frame = self.inbox.get(timeout=0.5)
            except queue.Empty:
                continue
            if predicate(frame):
                return frame
        return None

    def close(self):
        try:
            self.child.stdin.close()
        except OSError:
            pass
        try:
            self.child.wait(timeout=10)
        except subprocess.TimeoutExpired:
            self.child.kill()
            self.child.wait()


def record_resume(path):
    """Two processes: first turn, close, then resume the same thread and run a second turn.

    Captures how the server replays the previous turn's frames after `thread/resume`.
    """
    cwd = tempfile.mkdtemp(prefix="regia-fixture-")
    with open(path, "w", encoding="utf-8") as sink:
        first = Recorder(cwd, sink)
        try:
            first.request("initialize", {"clientInfo": {"name": "regia", "version": "0.0.0"}})
            first.send({"jsonrpc": "2.0", "method": "initialized"})
            thread = first.request(
                "thread/start",
                {"cwd": cwd, "approvalPolicy": "on-request", "sandbox": "workspace-write"},
            )
            thread_id = thread["result"]["thread"]["id"]
            first.request(
                "turn/start",
                {"threadId": thread_id, "input": [{"type": "text", "text": "Remember the word KIWI. Reply with exactly: OK"}]},
            )
            if first.wait_for(lambda f: f.get("method") == "turn/completed", 180) is None:
                raise TimeoutError("first turn")
        finally:
            first.close()
        time.sleep(0.5)

        second = Recorder(cwd, sink)
        try:
            second.request("initialize", {"clientInfo": {"name": "regia", "version": "0.0.0"}})
            second.send({"jsonrpc": "2.0", "method": "initialized"})
            second.request("thread/resume", {"threadId": thread_id, "excludeTurns": True})
            second.request(
                "turn/start",
                {"threadId": thread_id, "input": [{"type": "text", "text": "What was the word? Reply with only it."}]},
            )
            if second.wait_for(lambda f: f.get("method") == "turn/completed", 180) is None:
                raise TimeoutError("second turn")
        finally:
            second.close()
    print(f"wrote {path}")


def record(path, prompt, approval_policy, sandbox):
    cwd = tempfile.mkdtemp(prefix="regia-fixture-")
    with open(path, "w", encoding="utf-8") as sink:
        client = Recorder(cwd, sink)
        try:
            client.request("initialize", {"clientInfo": {"name": "regia", "version": "0.0.0"}})
            client.send({"jsonrpc": "2.0", "method": "initialized"})
            thread = client.request(
                "thread/start",
                {"cwd": cwd, "approvalPolicy": approval_policy, "sandbox": sandbox},
            )
            thread_id = thread["result"]["thread"]["id"]
            client.request("turn/start", {"threadId": thread_id, "input": [{"type": "text", "text": prompt}]})

            while True:
                frame = client.wait_for(
                    lambda f: f.get("method") in {
                        "item/commandExecution/requestApproval",
                        "item/fileChange/requestApproval",
                        "item/permissions/requestApproval",
                    }
                    or f.get("method") == "turn/completed",
                    180,
                )
                if frame is None:
                    raise TimeoutError("turn/completed")
                if frame.get("method") == "turn/completed":
                    break
                client.send({"jsonrpc": "2.0", "id": frame["id"], "result": {"decision": "accept"}})
        finally:
            client.close()
    print(f"wrote {path}")


if __name__ == "__main__":
    target = sys.argv[1] if len(sys.argv) > 1 else "session.jsonl"
    if target.endswith("resume.jsonl"):
        record_resume(target)
    elif target.endswith("file_change.jsonl"):
        record(
            target,
            "Use your apply_patch tool to create a file named g.txt containing exactly the word hi. Then reply DONE.",
            "untrusted",
            "workspace-write",
        )
    else:
        record(
            target,
            "Run `pwd` then create f.txt with hi, and reply DONE.",
            "untrusted",
            "read-only",
        )

#!/usr/bin/env python3
"""Scripted stand-in for `codex app-server`, used by offline tests.

The Adapter spawns `<program> <args...> app-server`; this script ignores the trailing
`app-server` and speaks the same newline-delimited JSON-RPC 2.0 that codex-cli 0.169.0
speaks: responses carry `id`, notifications carry `method` + `params`, and approvals are
server-initiated *requests* (also carrying `id`).

Usage:

    python3 scripted_app_server.py --script <turns.json> [--log <frames.jsonl>] app-server

Script format:

    {
      "userAgent": "regia/0.169.0 (scripted; x86_64) unknown (regia; 0.0.0)",
      "threadId": "thread-scripted",
      "turns": [
        {
          "match": "<substring of the turn prompt>",
          "turnId": "turn-1",                 # optional, auto-numbered
          "before_start_response": [ ...steps ],
          "frames": [ ...steps ],
          "interrupt": {"respond": true, "status": "interrupted", "delay_ms": 0},
          "on_steer": [ ...steps ],
          "error": {"message": "...", "willRetry": false}   # `turn/completed` error
        }
      ]
    }

Steps (executed in order):

    {"delta": "text"}                  item/agentMessage/delta
    {"reasoning": "text"}              item/reasoning/textDelta
    {"pwd": true}                      agentMessage delta carrying the process cwd
    {"notify": {"method": ..., "params": {...}}}
                                       emit an arbitrary notification verbatim
    {"item_started": {...}}            item/started with the given item object
    {"item_completed": {...}}          item/completed with the given item object
    {"approval": {"method": ..., "params": {...}, "wait": true,
                  "on_decision": {"accept": [...], "decline": [...], ...}}}
                                       server request; with `wait` (default true) the turn
                                       pauses until the client answers and then runs the
                                       steps registered for the returned decision value
    {"sleep": 50}                      pause 50 ms (interruptible)
    {"crash": 7}                       exit immediately with that status
    {"close_stdout": true}             close stdout (EOF) and exit 0
    {"stop_reading": {"ms": 3000}}     stop consuming stdin for N ms while staying alive and
                                       keeping stdout open: a large write must hit the
                                       Adapter's per-frame write timeout instead of blocking
                                       the whole session forever
    {"end": "completed"}               emit `turn/completed` with that status and stop
    {"write_file": {"path": "a.txt", "content": "x"}}
                                       write a file relative to the process cwd
    {"echo_steer": true}               delta carrying the text of the last `turn/steer`
    {"steer_forged": "text"}           wait for `turn/steer`, emit `text` as a delta (a marker
                                       the agent did **not** get from the steer frame), then ack
                                       and stay silent: a forgeable marker must not pass

`on_steer` steps run right after `turn/steer` is accepted, which is how the contract's
"steered input really was delivered" assertion is satisfied deterministically.

`--log` appends every frame the script saw (`dir: "in"`) and emitted (`dir: "out"`) so a
test can assert the exact request ids and decision values that reached the server.

Every emitted frame carries the fields codex-cli 0.169.0 marks as schema-required
(`itemId` on deltas, `startedAtMs`/`completedAtMs` on item notifications, `status` and
`commandActions` on `commandExecution`, `diff` on file updates). The Adapter parses with
closed types, so a missing required field would degrade the frame to a raw native event
and the test would stop exercising the mapping path it claims to cover. Defaults are
filled by `normalize_item`; a test only spells out the fields it is asserting on.
"""

import itertools
import json
import os
import queue
import select
import sys
import threading
import time

DEFAULT_USER_AGENT = "regia/0.169.0 (scripted; x86_64) unknown (regia; 0.0.0)"

# Item fields the schema requires but a test rarely asserts on. Values are neutral and
# schema-legal so the Adapter's closed types accept the frame.
ITEM_DEFAULTS = {
    "userMessage": {"content": []},
    "hookPrompt": {"fragments": []},
    "agentMessage": {"text": ""},
    "plan": {"text": ""},
    "reasoning": {"content": [], "summary": []},
    "commandExecution": {"command": "", "commandActions": [], "cwd": "/", "status": "completed"},
    "fileChange": {"status": "completed"},
    "mcpToolCall": {"arguments": {}, "server": "scripted", "tool": "tool", "status": "completed"},
    "webSearch": {"query": ""},
}

out_lock = threading.Lock()
LOG_LOCK = threading.Lock()
LOG = None
INBOX = queue.Queue()
STOP = threading.Event()
ITEM_SEQ = itertools.count(1)
# 读循环的人工暂停（剩余毫秒）；由 `{"stop_reading": {"ms": N}}` 设置。
STOP_PAUSE = [0.0]


def arg_value(name):
    if name in sys.argv:
        index = sys.argv.index(name)
        if index + 1 < len(sys.argv):
            return sys.argv[index + 1]
    return None


def log(direction, frame):
    if LOG is None:
        return
    with LOG_LOCK:
        with open(LOG, "a", encoding="utf-8") as handle:
            handle.write(json.dumps({"dir": direction, "frame": frame}) + "\n")


def emit(frame):
    with out_lock:
        log("out", frame)
        sys.stdout.write(json.dumps(frame) + "\n")
        sys.stdout.flush()


def notify(method, params):
    emit({"jsonrpc": "2.0", "method": method, "params": params})


def now_ms():
    return int(time.time() * 1000)


def normalize_item(item):
    """Fill the schema-required fields a test did not spell out.

    The Adapter parses items with `deny_unknown_fields` types, so an item missing a
    required field is degraded to a raw native event instead of being mapped. Adding the
    neutral defaults here keeps every scripted item schema-legal without repeating them
    in each test script.
    """
    kind = item.get("type")
    item = {"id": f"item-{next(ITEM_SEQ)}", **ITEM_DEFAULTS.get(kind, {}), **item}
    if kind == "fileChange":
        # 每个改动条目都要 `path`/`kind`/`diff`；测试只关心 path 与 kind。
        item["changes"] = [{"diff": "", **change} for change in item.get("changes") or []]
    return item


def respond(request_id, result):
    emit({"jsonrpc": "2.0", "id": request_id, "result": result})


def fail(request_id, code, message):
    emit({"jsonrpc": "2.0", "id": request_id, "error": {"code": code, "message": message}})


def read_loop():
    pending = b""
    while not STOP.is_set():
        if STOP_PAUSE[0] > 0:
            # 进程活着、stdout 也开着，但暂时不读 stdin：管道填满后写入方必须自己超时，
            # 否则 2 MB 的帧会把整个会话永久挂住（这是 #5 的回归场景）。
            time.sleep(min(STOP_PAUSE[0], 20) / 1000.0)
            STOP_PAUSE[0] = max(0, STOP_PAUSE[0] - 20)
            continue
        try:
            readable, _, _ = select.select([sys.stdin.fileno()], [], [], 0.02)
        except (OSError, ValueError):
            break
        if not readable:
            continue
        try:
            chunk = os.read(sys.stdin.fileno(), 65536)
        except (OSError, ValueError):
            break
        if not chunk:
            break
        pending += chunk
        while b"\n" in pending:
            line, pending = pending.split(b"\n", 1)
            line = line.strip()
            if not line:
                continue
            try:
                frame = json.loads(line)
            except json.JSONDecodeError:
                continue
            log("in", frame)
            INBOX.put(frame)
    STOP.set()


def poll(timeout):
    """Next inbound frame, or None.

    `timeout=0` is a non-blocking poll. A closed stdin returns a sentinel `"eof"`.
    """
    if timeout <= 0:
        try:
            return INBOX.get_nowait()
        except queue.Empty:
            return None
    try:
        return INBOX.get(timeout=timeout)
    except queue.Empty:
        return None


def prompt_text(params):
    parts = []
    for block in params.get("input") or []:
        if isinstance(block, dict) and block.get("type") == "text":
            parts.append(block.get("text", ""))
    return "".join(parts)


def pick_turn(turns, prompt):
    for turn in turns:
        if turn.get("match", "") in prompt:
            return turn
    return None


class Server:
    def __init__(self, script):
        self.script = script
        # 默认按进程号生成线程 id：并行测试的多个会话不能共用同一个原生线程（租约独占）。
        self.thread_id = script.get("threadId") or f"thread-scripted-{os.getpid()}"
        self.user_agent = script.get("userAgent", DEFAULT_USER_AGENT)
        self.turns = script.get("turns", [])
        self.turn_seq = 0
        self.last_steer = None
        # 当前回合的取消状态：收到 `turn/interrupt` 后置位，帧循环据此收尾。
        self.interrupted = False
        self.interrupt_request = None
        self.exit_code = None
        # drain 递归保护：步骤内部（如 sleep）可以安全地处理控制帧。
        self.draining = False

    # -- 入站请求分发 -----------------------------------------------------

    def run(self):
        while not STOP.is_set():
            message = poll(0.05)
            if message is None:
                continue
            if message.get("method") is None and "id" in message:
                # 客户端对审批请求的回应在等待点被消费；走到这里说明没有等待者。
                continue
            self.dispatch(message)
            if self.exit_code is not None:
                os._exit(self.exit_code)
        return 0

    def dispatch(self, message):
        method = message.get("method")
        request_id = message.get("id")
        params = message.get("params") or {}
        if method in ("initialize", "initialized"):
            if method == "initialize":
                respond(
                    request_id,
                    {
                        "userAgent": self.user_agent,
                        "codexHome": "/home/user/.codex",
                        "platformFamily": "unix",
                        "platformOs": "linux",
                    },
                )
            return
        if method == "model/list" and "models" in self.script:
            respond(request_id, {"data": self.script["models"], "nextCursor": None})
            return
        if method in ("thread/start", "thread/resume"):
            if method == "thread/resume" and self.script.get("resumeError"):
                error = self.script["resumeError"]
                fail(request_id, error.get("code", -32600), error.get("message", "no rollout found for thread id"))
                return
            respond(
                request_id,
                {
                    **self.script.get("threadDefaults", {}),
                    "thread": {
                        # `resumeThreadId` 让服务端在恢复时返回与请求不同的 id（防御性路径）。
                        "id": (
                            self.script.get("resumeThreadId")
                            if method == "thread/resume" and self.script.get("resumeThreadId")
                            else params.get("threadId") or self.thread_id
                        ),
                        "cwd": params.get("cwd") or os.getcwd(),
                        "model": "scripted-model",
                        "modelProvider": "scripted",
                        "cliVersion": "0.169.0",
                        "turns": self.script.get("resumeTurns", []) if method == "thread/resume" and not params.get("excludeTurns") else [],
                    }
                },
            )
            notify("thread/started", {"thread": {"id": self.thread_id, "status": {"type": "idle"}}})
            return
        if method == "turn/start":
            if getattr(self, "active_turn_id", None) is not None:
                self.last_steer = prompt_text(params)
                respond(request_id, {"turn": {"id": self.active_turn_id, "status": "inProgress", "items": []}})
                return
            self.run_turn(request_id, params)
            return
        if method == "turn/interrupt":
            self.handle_interrupt(request_id, params)
            return
        if method == "turn/steer":
            self.handle_steer(request_id, params)
            return
        if request_id is not None:
            fail(request_id, -32601, f"method `{method}` not scripted")

    # -- 回合 -------------------------------------------------------------

    def run_turn(self, request_id, params):
        prompt = prompt_text(params)
        turn = pick_turn(self.turns, prompt) or {}
        if turn.get("start_error"):
            error = turn["start_error"]
            if isinstance(error, dict):
                fail(request_id, error["code"], error["message"])
            else:
                fail(request_id, -32000, "scripted turn start failure")
            return
        self.turn_seq += 1
        turn_id = turn.get("turnId") or f"turn-{self.turn_seq}"
        self.active_turn_id = turn_id
        self.interrupted = False
        self.exit_code = None
        self.last_steer = None

        # 响应之前到达的帧：驱动必须在原生回合 id 未知时缓冲它们。
        for step in turn.get("before_start_response", []):
            self.step(step, turn_id, turn)
            if self.exit_code is not None:
                return

        respond(request_id, {"turn": {"id": turn_id, "status": "inProgress", "items": []}})
        notify(
            "turn/started",
            {
                "threadId": self.thread_id,
                "turn": {
                    "id": turn_id,
                    "rootTurnId": turn_id,
                    "items": [],
                    "itemsView": "notLoaded",
                    "status": "inProgress",
                    "error": None,
                    "startedAt": int(time.time()),
                    "completedAt": None,
                    "durationMs": None,
                },
            },
        )

        for step in turn.get("frames", []):
            self.step(step, turn_id, turn)
            if self.exit_code is not None or self.interrupted:
                break

        if self.exit_code is not None:
            return
        self.finish_turn(turn, turn_id)
        self.active_turn_id = None

    def finish_turn(self, turn, turn_id):
        if self.interrupted:
            status = turn.get("interrupt", {}).get("status", "interrupted")
            error = None
        else:
            status = turn.get("end") or turn.get("final_status") or "completed"
            error = turn.get("error")
        notify(
            "turn/completed",
            {
                "threadId": self.thread_id,
                "turn": {
                    "id": turn_id,
                    "rootTurnId": turn_id,
                    "items": [],
                    "itemsView": "notLoaded",
                    "status": status,
                    "error": error,
                    "startedAt": int(time.time()),
                    "completedAt": int(time.time()),
                    "durationMs": 0,
                },
            },
        )
        code = turn.get("exit_code")
        if code is not None and not self.interrupted:
            self.exit_code = code

    def handle_interrupt(self, request_id, params):
        turn = self.current_turn_config(params.get("turnId"))
        policy = turn.get("interrupt", {})
        delay = policy.get("delay_ms", 0)
        if delay:
            deadline = time.time() + delay / 1000.0
            while time.time() < deadline:
                time.sleep(0.01)
        if policy.get("reject"):
            # 服务端明确拒绝中断（不是「没有回执」）：所有等待者都必须收到同一个错误。
            fail(request_id, -32600, policy.get("reject_message", "no active turn to interrupt"))
            return
        if policy.get("respond", True):
            respond(request_id, {})
        else:
            # 不确认：模拟取消始终得不到回执。
            self.interrupt_request = request_id
            return
        if policy.get("end", True):
            self.interrupted = True

    def emit_steer_echo(self, text, turn_id):
        """Emit a delta carrying `text` (shared by `echo_steer` and `steer_before_ack`)."""
        notify(
            "item/agentMessage/delta",
            {
                "threadId": self.thread_id,
                "turnId": turn_id,
                "itemId": f"msg-{next(ITEM_SEQ)}",
                "delta": text,
            },
        )

    def handle_steer(self, request_id, params):
        respond(request_id, {})
        self.last_steer = prompt_text(params)
        turn = self.current_turn_config()
        for step in turn.get("on_steer", []):
            self.step(step, self.current_turn_id(), turn)

    def current_turn_config(self, turn_id=None):
        # 脚本里的回合按顺序编号；`turn_id` 只用于选择配置，找不到就用第一个。
        if turn_id is not None:
            for turn in self.turns:
                if turn.get("turnId") == turn_id:
                    return turn
        return self.turns[0] if self.turns else {}

    def current_turn_id(self):
        return f"turn-{self.turn_seq}"

    # -- 步骤 -------------------------------------------------------------

    def step(self, step, turn_id, turn):
        if "delta" in step:
            notify(
                "item/agentMessage/delta",
                {
                    "threadId": self.thread_id,
                    "turnId": turn_id,
                    "itemId": step.get("itemId") or f"msg-{next(ITEM_SEQ)}",
                    "delta": step["delta"],
                },
            )
            return
        if "reasoning" in step:
            # 两种推理增量字段集合不同：`textDelta` 带 `contentIndex`，`summaryTextDelta`
            # 带 `summaryIndex`。脚本默认发正文增量。
            if step.get("summary"):
                notify(
                    "item/reasoning/summaryTextDelta",
                    {
                        "threadId": self.thread_id,
                        "turnId": turn_id,
                        "itemId": step.get("itemId") or f"rsn-{next(ITEM_SEQ)}",
                        "summaryIndex": step.get("index", 0),
                        "delta": step["reasoning"],
                    },
                )
            else:
                notify(
                    "item/reasoning/textDelta",
                    {
                        "threadId": self.thread_id,
                        "turnId": turn_id,
                        "itemId": step.get("itemId") or f"rsn-{next(ITEM_SEQ)}",
                        "contentIndex": step.get("index", 0),
                        "delta": step["reasoning"],
                    },
                )
            return
        if "pwd" in step:
            notify(
                "item/agentMessage/delta",
                {
                    "threadId": self.thread_id,
                    "turnId": turn_id,
                    "itemId": f"msg-{next(ITEM_SEQ)}",
                    "delta": os.getcwd(),
                },
            )
            return
        if "error" in step:
            notify(
                "error",
                {
                    "threadId": self.thread_id,
                    "turnId": turn_id,
                    "error": {
                        "message": step["error"],
                        "codexErrorInfo": step.get("code", "scriptedError"),
                        "additionalDetails": None,
                        "misalignment": None,
                    },
                    "willRetry": False,
                },
            )
            return
        if "notify" in step:
            notify(step["notify"]["method"], step["notify"].get("params") or {})
            return
        if "item_started" in step:
            notify(
                "item/started",
                {
                    "threadId": self.thread_id,
                    "turnId": turn_id,
                    "startedAtMs": now_ms(),
                    "item": normalize_item(step["item_started"]),
                },
            )
            return
        if "item_completed" in step:
            notify(
                "item/completed",
                {
                    "threadId": self.thread_id,
                    "turnId": turn_id,
                    "completedAtMs": now_ms(),
                    "contentTokenCount": None,
                    "item": normalize_item(step["item_completed"]),
                },
            )
            return
        if "write_file" in step:
            spec = step["write_file"]
            with open(spec.get("path", "written.txt"), "w", encoding="utf-8") as handle:
                handle.write(spec.get("content", "x"))
            return
        if "echo_steer" in step:
            self.emit_steer_echo(self.last_steer or "", turn_id)
            return
        if "steer_forged" in step:
            message = poll(5.0)
            if message is None or message.get("method") != "turn/steer":
                raise SystemExit("steer_forged expected a `turn/steer` frame")
            # 吐出一个**自己编的**标记（不读 steer 的参数），然后回执；回执之后没有任何文本。
            # 这正是旧契约能被假通过的形状：标记是固定字符串，猜中就能冒充「已交付」。
            self.emit_steer_echo(step["steer_forged"], turn_id)
            respond(message.get("id"), {})
            return
        if "approval" in step:
            self.approval(step["approval"], turn_id)
            return
        if "sleep" in step:
            self.sleep(step["sleep"])
            return
        if "crash" in step:
            sys.stdout.flush()
            self.exit_code = int(step["crash"])
            return
        if "close_stdout" in step:
            sys.stdout.flush()
            try:
                os.close(sys.stdout.fileno())
            except (OSError, ValueError):
                pass
            self.exit_code = 0
            return
        if "stop_reading" in step:
            spec = step["stop_reading"] or {}
            STOP_PAUSE[0] = float(spec.get("ms", 3000))
            return
        if "end" in step:
            self.finish_turn({**turn, "end": step["end"]}, turn_id)
            self.interrupted = False
            self.exit_code = self.exit_code or 0
            return
        raise SystemExit(f"unknown scripted step: {step}")

    def sleep(self, millis):
        """Sleep, but keep handling interrupts (a real CLI unwinds promptly)."""
        deadline = time.time() + millis / 1000.0
        while time.time() < deadline and not self.interrupted:
            self.drain_controls()
            time.sleep(0.01)
        self.drain_controls()

    def drain_controls(self):
        if self.draining:
            return
        self.draining = True
        try:
            self._drain()
        finally:
            self.draining = False

    def _drain(self):
        while True:
            message = poll(0)
            if message is None:
                return
            method = message.get("method")
            if method == "turn/interrupt":
                self.handle_interrupt(message.get("id"), message.get("params") or {})
            elif method == "turn/steer":
                self.handle_steer(message.get("id"), message.get("params") or {})
            elif method is None and "id" in message:
                # 迟到的审批回应：忽略。
                continue
            else:
                self.dispatch(message)

    def approval(self, spec, turn_id):
        request_id = spec.get("id", 0)
        params = dict(spec.get("params") or {})
        params.setdefault("threadId", self.thread_id)
        params.setdefault("turnId", turn_id)
        params.setdefault("itemId", f"item-{request_id}")
        params.setdefault("startedAtMs", int(time.time() * 1000))
        emit({"jsonrpc": "2.0", "id": request_id, "method": spec["method"], "params": params})
        if not spec.get("wait", True):
            return
        answer = self.wait_for_answer(request_id)
        decision = answer.get("decision") or answer.get("scope") or "unknown"
        for step in (spec.get("on_decision") or {}).get(decision, []):
            self.step(step, turn_id, {})

    def wait_for_answer(self, request_id):
        while True:
            message = poll(5.0)
            if message is None:
                # 没有回应：继续（超时由 Adapter 侧断言，不由脚本挂死）。
                return {}
            if message.get("id") == request_id and message.get("method") is None:
                return message.get("result") or message.get("error") or {}
            method = message.get("method")
            if method == "turn/interrupt":
                self.handle_interrupt(message.get("id"), message.get("params") or {})
                if self.interrupted:
                    return {}
            elif method == "turn/steer":
                self.handle_steer(message.get("id"), message.get("params") or {})
            elif method is None:
                continue
            else:
                self.dispatch(message)


def main():
    global LOG
    script_path = arg_value("--script")
    if "--version" in sys.argv or "-V" in sys.argv:
        # `probe()` 走的就是这条路径。
        print(DEFAULT_USER_AGENT)
        return 0
    if script_path is None:
        raise SystemExit("--script is required")
    LOG = arg_value("--log")
    with open(script_path, encoding="utf-8") as handle:
        script = json.load(handle)
    threading.Thread(target=read_loop, daemon=True).start()
    return Server(script).run()


if __name__ == "__main__":
    sys.exit(main())

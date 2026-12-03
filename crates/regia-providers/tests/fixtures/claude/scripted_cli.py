#!/usr/bin/env python3
"""Scripted stand-in for the Claude Code CLI, used by offline tests.

It speaks the same `--input-format stream-json` / `--output-format stream-json`
shape as Claude Code 2.1.335, driven by a JSON script:

    python3 scripted_cli.py --script <turns.json> -p --input-format stream-json ...

The Adapter under test passes its real flags after the script path, so they are
visible in argv but unused here.

Script format: a list of turns, each

    {"match": "<substring of the incoming prompt>", "frames": [ ... ]}

Frame shorthands (all other objects are emitted verbatim as output frames):

    {"$init": true}                 -> system/init with the scripted session id
    {"$delta": "text"}              -> stream_event/content_block_delta (text_delta)
    {"$thinking": "text"}           -> stream_event/content_block_delta (thinking_delta)
    {"$sleep": 20}                  -> pause 20 ms
    {"$ask": {"tool_name": ..., "input": {...}, "suggestions": [...]}}
                                    -> control_request/can_use_tool, waits for the answer
    {"$write_file": {"path": "a.txt", "content": "x"}}
                                    -> emulate a confirmed Write: writes the file (relative to
                                       cwd) and emits a user frame with `tool_use_result`
                                       ({"type": "create", "filePath": ...})
    {"$write_file_after_answer": {"path": "a.txt"}}
                                    -> same, but only once the pending ask was answered
                                       with behavior "allow" (deny leaves the file unwritten
                                       and emits an is_error tool result)
    {"$result": {"subtype": "success", "is_error": false, "usage": {...}}}
    {"$crash": 1}                   -> exit immediately with the given status
    {"$tool_result": {"id": ..., "content": ..., "is_error": false}}
                                    -> user frame carrying a tool_result
    {"$close_stdin": true}          -> stop reading stdin, keep it open (writes still succeed);
                                       this is a barrier: no interrupt is ever acknowledged
                                       once it has run, including one read just before it
    {"$shutdown_stdin": true}       -> close our stdin read end (adapter writes fail)
    {"$ask_then_shutdown": {...}}   -> emit a can_use_tool ask, close stdin, mark it
    {"$ignore_interrupt_until_exit": true}
                                    -> stop answering interrupts for this turn; with
                                       {"$sleep": ...} after it the process exits before
                                       confirming the cancel
    {"$interrupt": {"ack": true, "end": true, "echo": false, "subtype": ...}}
                                    -> on the *next* interrupt: reply (or not) with a
                                       control_response, optionally echo the interrupting
                                       request back first, then (end) finish the turn with
                                       the given result subtype (default
                                       result/error_during_execution). `end: false` keeps
                                       the turn running after the acknowledgement, which is
                                       how a slow CLI behaves before unwinding.

An `interrupt` control request ends the running turn with
`result/error_during_execution`, exactly as the real CLI does.

Additional turn-level keys:

    "interrupt_mode": "normal" | "ignore_until_exit"
    "exit_code": N                 -> exit with N when the turn ends (crash after result)
    "no_auto_result": true         -> the script emitted its own `$result`; do not add another
"frame_interrupts": true          -> check for a queued interrupt before every frame

Interrupt handling is chosen per turn by the first matching `"$interrupt"` frame (or by
`interrupt_control` at turn level); once it fires, the turn ends and the process stays
alive, exactly like the real CLI.

`interrupt_control.hold_receipt_ms`: do not answer the interrupt immediately. The turn ends
with the natural/configured result first, then (after N ms) the acknowledgement is emitted.
This reproduces a slow CLI that has already produced the turn's result but has not yet
acknowledged our interrupt.

An `interrupt` arriving while the script is idle (between turns) is acknowledged
immediately, so a delayed cancel can be observed arriving at the *next* turn.
"""

import json
import os
import queue
import select
import sys
import threading
import time


def arg_value(name):
    if name in sys.argv:
        index = sys.argv.index(name)
        if index + 1 < len(sys.argv):
            return sys.argv[index + 1]
    return None


DATA = arg_value("--script")
SESSION_ID = arg_value("--session-id-value") or "0f4b6b26-7f0e-4e63-9f4a-0c2c1a4e5d11"

out_lock = threading.Lock()
# Set when the scripted CLI stops reading stdin (`$close_stdin`).
STOP_READING = threading.Event()
# Set when the reader thread must release the stdin descriptor entirely, so closing it
# is not defeated by a thread still parked inside `select`/`read`.
STOP_READER = threading.Event()
# Set while the reader thread is parked between polls (or has stopped for good). `$close_stdin`
# waits on it before draining, so "we stopped reading" is a real barrier: no interrupt read
# *before* the barrier can leak into the turn and be acknowledged afterwards.
READER_IDLE = threading.Event()
READER_IDLE.set()
READER = None
# Ask id -> answered behavior ("allow" / "deny") and the id of the ask currently waiting.
answers = {}
PENDING = {}
# Ask id -> the assistant tool_use id that requested it. Real CLIs emit the `assistant`
# tool_use frame before the matching `can_use_tool`, so results carry that same id.
TOOL_USE_IDS = {}
# Frames the adapter sent that the stand-in does not understand. A correct adapter only
# sends whitelisted frames; a bounded count turns "adapter went off-protocol" into a
# non-zero exit instead of an endless back-and-forth.
MAX_WHITELIST_MISSES = 100
WHITELIST_MISSES = 0


def shutdown_stdin():
    """Close the stdin read end so the adapter's next write fails with EPIPE.

    Two things have to happen in this order. First the reader thread must stop: a thread
    parked in `select`/`read` holds a reference to the open file description, which keeps
    the pipe read end alive and lets writes keep succeeding after the descriptor close.
    Then the raw descriptor is closed. `sys.stdin.close()` is not used because the
    buffered reader would wait for a `readline()` in flight, and the frames emitted after
    this point (the marker) would never reach stdout.
    """
    STOP_READING.set()
    STOP_READER.set()
    if READER is not None:
        READER.join(timeout=1.0)
    try:
        os.close(sys.stdin.fileno())
    except (OSError, ValueError):
        pass


def emit(frame):
    with out_lock:
        sys.stdout.write(json.dumps(frame) + "\n")
        sys.stdout.flush()


def emit_write(spec, ok):
    """Emit a confirmed (or denied) Write tool result, as Claude Code does.

    `ok` mirrors what the user actually answered: on "allow" the file is really created
    (relative to the cwd) and the result frame carries `tool_use_result` with
    `type: "create"`; on "deny" nothing is written and the result is an error string.
    """
    path = spec.get("path", "written.txt")
    request_id = PENDING.get("ask") or "ask-0"
    tool_use_id = TOOL_USE_IDS.get(request_id, f"toolu-{request_id}")
    if ok:
        try:
            with open(path, "w", encoding="utf-8") as handle:
                handle.write(spec.get("content", "x"))
        except OSError:
            pass
        emit(
            {
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": tool_use_id,
                            "content": f"File created successfully at: {os.path.abspath(path)}",
                        }
                    ],
                },
                "session_id": SESSION_ID,
                "tool_use_result": {
                    "type": "create",
                    "filePath": os.path.abspath(path),
                    "content": spec.get("content", "x"),
                    "structuredPatch": [],
                    "originalFile": None,
                    "userModified": False,
                },
            }
        )
        return
    emit(
        {
            "type": "user",
            "message": {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": tool_use_id,
                        "content": "Error: denied_by_user",
                        "is_error": True,
                    }
                ],
            },
            "session_id": SESSION_ID,
            "tool_use_result": "Error: denied_by_user",
        }
    )


def user_text(message):
    content = message.get("message", {}).get("content")
    if isinstance(content, str):
        return content
    parts = []
    for block in content or []:
        if isinstance(block, dict) and block.get("type") == "text":
            parts.append(block.get("text", ""))
    return "".join(parts)


def main():
    global WHITELIST_MISSES
    turns = json.load(open(DATA))
    inbox = queue.Queue()
    closed = STOP_READING

    def reader():
        # Never park a blocking `readline()` on stdin: a thread stuck in `read()` keeps
        # the whole pipe read end referenced, so closing the descriptor elsewhere would
        # NOT produce EPIPE for the writer. Poll with `select` instead, and only read
        # once the descriptor is readable.
        pending = b""
        while not STOP_READER.is_set():
            if STOP_READING.is_set():
                # Stop reading but keep the OS pipe open: writes succeed (no EPIPE), they
                # are simply never consumed. Tests use this when they need the reader to
                # be idle without perturbing the write path.
                READER_IDLE.set()
                time.sleep(0.05)
                continue
            READER_IDLE.clear()
            try:
                readable, _, _ = select.select([sys.stdin.fileno()], [], [], 0.02)
            except (OSError, ValueError):
                # The descriptor was closed by `$shutdown_stdin` under us.
                break
            if not readable:
                READER_IDLE.set()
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
                    inbox.put(json.loads(line))
                except json.JSONDecodeError:
                    continue
        closed.set()
        READER_IDLE.set()

    global READER
    READER = threading.Thread(target=reader, daemon=True)
    READER.start()

    asks = 0
    WHITELIST_MISSES = 0
    while not closed.is_set():
        try:
            message = inbox.get(timeout=0.2)
        except queue.Empty:
            continue
        if message.get("type") == "control_request":
            # 回合之间到达的控制请求（例如 interrupt）：回执后丢弃。
            acknowledge(message)
            continue
        if message.get("type") != "user":
            WHITELIST_MISSES += 1
            sys.stderr.write(
                f"scripted_cli: unknown inbound frame type {message.get('type')!r}\n"
            )
            continue
        prompt = user_text(message)
        turn = pick_turn(turns, prompt)
        if turn is None:
            continue
        asks = run_turn(turn, inbox, asks)
        if WHITELIST_MISSES >= MAX_WHITELIST_MISSES:
            fail_usage(
                "adapter repeatedly sent frames outside the whitelist "
                f"({WHITELIST_MISSES} misses); refusing to keep answering"
            )
    return 0


def pick_turn(turns, prompt):
    for turn in turns:
        if turn.get("match", "") in prompt:
            return turn
    return None


def acknowledge(message):
    request = message.get("request", {})
    emit(
        {
            "type": "control_response",
            "response": {
                "subtype": "success",
                "request_id": message.get("request_id"),
                "response": {"still_queued": []} if request.get("subtype") == "interrupt" else {},
            },
        }
    )


def run_turn(turn, inbox, asks):
    emit({"type": "system", "subtype": "init", "session_id": SESSION_ID, "cwd": os.getcwd()})
    mode = turn.get("interrupt_mode", "normal")
    ignoring = mode == "ignore_until_exit"
    control = turn.get("interrupt_control", {"ack": True, "end": True, "echo": False})
    interrupted = None
    for frame in turn.get("frames", []):
        if "$interrupt" in frame:
            control = frame["$interrupt"]
            continue
        if "$write_file_after_answer" in frame:
            spec = frame["$write_file_after_answer"]
            answered = answers.get(PENDING.get("ask"))
            if answered not in ("allow", "deny"):
                # No explicit allow/deny was recorded: that is a test bug, not a default.
                fail_usage(
                    f"$write_file_after_answer ran without an explicit allow/deny ({answered!r})"
                )
            emit_write(spec, ok=answered == "allow")
            continue
        if "$write_file" in frame:
            emit_write(frame["$write_file"], ok=True)
            continue
        if turn.get("frame_interrupts", False):
            request = drain_controls(inbox, ignore=ignoring, ack=control.get("ack", True))
            if request is not None:
                if not control.get("end", True):
                    # Acknowledged, but the CLI has not unwound the turn yet.
                    interrupted = request
                    continue
                interrupted = request
                break
        request = drain_controls(inbox, ignore=ignoring, ack=control.get("ack", True))
        if request is not None:
            if not ignoring:
                if not control.get("end", True):
                    interrupted = request
                    continue
                interrupted = request
                break
            # Deliberately swallow the interrupt: a real CLI that is stuck may never
            # confirm. The script keeps running; a following "$sleep" lets the adapter
            # time out (or the process be killed) before any confirmation.
        asks = emit_frame(frame, inbox, asks)
    if interrupted is not None:
        if control.get("echo"):
            # Mirror the interrupting control request back before confirming: the adapter
            # must not treat a mere echo as acknowledgement.
            emit(
                {
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": interrupted.get("request_id"),
                        "response": {},
                    },
                }
            )
        emit(
            {
                "type": "result",
                "subtype": control.get("subtype", "error_during_execution"),
                "is_error": control.get("is_error", control.get("subtype", "error_during_execution") != "success"),
                "terminal_reason": control.get(
                    "terminal_reason",
                    "aborted_streaming"
                    if control.get("subtype", "error_during_execution") != "success"
                    else "completed",
                ),
                "session_id": SESSION_ID,
            }
        )
        hold = control.get("hold_receipt_ms")
        if hold is not None:
            # A slow CLI: the result is out, the acknowledgement is still queued.
            time.sleep(hold / 1000.0)
            acknowledge(interrupted)
        maybe_exit(turn)
        return asks
    if turn.get("no_auto_result", False):
        # The script emitted its own `$result`; a second one would be a duplicate turn end.
        maybe_exit(turn)
        return asks
    emit(
        {
            "type": "result",
            "subtype": turn.get("result_subtype", "success"),
            "is_error": turn.get("is_error", False),
            "session_id": SESSION_ID,
            "usage": turn.get("usage", {"input_tokens": 3, "output_tokens": 5}),
            "total_cost_usd": 0.001,
        }
    )
    maybe_exit(turn)
    return asks


def maybe_exit(turn):
    code = turn.get("exit_code")
    if code is not None:
        os._exit(code)


def drain_controls(inbox, ignore=False, ack=True):
    """Drain queued control requests.

    Returns the interrupt request message when one arrived (and `ignore` is False),
    otherwise None. When `ignore` is True the interrupt is left unacknowledged on
    purpose so the adapter cannot mistake it for a confirmation. `ack=False` reports the
    interrupt back without answering it (a CLI that has not processed it yet); the caller
    can then emit the acknowledgement later (`hold_receipt_ms`).
    """
    while True:
        try:
            message = inbox.get_nowait()
        except queue.Empty:
            return None
        if message.get("type") != "control_request":
            continue
        if message.get("request", {}).get("subtype") == "interrupt":
            if ignore or STOP_READING.is_set():
                # Unacknowledged on purpose: no confirmation is possible. Once the reader
                # has stopped (`$close_stdin`), a real CLI cannot process an interrupt
                # either, so a frame the reader happened to pick up must not be acked.
                continue
            if ack:
                acknowledge(message)
            return message
        acknowledge(message)


def emit_frame(frame, inbox, asks):
    """Emit one scripted frame and return the updated ask counter."""
    if "$init" in frame:
        emit({"type": "system", "subtype": "init", "session_id": SESSION_ID, "cwd": os.getcwd()})
        return asks
    if "$sleep" in frame:
        time.sleep(frame["$sleep"] / 1000.0)
        return asks
    if "$close_stdin" in frame:
        # Pause reading without closing the pipe: writes still succeed, so a *review
        # request that is never answered* is the only way to stall the turn. To make
        # writes fail instead, close the underlying descriptor.
        #
        # Make it a barrier: wait until the reader thread has actually left `select`. Frames it
        # read before this point stay queued, but `drain_controls` refuses to acknowledge an
        # interrupt once `STOP_READING` is set, so a frame read in the same 20 ms poll cannot
        # be mistaken for a confirmation. That is the "CLI answered although it stopped
        # reading" race this flag must rule out.
        STOP_READING.set()
        READER_IDLE.wait(timeout=1.0)
        return asks
    if "$marker" in frame:
        # Observable marker for tests: a normal text delta with a known payload.
        emit(
            {
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": frame["$marker"]},
                },
                "session_id": SESSION_ID,
            }
        )
        return asks
    if "$shutdown_stdin" in frame:
        # Close our read end: the adapter's next write hits EPIPE. Keep stdout open.
        shutdown_stdin()
        return asks
    if "$pwd" in frame:
        emit(
            {
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": os.getcwd()},
                },
                "session_id": SESSION_ID,
            }
        )
        return asks
    if "$delta" in frame:
        emit(
            {
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": frame["$delta"]},
                },
                "session_id": SESSION_ID,
            }
        )
        return asks
    if "$thinking" in frame:
        emit(
            {
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "thinking_delta", "thinking": frame["$thinking"]},
                },
                "session_id": SESSION_ID,
            }
        )
        return asks
    if "$crash" in frame:
        os._exit(frame["$crash"])
    if "$result" in frame:
        spec = frame["$result"]
        result = {
            "type": "result",
            "subtype": spec.get("subtype", "success"),
            "is_error": spec.get("is_error", spec.get("subtype", "success") != "success"),
            "session_id": SESSION_ID,
            "usage": spec.get("usage", {"input_tokens": 3, "output_tokens": 5}),
            "total_cost_usd": spec.get("total_cost_usd", 0.001),
        }
        if "terminal_reason" in spec:
            result["terminal_reason"] = spec["terminal_reason"]
        emit(result)
        return asks
    if "$tool_result" in frame:
        block = frame["$tool_result"]
        emit(
            {
                "type": "user",
                "message": {
                    "role": "user",
                    "content": [
                        {
                            "type": "tool_result",
                            "tool_use_id": block.get("id"),
                            "content": block.get("content", ""),
                            "is_error": block.get("is_error", False),
                        }
                    ],
                },
                "session_id": SESSION_ID,
            }
        )
        return asks
    if "$ask_then_shutdown" in frame:
        # Emit the ask, then close our stdin read end and announce it on stdout: the
        # adapter's answer write is guaranteed to fail from the marker onwards.
        asks += 1
        spec = frame["$ask_then_shutdown"]
        request_id = f"ask-{asks}"
        emit(
            {
                "type": "control_request",
                "request_id": request_id,
                "request": {
                    "subtype": "can_use_tool",
                    "tool_name": spec.get("tool_name", "Write"),
                    "input": spec.get("input", {}),
                    "permission_suggestions": spec.get("suggestions", []),
                },
            }
        )
        shutdown_stdin()
        emit(
            {
                "type": "stream_event",
                "event": {
                    "type": "content_block_delta",
                    "index": 0,
                    "delta": {"type": "text_delta", "text": "stdin-shutdown"},
                },
                "session_id": SESSION_ID,
            }
        )
        time.sleep(60.0)
        return asks
    if "$ask" in frame:
        asks += 1
        spec = frame["$ask"]
        request_id = f"ask-{asks}"
        emit_tool_use_and_ask(spec, request_id)
        PENDING["ask"] = request_id
        answer = wait_for_answer(request_id, inbox)
        answers[request_id] = answer
        # Keep `PENDING["ask"]` pointing at the last answered ask so the following
        # `$write_file_after_answer` frame can mirror what the user actually chose.
        return asks
    if "$ask_cancelled" in frame:
        # The CLI withdraws the ask it just made (real behaviour when the turn is
        # interrupted while a `can_use_tool` is pending): `control_cancel_request`
        # arrives with the same `request_id`, before the turn's `result`.
        asks += 1
        spec = frame["$ask_cancelled"]
        request_id = f"ask-{asks}"
        emit_tool_use_and_ask(spec, request_id)
        PENDING["ask"] = request_id
        emit({"type": "control_cancel_request", "request_id": request_id})
        return asks
    if "$hook" in frame:
        spec = frame["$hook"]
        phase = spec.get("phase", "started")
        hook = {
            "type": "system",
            "subtype": "hook_started" if phase == "started" else "hook_response",
            "hook_id": spec.get("hook_id", "hook-1"),
            "hook_name": spec.get("name", "Stop"),
            "hook_event": spec.get("name", "Stop"),
            "session_id": SESSION_ID,
            "uuid": spec.get("uuid", "00000000-0000-4000-8000-000000000000"),
        }
        if phase != "started":
            hook.update({"output": spec.get("output", ""), "stdout": "", "stderr": "", "exit_code": 0, "outcome": "success"})
        emit(hook)
        return asks
    emit(frame)
    return asks


def emit_tool_use_and_ask(spec, request_id):
    """Emit the assistant `tool_use` frame and then its `can_use_tool` request.

    The real CLI writes the tool_use block and its approval request with the same
    `tool_use_id`, so a result can be tied to the call it belongs to.
    """
    tool_use_id = spec.get("tool_use_id", f"toolu-{request_id}")
    TOOL_USE_IDS[request_id] = tool_use_id
    emit(
        {
            "type": "assistant",
            "message": {
                "id": spec.get("message_id", f"msg-{request_id}"),
                "role": "assistant",
                "content": [
                    {
                        "type": "tool_use",
                        "id": tool_use_id,
                        "name": spec.get("tool_name", "Write"),
                        "input": spec.get("input", {}),
                    }
                ],
            },
            "session_id": SESSION_ID,
        }
    )
    emit(
        {
            "type": "control_request",
            "request_id": request_id,
            "request": {
                "subtype": "can_use_tool",
                "tool_name": spec.get("tool_name", "Write"),
                "input": spec.get("input", {}),
                "permission_suggestions": spec.get("suggestions", []),
                "tool_use_id": tool_use_id,
            },
        }
    )


def fail_usage(reason):
    """Abort the script on an answer the real protocol cannot carry.

    The stand-in must not paper over adapter bugs by guessing a behavior: an answer
    without an explicit `allow` / `deny` is a test failure, reported on stderr with a
    non-zero exit so the offending case cannot pass silently.
    """
    sys.stderr.write(f"scripted_cli: {reason}\n")
    sys.stderr.flush()
    os._exit(2)


def wait_for_answer(request_id, inbox):
    """Wait for the control_response to `request_id`; return its behavior.

    Only the two protocol behaviors `allow` / `deny` are accepted. Anything else
    (missing, misspelled, `allowForSession`, …) exits non-zero, so a test cannot pass by
    relying on an implicit default.
    """
    while True:
        message = inbox.get()
        if message.get("type") == "control_request":
            acknowledge(message)
            continue
        if message.get("type") != "control_response":
            continue
        response = message.get("response", {})
        if response.get("request_id") != request_id:
            continue
        if response.get("subtype") != "success":
            fail_usage(f"control_response for {request_id} is not a success: {message!r}")
        behavior = response.get("response", {}).get("behavior")
        if behavior not in ("allow", "deny"):
            fail_usage(f"control_response for {request_id} has unusable behavior: {behavior!r}")
        return behavior


if __name__ == "__main__":
    sys.exit(main())

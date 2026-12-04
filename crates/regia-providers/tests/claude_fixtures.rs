//! Claude Code 离线解析测试：用真实 CLI 录制的 fixtures 回放翻译状态机。
//!
//! fixtures 位于 `tests/fixtures/claude/*.jsonl`，由 Claude Code 2.1.335 录制，
//! 录制机器的身份信息已清除，JSON 结构保持不变：
//!
//! - 工作目录、home、插件目录、socket 目录 → `<WORKDIR>` / `<HOME>` / `<PLUGIN_DIR>` /
//!   `<SOCKET_DIR>` 占位符；
//! - MCP 服务名、工具名、插件名、agent、skill、slash command → `mcp-server-N`、
//!   `tool-N`、`plugin-N` 等合成值；
//! - 会话级 hook 输出中的产品名 → `[session-hook]`。
//!
//! `fixtures_carry_no_recording_machine_metadata` 守住这些约束。
//! 这一层不启动进程，只验证「原生帧 → 统一事件」的映射与不变式。

use regia_protocol::event::{EventPayload, PermissionDecision, ToolStatus, TurnOutcome};
use regia_protocol::ids::{PermissionRequestId, TurnId};
use regia_providers::AdapterEvent;
use regia_providers::claude::translate::{CancelStatus, Output};
use regia_providers::claude::{Classified, Translator};
use serde_json::Value;
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> Vec<Value> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/claude")
        .join(name);
    load(&path)
}

fn load(path: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(path).unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("fixture line must be JSON"))
        .collect()
}

/// 回放一个 fixture 的全部帧（登记一个回合），返回统一事件与写回的控制帧。
fn replay(frames: Vec<Value>) -> (Vec<AdapterEvent>, Vec<Value>) {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).expect("turn slot is free");
    let mut events = Vec::new();
    let mut writes = Vec::new();
    for frame in frames {
        for output in translator.on_frame(frame) {
            match output {
                Output::Event(event) => events.push(*event),
                Output::Write(frame) => writes.push(frame),
            }
        }
    }
    (events, writes)
}

/// 回放直到出现权限请求，返回请求 id、工具名与事件。
fn replay_until_permission(name: &str) -> (Translator, PermissionRequestId, String, Vec<AdapterEvent>) {
    let mut translator = Translator::new();
    translator.begin_turn(TurnId::new()).expect("turn slot is free");
    let mut events = Vec::new();
    for frame in fixture(name) {
        for output in translator.on_frame(frame) {
            if let Output::Event(event) = output {
                if let EventPayload::PermissionRequest { request_id, tool, .. } = event.payload() {
                    let id = *request_id;
                    let tool = tool.clone();
                    events.push(*event);
                    return (translator, id, tool, events);
                }
                events.push(*event);
            }
        }
    }
    panic!("fixture {name} must contain a permission request");
}

fn text_of(events: &[AdapterEvent]) -> String {
    let mut text = String::new();
    for event in events {
        if let EventPayload::TextDelta { text: delta } = event.payload() {
            text.push_str(delta);
        }
    }
    text
}

fn turn_ends(events: &[AdapterEvent]) -> Vec<TurnOutcome> {
    events
        .iter()
        .filter_map(|event| match event.payload() {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect()
}

#[test]
fn every_fixture_frame_classifies_without_panic() {
    for name in FIXTURES {
        for frame in fixture(name) {
            // 分类必须对任意录制帧都给出结果（未识别 → Unmapped）。
            let _ = regia_providers::claude::wire::classify(&frame);
        }
    }
}

const FIXTURES: [&str; 5] = [
    "text_turn.jsonl",
    "multi_turn.jsonl",
    "permission_allow.jsonl",
    "permission_deny.jsonl",
    "interrupt.jsonl",
];

/// 回归（审查 #8）：fixtures 不得携带录制机器的个人信息。
///
/// 录制时保留 JSON 结构与字段类型，只把身份信息换成合成值。这个测试同时守住
/// 「结构未被清洗破坏」（`init` 帧仍可解析、仍带原有字段）与「没有真实标识泄漏」。
#[test]
fn fixtures_carry_no_recording_machine_metadata() {
    // 真实机器的痕迹：home/工作目录/socket 目录等绝对路径前缀，以及录制者本机的
    // MCP 服务、插件、agent、skill 名称。`source: "claudeai"` 是协议里的服务来源
    // 枚举值，不标识机器，因此不在禁止列表里。
    const FORBIDDEN: [&str; 6] = ["/home/", "/run/user/", "/media/", "/Users/", "cc-socks", "claude.ai"];

    let mut checked_init = 0;
    for name in FIXTURES {
        let text = std::fs::read_to_string(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/claude")
                .join(name),
        )
        .expect("fixture must be readable");
        for needle in FORBIDDEN {
            assert!(
                !text.contains(needle),
                "{name} must not contain {needle:?} (recording machine metadata)"
            );
        }

        for frame in fixture(name) {
            if frame.get("subtype") != Some(&Value::String("init".to_owned())) {
                continue;
            }
            checked_init += 1;
            // 结构与类型保持原样：仍是同一批字段。
            for key in ["cwd", "original_cwd", "session_id", "tools", "mcp_servers", "plugins"] {
                assert!(frame.get(key).is_some(), "{name}: init frame lost {key}");
            }
            assert_eq!(frame["cwd"], Value::String("<WORKDIR>".into()));
            assert_eq!(frame["original_cwd"], Value::String("<WORKDIR>".into()));
            assert_eq!(
                frame["messaging_socket_path"],
                Value::String("<SOCKET_DIR>/session.sock".into())
            );

            // 合成值：每一项都落在约定形状里，真实名称无法保留下来。
            for (index, server) in frame["mcp_servers"].as_array().expect("array").iter().enumerate() {
                assert_eq!(
                    server["name"],
                    Value::String(format!("mcp-server-{}", index + 1)),
                    "{name}: mcp server names must be synthetic"
                );
            }
            for (index, plugin) in frame["plugins"].as_array().expect("array").iter().enumerate() {
                assert_eq!(
                    plugin["name"],
                    Value::String(format!("plugin-{}", index + 1)),
                    "{name}: plugin names must be synthetic"
                );
                let path = plugin["path"].as_str().expect("path string");
                assert!(
                    path == "builtin" || path.starts_with("<PLUGIN_DIR>/"),
                    "{name}: plugin path must be a placeholder, got {path}"
                );
            }
            for tool in frame["tools"].as_array().expect("array") {
                let tool = tool.as_str().expect("tool string");
                if let Some(rest) = tool.strip_prefix("mcp__") {
                    let (server, tool_name) = rest.split_once("__").expect("mcp tool shape");
                    assert!(
                        server.starts_with("mcp-server-") && tool_name.starts_with("tool-"),
                        "{name}: mcp tool {tool} leaks a real name"
                    );
                }
            }
            for skill in frame["skills"].as_array().expect("array") {
                assert!(
                    skill.as_str().is_some_and(|s| s.starts_with("skill-")),
                    "{name}: skill names must be synthetic"
                );
            }
            for command in frame["slash_commands"].as_array().expect("array") {
                assert!(
                    command.as_str().is_some_and(|s| s.starts_with("command-")),
                    "{name}: slash commands must be synthetic"
                );
            }
        }
    }
    assert!(checked_init >= FIXTURES.len(), "every fixture must keep its init frame");

    // hook 输出也检查一遍：它们是最容易夹带环境信息的地方。
    for name in FIXTURES {
        for frame in fixture(name) {
            if frame.get("subtype") != Some(&Value::String("hook_response".to_owned())) {
                continue;
            }
            for key in ["output", "stdout", "stderr"] {
                let text = frame.get(key).and_then(Value::as_str).unwrap_or_default();
                for needle in FORBIDDEN {
                    assert!(!text.contains(needle), "{name}: hook {key} must not contain {needle:?}");
                }
            }
        }
    }
}

#[test]
fn text_turn_streams_deltas_then_completes() {
    let (events, _) = replay(fixture("text_turn.jsonl"));
    // 增量文本在 TurnEnd 之前到达，且拼起来就是完整回答。
    let end_index = events
        .iter()
        .position(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
        .expect("result frame must end the turn");
    let first_delta = events
        .iter()
        .position(|event| matches!(event.payload(), EventPayload::TextDelta { .. }))
        .expect("text deltas must be reported");
    assert!(first_delta < end_index, "deltas must precede TurnEnd");
    assert_eq!(text_of(&events), "pong");

    // 会话级原生 id 只上报一次，且在首帧之后。
    let assigned: Vec<_> = events
        .iter()
        .filter(|event| matches!(event.payload(), EventPayload::NativeSessionAssigned { .. }))
        .collect();
    assert_eq!(assigned.len(), 1, "native session id must be announced exactly once");
    assert_eq!(assigned[0].turn_id, None, "assignment is a session-level event");

    assert_eq!(turn_ends(&events), vec![TurnOutcome::Completed]);
    // 每个事件都带来源原生帧（spec「统一事件」）。
    assert!(
        events.iter().all(|event| event.native.is_some()),
        "every event needs a native source"
    );
}

#[test]
fn usage_is_reported_from_result_frame() {
    let (events, _) = replay(fixture("text_turn.jsonl"));
    let usage = events
        .iter()
        .find_map(|event| match event.payload() {
            EventPayload::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            } => Some((*input_tokens, *output_tokens, *cost_usd)),
            _ => None,
        })
        .expect("result frame carries usage");
    assert!(usage.0.is_some() && usage.1.is_some(), "token counts expected");
    assert!(usage.2.is_some(), "cost expected");
    // Usage 必须早于该回合的 TurnEnd。
    let usage_index = events
        .iter()
        .position(|event| matches!(event.payload(), EventPayload::Usage { .. }))
        .unwrap();
    let end_index = events
        .iter()
        .position(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
        .unwrap();
    assert!(usage_index < end_index);
}

#[test]
fn multi_turn_yields_one_turn_end_per_turn() {
    // 回放两个连续回合：每当翻译层空闲而新 init 到达时，就像驱动那样登记新回合。
    let mut translator = Translator::new();
    let mut events = Vec::new();
    let mut turns = Vec::new();
    for frame in fixture("multi_turn.jsonl") {
        let starts_turn = matches!(
            regia_providers::claude::wire::classify(&frame),
            Classified::SessionInit { .. }
        ) && translator.active_turn().is_none();
        if starts_turn {
            let id = TurnId::new();
            translator.begin_turn(id).expect("turn slot is free");
            turns.push(id);
        }
        for output in translator.on_frame(frame) {
            if let Output::Event(event) = output {
                events.push(*event);
            }
        }
    }
    assert_eq!(turns.len(), 2, "fixture must contain two turns");
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Completed, TurnOutcome::Completed]);
    // 每个回合恰好一个 TurnEnd，且都归属自己的回合。
    let mut counts = std::collections::BTreeMap::new();
    for event in &events {
        if matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            *counts
                .entry(event.turn_id.expect("TurnEnd must be attributed"))
                .or_insert(0usize) += 1;
        }
    }
    assert_eq!(counts.keys().copied().collect::<Vec<_>>(), turns);
    assert!(counts.values().all(|count| *count == 1));
    // 第二个回合的文本属于第二个回合，不会回流到第一个。
    let second_text: String = events
        .iter()
        .filter(|event| event.turn_id == Some(turns[1]))
        .filter_map(|event| match event.payload() {
            EventPayload::TextDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(!second_text.is_empty(), "second turn must stream its own text");
}

#[test]
fn permission_allow_maps_request_and_writes_allow() {
    let (mut translator, request_id, tool, events) = replay_until_permission("permission_allow.jsonl");
    assert_eq!(tool, "Write");
    let request = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::PermissionRequest { .. }))
        .expect("permission request event");
    assert_eq!(request.turn_id, Some(translator.active_turn().expect("turn is active")));
    match request.payload() {
        EventPayload::PermissionRequest { input, .. } => {
            assert!(input.get("file_path").is_some(), "tool input must stay structured");
        }
        other => panic!("expected PermissionRequest, got {other:?}"),
    }

    // 允许：写回控制帧，并上报决议。
    let mut write = None;
    let mut resolved = None;
    for output in translator
        .respond(request_id, PermissionDecision::Allow)
        .expect("first response is accepted")
    {
        match output {
            Output::Write(frame) => write = Some(frame),
            Output::Event(event) => resolved = Some(event),
        }
    }
    let write = write.expect("allow must be written back");
    assert_eq!(write["type"], "control_response");
    assert_eq!(write["response"]["response"]["behavior"], "allow");
    assert_eq!(
        write["response"]["request_id"],
        request.native.as_ref().expect("request keeps its native frame").raw["request_id"],
        "Claude Code request id must be echoed verbatim"
    );
    assert_eq!(write["response"]["response"]["updatedInput"]["content"], "hello");
    let resolved = resolved.expect("decision event");
    assert!(matches!(
        resolved.payload(),
        EventPayload::PermissionResolved {
            decision: PermissionDecision::Allow,
            ..
        }
    ));

    // 同一请求只能回应一次。
    assert!(translator.respond(request_id, PermissionDecision::Deny).is_err());
}

#[test]
fn permission_deny_writes_deny_without_updated_input() {
    let (mut translator, request_id, _, _) = replay_until_permission("permission_deny.jsonl");
    let write = translator
        .respond(request_id, PermissionDecision::Deny)
        .expect("deny is accepted")
        .into_iter()
        .find_map(|output| match output {
            Output::Write(frame) => Some(frame),
            Output::Event(_) => None,
        })
        .expect("deny must be written back");
    assert_eq!(write["response"]["response"]["behavior"], "deny");
    assert!(write["response"]["response"].get("updatedInput").is_none());
}

#[test]
fn allow_for_session_keeps_permission_suggestions() {
    let (mut translator, request_id, _, _) = replay_until_permission("permission_allow.jsonl");
    let write = translator
        .respond(request_id, PermissionDecision::AllowForSession)
        .expect("allow-for-session is accepted")
        .into_iter()
        .find_map(|output| match output {
            Output::Write(frame) => Some(frame),
            Output::Event(_) => None,
        })
        .expect("must be written back");
    let permissions = write["response"]["response"]["updatedPermissions"]
        .as_array()
        .expect("updatedPermissions must be forwarded");
    assert!(
        !permissions.is_empty(),
        "session-wide allow must not degrade to a single allow"
    );
}

#[test]
fn interrupt_fixture_ends_turn_as_cancelled() {
    let frames = fixture("interrupt.jsonl");
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let mut events = Vec::new();
    let mut writes = Vec::new();
    let mut interrupt_sent = false;
    for frame in frames {
        for output in translator.on_frame(frame) {
            match output {
                Output::Event(event) => events.push(*event),
                Output::Write(frame) => writes.push(frame),
            }
        }
        if !interrupt_sent && text_of(&events).len() >= 10 {
            // 真实时序：回合进行中发出中断。
            let start = translator.begin_cancel(Some(turn)).expect("cancel accepted");
            assert_eq!(start.turn_id, turn);
            if let Some(frame) = start.frame {
                // 真实 CLI 会先回执我们的 interrupt（按 request id），随后以中断收尾。
                // 终态要求「回执已确认 + result 以中断收尾」，因此这里必须模拟回执。
                let request_id = frame["request_id"].clone();
                writes.push(frame);
                let _ = translator.on_frame(serde_json::json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "success",
                        "request_id": request_id,
                        "response": {"still_queued": []}
                    }
                }));
            }
            interrupt_sent = true;
        }
    }
    assert!(interrupt_sent, "fixture must stream enough text before the interrupt");
    assert_eq!(writes[0]["request"]["subtype"], "interrupt");
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Cancelled]);
    // 不变量：该回合的 result 提交 Cancelled 之后，cancel_status 才报告 Cancelled。
    assert_eq!(
        translator.cancel_status(turn),
        CancelStatus::Cancelled,
        "a confirmed cancel must report Cancelled, not Pending"
    );
    // 中断后的结果帧不再产生第二个 TurnEnd。
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
            .count(),
        1
    );
}

#[test]
fn tool_call_and_tool_result_become_call_then_update() {
    let (events, _) = replay(fixture("permission_allow.jsonl"));
    let call = events
        .iter()
        .find_map(|event| match event.payload() {
            EventPayload::ToolCall { call_id, tool, input } => Some((call_id.clone(), tool.clone(), input.clone())),
            _ => None,
        })
        .expect("assistant tool_use becomes ToolCall");
    assert_eq!(call.1, "Write");
    assert!(call.2.is_object(), "tool input stays a JSON object");

    let update = events
        .iter()
        .find_map(|event| match event.payload() {
            EventPayload::ToolUpdate {
                call_id,
                status,
                output,
            } => Some((call_id.clone(), *status, output.clone())),
            _ => None,
        })
        .expect("tool_result becomes ToolUpdate");
    assert_eq!(update.0, call.0, "ToolUpdate must reference the same call id");
    assert_eq!(update.1, ToolStatus::Completed);
    assert!(update.2.is_some_and(|output| output.contains("regia-allow.txt")));
}

/// 回归（本轮 #5）：确认成功的原生工具结果生成 `FileChange`，来源原生帧随事件保留。
#[test]
fn confirmed_write_generates_file_change_with_native_source() {
    use regia_protocol::event::FileChangeKind;

    let frames = fixture("permission_allow.jsonl");
    let (events, _) = replay(frames.clone());
    let change = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::FileChange { .. }))
        .expect("confirmed create must produce FileChange");
    match change.payload() {
        EventPayload::FileChange { path, kind } => {
            assert_eq!(path, "<WORKDIR>/regia-allow.txt");
            assert_eq!(*kind, FileChangeKind::Add);
        }
        other => panic!("expected FileChange, got {other:?}"),
    }
    // 来源必须是产生该结果的整帧（含 `tool_use_result`），不是拼接过的摘要。
    let native = change.native.as_ref().expect("FileChange keeps its native frame");
    assert_eq!(native.raw["type"], "user");
    assert_eq!(native.raw["tool_use_result"]["filePath"], "<WORKDIR>/regia-allow.txt");

    // 被拒绝的写入不生成 FileChange。
    let (denied, _) = replay(fixture("permission_deny.jsonl"));
    assert!(
        denied
            .iter()
            .all(|event| !matches!(event.payload(), EventPayload::FileChange { .. })),
        "a denied write must not report FileChange"
    );
}

/// 回归（本轮 #4）：骨架帧带未知嵌套内容时整帧保留，原始 JSON 完整出现在 NativeEvent。
#[test]
fn skeleton_frames_with_unknown_nested_content_keep_raw_json() {
    let mut translator = Translator::new();
    translator.begin_turn(TurnId::new()).unwrap();
    for frame in [
        serde_json::json!({
            "type": "stream_event",
            "event": {
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "future_block", "payload": {"nested": [1, 2, 3]}}
            }
        }),
        serde_json::json!({
            "type": "stream_event",
            "event": {
                "type": "message_start",
                "message": {"id": "msg_1", "content": []}
            }
        }),
        serde_json::json!({
            "type": "stream_event",
            "event": {"type": "message_delta"}
        }),
    ] {
        let events = only_events(translator.on_frame(frame.clone()));
        let native = events
            .iter()
            .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
            .unwrap_or_else(|| panic!("frame with unknown content must be preserved: {frame}"));
        make_native_assertion(native, &frame);
    }

    // 已知形状的骨架仍然被安全丢弃（不产生噪音事件）。
    for frame in [
        serde_json::json!({
            "type": "stream_event",
            "event": {"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}
        }),
        serde_json::json!({"type": "stream_event", "event": {"type": "message_stop"}}),
        serde_json::json!({"type": "stream_event", "event": {"type": "content_block_stop", "index": 0}}),
    ] {
        assert!(
            only_events(translator.on_frame(frame.clone())).is_empty(),
            "known skeleton must be consumed: {frame}"
        );
    }
}

/// 回归（本轮 #3）：invalid-mode / 畸形 rules 的会话级建议一律拒绝，且不消耗审批。
#[test]
fn invalid_permission_suggestions_are_rejected_without_consuming_the_request() {
    use regia_providers::ProviderError;

    for suggestions in [
        // 未知 mode 枚举。
        vec![serde_json::json!({
            "type": "setMode", "mode": "totallyNewMode", "destination": "session"
        })],
        // mode 缺失。
        vec![serde_json::json!({"type": "setMode", "destination": "session"})],
        // 空 rules。
        vec![serde_json::json!({
            "type": "addRules", "behavior": "allow", "destination": "session", "rules": []
        })],
        // rules 不是数组。
        vec![serde_json::json!({
            "type": "addRules", "behavior": "allow", "destination": "session", "rules": "toolName"
        })],
        // 规则缺 toolName。
        vec![serde_json::json!({
            "type": "addRules", "behavior": "allow", "destination": "session",
            "rules": [{"ruleContent": "Bash(git:*)"}]
        })],
        // 规则 ruleContent 类型错误。
        vec![serde_json::json!({
            "type": "addRules", "behavior": "allow", "destination": "session",
            "rules": [{"toolName": "Bash", "ruleContent": {"not": "a string"}}]
        })],
        // behavior 不是 allow/deny。
        vec![serde_json::json!({
            "type": "addRules", "behavior": "maybe", "destination": "session",
            "rules": [{"toolName": "Bash"}]
        })],
        // 未知建议类型。
        vec![serde_json::json!({"type": "futureSuggestion", "destination": "session"})],
    ] {
        let mut translator = Translator::new();
        translator.begin_turn(TurnId::new()).unwrap();
        let request_id = only_events(translator.on_frame(super_ask(suggestions.clone())))
            .into_iter()
            .find_map(|event| match event.payload() {
                EventPayload::PermissionRequest { request_id, .. } => Some(*request_id),
                _ => None,
            })
            .expect("permission request");
        assert!(
            matches!(
                translator.respond(request_id, PermissionDecision::AllowForSession),
                Err(ProviderError::UnsupportedWithReason { .. })
            ),
            "suggestions must be rejected: {suggestions:?}"
        );
        // 不被消耗：仍可用 Allow 回应，且没有写回 updatedPermissions。
        let writes: Vec<_> = translator
            .respond(request_id, PermissionDecision::Allow)
            .expect("allow still works")
            .into_iter()
            .filter_map(|output| match output {
                Output::Write(frame) => Some(frame),
                Output::Event(_) => None,
            })
            .collect();
        assert_eq!(writes.len(), 1);
        assert!(writes[0]["response"]["response"].get("updatedPermissions").is_none());
    }
}

/// 回归（本轮 #1）：interrupt 已发出、回执前到达 `result/success` → 终态仍是 Completed，
/// `cancel_status` 报告 Finished（而不是 Cancelled/Crashed），下一回合不被提前开放。
#[test]
fn natural_completion_before_ack_keeps_completed_outcome() {
    let mut translator = Translator::new();
    let first = TurnId::new();
    translator.begin_turn(first).unwrap();
    let start = translator.begin_cancel(Some(first)).expect("cancel accepted");
    let request_id = start.frame.expect("interrupt frame")["request_id"].clone();

    // 回执还没到，自然成功结果先到。
    let events = only_events(translator.on_frame(serde_json::json!({
        "type": "result", "subtype": "success",
        "usage": {"input_tokens": 1, "output_tokens": 1}
    })));
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Completed]);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload(), EventPayload::Error { .. })),
        "a natural success must not be turned into an error"
    );
    assert_eq!(
        translator.cancel_status(first),
        CancelStatus::Finished(TurnOutcome::Completed)
    );

    // 迟到的回执只记录事实，不改变已提交的终态。
    translator.on_frame(serde_json::json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": request_id, "response": {}}
    }));
    assert_eq!(
        translator.cancel_status(first),
        CancelStatus::Finished(TurnOutcome::Completed)
    );

    // 普通错误结果同样保留 Failed。
    let second = TurnId::new();
    translator.begin_turn(second).unwrap();
    translator.begin_cancel(Some(second)).unwrap();
    let events = only_events(translator.on_frame(serde_json::json!({
        "type": "result", "subtype": "error_max_turns", "is_error": true
    })));
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Failed]);
    assert_eq!(
        translator.cancel_status(second),
        CancelStatus::Finished(TurnOutcome::Failed)
    );
}

/// 回归（本轮 #1）：回执按 control request id 归属——别人的回执（包含我们自己 playback
/// 的 interrupt 帧回显）不得把中断误认为已确认。
#[test]
fn acknowledgement_is_scoped_to_the_interrupt_request_id() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let first_interrupt = translator.begin_cancel(Some(turn)).expect("cancel accepted");
    let first_request_id = first_interrupt.frame.expect("interrupt frame")["request_id"]
        .as_str()
        .expect("request id is a string")
        .to_owned();

    for foreign in ["ask-1", "regia-interrupt-someone-else"] {
        translator.on_frame(serde_json::json!({
            "type": "control_response",
            "response": {"subtype": "success", "request_id": foreign, "response": {}}
        }));
        assert_eq!(
            translator.cancel_status(turn),
            CancelStatus::Pending,
            "a foreign request id ({foreign}) must not acknowledge our interrupt"
        );
    }

    // 到达的是普通中断结果（error_during_execution），但回执从未确认 → 不得算作取消。
    let events = only_events(translator.on_frame(serde_json::json!({
        "type": "result",
        "subtype": "error_during_execution",
        "is_error": true
    })));
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Failed]);
    assert_eq!(
        translator.cancel_status(turn),
        CancelStatus::Finished(TurnOutcome::Failed)
    );
    // 回执未到：槽位停在 Unwinding，下一回合不得开始；补上迟到的回执才释放。
    assert!(translator.awaiting_receipt());
    assert!(matches!(
        translator.begin_turn(TurnId::new()),
        Err(regia_providers::ProviderError::TurnInProgress { .. })
    ));

    // 迟到的、我们自己的回执只释放槽位，不把已提交的 Failed 改写成 Cancelled。
    translator.on_frame(serde_json::json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": first_request_id, "response": {}}
    }));
    assert!(!translator.awaiting_receipt(), "a late receipt releases the slot");
    assert_eq!(
        translator.cancel_status(turn),
        CancelStatus::Finished(TurnOutcome::Failed)
    );

    // 对应 id 的回执才有效：新回合里先确认再收尾 → Cancelled。
    // 这里必须用真机中断帧的形状（`terminal_reason` 为 abort 值），
    // 光是 `error_during_execution` 不足以证明中断。
    let second = TurnId::new();
    translator.begin_turn(second).unwrap();
    let start = translator.begin_cancel(Some(second)).unwrap();
    let own = start.frame.expect("interrupt frame")["request_id"]
        .as_str()
        .expect("request id is a string")
        .to_owned();
    translator.on_frame(serde_json::json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": own, "response": {}}
    }));
    let events = only_events(translator.on_frame(serde_json::json!({
        "type": "result",
        "subtype": "error_during_execution",
        "is_error": true,
        "terminal_reason": "aborted_streaming"
    })));
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Cancelled]);
    assert_eq!(translator.cancel_status(second), CancelStatus::Cancelled);
}

#[test]
fn unknown_frames_are_preserved_as_native_events() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let events = translator.on_frame(serde_json::json!({
        "type": "future_event",
        "payload": {"x": 1}
    }));
    let events = only_events(events);
    let event = events.first().expect("unknown frame must be preserved");
    match event.payload() {
        EventPayload::NativeEvent { provider, raw } => {
            assert_eq!(provider, "claude-code");
            assert_eq!(raw["type"], "future_event");
        }
        other => panic!("expected NativeEvent, got {other:?}"),
    }
    let native = event.native.as_ref().expect("NativeEvent carries its own raw frame");
    assert_eq!(native.raw["type"], "future_event");
    assert!(matches!(event.payload(), EventPayload::NativeEvent { raw, .. } if raw == &native.raw));
}

#[test]
fn crash_during_turn_produces_error_and_failed_turn_end() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let events: Vec<_> = translator
        .on_eof(Some(1))
        .into_iter()
        .filter_map(|output| match output {
            Output::Event(event) => Some(*event),
            Output::Write(_) => None,
        })
        .collect();
    assert!(matches!(events[0].payload(), EventPayload::Error { code, .. } if code == "agent_crashed"));
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Failed]);
    assert_eq!(events[1].turn_id, Some(turn));
    // 崩溃后再次 on_eof 不再补发终点。
    assert!(translator.on_eof(Some(1)).is_empty());
}

#[test]
fn second_turn_may_start_after_completion() {
    let mut translator = Translator::new();
    let first = TurnId::new();
    translator.begin_turn(first).unwrap();
    for output in translator.on_frame(serde_json::json!({
        "type": "result", "subtype": "success", "usage": {"input_tokens": 1, "output_tokens": 1}
    })) {
        let Output::Event(event) = output else { continue };
        if matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            assert_eq!(event.turn_id, Some(first));
        }
    }
    let second = TurnId::new();
    translator.begin_turn(second).expect("previous turn finished");
    // 同回合重复登记被拒绝。
    assert!(translator.begin_turn(TurnId::new()).is_err());
}

#[test]
fn cancel_targeting_another_turn_is_rejected() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let other = TurnId::new();
    assert!(translator.begin_cancel(Some(other)).is_err());
    // 没有进行中的回合时也无处取消。
    let mut idle = Translator::new();
    assert!(idle.begin_cancel(None).is_err());
}

/// 回归（审查 #3）：CLI 回执了 interrupt 但进程先退出 → 终态是 Failed 而非 Cancelled，
/// `cancel_status` 报告 Crashed，`cancel_turn` 因此不会返回 Ok。
#[test]
fn cancel_acknowledged_then_crash_is_not_cancelled() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let start = translator.begin_cancel(Some(turn)).expect("cancel accepted");
    assert_eq!(start.turn_id, turn);
    assert_eq!(translator.cancel_status(turn), CancelStatus::Pending);

    // control_response 只是回执，不改变终态。
    let request_id = start.frame.expect("interrupt frame")["request_id"].clone();
    translator.on_frame(serde_json::json!({
        "type": "control_response",
        "response": {"subtype": "success", "request_id": request_id, "response": {}}
    }));
    assert_eq!(
        translator.cancel_status(turn),
        CancelStatus::Pending,
        "acknowledgement is not confirmation"
    );

    // 进程在 result 之前退出：告警 + 唯一 Failed 终点。
    let mut events = Vec::new();
    for output in translator.on_eof(Some(1)) {
        if let Output::Event(event) = output {
            events.push(*event);
        }
    }
    assert!(matches!(events[0].payload(), EventPayload::Error { code, .. } if code == "agent_crashed"));
    assert_eq!(turn_ends(&events), vec![TurnOutcome::Failed]);
    assert_eq!(translator.cancel_status(turn), CancelStatus::Crashed);
}

/// 回归（审查 #4）：审批没有可应用的会话级 suggestion 时，AllowForSession 必须返回
/// 结构化 Unsupported 且请求保持待决，仍可改用 Allow 回应。
#[test]
fn allow_for_session_without_session_suggestions_is_rejected_and_stays_pending() {
    use regia_providers::ProviderError;

    let mut translator = Translator::new();
    translator.begin_turn(TurnId::new()).unwrap();
    // 原生 permission_suggestions 指向 user 作用域：不能当作会话级授权。
    let ask = super_ask(vec![serde_json::json!({
        "type": "setMode", "mode": "acceptEdits", "destination": "user"
    })]);
    let request_id = {
        let outputs = translator.on_frame(ask);
        outputs
            .into_iter()
            .find_map(|output| match output {
                Output::Event(event) => match event.payload() {
                    EventPayload::PermissionRequest { request_id, .. } => Some(*request_id),
                    _ => None,
                },
                _ => None,
            })
            .expect("permission request")
    };

    match translator.respond(request_id, PermissionDecision::AllowForSession) {
        Err(ProviderError::UnsupportedWithReason {
            capability: regia_providers::Capability::PermissionRequests,
            reason,
        }) => assert!(!reason.is_empty()),
        other => panic!("expected UnsupportedWithReason, got {other:?}"),
    }

    // 请求未被消费：仍可用 Allow 正常回应。
    let outputs = translator
        .respond(request_id, PermissionDecision::Allow)
        .expect("allow still works");
    assert!(outputs.iter().any(|output| matches!(output, Output::Write(_))));
}

/// 回归（审查 #4）：空 suggestion 列表同样不能支持 AllowForSession。
#[test]
fn allow_for_session_with_empty_suggestions_is_rejected() {
    use regia_providers::ProviderError;
    let mut translator = Translator::new();
    translator.begin_turn(TurnId::new()).unwrap();
    let request_id = {
        let outputs = translator.on_frame(super_ask(Vec::new()));
        outputs.into_iter().find_map(|output| match output {
            Output::Event(event) => match event.payload() {
                EventPayload::PermissionRequest { request_id, .. } => Some(*request_id),
                _ => None,
            },
            _ => None,
        })
    }
    .expect("permission request");
    assert!(matches!(
        translator.respond(request_id, PermissionDecision::AllowForSession),
        Err(ProviderError::UnsupportedWithReason { .. })
    ));
}

/// 回归（审查 #6）：未知 `content_block_delta` 子类型的原始 JSON 完整保留。
#[test]
fn unknown_delta_subtype_keeps_raw_json() {
    let mut translator = Translator::new();
    translator.begin_turn(TurnId::new()).unwrap();
    let frame = serde_json::json!({
        "type": "stream_event",
        "event": {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "citation_delta", "citation": {"url": "https://example.test/x"}}
        }
    });
    let events = only_events(translator.on_frame(frame.clone()));
    let native = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("unknown delta must not be silently dropped");
    make_native_assertion(native, &frame);
}

/// 回归（审查 #6）：含未知内容块的 assistant 帧既上报可映射部分，又完整保留原始 JSON。
#[test]
fn assistant_with_unknown_block_keeps_raw_json() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let frame = serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "msg_unknown",
            "role": "assistant",
            "content": [
                {"type": "text", "text": "partial answer"},
                {"type": "future_block", "payload": {"nested": [1, 2, 3]}}
            ]
        }
    });
    let events = only_events(translator.on_frame(frame.clone()));
    // 原始帧完整保留。
    let native = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("unknown block must be preserved as NativeEvent");
    make_native_assertion(native, &frame);
    // 可映射的文本仍然上报。
    assert!(events.iter().any(|event| matches!(
        event.payload(),
        EventPayload::TextDelta { text } if text == "partial answer"
    )));
}

/// 回归（审查 #6）：未知 stream_event 类型（非白名单骨架）必须保留。
#[test]
fn unknown_stream_event_kind_keeps_raw_json() {
    let mut translator = Translator::new();
    translator.begin_turn(TurnId::new()).unwrap();
    let frame = serde_json::json!({
        "type": "stream_event",
        "event": {"type": "future_stream_thing", "value": 7}
    });
    let events = only_events(translator.on_frame(frame.clone()));
    let native = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("unknown stream event must be preserved");
    make_native_assertion(native, &frame);
}

// ---------------------------------------------------------------------------
// 回归（第四轮审查 #1–#4）
// ---------------------------------------------------------------------------

/// 审查 #1：CLI 撤回审批（`control_cancel_request`）后，同一请求的 `respond` 必须失败。
///
/// 真机流程：中断一个正在等待审批的回合 → CLI 先发 `control_cancel_request`（原生
/// request_id），随后才发 `result`。撤回与 `result` 之间提交 `Allow` 曾会得到 `Ok` 并
/// 发出 `PermissionResolved{Allow}`，而 CLI 已撤回、文件根本不会写。
///
/// 负向对照：把 `apply_withdrawal` 换成空实现（不使请求失效），`respond` 会返回 `Ok`，
/// 本测试失败。
#[test]
fn withdrawn_approval_cannot_be_allowed_afterwards() {
    use regia_providers::ProviderError;

    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).expect("turn slot is free");
    let ask = super_ask(Vec::new());
    let native_id = ask["request_id"].as_str().expect("native ask id").to_owned();
    let request_id = request_id_of(translator.on_frame(ask));

    // CLI 撤回同一 request_id。
    let events = only_events(translator.on_frame(serde_json::json!({
        "type": "control_cancel_request",
        "request_id": native_id,
    })));
    let resolved = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::PermissionResolved { .. }))
        .expect("withdrawal must be reported as a terminal permission event");
    assert_eq!(resolved.turn_id, Some(turn));
    match resolved.payload() {
        // 协议没有「撤回/过期」枚举：`Deny` 是唯一不冒充用户批准的现有表示。
        EventPayload::PermissionResolved {
            request_id: id,
            decision,
        } => {
            assert_eq!(*id, request_id);
            assert_eq!(*decision, PermissionDecision::Deny);
        }
        other => panic!("expected PermissionResolved, got {other:?}"),
    }
    let native = resolved.native.as_ref().expect("withdrawal keeps its native frame");
    assert_eq!(native.raw["type"], "control_cancel_request");
    assert_eq!(native.raw["request_id"], native_id);

    // 之后的 Allow 必须失败，且绝不发出 PermissionResolved{Allow}、绝不回写。
    match translator.respond(request_id, PermissionDecision::Allow) {
        Err(ProviderError::AlreadyDecided { request_id: id }) => assert_eq!(id, request_id),
        other => panic!("a withdrawn ask must not be answerable, got {other:?}"),
    }
    // 重复撤回（或撤回陌生 id）不得产生第二个事件。
    assert!(
        only_events(translator.on_frame(serde_json::json!({
            "type": "control_cancel_request",
            "request_id": native_id,
        })))
        .is_empty(),
        "a repeated withdrawal must not produce a second decision"
    );
}

/// 审查 #2：A 的迟到 hook 输出必须仍归 A，不能归给随后开始的 B。
///
/// 脚本顺序：`hook_started(A)` → A 的 `result` → B 开始 → `hook_response(同 hook_id)`。
///
/// 负向对照：把 `frame_owner` 改回「当前回合优先」（`active_turn().or(last_finished)`），
/// 迟到的 `hook_response` 会落到 B 上，本测试失败。
#[test]
fn late_hook_output_stays_with_the_turn_that_started_it() {
    let mut translator = Translator::new();
    let a = TurnId::new();
    translator.begin_turn(a).expect("turn A");
    let hook_id = "hook-late-1";

    let started = only_events(translator.on_frame(serde_json::json!({
        "type": "system",
        "subtype": "hook_started",
        "hook_id": hook_id,
        "hook_name": "Stop",
        "hook_event": "Stop",
    })));
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].turn_id, Some(a), "hook_started belongs to the running turn");

    // A 结束。
    let ended = only_events(translator.on_frame(serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false
    })));
    assert!(
        ended
            .iter()
            .any(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
    );

    // B 开始。
    let b = TurnId::new();
    translator.begin_turn(b).expect("turn B");

    // 同一 hook_id 的输出迟到：仍属 A。
    let late = only_events(translator.on_frame(serde_json::json!({
        "type": "system",
        "subtype": "hook_response",
        "hook_id": hook_id,
        "hook_name": "Stop",
        "hook_event": "Stop",
        "output": "late",
        "stdout": "",
        "stderr": "",
        "exit_code": 0,
        "outcome": "success",
    })));
    let frame = late
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("hook_response must be preserved");
    assert_eq!(
        frame.turn_id,
        Some(a),
        "a late frame carrying a known hook_id belongs to the turn that started it, not to B"
    );

    // 归属不明的 hook 帧（从未登记的 hook_id，回合里也没有活动回合之外的信息）：
    // 迟到且无法归属 → 会话级，绝不冒充 B。
    let mut idle = Translator::new();
    let first = TurnId::new();
    idle.begin_turn(first).expect("turn");
    only_events(idle.on_frame(serde_json::json!({
        "type": "result", "subtype": "success", "is_error": false
    })));
    let orphan = only_events(idle.on_frame(serde_json::json!({
        "type": "system",
        "subtype": "hook_response",
        "hook_id": "hook-never-started",
        "hook_name": "Stop",
        "hook_event": "Stop",
        "output": "orphan",
        "stdout": "",
        "stderr": "",
        "exit_code": 0,
        "outcome": "success",
    })));
    let orphan = orphan
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("orphan hook frame preserved");
    assert_eq!(
        orphan.turn_id, None,
        "an unattributable late hook frame must be session-level, never a turn's output"
    );
}

/// 审查 #3：白名单白名单不得吞掉真实信息，`message_start` 的逐消息 `ttft_ms` 必须保留。
///
/// 用真实录制的 `permission_allow.jsonl` 回放：两个 `message_start` 的 `ttft_ms`
/// （966 / 804）都必须出现在 NativeEvent 的原始 JSON 里。
///
/// 负向对照：把 `message_start` 重新放进白名单（返回 `Consumed`），这两个值消失，测试失败。
#[test]
fn real_message_start_metadata_is_never_dropped() {
    let (events, _) = replay(fixture("permission_allow.jsonl"));
    let natives: Vec<&Value> = events
        .iter()
        .filter_map(|event| event.native.as_ref().map(|native| &native.raw))
        .collect();
    for expected in [966u64, 804u64] {
        assert!(
            natives.iter().any(|raw| raw["ttft_ms"].as_u64() == Some(expected)),
            "per-message ttft_ms {expected} must survive as a NativeEvent; saw {:?}",
            natives
                .iter()
                .filter(|raw| raw["event"]["type"] == "message_start")
                .collect::<Vec<_>>()
        );
    }
    // `message_delta` 的逐消息用量同样不被吞掉（结果帧之外唯一来源）。
    assert!(
        natives.iter().any(|raw| raw["event"]["type"] == "message_delta"),
        "message_delta carries per-message usage and must be preserved"
    );
}

/// 审查 #3：`Value` 兜底字段不能藏未知对象（`delta.stop_details` 里的新形状必须保留）。
///
/// 负向对照：把 `stop_details` 之类字段改回 `Option<Value>`，解析依旧成功，
/// 帧会被当作 `Consumed` 丢弃，本测试失败。
#[test]
fn skeleton_whitelist_never_hides_unknown_nested_objects() {
    let mut translator = Translator::new();
    translator.begin_turn(TurnId::new()).unwrap();

    for frame in [
        // `message_delta` 永远不在白名单里：`stop_details` 可能藏着新对象。
        serde_json::json!({
            "type": "stream_event",
            "session_id": "s-1",
            "event": {
                "type": "message_delta",
                "delta": {"stop_reason": "end_turn", "stop_details": {"unknown_object": {"a": [1]}}},
                "usage": {"input_tokens": 1, "output_tokens": 2}
            }
        }),
        // `content_block_start` 的 `input` 必须是空对象；藏了东西就不是已知形状。
        serde_json::json!({
            "type": "stream_event",
            "session_id": "s-1",
            "event": {
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "tool_use", "id": "t-1", "name": "Write", "input": {"hidden": 1}}
            }
        }),
        // 外层包装里的未知键（例如 `message_start` 的 `ttft_ms`）让整帧不匹配白名单。
        serde_json::json!({
            "type": "stream_event",
            "session_id": "s-1",
            "ttft_ms": 123,
            "event": {"type": "content_block_stop", "index": 0}
        }),
        // `abandoned_blocks` 在 `message_stop` 外侧，同样不是「没有信息」的形状。
        serde_json::json!({
            "type": "stream_event",
            "session_id": "s-1",
            "event": {"type": "message_stop"},
            "abandoned_blocks": {"api_message_id": "msg-1", "from_block_index": 2}
        }),
    ] {
        let events = only_events(translator.on_frame(frame.clone()));
        let native = events
            .iter()
            .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
            .unwrap_or_else(|| panic!("unknown nested object must be preserved: {frame}"));
        make_native_assertion(native, &frame);
    }
}

/// 审查 #4：只有「命中本回合已登记工具调用」的成功结果才生成 `FileChange`。
///
/// 负向对照：去掉 `registered` 校验，孤立的 `tool_result`（没有对应 `tool_use`）会凭空
/// 报告一次文件变更，本测试失败。
#[test]
fn file_change_requires_a_registered_tool_call() {
    use regia_protocol::event::FileChangeKind;

    // 1) 只有结果帧、没有对应 tool_use → 不生成 FileChange。
    let mut orphan = Translator::new();
    orphan.begin_turn(TurnId::new()).unwrap();
    let orphan_events = only_events(orphan.on_frame(serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu-never-called",
                         "content": "File created successfully at: /tmp/x.txt"}]
        },
        "tool_use_result": {"type": "create", "filePath": "/tmp/x.txt"}
    })));
    assert!(
        orphan_events
            .iter()
            .all(|event| !matches!(event.payload(), EventPayload::FileChange { .. })),
        "a result without a matching tool_use must not report a FileChange"
    );
    // 但工具更新本身仍然上报（信息不丢）。
    assert!(orphan_events.iter().any(|event| matches!(
        event.payload(),
        EventPayload::ToolUpdate {
            status: ToolStatus::Completed,
            ..
        }
    )));

    // 2) 先登记 tool_use，再给成功结果 → 生成 FileChange。
    let mut matched = Translator::new();
    matched.begin_turn(TurnId::new()).unwrap();
    only_events(matched.on_frame(serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "msg-1",
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "toolu-call", "name": "Write", "input": {"file_path": "/tmp/y.txt"}}]
        }
    })));
    let events = only_events(matched.on_frame(serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu-call",
                         "content": "File created successfully at: /tmp/y.txt"}]
        },
        "tool_use_result": {"type": "create", "filePath": "/tmp/y.txt"}
    })));
    let change = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::FileChange { .. }))
        .expect("a confirmed result for a registered call must report FileChange");
    assert!(matches!(
        change.payload(),
        EventPayload::FileChange {
            kind: FileChangeKind::Add,
            ..
        }
    ));
}

fn super_ask(suggestions: Vec<serde_json::Value>) -> serde_json::Value {
    serde_json::json!({
        "type": "control_request",
        "request_id": "ask-1",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "Write",
            "input": {"file_path": "/tmp/x.txt", "content": "hi"},
            "permission_suggestions": suggestions,
        }
    })
}

// ---------------------------------------------------------------------------
// 回归（第五轮审查 #1–#3）
// ---------------------------------------------------------------------------

/// 审查 #1：只含 `thinking` 块的 `assistant` 快照不得整帧消失。
///
/// 真实录制 `permission_allow.jsonl:14` 就是这种帧：`content` 只有一个 thinking 块，
/// 但帧上带 `thinking_duration_ms` / `thinking_display` / `signature` / 逐消息 `usage`，
/// 统一事件一个都不承载这些信息。旧实现在这里返回 `Consumed`，整帧连同
/// `thinking_duration_ms` 一起丢掉。
///
/// 负向对照：把 `classify_assistant` 的 `blocks.is_empty()` 分支改回
/// `return Classified::Consumed`，本测试失败。
#[test]
fn thinking_only_assistant_snapshot_keeps_whole_frame() {
    // 1) 真实录制回放：该帧原样出现在 NativeEvent 里，且带回合归属。
    let frames = fixture("permission_allow.jsonl");
    let thinking_frame = frames
        .iter()
        .find(|frame| {
            frame["type"] == "assistant"
                && frame["message"]["content"]
                    .as_array()
                    .is_some_and(|blocks| !blocks.is_empty() && blocks.iter().all(|b| b["type"] == "thinking"))
        })
        .expect("permission_allow.jsonl must contain the thinking-only snapshot")
        .clone();
    assert_eq!(
        thinking_frame["thinking_duration_ms"], 1,
        "the recorded frame must carry thinking_duration_ms"
    );

    let (events, _) = replay(frames);
    let preserved = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { raw, .. } if raw == &thinking_frame))
        .expect("the thinking-only assistant snapshot must be preserved as a NativeEvent");
    assert!(
        preserved.turn_id.is_some(),
        "a frame from inside a turn must keep its turn attribution"
    );

    // 2) 合成帧：同样必须保留整个帧（含 signature 与逐消息 usage）。
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).expect("turn slot is free");
    let frame = serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "msg_thinking_only",
            "role": "assistant",
            "content": [{"type": "thinking", "thinking": "", "signature": "sig-abc"}],
            "usage": {"input_tokens": 3, "output_tokens": 4}
        },
        "thinking_duration_ms": 42,
    });
    let events = only_events(translator.on_frame(frame.clone()));
    assert_eq!(events.len(), 1, "no unified content exists, so the frame is kept as-is");
    make_native_assertion(&events[0], &frame);
    assert_eq!(events[0].turn_id, Some(turn));
}

/// 审查 #1 顺带：#5 的「重复文本快照」分支同样不得整帧消失。
///
/// 文本已经由增量表达过时，快照不再重复上报 `TextDelta`，但快照本身仍带 `usage` /
/// `stop_reason` / `thinking_duration_ms` 等未承载信息，必须整帧保留。
///
/// 负向对照：把 `on_assistant` 末尾的 `outputs.is_empty()` 分支删掉，本测试失败。
#[test]
fn duplicate_text_assistant_snapshot_keeps_whole_frame() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).expect("turn slot is free");

    // 先让增量把该 message id 的文本表达出来。
    let delta = serde_json::json!({
        "type": "stream_event",
        "event": {
            "type": "content_block_delta",
            "index": 0,
            "delta": {"type": "text_delta", "text": "pong"}
        },
        "api_message_id": "msg_dup",
    });
    let deltas = only_events(translator.on_frame(delta));
    assert!(
        deltas
            .iter()
            .any(|event| matches!(event.payload(), EventPayload::TextDelta { text } if text == "pong"))
    );

    let snapshot = serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "msg_dup",
            "role": "assistant",
            "content": [{"type": "text", "text": "pong"}],
            "usage": {"input_tokens": 5, "output_tokens": 6}
        },
        "thinking_duration_ms": 7,
    });
    let events = only_events(translator.on_frame(snapshot.clone()));
    assert!(
        events
            .iter()
            .all(|event| !matches!(event.payload(), EventPayload::TextDelta { .. })),
        "already-streamed text must not be reported twice"
    );
    let native = events
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("a snapshot with no unified content must be preserved wholesale");
    make_native_assertion(native, &snapshot);
    assert_eq!(native.turn_id, Some(turn));
}

/// 审查 #2：未登记的 `hook_response` 出现在 B 回合进行中时，不得归给 B。
///
/// 真实场景：A 回合里启动的钩子在 A 结束后才写出 `hook_response`，此时 B 已经开始；
/// 或者该 `hook_started` 从未被我们看到。这两种情况都无法证明它属于 B，只能作为会话级
/// `NativeEvent`（`turn_id: None`）。
///
/// 负向对照：把 `hook_owner` 改回「有活动回合就登记」，本测试的第二个断言失败。
#[test]
fn unreregistered_hook_response_is_never_attributed_to_the_running_turn() {
    // 1) B 正在运行、hook_id 从未登记 → 会话级。
    let mut translator = Translator::new();
    let b = TurnId::new();
    translator.begin_turn(b).expect("turn B");
    let orphan = only_events(translator.on_frame(serde_json::json!({
        "type": "system",
        "subtype": "hook_response",
        "hook_id": "hook-from-before-the-session",
        "hook_name": "Stop",
        "hook_event": "Stop",
        "output": "stale",
        "stdout": "",
        "stderr": "",
        "exit_code": 0,
        "outcome": "success",
    })));
    let orphan = orphan
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("an unreregistered hook_response must still be preserved");
    assert_eq!(
        orphan.turn_id, None,
        "a hook_response whose hook_started was never seen cannot belong to the running turn"
    );

    // 2) 对照：同一回合里先 `hook_started` 再 `hook_response` → 仍归该回合。
    let mut live = Translator::new();
    let a = TurnId::new();
    live.begin_turn(a).expect("turn A");
    let started = only_events(live.on_frame(serde_json::json!({
        "type": "system",
        "subtype": "hook_started",
        "hook_id": "hook-live-1",
        "hook_name": "Stop",
        "hook_event": "Stop",
    })));
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].turn_id, Some(a));
    let response = only_events(live.on_frame(serde_json::json!({
        "type": "system",
        "subtype": "hook_response",
        "hook_id": "hook-live-1",
        "hook_name": "Stop",
        "hook_event": "Stop",
        "output": "ok",
        "stdout": "",
        "stderr": "",
        "exit_code": 0,
        "outcome": "success",
    })));
    let response = response
        .iter()
        .find(|event| matches!(event.payload(), EventPayload::NativeEvent { .. }))
        .expect("hook_response preserved");
    assert_eq!(
        response.turn_id,
        Some(a),
        "a hook_response with a registered hook_id still belongs to its turn"
    );
}

/// 审查 #3：`can_use_tool` 审批帧的 `tool_use_id` 不算「已观察到的 `tool_use`」。
///
/// 门禁只用 `assistant` 快照登记的集合。只有审批 + 成功结果、没有对应 `assistant`
/// 快照时不得生成 `FileChange`。
///
/// 负向对照：把门禁改回 `owners.contains_key(&call_id)`（审批帧也写 `owners`），
/// 下面的 `FileChange` 会凭空出现，本测试失败。
#[test]
fn permission_ask_id_is_not_a_observed_tool_use() {
    use regia_protocol::event::FileChangeKind;

    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).expect("turn slot is free");

    // 审批帧带 tool_use_id（真实 CLI 会这么做），但没有对应的 assistant 快照。
    let ask = serde_json::json!({
        "type": "control_request",
        "request_id": "ask-approve-1",
        "request": {
            "subtype": "can_use_tool",
            "tool_name": "Write",
            "input": {"file_path": "/tmp/ask-only.txt", "content": "hi"},
            "permission_suggestions": [],
            "tool_use_id": "toolu-approval-only",
        }
    });
    let request_id = request_id_of(translator.on_frame(ask));
    translator
        .respond(request_id, PermissionDecision::Allow)
        .expect("allow is accepted");

    // 成功结果帧：命中审批帧里的 tool_use_id，但该调用从未被快照观察到。
    let events = only_events(translator.on_frame(serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu-approval-only",
                         "content": "File created successfully at: /tmp/ask-only.txt"}]
        },
        "tool_use_result": {"type": "create", "filePath": "/tmp/ask-only.txt"}
    })));
    assert!(
        events
            .iter()
            .all(|event| !matches!(event.payload(), EventPayload::FileChange { .. })),
        "an approval id is not an observed tool_use; no FileChange may be reported"
    );
    // 工具更新本身仍上报（信息不丢）。
    assert!(events.iter().any(|event| matches!(
        event.payload(),
        EventPayload::ToolUpdate {
            status: ToolStatus::Completed,
            ..
        }
    )));

    // 对照：同一 call id 先经 assistant 快照登记 → 生成 FileChange。
    let mut matched = Translator::new();
    matched.begin_turn(TurnId::new()).expect("turn slot is free");
    only_events(matched.on_frame(serde_json::json!({
        "type": "assistant",
        "message": {
            "id": "msg-observed",
            "role": "assistant",
            "content": [{"type": "tool_use", "id": "toolu-observed", "name": "Write",
                         "input": {"file_path": "/tmp/observed.txt"}}]
        }
    })));
    let events = only_events(matched.on_frame(serde_json::json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [{"type": "tool_result", "tool_use_id": "toolu-observed",
                         "content": "File created successfully at: /tmp/observed.txt"}]
        },
        "tool_use_result": {"type": "create", "filePath": "/tmp/observed.txt"}
    })));
    assert!(
        events.iter().any(|event| matches!(
            event.payload(),
            EventPayload::FileChange {
                kind: FileChangeKind::Add,
                ..
            }
        )),
        "a result for an observed tool_use must still report FileChange"
    );
}

/// 从一帧的产物里取出我们发出的权限请求 id。
fn request_id_of(outputs: Vec<Output>) -> PermissionRequestId {
    outputs
        .into_iter()
        .find_map(|output| match output {
            Output::Event(event) => match event.payload() {
                EventPayload::PermissionRequest { request_id, .. } => Some(*request_id),
                _ => None,
            },
            Output::Write(_) => None,
        })
        .expect("permission request event")
}

fn only_events(outputs: Vec<Output>) -> Vec<AdapterEvent> {
    outputs
        .into_iter()
        .filter_map(|output| match output {
            Output::Event(event) => Some(*event),
            Output::Write(_) => None,
        })
        .collect()
}

fn make_native_assertion(event: &AdapterEvent, frame: &Value) {
    match event.payload() {
        EventPayload::NativeEvent { provider, raw } => {
            assert_eq!(provider, "claude-code");
            assert_eq!(raw, frame, "raw JSON must be preserved verbatim");
        }
        other => panic!("expected NativeEvent, got {other:?}"),
    }
    assert_eq!(
        event.native.as_ref().expect("native source").raw,
        *frame,
        "native source must be the raw frame"
    );
}

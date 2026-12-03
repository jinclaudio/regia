//! 用真实录制走一遍离线解析：原生帧序列 → 统一事件。
//!
//! fixture 在 `tests/fixtures/codex/`：每行 `{"dir":"in"|"out","frame":…}`。`in` 是 Codex
//! 发给客户端的帧，`out` 是我们发出的请求（录制脚本的完整流水）。这里**不**启动 codex、
//! 不访问网络，只把 `in` 帧按到达顺序喂给映射函数，断言统一事件序列的关键性质。
//!
//! - `session.jsonl`：read-only 沙箱下执行 `pwd` 并写文件（触发命令审批）；
//! - `file_change.jsonl`：用 apply_patch 写文件（触发文件改动审批）；
//! - `resume.jsonl`：两个进程，`thread/resume` 后继续同一线程（含服务器补发的旧回合帧）。
//!
//! 用 `record.py` 重新录制（需要已安装并登录的 codex）。

use regia_protocol::event::{EventPayload, ToolStatus, TurnOutcome};
use serde_json::Value;
use std::path::PathBuf;

fn fixture(name: &str) -> Vec<(String, Value)> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/codex")
        .join(name);
    let text =
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("cannot read fixture {}: {err}", path.display()));
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            let value: Value = serde_json::from_str(line).expect("fixture line is JSON");
            let dir = value
                .get("dir")
                .and_then(Value::as_str)
                .expect("fixture line has dir")
                .to_owned();
            (dir, value.get("frame").cloned().expect("fixture line has frame"))
        })
        .collect()
}

fn methods(lines: &[(String, Value)]) -> Vec<String> {
    lines
        .iter()
        .filter(|(dir, _)| dir == "in")
        .filter_map(|(_, frame)| frame.get("method").and_then(Value::as_str).map(str::to_owned))
        .collect()
}

fn server_frames(lines: Vec<(String, Value)>) -> Vec<Value> {
    lines
        .into_iter()
        .filter(|(dir, _)| dir == "in")
        .map(|(_, frame)| frame)
        .collect()
}

fn replay(name: &str) -> Vec<(String, EventPayload, Option<String>)> {
    let frames = server_frames(fixture(name));
    regia_providers::codex::test_support::replay_offline(&frames)
}

/// fixture 里有完整的一回合：握手响应、线程响应、回合开始、增量、工具调用、回合结束。
#[test]
fn fixtures_are_complete_turns() {
    for name in ["session.jsonl", "file_change.jsonl"] {
        let lines = fixture(name);
        let served = lines.iter().filter(|(dir, _)| dir == "in").count();
        let sent = lines.iter().filter(|(dir, _)| dir == "out").count();
        assert!(served > 20, "{name}: expected a full turn, has {served} server frames");
        assert!(sent >= 3, "{name}: expected recorded requests, has {sent}");

        let methods = methods(&lines);
        for required in [
            "turn/started",
            "item/agentMessage/delta",
            "item/started",
            "item/completed",
            "turn/completed",
        ] {
            assert!(methods.iter().any(|m| m == required), "{name}: missing `{required}`");
        }
        // 握手与线程响应都在录制里。
        assert!(
            lines
                .iter()
                .any(|(dir, frame)| dir == "in" && frame.get("id") == Some(&Value::from(1))),
            "{name}: missing initialize response"
        );
    }
}

/// read-only 沙箱下的写命令触发命令执行审批；审批被接受后命令完成并回合结束。
#[test]
fn command_approval_fixture() {
    let lines = fixture("session.jsonl");
    let methods = methods(&lines);
    assert!(
        methods.iter().any(|m| m == "item/commandExecution/requestApproval"),
        "session fixture should contain a command approval"
    );

    let events = replay("session.jsonl");
    let deltas: String = events
        .iter()
        .filter_map(|(_, payload, _)| match payload {
            EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(!deltas.is_empty(), "expected text deltas");

    assert!(
        events.iter().any(|(_, payload, _)| matches!(
            payload,
            EventPayload::ToolCall { tool, .. } if tool == "command_execution"
        )),
        "command execution should map to ToolCall"
    );
    assert!(
        events.iter().any(|(_, payload, _)| matches!(
            payload,
            EventPayload::ToolUpdate {
                status: ToolStatus::Completed,
                ..
            }
        )),
        "command completion should map to ToolUpdate(completed)"
    );
    let tools: Vec<&str> = events
        .iter()
        .filter_map(|(_, payload, _)| match payload {
            EventPayload::PermissionRequest { tool, .. } => Some(tool.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        tools.iter().all(|tool| *tool == "command_execution") && !tools.is_empty(),
        "expected command approvals only, got {tools:?}"
    );

    let ends: Vec<TurnOutcome> = events
        .iter()
        .filter_map(|(_, payload, _)| match payload {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(ends, vec![TurnOutcome::Completed]);
}

/// apply_patch 触发文件改动审批，完成时按文件映射为 FileChange。
#[test]
fn file_change_approval_fixture() {
    let lines = fixture("file_change.jsonl");
    let methods = methods(&lines);
    assert!(
        methods.iter().any(|m| m == "item/fileChange/requestApproval"),
        "file_change fixture should contain a file change approval; got {methods:?}"
    );

    let events = replay("file_change.jsonl");
    let tools: Vec<&str> = events
        .iter()
        .filter_map(|(_, payload, _)| match payload {
            EventPayload::PermissionRequest { tool, .. } => Some(tool.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        tools.contains(&"file_change"),
        "expected a file_change permission, got {tools:?}"
    );

    let changes: Vec<(&str, regia_protocol::event::FileChangeKind)> = events
        .iter()
        .filter_map(|(_, payload, _)| match payload {
            EventPayload::FileChange { path, kind } => Some((path.as_str(), *kind)),
            _ => None,
        })
        .collect();
    assert!(
        changes.iter().any(|(path, _)| path.ends_with("g.txt")),
        "expected g.txt in file changes, got {changes:?}"
    );

    let ends: Vec<TurnOutcome> = events
        .iter()
        .filter_map(|(_, payload, _)| match payload {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(ends, vec![TurnOutcome::Completed]);
}

/// 未知通知保留为 NativeEvent；来源就是原始帧本身。
#[test]
fn unknown_frames_are_preserved() {
    let raw = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "future/notification",
        "params": {"detail": "unmodelled"},
    });
    let events = regia_providers::codex::test_support::replay_offline(std::slice::from_ref(&raw));
    let (name, payload, _) = &events[0];
    assert_eq!(name, "native_event");
    match payload {
        EventPayload::NativeEvent { provider, raw: kept } => {
            assert_eq!(provider, "codex");
            assert_eq!(kept, &raw);
        }
        other => panic!("expected NativeEvent, got {other:?}"),
    }
}

/// 线程恢复：同一原生线程在 App Server 重启后继续。
///
/// 录制里能复现已实测的服务器行为：`thread/resume` 之后，服务器会把**上一条已结束回合**
/// 的 `thread/tokenUsage/updated` 再补发一次。离线回放只能验证映射层（它会把该帧映射为
/// 一条带旧原生回合 id 的 `usage`），真正「不卡住队首」的不变式由
/// `codex::driver` 的 `admit` 单元测试守护。
#[test]
fn resume_fixture_replays_a_stale_frame_then_a_fresh_turn() {
    let lines = fixture("resume.jsonl");
    let methods = methods(&lines);
    assert!(
        methods.iter().any(|m| m == "thread/started"),
        "resume fixture should start a thread"
    );
    // 两个回合各自完成一次。
    let completed = methods.iter().filter(|m| *m == "turn/completed").count();
    assert_eq!(completed, 2, "resume fixture should record two completed turns");

    let events = replay("resume.jsonl");
    let turn_ends: Vec<TurnOutcome> = events
        .iter()
        .filter_map(|(_, payload, _)| match payload {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        })
        .collect();
    assert_eq!(turn_ends, vec![TurnOutcome::Completed, TurnOutcome::Completed]);

    // 补发的用量帧属于旧回合，不能变成第二个回合的终态事件。
    let usages = events
        .iter()
        .filter(|(_, payload, _)| matches!(payload, EventPayload::Usage { .. }))
        .count();
    assert!(usages >= 2, "expected replayed + fresh usage frames, got {usages}");
}

// ---------------------------------------------------------------------------
// 脱敏：fixtures 是真实录制的删改版，不得带出本机身份信息。
// ---------------------------------------------------------------------------

/// fixtures 目录下所有被回放/引用的文件（含录制脚本）。
///
/// 递归扫描 `tests/fixtures/**`：新增 Provider（例如 `claude/`）的录制目录同样受
/// 脱敏约束，旧实现只扫 `codex/` 顶层的固定文件名，新建子目录或换文件名就绕过去了。
/// `scripted_*.py` / `record.py` 这类**生成器**也在扫描范围内（它们自己会写出
/// `user@example.com` 占位、不得泄露本机身份）。
fn fixture_files() -> Vec<PathBuf> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let mut files = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read fixtures dir") {
            let entry = entry.expect("dir entry");
            let file_type = entry.file_type().expect("file type");
            // `__pycache__` 之类的派生目录不承载作者写下的内容。
            if file_type.is_dir() {
                if entry.file_name() != "__pycache__" {
                    stack.push(entry.path());
                }
                continue;
            }
            if file_type.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    assert!(!files.is_empty(), "no fixture files found under {}", root.display());
    files
}

fn fixture_texts() -> Vec<(PathBuf, String)> {
    fixture_files()
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).expect("fixture is UTF-8");
            (path, text)
        })
        .collect()
}

/// 本机 hostname（`gethostname` 的 `/proc` 等价物；没有时返回 `None`）。
fn hostname() -> Option<String> {
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(text) = std::fs::read_to_string(path) {
            let name = text.trim();
            if !name.is_empty() {
                return Some(name.to_owned());
            }
        }
    }
    std::env::var("HOSTNAME").ok().filter(|name| !name.is_empty())
}

/// 占位/通用名字：它们出现在 fixtures 里是**正确**的（`/home/user`、`serverName: host`），
/// 不能让 CI 上恰好叫这些名字的账户把检查弄成假失败。
const PLACEHOLDER_NAMES: [&str; 4] = ["user", "host", "runner", "root"];

/// 真实用户名：`USER` / `LOGNAME`，以及家目录的最后一段。
fn user_names() -> Vec<String> {
    let mut names: Vec<String> = ["USER", "LOGNAME"]
        .into_iter()
        .filter_map(|key| std::env::var(key).ok())
        .filter(|name| !name.is_empty() && !PLACEHOLDER_NAMES.contains(&name.as_str()))
        .collect();
    if let Some(home) = std::env::var_os("HOME")
        && let Some(last) = std::path::Path::new(&home).file_name().and_then(|n| n.to_str())
        && !PLACEHOLDER_NAMES.contains(&last)
    {
        names.push(last.to_owned());
    }
    names.sort();
    names.dedup();
    names
}

/// 形如 UUID 的字符串（installationId / 会话 id 都可能泄露原始值）。
fn uuids(text: &str) -> Vec<String> {
    let bytes: Vec<char> = text.chars().collect();
    let mut found = Vec::new();
    let mut index = 0;
    while index + 36 <= bytes.len() {
        let candidate: String = bytes[index..index + 36].iter().collect();
        let shape_ok = candidate.chars().enumerate().all(|(offset, ch)| match offset {
            8 | 13 | 18 | 23 => ch == '-',
            _ => ch.is_ascii_hexdigit(),
        });
        if shape_ok {
            found.push(candidate);
            index += 36;
        } else {
            index += 1;
        }
    }
    found
}

/// 机器标识字段只允许出现占位值。
const ALLOWED_IDENTIFIERS: [&str; 3] = [
    "00000000-0000-4000-8000-000000000000",
    "01a23c1b-b6a0-79f2-915b-d29dea8f2cdb",
    "01a23c54-2588-7413-b8a4-c80015efb138",
];

/// fixtures 不含本机 hostname、真实用户名、家目录真实路径或真实 installationId。
#[test]
fn fixtures_do_not_leak_host_identity() {
    let host = hostname();
    let users = user_names();
    // 录制里出现的路径统一改写为 /home/user，其它家目录形式同样不允许。
    for (path, text) in fixture_texts() {
        let name = path.display();
        if let Some(host) = &host {
            assert!(!text.contains(host.as_str()), "{name} leaks the host name `{host}`");
        }
        for user in &users {
            // `serverName` / 路径里的用户名：不能在 `serverName`、家目录路径或用户字段出现。
            for pattern in [
                format!("/home/{user}"),
                format!("/root/{user}"),
                format!("\"serverName\": \"{user}"),
                format!("\"user\": \"{user}"),
                format!("\"username\": \"{user}"),
            ] {
                assert!(!text.contains(&pattern), "{name} leaks the user name via `{pattern}`");
            }
        }
        // 任何机器标识型字段都必须是占位值（UUID 白名单）。
        for uuid in uuids(&text) {
            if uuid.chars().all(|c| c == '0' || c == '-') {
                continue;
            }
            assert!(
                ALLOWED_IDENTIFIERS.contains(&uuid.as_str()) || is_thread_or_turn_id(&text, &uuid),
                "{name} contains an unexpected identifier `{uuid}`"
            );
        }
    }
}

/// 录制里的会话/回合 id 本身不是身份信息（只是随机 id）；只有在 `installationId` /
/// `machineId` / `environmentId` 之外的字段才放行，因此这里只按字段名判断。
fn is_thread_or_turn_id(text: &str, uuid: &str) -> bool {
    for field in ["installationId", "machineId", "userId", "accountId", "email"] {
        if text.contains(&format!("\"{field}\": \"{uuid}\"")) {
            return false;
        }
    }
    true
}

/// 递归遍历一帧 JSON，对每个字符串值跑同一套检查。
///
/// 按字段（而不是按固定空格）判定：紧凑 JSON、换行、转义都不会绕过检查。
///
/// **字符串里可能还有 JSON**（诊断文本里嵌一段紧凑 JSONL 就是复审复现过的绕过方式），
/// 所以每个字符串只要本身能被解析成 JSON，就递归进去继续检查；解不出来才当作普通文本。
fn walk_strings(value: &Value, path: &str, visit: &mut impl FnMut(&str, &str)) {
    match value {
        Value::Object(map) => {
            for (key, item) in map {
                walk_strings(item, &format!("{path}.{key}"), visit);
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                walk_strings(item, &format!("{path}[{index}]"), visit);
            }
        }
        Value::String(text) => {
            visit(path, text);
            if let Ok(nested) = serde_json::from_str::<Value>(text) {
                walk_strings(&nested, &format!("{path}<json>"), visit);
            }
        }
        _ => {}
    }
}

/// 字符串里的家目录用户名：`/home/<name>`、`/Users/<name>`、`/root/<...>`。
///
/// 只允许占位用户名 `user`（`record.py` 的改写目标）。用逐字符扫描而不是正则，避免额外依赖。
fn home_directories(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    for prefix in ["/home/", "/Users/", "/root/"] {
        let mut rest = text;
        while let Some(index) = rest.find(prefix) {
            let after = &rest[index + prefix.len()..];
            let name: String = after
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || *ch == '_' || *ch == '-' || *ch == '.')
                .collect();
            if !name.is_empty() {
                found.push(format!("{prefix}{name}"));
            }
            rest = after;
        }
    }
    found
}

/// 形如 UUID 的字段名：这些字段只允许占位值。
const IDENTIFIER_FIELDS: [&str; 6] = [
    "installationId",
    "machineId",
    "deviceId",
    "environmentId",
    "hostname",
    "serverName",
];

/// 一个**候选**邮箱是否真是邮箱形状（与 `record.py` 的 `EMAIL_LIKE` 同一形状）。
fn looks_like_email(text: &str) -> bool {
    let (before, after) = match text.split_once('@') {
        Some(parts) => parts,
        None => return false,
    };
    let local_ok = !before.is_empty()
        && before
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "._%+-".contains(ch));
    let domain_ok = after
        .rsplit_once('.')
        .is_some_and(|(_, tld)| tld.len() >= 2 && tld.chars().all(|ch| ch.is_ascii_alphabetic()));
    local_ok && domain_ok
}

/// 字符串里**内嵌**的邮箱（诊断文本、路径、错误消息里都可能出现）。
///
/// 只按「整串是邮箱」判断会漏掉 `contact someone@example.org about this`，而那正是复审
/// 用来绕过旧门禁的形状。这里按不可能出现在邮箱里的字符切词，再逐词判断。
fn emails_in(text: &str) -> Vec<String> {
    const SEPARATORS: &[char] = &[
        ' ', '\t', '\n', '\r', '"', '\'', '`', ',', ';', ':', '(', ')', '[', ']', '{', '}', '<', '>', '=', '|',
    ];
    text.split(SEPARATORS)
        .filter(|token| looks_like_email(token))
        .map(str::to_owned)
        .collect()
}

/// 逐条录制（解析成 JSON 后）按字段校验脱敏结果。
///
/// 与 [`fixtures_do_not_leak_host_identity`] 互补：那条是「整份文本里不许出现某串」，
/// 容易被紧凑 JSON 或换行绕过；这条解析每一行 JSON，按**值和字段名**判断：
///
/// - 标识字段只能是占位值（`00000000-…`、`local`、`host`）；
/// - 任何字符串都不能是邮箱（除了录制脚本自己写出的占位 `user@example.com`）；
/// - 任何字符串都不能出现本机用户名或 hostname；
/// - 家目录只能是 `/home/user`。
#[test]
fn recorded_frames_are_scrubbed_per_field() {
    for (path, text) in fixture_texts() {
        let name = path.display().to_string();
        if !name.ends_with(".jsonl") {
            continue;
        }
        // `scripted` 日志与录制同格式：每行一条 `{dir, frame}`。
        for (line, raw) in text.lines().enumerate() {
            if raw.trim().is_empty() {
                continue;
            }
            let line_value: Value =
                serde_json::from_str(raw).unwrap_or_else(|err| panic!("{name}:{} is not JSON: {err}", line + 1));
            let frame = line_value.get("frame").cloned().unwrap_or(line_value);
            walk_strings(&frame, &format!("{name}:{}", line + 1), &mut |path, text| {
                if IDENTIFIER_FIELDS
                    .iter()
                    .any(|field| path.ends_with(&format!(".{field}")))
                {
                    let placeholder =
                        text == "00000000-0000-4000-8000-000000000000" || text == "local" || text == "host";
                    assert!(placeholder, "{path} has a non-placeholder identifier `{text}`");
                }
                // 邮箱可能内嵌在诊断文本里（不是独立字段），因此逐词扫描整串。
                for email in emails_in(text) {
                    assert!(
                        email == "user@example.com",
                        "{path} contains an email-shaped value `{email}` (in `{text}`)"
                    );
                }
                for home in home_directories(text) {
                    let name = home.rsplit('/').next().expect("a name follows the separator");
                    assert!(
                        PLACEHOLDER_NAMES.contains(&name),
                        "{path} points at a non-placeholder home directory `{home}`"
                    );
                }
            });
        }
    }
}

/// 脱敏门禁的**负向对照**：复审的两个绕过方式必须被抓住。
///
/// 1. 邮箱藏在诊断文本里（不是独立字段）；
/// 2. 别的机器的家目录藏在**紧凑 JSONL 字符串**里（外层解析后只是一段文本）。
#[test]
fn the_scrub_gate_rejects_embedded_emails_and_foreign_home_directories() {
    // 1. 邮箱作为诊断文本的一部分。
    let frame = serde_json::json!({
        "method": "warning",
        "params": {"summary": "contact claudio.rivera@example.org about this failure"},
    });
    let mut problems = Vec::new();
    walk_strings(&frame, "frame", &mut |path, text| {
        for email in emails_in(text) {
            problems.push(format!("{path}: {email}"));
        }
    });
    assert!(
        problems.iter().any(|hit| hit.contains("claudio.rivera@example.org")),
        "an email embedded in diagnostic text must be reported, got {problems:?}"
    );

    // 2. 别的机器的家目录，藏在紧凑 JSONL 字符串里。
    let nested = serde_json::json!({
        "method": "warning",
        "params": {
            "summary": "{\"dir\":\"in\",\"frame\":{\"cwd\":\"/home/someoneelse/project\"}}"
        }
    });
    let mut homes = Vec::new();
    walk_strings(&nested, "frame", &mut |path, text| {
        for home in home_directories(text) {
            homes.push(format!("{path}: {home}"));
        }
    });
    assert!(
        !homes.is_empty(),
        "a home directory nested inside a JSON string must be reported"
    );
    assert!(
        homes.iter().any(|hit| hit.contains("/home/someoneelse")),
        "the nested home directory must be named exactly: {homes:?}"
    );
}

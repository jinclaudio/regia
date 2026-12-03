//! Codex Adapter 的 live 契约测试：走同一套契约断言（`REGIA_LIVE=1` + 本机已登录 codex）。
//!
//! 运行：
//!
//! ```text
//! REGIA_LIVE=1 cargo test -p regia-providers --test codex_live -- --ignored --nocapture
//! ```
//!
//! 每次会话都在临时目录里运行，不设置 `HOME`、不改写用户 `~/.codex/config.toml`、
//! 不注入或覆盖登录态。提示词尽量短，模型/审批策略沿用用户配置。
//!
//! 网络与模型行为不可控：`Crash` 与 `UnknownEvent` 需要故障注入钩子，这里用
//! 「首个文本增量后杀掉子进程」的配置真实复现崩溃；`UnknownEvent` 无法由真实 Codex
//! 稳定触发，声明为跳过。

use regia_providers::ProviderAdapter;
use regia_providers::codex::{AskForApproval, SandboxMode};
use regia_providers::codex::{CodexAdapter, CodexConfig};
use regia_providers::contract::{
    ContractScenario, ContractSubject, PermissionExpectation, PreparedSubject, live_enabled,
};
use std::path::PathBuf;
use std::time::Duration;

/// 契约对象的配置：临时工作目录 + 每场景的 Adapter 构造。
#[derive(Debug)]
struct CodexSubject {
    cwd: PathBuf,
    program: String,
}

impl ContractSubject for CodexSubject {
    fn provider_id(&self) -> &str {
        "codex"
    }

    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }

    fn adapter(&self, scenario: ContractScenario) -> Box<dyn ProviderAdapter> {
        // 默认沿用用户配置的模型与 on-request + workspace-write。
        let mut config = CodexConfig {
            program: self.program.clone(),
            ..CodexConfig::default()
        };
        match scenario {
            ContractScenario::Crash => {
                // 真实复现崩溃：首个文本增量后杀掉 app-server 子进程。
                config.kill_after_first_delta = true;
            }
            ContractScenario::Permission => {
                // `workspace-write` 会直接放行工作目录内的写操作，不会产生审批；改用
                // `read-only` + `untrusted`，让一条写文件的命令稳定触发一次命令审批。
                config.approval_policy = Some(AskForApproval::Untrusted);
                config.sandbox = Some(SandboxMode::ReadOnly);
            }
            ContractScenario::Error => {
                // 真实模型不会稳定失败；用一个不存在的模型名让线程建立成功、回合以
                // `modelNotFound` 错误 + `failed` 收尾。不产生 token 消耗。
                config.model = Some("regia-nonexistent-model".to_owned());
            }
            _ => {}
        }
        Box::new(CodexAdapter::with_config(config))
    }

    fn supports_scenario(&self, scenario: ContractScenario) -> bool {
        // 真实 Codex 无法被要求输出未知事件类型；其余场景都可触发。
        scenario != ContractScenario::UnknownEvent
    }

    fn permission_expectation(&self) -> Option<PermissionExpectation> {
        // live 场景用 `read-only` + `untrusted`：写 note.txt 会触发一次命令审批。
        // 接受后命令真的写文件并回显内容；拒绝时文件不存在。
        Some(
            PermissionExpectation::new()
                .with_allowed_output("permission-ok")
                .with_allowed_path("note.txt")
                .with_denied_path("note.txt"),
        )
    }

    fn cancel_grace(&self) -> Duration {
        // 模型要真正开始产出。
        Duration::from_secs(3)
    }

    fn timeout(&self) -> Duration {
        // 真实模型 + MCP 启动可能较慢。
        Duration::from_secs(180)
    }

    fn turn_text(&self, scenario: ContractScenario) -> Option<String> {
        // 尽量短、尽量快。
        let text = match scenario {
            ContractScenario::Basic => "Reply with exactly: OK",
            ContractScenario::Streaming => "Count from 1 to 20, one number per line, nothing else.",
            ContractScenario::MultiTurn => "Reply with exactly: OK",
            ContractScenario::Cancel => "Count from 1 to 500, one number per line, nothing else.",
            ContractScenario::Crash => "Count from 1 to 500, one number per line, nothing else.",
            ContractScenario::Error => "Reply with exactly: OK",
            ContractScenario::Permission => {
                // 单一命令审批（`read-only` 下写文件），一条 shell 命令同时产生文件与输出，
                // 因此「命令真的执行」既有文件可查，也有可观测的工具输出。
                "Run exactly this shell command and show its output: printf 'permission-ok' > note.txt; cat note.txt"
            }
            ContractScenario::MinimalCapabilities => "Reply with exactly: OK",
            ContractScenario::WorkingDirectory => "Run `pwd` and reply with just its output, nothing else.",
            ContractScenario::UnsupportedSteering => return None,
            // 契约在后面追加一次性口令（`regia-steer-<turn id>`）；要求模型收到新消息后
            // 原样复述并停止计数，这样「输入真的被交付」可被输出证明。不要写「一直等第二条
            // 消息」：模型会用反复调用 sleep 工具来空转，既花时间又不会结束回合。
            ContractScenario::Steering => {
                "Count from 1 to 200, one number per line. If you receive another message, \
                 stop counting, reply with that message's exact text, and end the turn."
            }
            ContractScenario::NativeAssignment => "Reply with exactly: OK",
            ContractScenario::UnknownEvent => return None,
        };
        Some(text.to_owned())
    }

    fn prepare(&self, scenario: ContractScenario) -> PreparedSubject {
        PreparedSubject::new(self.adapter(scenario))
    }
}

#[tokio::test]
#[ignore = "requires REGIA_LIVE=1 and an installed, logged-in codex CLI"]
async fn codex_live_contract() {
    if !live_enabled() {
        panic!("codex live contract test requires REGIA_LIVE=1");
    }
    let temp = tempfile::tempdir().expect("temp dir");
    let subject = CodexSubject {
        cwd: temp.path().to_path_buf(),
        program: std::env::var("REGIA_CODEX_BIN").unwrap_or_else(|_| "codex".to_owned()),
    };
    let reports = regia_providers::contract::run_contract(&subject)
        .await
        .unwrap_or_else(|err| panic!("codex violated the provider contract:\n{err}"));
    for report in &reports {
        println!("{report}");
    }
}

/// 恢复：同一原生线程在 App Server 进程重启后仍保留上下文。
#[tokio::test]
#[ignore = "requires REGIA_LIVE=1 and an installed, logged-in codex CLI"]
async fn codex_live_resume_keeps_context() {
    if !live_enabled() {
        panic!("codex live test requires REGIA_LIVE=1");
    }
    use regia_protocol::ids::TurnId;
    use regia_providers::contract::{DEFAULT_TIMEOUT, collect_turn_stream};
    use regia_providers::{SessionContext, TurnInput};

    let temp = tempfile::tempdir().expect("temp dir");
    let adapter = CodexAdapter::new();
    let mut session = adapter
        .start_session(SessionContext::new(temp.path()))
        .await
        .expect("start session");
    let native = session.native_session_id().expect("codex threads are known at start");
    let mut stream = session.take_stream().expect("stream");

    let first = TurnId::new();
    session
        .send(
            first,
            TurnInput::new("Remember the secret word: KIWI. Reply with exactly: OK"),
        )
        .await
        .expect("send");
    collect_turn_stream(&mut stream, first, DEFAULT_TIMEOUT)
        .await
        .expect("first turn");

    // 关闭会终止子进程；恢复时启动新进程。
    session.close().await.expect("close");
    drop(session);

    let ctx = SessionContext::new(temp.path()).resume_from(native.clone());
    let mut resumed = adapter.resume_session(ctx).await.expect("resume");
    assert_eq!(resumed.native_session_id(), Some(native));
    let mut stream = resumed.take_stream().expect("stream");
    let second = TurnId::new();
    resumed
        .send(
            second,
            TurnInput::new("What was the secret word? Reply with only that word."),
        )
        .await
        .expect("send");
    let events = collect_turn_stream(&mut stream, second, DEFAULT_TIMEOUT)
        .await
        .expect("second turn");
    let text: String = events
        .iter()
        .filter_map(|event| match event.payload() {
            regia_protocol::event::EventPayload::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("KIWI"),
        "resumed thread should remember the context, got {text:?}"
    );
}

/// schema 快照比对：`REGIA_LIVE=1` 时重新生成并与快照逐文件比较。
#[tokio::test]
#[ignore = "requires REGIA_LIVE=1 and the pinned codex CLI version"]
async fn codex_schema_snapshot_matches_installed_cli() {
    if !live_enabled() {
        panic!("schema snapshot check requires REGIA_LIVE=1");
    }
    let out = tempfile::tempdir().expect("temp dir");
    let status = tokio::process::Command::new(std::env::var("REGIA_CODEX_BIN").unwrap_or_else(|_| "codex".to_owned()))
        .args(["app-server", "generate-json-schema", "--out"])
        .arg(out.path())
        .status()
        .await
        .expect("run generate-json-schema");
    assert!(status.success(), "generate-json-schema failed");

    let snapshot = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas/codex-0.169.0");
    let mut diffs = Vec::new();
    compare_dirs(&snapshot, out.path(), "", &mut diffs);
    assert!(
        diffs.is_empty(),
        "schema snapshot is stale ({} differences); first 10:\n{}",
        diffs.len(),
        diffs.iter().take(10).cloned().collect::<Vec<_>>().join("\n")
    );
}

/// 比较两份 schema 输出：相对路径集合必须完全一致，同名文件内容必须相同。
///
/// 遍历错误（读不到目录、读不到文件）一律记为差异，不静默跳过：否则「新快照缺少
/// 整个目录」会被当成通过。
fn compare_dirs(expected: &std::path::Path, actual: &std::path::Path, prefix: &str, diffs: &mut Vec<String>) {
    let (expected_files, expected_errors) = collect_files(expected);
    diffs.extend(expected_errors);
    let (actual_files, actual_errors) = collect_files(actual);
    diffs.extend(actual_errors);

    for (rel, path) in &expected_files {
        let Some(other) = actual_files.get(rel) else {
            diffs.push(format!("{prefix}{rel}: missing from fresh output"));
            continue;
        };
        match (std::fs::read_to_string(path), std::fs::read_to_string(other)) {
            (Ok(a), Ok(b)) if a == b => {}
            (Ok(a), Ok(b)) => {
                let (line, summary) = first_diff(&a, &b);
                diffs.push(format!("{prefix}{rel}: differs at line {line}: {summary}"));
            }
            (_, Err(err)) => diffs.push(format!("{prefix}{rel}: cannot read fresh output: {err}")),
            (Err(err), _) => diffs.push(format!("{prefix}{rel}: cannot read snapshot: {err}")),
        }
    }
    for rel in actual_files.keys() {
        if !expected_files.contains_key(rel) {
            diffs.push(format!("{prefix}{rel}: unexpected file in fresh output"));
        }
    }
}

/// 递归列出目录下的所有文件，键是相对路径。
///
/// 返回 `(文件表, 错误列表)`；错误不吞掉，由调用方计入差异。
fn collect_files(root: &std::path::Path) -> (std::collections::BTreeMap<String, std::path::PathBuf>, Vec<String>) {
    let mut files = std::collections::BTreeMap::new();
    let mut errors = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) => {
                errors.push(format!("cannot read directory {}: {err}", dir.display()));
                continue;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    errors.push(format!("cannot read entry in {}: {err}", dir.display()));
                    continue;
                }
            };
            let name = entry.file_name().to_string_lossy().into_owned();
            let rel = format!("{prefix}{name}");
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => stack.push((path, format!("{rel}/"))),
                Ok(_) => {
                    files.insert(rel, path);
                }
                Err(err) => errors.push(format!("cannot stat {rel}: {err}")),
            }
        }
    }
    (files, errors)
}

/// 第一处不同的行号与两侧摘要。
fn first_diff(left: &str, right: &str) -> (usize, String) {
    for (index, (a, b)) in left.lines().zip(right.lines()).enumerate() {
        if a != b {
            return (index + 1, format!("snapshot={:?} fresh={:?}", truncate(a), truncate(b)));
        }
    }
    (
        0,
        format!("line count {} vs {}", left.lines().count(), right.lines().count()),
    )
}

fn truncate(text: &str) -> String {
    if text.len() > 120 {
        format!("{}…", &text[..120])
    } else {
        text.to_owned()
    }
}

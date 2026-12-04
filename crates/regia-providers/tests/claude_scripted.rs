//! 用脚本化 CLI 跑完整契约套件：不需要网络与登录态。
//!
//! 脚本 CLI 位于 `tests/fixtures/claude/scripted_cli.py`，按回合脚本输出与真实
//! Claude Code 2.1.335 相同形状的帧（init / 增量 / 权限控制请求 / 结果帧），
//! 因此与 `claude_live.rs` 的 live 检查共用同一套不变式。

use regia_providers::claude::ClaudeAdapter;
use regia_providers::claude::wire::PROVIDER_ID;
use regia_providers::contract::{ContractScenario, ContractSubject, PreparedSubject, ScenarioReport, run_contract};
use regia_providers::{Capabilities, Capability, ProviderAdapter, ProviderError};
use serde_json::json;
use std::path::PathBuf;
use std::time::Duration;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude")
}

fn scripted_cli() -> PathBuf {
    fixture_dir().join("scripted_cli.py")
}

/// 让 Adapter 通过 `sh -c` 运行脚本 CLI：追加给程序的 claude 参数经 `"$@"` 原样传入。
fn script_cli_adapter(script: &std::path::Path) -> ClaudeAdapter {
    ClaudeAdapter::with_program("/bin/sh").with_args([
        "-c".to_owned(),
        format!(
            "exec python3 '{}' --script '{}' \"$@\"",
            scripted_cli().display(),
            script.display()
        ),
        "regia".to_owned(),
    ])
}

/// 每个场景一个回合脚本；`match` 决定回合与提示词的对应关系。
fn script_for(scenario: ContractScenario) -> serde_json::Value {
    let chunked: Vec<_> = ["Strea", "ming ", "incre", "ments"]
        .iter()
        .map(|text| json!({ "$delta": text }))
        .collect();
    match scenario {
        ContractScenario::Streaming => json!([
            {"match": "stream please", "frames": chunked},
        ]),
        ContractScenario::MultiTurn => json!([
            {"match": "first", "frames": [{"$delta": "first reply"}]},
            {"match": "second", "frames": [{"$delta": "second reply"}]},
        ]),
        ContractScenario::Cancel => json!([
            {
                // 回合必须比 `cancel_grace` 更长，取消才能在回合进行中到达。
                "match": "long turn",
                "frames": [
                    {"$delta": "a"}, {"$delta": "b"}, {"$sleep": 200},
                    {"$delta": "c"}, {"$delta": "d"}, {"$sleep": 200},
                    {"$delta": "e"}, {"$delta": "f"}, {"$sleep": 200},
                    {"$delta": "g"}, {"$delta": "h"}, {"$sleep": 200},
                    {"$delta": "i"}, {"$delta": "j"}, {"$sleep": 200},
                    {"$delta": "k"}, {"$delta": "l"}, {"$sleep": 200},
                    {"$delta": "m"}, {"$delta": "n"}, {"$sleep": 200},
                    {"$delta": "o"}, {"$delta": "p"}
                ]
            },
            {"match": "after cancel", "frames": [{"$delta": "after cancel"}]},
        ]),
        ContractScenario::Crash => json!([
            {"match": "crash", "frames": [{"$delta": "partial"}, {"$crash": 3}]},
        ]),
        ContractScenario::Error => json!([
            {"match": "fail", "frames": [{"$delta": "about to fail"}, {"$crash": 4}]},
        ]),
        ContractScenario::Permission => json!([
            {
                "match": "need permission",
                "frames": [
                    {"$ask": {"tool_name": "Bash", "input": {"command": "ls"},
                              "suggestions": [{"type": "addRules", "behavior": "allow",
                                               "destination": "session",
                                               "rules": [{"toolName": "Bash"}]}]}},
                    {"$tool_result": {"id": "ask-tool", "content": "allowed"}},
                    {"$delta": "allowed"}
                ]
            },
        ]),
        ContractScenario::WorkingDirectory => json!([
            {"match": "pwd", "frames": [{"$pwd": true}]},
        ]),
        ContractScenario::Steering => json!([
            {"match": "first", "frames": [{"$delta": "a"}, {"$sleep": 30}, {"$delta": "b"}]},
        ]),
        ContractScenario::NativeAssignment => json!([
            {"match": "hello", "frames": [{"$delta": "hello"}]},
            {"match": "continue", "frames": [{"$delta": "continued"}]},
        ]),
        ContractScenario::UnknownEvent => json!([
            {
                "match": "emit something unknown",
                "frames": [{"type": "future_event", "payload": {"x": 1}}, {"$delta": "after unknown"}]
            },
        ]),
        _ => json!([
            {"match": "", "frames": [{"$delta": "hello"}]},
        ]),
    }
}

#[derive(Debug)]
struct ScriptedSubject {
    dir: PathBuf,
}

impl ContractSubject for ScriptedSubject {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn cwd(&self) -> PathBuf {
        self.dir.clone()
    }

    fn adapter(&self, scenario: ContractScenario) -> Box<dyn ProviderAdapter> {
        // 每个场景一个独立子目录：并行运行（契约套件 + 回归测试）时不会覆盖彼此的脚本。
        // 直接用 `python3 <scripted_cli.py> --script <file>` 作程序，不生成临时 shell 脚本
        // （并行 exec 同名脚本会撞上 `Text file busy`）。
        let case = self.dir.join(format!("scenario-{}", scenario.as_str()));
        std::fs::create_dir_all(&case).expect("create scenario dir");
        let script = case.join("script.json");
        std::fs::write(&script, script_for(scenario).to_string()).expect("write script");
        Box::new(script_cli_adapter(&script))
    }

    fn supports_scenario(&self, scenario: ContractScenario) -> bool {
        // 脚本 CLI 能精确注入未知帧与崩溃；steering 未声明（见能力矩阵）。
        !matches!(scenario, ContractScenario::Steering)
    }

    fn cancel_grace(&self) -> Duration {
        Duration::from_millis(300)
    }

    fn prepare(&self, scenario: ContractScenario) -> PreparedSubject {
        PreparedSubject::new(self.adapter(scenario))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn claude_contract_against_scripted_cli() {
    let dir = tempfile::tempdir().expect("tempdir");
    let subject = ScriptedSubject {
        dir: dir.path().to_path_buf(),
    };
    let reports = match run_contract(&subject).await {
        Ok(reports) => reports,
        Err(error) => panic!("scripted claude violated the contract:\n{error}"),
    };
    let skipped: Vec<_> = reports
        .iter()
        .filter(|report| matches!(report, ScenarioReport::Skipped(_)))
        .map(|report| report.to_string())
        .collect();
    // 只允许未声明能力导致的跳过（steering）。
    assert!(
        skipped.iter().all(|line| line.contains("steering")),
        "unexpected skipped scenarios: {skipped:?}"
    );
}

#[tokio::test]
async fn capabilities_match_documented_matrix() {
    let adapter = ClaudeAdapter::new();
    let capabilities: Capabilities = ProviderAdapter::capabilities(&adapter);
    for expected in [
        Capability::Resume,
        Capability::Cancel,
        Capability::PermissionRequests,
        Capability::Usage,
    ] {
        assert!(capabilities.contains(expected), "missing {expected}");
    }
    // steering 未声明：Claude Code 的 stream-json 不支持回合中插入。
    assert!(!capabilities.contains(Capability::Steering));
    // 关闭权限通路时能力同步收窄。
    let narrowed = ClaudeAdapter::new().with_permission_channel(false);
    assert!(!ProviderAdapter::capabilities(&narrowed).contains(Capability::PermissionRequests));
}

#[tokio::test]
async fn probe_reports_scripted_version() {
    let dir = tempfile::tempdir().expect("tempdir");
    let stub = dir.path().join("claude-stub");
    std::fs::write(&stub, "#!/bin/sh\necho '9.9.9 (stub)'\n").expect("write stub");
    std::fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).expect("chmod");
    let adapter = ClaudeAdapter::with_program(&stub);
    // 刚写完的可执行文件在某些内核/文件系统上会短暂返回 `Text file busy`（写入者的
    // 描述符尚未完全释放，尤其是测试二进制并发 fork 时）。这是环境瞬态，不是探针错误：
    // 有界重试，绝不把 ETXTBSY 当成 Adapter 的失败。
    let mut attempts = 0;
    let version = loop {
        match ProviderAdapter::probe(&adapter).await {
            Ok(version) => break version,
            Err(ProviderError::Unavailable { detail }) if detail.contains("Text file busy") && attempts < 20 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(error) => panic!("probe: {error:?}"),
        }
    };
    assert_eq!(version.as_deref(), Some("9.9.9 (stub)"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn agent_exit_ends_stream_after_failed_turn_end() {
    use regia_protocol::event::{EventPayload, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::contract::{collect_turn_stream, drain_to_eof};
    use regia_providers::{SessionContext, TurnInput};

    let dir = tempfile::tempdir().expect("tempdir");
    let script = dir.path().join("crash.json");
    std::fs::write(
        &script,
        json!([{"match": "crash", "frames": [{"$delta": "partial"}, {"$crash": 3}]}]).to_string(),
    )
    .expect("script");
    let adapter = script_cli_adapter(&script);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start");
    let mut stream = session.take_stream().expect("stream");
    let turn = TurnId::new();
    session.send(turn, TurnInput::new("crash")).await.expect("send");
    let events = collect_turn_stream(&mut stream, turn, Duration::from_secs(30))
        .await
        .expect("turn ends with a terminal event");
    assert!(
        events
            .iter()
            .any(|event| matches!(event.payload(), EventPayload::Error { .. }))
    );
    assert!(matches!(
        events.iter().find_map(|event| match event.payload() {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        }),
        Some(TurnOutcome::Failed)
    ));
    // 进程退出后流必须自行结束，不需要显式 close。
    let trailing = drain_to_eof(&mut stream, Duration::from_secs(10))
        .await
        .expect("stream ends after the process exits");
    assert!(
        !trailing
            .iter()
            .any(|event| matches!(event.payload(), EventPayload::TurnEnd { .. })),
        "no extra TurnEnd may follow the failed one"
    );
    // 之后发送必须失败（进程已退出），而不是静默挂起。
    let next = TurnId::new();
    assert!(session.send(next, TurnInput::new("hello")).await.is_err());
}

// ---------------------------------------------------------------------------
// 回归测试：审查意见 #1/#2/#5/#7 的确定性时序。
//
// 每个用例都用 `scripted_cli.py` 精确编排帧的先后，不用 sleep 等状态；所有跨进程等待
// 都套 `tokio::time::timeout`，避免挂死。
// ---------------------------------------------------------------------------

mod regressions {
    use super::{fixture_dir, script_cli_adapter, scripted_cli};
    use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
    use regia_protocol::ids::{PermissionRequestId, TurnId};
    use regia_providers::claude::ClaudeAdapter;
    use regia_providers::contract::{collect_turn_stream, drain_to_eof};
    use regia_providers::{ProviderAdapter, ProviderError, SessionContext, TurnInput};
    use serde_json::{Value, json};
    use std::path::Path;
    use std::time::Duration;

    const WAIT: Duration = Duration::from_secs(30);

    /// 在 `dir` 的子目录里写脚本，返回一个「跑脚本 CLI」的 Adapter。
    ///
    /// 用 `sh -c 'exec python3 … "$@"' regia` 作入口：Adapter 追加的 claude 参数会进入
    /// `"$@"`，因此不需要生成临时可执行文件（在 FUSE 挂载上反复 exec 新写入的脚本会撞上
    /// `Text file busy`）。
    fn scripted(dir: &Path, script: Value) -> ClaudeAdapter {
        let dir = dir.join(format!("case-{}", regia_protocol::ids::TurnId::new()));
        std::fs::create_dir_all(&dir).expect("create case dir");
        let script_path = dir.join("script.json");
        std::fs::write(&script_path, script.to_string()).expect("write script");
        script_cli_adapter(&script_path)
    }

    fn outcomes(events: &[regia_providers::AdapterEvent]) -> Vec<TurnOutcome> {
        events
            .iter()
            .filter_map(|event| match event.payload() {
                EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
                _ => None,
            })
            .collect()
    }

    /// #5：CLI 收到答复后立即输出 result。PermissionResolved 必须先于同一回合的 TurnEnd。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permission_resolved_precedes_turn_end_when_result_follows_immediately() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([{
                "match": "need permission",
                "frames": [
                    {"$ask": {"tool_name": "Write", "input": {"file_path": "a.txt"},
                              "suggestions": [{"type": "setMode", "mode": "acceptEdits", "destination": "session"}]}},
                    {"$result": {"subtype": "success"}}
                ]
            }]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");

        // 读到 PermissionRequest。
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission within timeout")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        session
            .respond_permission(request_id, PermissionDecision::Allow)
            .await
            .expect("respond");

        let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends within timeout")
            .expect("turn ends");
        let resolved = rest
            .iter()
            .position(|event| matches!(event.payload(), EventPayload::PermissionResolved { .. }))
            .expect("PermissionResolved must be reported");
        let end = rest
            .iter()
            .position(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
            .expect("TurnEnd");
        assert!(
            resolved < end,
            "PermissionResolved (index {resolved}) must precede TurnEnd (index {end})"
        );
        assert_eq!(outcomes(&rest).last(), Some(&TurnOutcome::Completed));
    }

    /// #3：取消在 CLI 确认前进程退出 → cancel_turn 返回结构化错误，回合以 Failed 结束。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_before_confirmation_crash_reports_error_and_failed_turn_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([{
                "match": "long turn",
                // 永远不确认 interrupt，随即退出：取消无法被确认。
                "interrupt_mode": "ignore_until_exit",
                "frames": [{"$delta": "a"}, {"$sleep": 400}, {"$crash": 9}]
            }]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("long turn")).await.expect("send");
        // 等到回合真的开始产出（deterministic：首条增量）。
        let _first = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("first event within timeout")
            .expect("stream open");

        let cancel = tokio::time::timeout(WAIT, session.cancel_turn(turn))
            .await
            .expect("cancel returns within timeout");
        assert!(
            matches!(
                cancel,
                Err(ProviderError::Crashed { .. }) | Err(ProviderError::Unavailable { .. })
            ),
            "cancel without confirmation must be a structured error, got {cancel:?}"
        );

        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends within timeout")
            .expect("turn ends");
        assert!(
            events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::Error { code, .. } if code == "agent_crashed"))
        );
        assert_eq!(outcomes(&events), vec![TurnOutcome::Failed]);
        let trailing = drain_to_eof(&mut stream, WAIT).await.expect("stream ends");
        assert!(
            !trailing
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
        );
    }

    /// #2：stdin 写失败（CLI 先退出，下一帧写入 EPIPE）→ 统一收尾：
    /// 该回合得到归属自己的 Error 与唯一 `TurnEnd{Failed}`，随后 EOF。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn write_to_closed_stdin_fails_the_turn_and_ends_the_stream() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                // 回合中脚本直接退出，stdout 随之关闭；adapter 随后（或已入队）的写入失败。
                {"match": "first", "frames": [{"$delta": "hello"}, {"$crash": 7}]},
                {"match": "second", "frames": [{"$delta": "never"}]},
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let first = TurnId::new();
        // 写入与读取交错：即使写入在关闭前完成，读侧仍会以崩溃收尾。
        let sent = tokio::time::timeout(WAIT, session.send(first, TurnInput::new("first")))
            .await
            .expect("send must not hang");
        let tail = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT))
            .await
            .expect("stream ends within timeout")
            .expect("stream ends");

        if sent.is_ok() {
            // 已登记回合：必须有崩溃错误 + 唯一 Failed 终点。
            let ends: Vec<_> = tail
                .iter()
                .filter(|event| event.turn_id == Some(first) && matches!(event.payload(), EventPayload::TurnEnd { .. }))
                .collect();
            assert_eq!(ends.len(), 1, "exactly one TurnEnd for the failed turn: {tail:?}");
            assert!(matches!(
                ends[0].payload(),
                EventPayload::TurnEnd {
                    outcome: TurnOutcome::Failed,
                    ..
                }
            ));
            assert!(
                tail.iter()
                    .any(|event| event.turn_id == Some(first) && matches!(event.payload(), EventPayload::Error { .. }))
            );
        } else {
            // 写入失败被立即拒绝：回合未登记，不得凭空制造 TurnEnd。
            assert!(
                !tail.iter().any(
                    |event| event.turn_id == Some(first) && matches!(event.payload(), EventPayload::TurnEnd { .. })
                ),
                "a rejected send must not fabricate a TurnEnd: {tail:?}"
            );
        }
        // 进程已退出：后续 send 必须结构化失败（而不是挂起）。
        let second = TurnId::new();
        let again = tokio::time::timeout(WAIT, session.send(second, TurnInput::new("second")))
            .await
            .expect("second send must not hang");
        assert!(again.is_err(), "sending on a dead session must fail");
    }

    /// #5b：审批答复写入失败时不得宣布 PermissionResolved；回合以失败收场。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn permission_response_write_failure_reports_error_without_resolution() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([{
                "match": "need permission",
                // 发出审批请求后关闭 stdin 读端：答复写入直接失败（EPIPE），且永远没有
                // result；stdout 仍开着。关闭前先发一条可观测标记（`stdin-shutdown`），
                // 测试据此确定关读端已经发生，不靠 sleep 猜时序。
                "frames": [
                    {"$ask_then_shutdown": {"tool_name": "Write", "input": {"file_path": "a.txt"}}}
                ]
            }]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission within timeout")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        // 等脚本关掉 stdin 读端的可观测标记：之后答复写入必然失败（不用 sleep 猜时序）。
        // 标记会作为 NativeEvent 出现（它是无 message id 的独立增量，分类为文本增量时
        // 也会同时带上原始帧），因此两种形状都接受。
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("marker within timeout")
                .expect("stream open");
            let saw = match event.payload() {
                EventPayload::TextDelta { text } => text == "stdin-shutdown",
                EventPayload::NativeEvent { raw, .. } => raw.to_string().contains("stdin-shutdown"),
                _ => false,
            };
            if saw {
                break;
            }
        }
        let error = tokio::time::timeout(WAIT, session.respond_permission(request_id, PermissionDecision::Deny))
            .await
            .expect("respond must not hang")
            .expect_err("writing a response to a closed stdin must fail");
        assert!(
            matches!(error, ProviderError::Crashed { .. } | ProviderError::Unavailable { .. }),
            "write failure must be structured, got {error:?}"
        );

        // 回合收尾：恰好一个 Failed TurnEnd。审批从未写回，因此请求按回合终止失效，
        // PermissionResolved 不会出现。
        let tail = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT))
            .await
            .expect("stream ends")
            .expect("stream ends");
        let ends: Vec<_> = tail
            .iter()
            .filter(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
            .collect();
        assert_eq!(ends.len(), 1, "exactly one TurnEnd: {tail:?}");
        assert!(matches!(
            ends[0].payload(),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                ..
            }
        ));
        assert!(
            !tail
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::PermissionResolved { .. })),
            "a failed write must not announce PermissionResolved"
        );
    }

    /// #1/#3：CLI 暂停读 stdin（不崩溃），interrupt 永远得不到确认。
    ///
    /// 这是「上一回合在途中断拖住下一回合」的根源场景：适配层必须在确认超时后按失败
    /// 收尾，并把取消请求升级为结构化错误——绝不能无限挂起，也不能谎报 Cancelled。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unconfirmed_cancel_times_out_and_fails_the_turn_instead_of_hanging() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {
                    "match": "stall",
                    // 先停止读取再发可观测增量：测试等到 "a" 才发 cancel，此时 stdin 必已停读，
                    // interrupt 不会被回执。首帧 init 早于这两个帧，不能用作就绪信号。
                    "frames": [{"$close_stdin": true}, {"$delta": "a"}, {"$sleep": 60_000}]
                },
                {"match": "never", "frames": [{"$delta": "never"}]}
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("stall")).await.expect("send");
        // 就绪信号必须是 `$close_stdin` **之后**发出的帧：脚本在 init 之后、处理
        // `$close_stdin` 之前仍会读 stdin（并在下一个帧边界回执 interrupt）。只等 init
        // 就调用 cancel_turn 会让 interrupt 赶在停读前到达、被正常回执并产生 abort 结果，
        // 于是 `cancel_turn` 合理地返回 Ok——那是脚本时序问题，不是适配器违约。
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("readiness marker within timeout")
                .expect("stream open");
            if matches!(event.payload(), EventPayload::TextDelta { text } if text == "a") {
                break;
            }
        }

        // 适配层的确认上限是 20s；这里给 45s 的总预算，确保它自己先收尾。
        let started = std::time::Instant::now();
        let cancel = tokio::time::timeout(Duration::from_secs(45), session.cancel_turn(turn))
            .await
            .expect("cancel must return on its own, not hang");
        assert!(
            matches!(
                cancel,
                Err(ProviderError::Crashed { .. }) | Err(ProviderError::Unavailable { .. })
            ),
            "an unconfirmed cancel must surface as a structured error, got {cancel:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(40),
            "the adapter must time out on its own budget, not the test's"
        );

        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Failed]);
    }

    /// #1：上一回合自然完成时到达的延迟 cancel 不得取消下一回合。
    ///
    /// 第一回合结束后，脚本处于空闲：此时发出的 interrupt 会立刻被回执，但当前没有
    /// 活动回合，因此 `begin_cancel` 必须拒绝（NoActiveTurn），中断帧也绝不能落到下一回合。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn delayed_cancel_cannot_cancel_the_next_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {"match": "first", "frames": [{"$delta": "one"}]},
                {"match": "second", "frames": [{"$delta": "two"}, {"$delta": "three"}]}
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let first = TurnId::new();
        session.send(first, TurnInput::new("first")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, first, WAIT))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);

        // 回合已结束：取消必须被拒绝，且不产生任何中断帧。
        let late = tokio::time::timeout(WAIT, session.cancel_turn(first))
            .await
            .expect("cancel returns quickly");
        assert!(
            matches!(
                late,
                Err(ProviderError::NoActiveTurn) | Err(ProviderError::TurnNotRunning { .. })
            ),
            "cancel of a finished turn must be rejected, got {late:?}"
        );

        // 下一回合不受影响：正常完成，且没有 Cancelled。
        let second = TurnId::new();
        session
            .send(second, TurnInput::new("second"))
            .await
            .expect("send second");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, second, WAIT))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
    }

    /// #1：send 与 cancel 并发时，cancel 只能作用在校验时的那个回合。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn concurrent_send_and_cancel_stay_on_one_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {
                    "match": "slow",
                    "frames": [
                        {"$delta": "a"}, {"$sleep": 60}, {"$delta": "b"}, {"$sleep": 60},
                        {"$delta": "c"}, {"$sleep": 60}, {"$delta": "d"}, {"$sleep": 60},
                        {"$delta": "e"}, {"$sleep": 60}, {"$delta": "f"}, {"$sleep": 60},
                        {"$delta": "g"}, {"$sleep": 60}, {"$delta": "h"}, {"$sleep": 60},
                        {"$delta": "i"}, {"$sleep": 60}, {"$delta": "j"}, {"$sleep": 60}
                    ]
                },
                {"match": "after", "frames": [{"$delta": "done"}]}
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("slow")).await.expect("send");
        // 同时发起取消与一次（必然失败的）新回合。
        let (cancel, send_again) = tokio::join!(
            tokio::time::timeout(WAIT, session.cancel_turn(turn)),
            tokio::time::timeout(WAIT, session.send(TurnId::new(), TurnInput::new("after"))),
        );
        // 新回合要么被拒绝（TurnInProgress），要么在取消确认后才被接受；都不能成功插队。
        let send_again = send_again.expect("send returns");
        assert!(
            send_again.is_err() || matches!(cancel.as_ref(), Ok(Ok(()))),
            "a second turn must not start ahead of the in-flight cancel"
        );
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        // 无论取消是否成功，该回合只能有一个终止事件。
        assert_eq!(
            events
                .iter()
                .filter(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
                .count(),
            1
        );
        // 取消若成功，终态必须是 Cancelled（不能是 Completed）。
        if matches!(cancel, Ok(Ok(()))) {
            assert_eq!(outcomes(&events), vec![TurnOutcome::Cancelled]);
        }
    }

    /// #7（离线）：拒绝写文件的权限请求后，ToolUpdate 以 Failed 报告，回合正常结束。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn denied_write_reports_failed_tool_and_completes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([{
                "match": "write",
                "frames": [
                    {"$ask": {"tool_name": "Write", "input": {"file_path": "denied.txt", "content": "x"}}},
                    // 脚本按实际收到的 behavior 决定是否真写文件，并回传对应的工具结果。
                    {"$write_file_after_answer": {"path": "denied.txt", "content": "x"}},
                    {"$delta": "I could not write the file."}
                ]
            }]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("write a file")).await.expect("send");
        let request_id: PermissionRequestId = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission within timeout")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        session
            .respond_permission(request_id, PermissionDecision::Deny)
            .await
            .expect("deny");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
        assert!(events.iter().any(|event| matches!(
            event.payload(),
            EventPayload::ToolUpdate {
                status: regia_protocol::event::ToolStatus::Failed,
                ..
            }
        )));
        assert!(!dir.path().join("denied.txt").exists(), "denied write must not happen");
        assert!(events.iter().any(|event| matches!(
            event.payload(),
            EventPayload::PermissionResolved {
                decision: PermissionDecision::Deny,
                ..
            }
        )));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::FileChange { .. })),
            "a denied write must not report FileChange"
        );
    }

    /// 本轮 #6：同一脚本，允许时真的写文件并生成 FileChange；拒绝时不写、不生成。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn allow_and_deny_mirror_actual_file_state() {
        for (decision, expect_exists) in [(PermissionDecision::Allow, true), (PermissionDecision::Deny, false)] {
            let dir = tempfile::tempdir().expect("tempdir");
            let adapter = scripted(
                dir.path(),
                json!([{
                    "match": "write",
                    "frames": [
                        {"$ask": {"tool_name": "Write", "input": {"file_path": "probe.txt", "content": "ok"}}},
                        {"$write_file_after_answer": {"path": "probe.txt", "content": "ok"}}
                    ]
                }]),
            );
            let mut session = adapter
                .start_session(SessionContext::new(dir.path()))
                .await
                .expect("start");
            let mut stream = session.take_stream().expect("stream");
            let turn = TurnId::new();
            session.send(turn, TurnInput::new("write")).await.expect("send");
            let request_id: PermissionRequestId = loop {
                let event = tokio::time::timeout(WAIT, stream.recv())
                    .await
                    .expect("permission within timeout")
                    .expect("stream open");
                if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                    break *request_id;
                }
            };
            session.respond_permission(request_id, decision).await.expect("respond");
            let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
                .await
                .expect("turn ends")
                .expect("turn ends");
            assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
            let path = dir.path().join("probe.txt");
            assert_eq!(
                path.exists(),
                expect_exists,
                "{decision:?}: on-disk state must match the answer"
            );
            let change = events
                .iter()
                .find(|event| matches!(event.payload(), EventPayload::FileChange { .. }));
            assert_eq!(
                change.is_some(),
                expect_exists,
                "{decision:?}: FileChange must follow the confirmed result"
            );
            if let Some(change) = change {
                match change.payload() {
                    EventPayload::FileChange { path, kind } => {
                        assert!(path.ends_with("probe.txt"));
                        assert_eq!(*kind, regia_protocol::event::FileChangeKind::Add);
                    }
                    other => panic!("expected FileChange, got {other:?}"),
                }
                let native = change.native.as_ref().expect("native source");
                assert_eq!(native.raw["tool_use_result"]["type"], "create");
            }
        }
    }

    /// 本轮 #1：interrupt 已发出、回执前 CLI 自然成功 → 回合保持 Completed，
    /// `cancel_turn` 返回结构化错误（TurnNotRunning）；并且回执到达前下一回合的 `send`
    /// 一律 `TurnInProgress`（迟到帧绝不落到 B），回执到达后才开放。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn natural_result_before_interrupt_ack_is_not_cancelled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {
                    "match": "race",
                    // 已收到 interrupt 但先不回执（ack: false）：以自然成功结束本回合后
                    // 再延迟 800 ms 确认，模拟「结果已出、回执还在路上」的慢 CLI。
                    "interrupt_control": {
                        "ack": false, "end": false, "echo": false,
                        "subtype": "success", "is_error": false,
                        "hold_receipt_ms": 800
                    },
                    "frame_interrupts": true,
                    "frames": [
                        {"$delta": "a"}, {"$sleep": 100}, {"$delta": "b"},
                        {"$sleep": 100}, {"$delta": "c"}, {"$sleep": 100}, {"$delta": "d"}
                    ]
                },
                {"match": "next", "frames": [{"$delta": "next reply"}]}
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("race")).await.expect("send");
        let _first = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("first event")
            .expect("stream open");

        let cancel = tokio::time::timeout(WAIT, session.cancel_turn(turn))
            .await
            .expect("cancel must not hang");
        assert!(
            matches!(cancel, Err(ProviderError::TurnNotRunning { .. })),
            "a natural finish must surface as TurnNotRunning, got {cancel:?}"
        );

        // 该回合的终态由实际 result 决定。
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::Error { .. })),
            "a natural success must not be reported as an error"
        );

        // 回执还没到（脚本故意扣住 800 ms）：B 不得被发给 CLI。
        let next = TurnId::new();
        assert!(
            matches!(
                session.send(next, TurnInput::new("next")).await,
                Err(ProviderError::TurnInProgress { .. })
            ),
            "B must not be sent before A's interrupt receipt arrives"
        );

        // 回执到齐后槽位释放，B 正常完成。
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            match session.send(next, TurnInput::new("next")).await {
                Ok(()) => break,
                Err(ProviderError::TurnInProgress { .. }) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                Err(error) => panic!("next turn is accepted after the receipt: {error:?}"),
            }
        }
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, next, WAIT))
            .await
            .expect("next turn ends")
            .expect("next turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
    }

    /// 本轮 #1：真实中断路径仍然成立——回执已确认且 result 以中断收尾 → Cancelled + Ok。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn acknowledged_interrupt_is_cancelled() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {
                    "match": "long turn",
                    "frame_interrupts": true,
                    "frames": [
                        {"$delta": "a"}, {"$sleep": 100}, {"$delta": "b"}, {"$sleep": 100},
                        {"$delta": "c"}, {"$sleep": 100}, {"$delta": "d"}
                    ]
                },
                {"match": "after", "frames": [{"$delta": "still usable"}]}
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("long turn")).await.expect("send");
        let _first = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("first event")
            .expect("stream open");
        tokio::time::timeout(WAIT, session.cancel_turn(turn))
            .await
            .expect("cancel returns")
            .expect("acknowledged interrupt must confirm");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Cancelled]);

        let after = TurnId::new();
        session
            .send(after, TurnInput::new("after"))
            .await
            .expect("session stays usable after cancel");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, after, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
    }

    /// 本轮 #1：A 的 interrupt 已确认但 result 尚未到达 → 回合仍占用槽位，B 的 send 被拒绝；
    /// result 到达后 B 才能开始。这就是「A 的在途中断处理完毕前不开放 B」。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn next_turn_stays_closed_until_the_interrupted_turn_unwinds() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {
                    "match": "unwind",
                    "frame_interrupts": true,
                    // 回执马上到，但 CLI 还要跑完剩余帧才真正收尾。
                    "interrupt_control": {"ack": true, "end": false, "subtype": "error_during_execution"},
                    "frames": [
                        {"$delta": "a"}, {"$sleep": 400}, {"$delta": "b"},
                        {"$sleep": 400}, {"$delta": "c"}, {"$sleep": 400}, {"$delta": "d"}
                    ]
                },
                {"match": "next", "frames": [{"$delta": "next"}]}
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("unwind")).await.expect("send");
        let _first = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("first event")
            .expect("stream open");

        // 确认已到达但 A 还没收尾时，B 的 send 必须被拒绝（TurnInProgress）；
        // 取消则要等到 result 提交才返回。
        let next = TurnId::new();
        let early_send = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            session.send(next, TurnInput::new("next")).await
        };
        let (cancel, early) = tokio::join!(
            tokio::time::timeout(WAIT, session.cancel_turn(turn)),
            tokio::time::timeout(WAIT, early_send),
        );
        cancel
            .expect("cancel returns after the result, not on the ack")
            .expect("acknowledged interrupt is confirmed");
        assert!(
            matches!(
                early.expect("early send returns"),
                Err(ProviderError::TurnInProgress { .. })
            ),
            "B must not start while A's interrupt is still unwinding"
        );
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Cancelled]);

        session
            .send(next, TurnInput::new("next"))
            .await
            .expect("B is accepted once A unwound");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, next, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
    }

    /// 本轮 #2：审批答复入队后调用方丢弃 future，写入 EPIPE → 泵任务自行收尾：
    /// 事件流得到 `Error` + 当前回合唯一 `TurnEnd{Failed}`，随后 EOF，不依赖任何回执接收者。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn write_failure_finishes_the_turn_when_the_caller_drops_its_future() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([{
                "match": "need permission",
                "frames": [
                    {"$ask_then_shutdown": {"tool_name": "Write", "input": {"file_path": "a.txt"}}}
                ]
            }]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission within timeout")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        // 等脚本关掉 stdin 读端的可观测标记，确保答复写入必然失败。
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("marker within timeout")
                .expect("stream open");
            let saw = match event.payload() {
                EventPayload::TextDelta { text } => text == "stdin-shutdown",
                EventPayload::NativeEvent { raw, .. } => raw.to_string().contains("stdin-shutdown"),
                _ => false,
            };
            if saw {
                break;
            }
        }

        // 让答复入队，然后丢弃 future：没有任何调用方等待写入回执。
        // 第一次 poll 会完成「校验 + 入队」，随后返回 Pending（等待回执）；此后 drop。
        {
            let mut respond = Box::pin(session.respond_permission(request_id, PermissionDecision::Allow));
            let mut polled = false;
            std::future::poll_fn(|cx| {
                if !polled {
                    assert!(
                        respond.as_mut().poll(cx).is_pending(),
                        "write must be in flight, not already acknowledged"
                    );
                    polled = true;
                }
                std::task::Poll::Ready(())
            })
            .await;
            drop(respond);
        }
        // 给泵任务一次完整轮转，确保 EPIPE 已发生并已自行请求收尾。
        tokio::time::sleep(Duration::from_millis(100)).await;

        let tail = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT))
            .await
            .expect("stream must end without a caller awaiting the ack")
            .expect("stream ends");
        let ends: Vec<_> = tail
            .iter()
            .filter(|event| matches!(event.payload(), EventPayload::TurnEnd { .. }))
            .collect();
        assert_eq!(ends.len(), 1, "exactly one TurnEnd: {tail:?}");
        assert!(matches!(
            ends[0].payload(),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                ..
            }
        ));
        assert!(
            tail.iter()
                .any(|event| matches!(event.payload(), EventPayload::Error { .. })),
            "write failure must be reported before the terminal TurnEnd"
        );
    }

    /// 回执永远不到、但回合已经以 `result` 收尾：适配层不得无限占用槽位，也不得猜取消。
    ///
    /// 这是 `Unwinding` 的唯一出口：`result` 已提交（`TurnEnd` 早发出，且是唯一一个），
    /// 回执超时后补一个**会话级** `Error{interrupt_unacknowledged}`（`turn_id: None`），
    /// 然后关闭进程，消费者读到 EOF。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unacknowledged_receipt_times_out_as_a_session_level_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([{
                "match": "swallow",
                // 中断被吞掉也永不回执；回合随后以 abort 结果收尾。
                "interrupt_mode": "ignore_until_exit",
                "frame_interrupts": true,
                "interrupt_control": {
                    "ack": false, "end": false, "echo": false,
                    "subtype": "error_during_execution", "is_error": true,
                    "terminal_reason": "aborted_streaming"
                },
                "frames": [
                    {"$delta": "a"}, {"$sleep": 200}, {"$delta": "b"}, {"$sleep": 200},
                    {"$delta": "c"}, {"$sleep": 200}, {"$delta": "d"}
                ]
            }]),
        )
        // 生产值是 10 s；这里压到 400 ms，让测试保持秒级且仍走同一条分支。
        .with_receipt_timeout(Duration::from_millis(400));
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("swallow")).await.expect("send");
        let _first = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("first event")
            .expect("stream open");
        // 取消：回执被吞，只有 20 s 上限才是它的终点。
        let cancel = tokio::time::timeout(WAIT, session.cancel_turn(turn))
            .await
            .expect("cancel must return");
        assert!(
            cancel.is_err(),
            "an unacknowledged interrupt must not surface as Ok, got {cancel:?}"
        );

        // 该回合唯一的终点（按实际 result 决定，不是 Cancelled）。
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        // 中断被吞掉（脚本在 ignore 模式下不会给出 abort 结果），因此终态是自然完成。
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);

        // 超时后补一个会话级错误，然后 EOF。
        let tail = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT))
            .await
            .expect("stream closes")
            .expect("stream closes");
        assert!(
            tail.iter().any(|event| event.turn_id.is_none()
                && matches!(event.payload(), EventPayload::Error { code, .. }
                    if code == "interrupt_unacknowledged")),
            "a swallowed receipt must surface as a session-level error: {tail:?}"
        );
        assert!(
            !tail
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::TurnEnd { .. })),
            "the turn already ended; a second TurnEnd is forbidden: {tail:?}"
        );
    }

    /// 迟到帧归属：A 结束后、B 开始前到达的输出必须落在 A 上，绝不落到 B。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn frames_arriving_between_turns_are_attributed_to_the_finished_turn() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {
                    "match": "first",
                    // 自己发 result（不要再自动补一个），随后还在吐增量：
                    // 这些帧属于 A，不属于下一个回合。
                    "no_auto_result": true,
                    "frames": [
                        {"$delta": "in-turn"},
                        {"$result": {"subtype": "success", "is_error": false}},
                        {"$marker": "stray"}
                    ]
                },
                {"match": "second", "frames": [{"$delta": "second reply"}]}
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let first = TurnId::new();
        session.send(first, TurnInput::new("first")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, first, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);

        // 迟到的 marker 可能已被 collect 收进 events，也可能还在通道里：两种都必须归 A。
        let stray = match events
            .iter()
            .find(|event| matches!(event.payload(), EventPayload::TextDelta { text } if text == "stray"))
        {
            Some(event) => event.clone(),
            None => {
                let found = tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let event = stream.recv().await?;
                        if matches!(event.payload(), EventPayload::TextDelta { text } if text == "stray") {
                            return Some(event);
                        }
                    }
                })
                .await
                .expect("stray delta arrives");
                found.expect("stream stays open")
            }
        };
        assert_eq!(
            stray.turn_id,
            Some(first),
            "a frame between turns belongs to the finished turn"
        );

        // B 开始后，事件只能属于 B。
        let second = TurnId::new();
        session
            .send(second, TurnInput::new("second"))
            .await
            .expect("send second");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, second, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
    }

    /// 第四轮 #1（端到端）：CLI 撤回审批后提交 `Allow` 必须结构化失败，且文件不出现。
    ///
    /// 脚本按真机顺序发：assistant tool_use → `can_use_tool` → `control_cancel_request`
    /// （同一 request_id）→ `result/error_during_execution`。适配器必须在撤回时立即让审批
    /// 失效（`PermissionResolved{Deny}`），`respond_permission(Allow)` 返回
    /// `AlreadyDecided`，且不向 CLI 写回任何批准。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn withdrawn_approval_cannot_be_allowed_end_to_end() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([{
                "match": "withdraw",
                "no_auto_result": true,
                "frames": [
                    {"$ask_cancelled": {"tool_name": "Write", "input": {"file_path": "withdrawn.txt", "content": "x"}}},
                    {"$result": {"subtype": "error_during_execution", "is_error": true,
                                 "terminal_reason": "aborted_tools"}}
                ]
            }]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("withdraw")).await.expect("send");

        let mut request_id = None;
        let mut resolved = None;
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("event within timeout")
                .expect("stream open");
            match event.payload() {
                EventPayload::PermissionRequest { request_id: id, .. } => request_id = Some(*id),
                EventPayload::PermissionResolved {
                    request_id: id,
                    decision,
                } => {
                    resolved = Some((*id, *decision));
                }
                _ => {}
            }
            if resolved.is_some() {
                break;
            }
        }
        let request_id = request_id.expect("permission request");
        let (resolved_id, decision) = resolved.expect("withdrawal must be reported");
        assert_eq!(resolved_id, request_id);
        assert_eq!(
            decision,
            PermissionDecision::Deny,
            "a withdrawal must never be reported as an approval"
        );

        // 撤回之后：结构化错误，且绝不写回批准。
        let error = session
            .respond_permission(request_id, PermissionDecision::Allow)
            .await
            .expect_err("a withdrawn ask must not be answerable");
        assert!(
            matches!(error, ProviderError::AlreadyDecided { .. }),
            "unexpected error: {error:?}"
        );

        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Failed]);
        assert!(
            events.iter().all(|event| !matches!(
                event.payload(),
                EventPayload::PermissionResolved {
                    decision: PermissionDecision::Allow,
                    ..
                }
            )),
            "no Allow may ever be announced for a withdrawn ask"
        );
        assert!(
            !dir.path().join("withdrawn.txt").exists(),
            "the withdrawn write must not happen"
        );
    }

    /// 第四/五轮 #2（端到端）：A 的 hook 输出在 **B 输入之后** 才到达。
    ///
    /// 脚本：`hook_started(A)` → A 的 `result` → B 开始并收到输入 → 两个 `hook_response`
    /// （一个带 A 已登记的 `hook_id`，一个从未登记的 `hook_id`）→ B 的文本。
    ///
    /// 期望：已登记的仍归 A（不因 B 已开始而改归 B）；未登记的一律会话级（`None`），
    /// 绝不冒充正在运行的 B。
    ///
    /// 负向对照：`hook_owner` 若回落到「有活动回合就登记」，未登记的 `hook_response`
    /// 会带上 B 的 `turn_id`，本测试失败。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn late_hook_output_from_turn_a_is_not_attributed_to_b() {
        let dir = tempfile::tempdir().expect("tempdir");
        let adapter = scripted(
            dir.path(),
            json!([
                {
                    "match": "first",
                    "no_auto_result": true,
                    "frames": [
                        {"$hook": {"phase": "started", "hook_id": "hook-a1", "name": "Stop"}},
                        {"$result": {"subtype": "success", "is_error": false}}
                    ]
                },
                {
                    // 这些帧只在 B 的输入到达后才写出，因此 B 已经在运行。
                    "match": "second",
                    "frames": [
                        {"$hook": {"phase": "response", "hook_id": "hook-a1", "name": "Stop", "output": "late-a"}},
                        {"$hook": {"phase": "response", "hook_id": "hook-never-seen", "name": "Stop", "output": "orphan"}},
                        {"$delta": "second reply"}
                    ]
                }
            ]),
        );
        let mut session = adapter
            .start_session(SessionContext::new(dir.path()))
            .await
            .expect("start");
        let mut stream = session.take_stream().expect("stream");
        let first = TurnId::new();
        session.send(first, TurnInput::new("first")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, first, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);

        let second = TurnId::new();
        session
            .send(second, TurnInput::new("second"))
            .await
            .expect("send second");

        // 收集 B 直到它的 TurnEnd：迟到帧可能归属 A 或会话级，因此不能直接用
        // `collect_turn_stream`（它把 foreign turn 事件当作失败）。
        let mut late_a = None;
        let mut orphan = None;
        let mut b_events = Vec::new();
        let deadline = tokio::time::Instant::now() + WAIT;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = tokio::time::timeout(remaining, stream.recv())
                .await
                .expect("events keep arriving")
                .expect("stream stays open");
            if let EventPayload::NativeEvent { raw, .. } = event.payload()
                && raw["subtype"] == "hook_response"
            {
                match raw["output"].as_str() {
                    Some("late-a") => late_a = Some(event.turn_id),
                    Some("orphan") => orphan = Some(event.turn_id),
                    _ => {}
                }
            }
            let is_end = event.turn_id == Some(second) && matches!(event.payload(), EventPayload::TurnEnd { .. });
            b_events.push(event);
            if is_end {
                break;
            }
        }

        assert_eq!(
            late_a,
            Some(Some(first)),
            "a late frame carrying A's registered hook_id belongs to A, never to B"
        );
        assert_eq!(
            orphan,
            Some(None),
            "a hook_response whose hook_started was never seen is session-level, never B's output"
        );
        assert!(
            b_events.iter().all(|event| !matches!(
                event.payload(),
                EventPayload::NativeEvent { raw, .. }
                    if raw["subtype"] == "hook_response" && event.turn_id == Some(second)
            )),
            "B must not own any of A's hook output"
        );
        assert_eq!(
            outcomes(
                &b_events
                    .iter()
                    .filter(|event| event.turn_id == Some(second))
                    .cloned()
                    .collect::<Vec<_>>()
            ),
            vec![TurnOutcome::Completed]
        );
    }

    /// 脚本 CLI 仍能解析测试依赖的全部能力（防止 fixture 被裁剪后测试静默退化）。
    ///
    /// `shutdown_stdin` 是 #5b 的前提：只有读端真的关闭，答复写入才会失败；
    /// `ignore_until_exit` 是 #3 的前提：不确认取消，`cancel` 才能走到超时/崩溃分支；
    /// `hold_receipt_ms` 是「结果已出、回执在途」慢 CLI 的唯一构造方式；
    /// `no_auto_result` 让脚本自己控制 result 帧（否则自动补的那一个就是重复终点）。
    #[test]
    fn scripted_cli_accepts_extended_script() {
        let text = std::fs::read_to_string(fixture_dir().join("scripted_cli.py")).expect("read");
        for capability in [
            "close_stdin",
            "shutdown_stdin",
            "ask_then_shutdown",
            "marker",
            "ignore_until_exit",
            "write_file_after_answer",
            "frame_interrupts",
            "interrupt_control",
            "hold_receipt_ms",
            "no_auto_result",
            "$result",
            "ask_cancelled",
            "$hook",
            "tool_use_id",
        ] {
            assert!(text.contains(capability), "scripted CLI lost {capability}");
        }
    }

    /// `$close_stdin` 必须是同步屏障：停读之后到达的 interrupt 永远不被回执。
    ///
    /// 这是 `unconfirmed_cancel_*` 的前提。reader 线程在 20 ms 轮询里可能已经把
    /// interrupt 读进队列，若脚本随后仍在帧边界 `drain_controls`，就会「停读后还回执」，
    /// 测试得到的 `Ok(())` 便属于伪造回执。这里直接驱动脚本验证该语义。
    #[test]
    fn scripted_cli_never_acknowledges_an_interrupt_after_close_stdin() {
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("script.json");
        std::fs::write(
            &script,
            json!([{
                "match": "stall",
                "frames": [{"$close_stdin": true}, {"$delta": "a"}, {"$sleep": 800}]
            }])
            .to_string(),
        )
        .expect("write script");

        let mut child = Command::new("python3")
            .arg(scripted_cli())
            .arg("--script")
            .arg(&script)
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn scripted CLI");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"stall\"}}\n")
            .expect("send prompt");
        stdin.flush().expect("flush");

        let stdout = child.stdout.take().expect("stdout");
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        // 等到 `$close_stdin` **之后**的增量：此刻停读屏障已经完成。
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).expect("read") > 0, "script exited early");
            if line.contains("\"text\": \"a\"") || line.contains("\"text\":\"a\"") {
                break;
            }
        }

        stdin
            .write_all(
                b"{\"type\":\"control_request\",\"request_id\":\"irq-1\",\"request\":{\"subtype\":\"interrupt\"}}\n",
            )
            .expect("send interrupt");
        stdin.flush().expect("flush");

        // 读到本回合的 result 为止：期间不得出现针对 irq-1 的回执。
        let mut frames = Vec::new();
        loop {
            line.clear();
            assert!(reader.read_line(&mut line).expect("read") > 0, "script exited early");
            frames.push(line.clone());
            if line.contains("\"type\": \"result\"") || line.contains("\"type\":\"result\"") {
                break;
            }
        }
        let all = frames.join("");
        assert!(
            !all.contains("irq-1"),
            "a script that stopped reading must never acknowledge the interrupt: {all}"
        );
        assert!(
            !all.contains("control_response"),
            "no control response may follow close_stdin: {all}"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    /// 负向对照（审查 #6/D）：脚本 CLI 只接受显式的 `allow` / `deny`。
    ///
    /// 直接以 stdin 喂一个协议里不存在的 behavior（`allowForSession` 在控制协议里不是
    /// behavior，大小写拿错的 `Allow` 也不是），脚本必须**非零退出并在 stderr 报错**，
    /// 不得默认成 allow。
    #[test]
    fn scripted_cli_rejects_unusable_permission_behavior() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let dir = tempfile::tempdir().expect("tempdir");
        let script = dir.path().join("script.json");
        std::fs::write(
            &script,
            json!([{
                "match": "ask",
                "no_auto_result": true,
                "frames": [{"$ask": {"tool_name": "Write", "input": {}}}]
            }])
            .to_string(),
        )
        .expect("write script");

        let mut child = Command::new("python3")
            .arg(scripted_cli())
            .arg("--script")
            .arg(&script)
            .current_dir(dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn scripted CLI");
        let mut stdin = child.stdin.take().expect("stdin");
        stdin
            .write_all(b"{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"ask\"}}\n")
            .expect("send prompt");
        stdin.flush().expect("flush");

        // 等脚本发出 ask（它会阻塞在等答复上），再用非法 behavior 回复。
        let answer = |behavior: &str| {
            format!(
                "{{\"type\":\"control_response\",\"response\":{{\"subtype\":\"success\",\"request_id\":\"ask-1\",\"response\":{{\"behavior\":\"{behavior}\"}}}}}}\n"
            )
        };
        // 先读一行 stdout 确认它已经发过 ask，避免与启动竞争。
        {
            use std::io::{BufRead, BufReader};
            let stdout = child.stdout.take().expect("stdout");
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                assert!(reader.read_line(&mut line).expect("read") > 0, "script exited early");
                if line.contains("can_use_tool") {
                    break;
                }
            }
        }
        stdin
            .write_all(answer("allowForSession").as_bytes())
            .expect("write bad answer");
        stdin.flush().expect("flush");

        let status = child.wait().expect("wait for scripted CLI");
        let mut stderr = String::new();
        if let Some(mut handle) = child.stderr.take() {
            use std::io::Read;
            handle.read_to_string(&mut stderr).expect("read stderr");
        }
        assert!(
            !status.success(),
            "an unusable behavior must abort the script, got {status:?}"
        );
        assert!(
            stderr.contains("unusable behavior"),
            "the script must name the reason on stderr, got {stderr:?}"
        );
    }
}

#[cfg(target_os = "linux")]
#[path = "support/process_tree.rs"]
mod process_tree;

// Scenario: 关闭时终止并回收 Provider 进程组。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn close_terminates_term_ignoring_descendant() {
    use regia_protocol::event::EventPayload;
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    let pids = dir.path().join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    std::fs::write(
        &script,
        json!([{"match":"hello","frames":[{"$delta":"ready"}]}]).to_string(),
    )
    .unwrap();
    let args = vec![
        process_tree::wrapper().display().to_string(),
        pids.display().to_string(),
        scripted_cli().display().to_string(),
        "--script".into(),
        script.display().to_string(),
    ];
    let adapter = ClaudeAdapter::with_program("python3").with_args(args);
    let mut session = adapter.start_session(SessionContext::new(dir.path())).await.unwrap();
    let mut stream = session.take_stream().unwrap();
    session.send(TurnId::new(), TurnInput::new("hello")).await.unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), stream.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event.payload(), EventPayload::NativeSessionAssigned { .. }) {
            break;
        }
    }
    let (parent, descendant) = process_tree::read_pids(&pids);
    let _guard = process_tree::TreeGuard(parent, descendant);
    tokio::time::timeout(Duration::from_secs(10), session.close())
        .await
        .unwrap()
        .unwrap();
    process_tree::assert_stopped_and_reaped(parent, descendant).await;
}

// Scenario: leader 崩溃且孙进程持有 stdout 时仍须终止进程组。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn crashed_leader_with_inherited_stdout_still_kills_descendant() {
    use regia_protocol::event::{EventPayload, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    let pids = dir.path().join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    std::fs::write(
        &script,
        json!([{"match":"crash","frames":[{"$delta":"before-crash"},{"$crash":7}]}]).to_string(),
    )
    .unwrap();
    let args = vec![
        process_tree::wrapper().display().to_string(),
        pids.display().to_string(),
        scripted_cli().display().to_string(),
        "--script".into(),
        script.display().to_string(),
    ];
    let adapter = ClaudeAdapter::with_program("python3").with_args(args);
    let ctx = SessionContext::new(dir.path()).with_env("REGIA_TREE_INHERIT_STDOUT", "1");
    let mut session = adapter.start_session(ctx).await.unwrap();
    let mut stream = session.take_stream().unwrap();
    session.send(TurnId::new(), TurnInput::new("crash")).await.unwrap();
    let mut guard = None;
    let mut saw_text = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(8), stream.recv())
            .await
            .unwrap()
            .unwrap();
        match event.payload() {
            EventPayload::NativeSessionAssigned { .. } => {
                let (p, d) = process_tree::read_pids(&pids);
                guard = Some(process_tree::TreeGuard(p, d));
            }
            EventPayload::TextDelta { text } if text == "before-crash" => saw_text = true,
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(saw_text);
    let guard = guard.expect("init before crash");
    tokio::time::timeout(Duration::from_secs(8), session.close())
        .await
        .unwrap()
        .unwrap();
    process_tree::assert_stopped_and_reaped(guard.0, guard.1).await;
}

// Scenario: continuous descendant output cannot extend the drain deadline.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn chattering_descendant_cannot_extend_drain_deadline() {
    use regia_protocol::event::{EventPayload, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    let pids = dir.path().join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    std::fs::write(
        &script,
        json!([{"match":"crash","frames":[{"$delta":"before-crash"},{"$crash":7}]}]).to_string(),
    )
    .unwrap();
    let args = vec![
        process_tree::wrapper().display().to_string(),
        pids.display().to_string(),
        scripted_cli().display().to_string(),
        "--script".into(),
        script.display().to_string(),
    ];
    let adapter = ClaudeAdapter::with_program("python3").with_args(args);
    let ctx = SessionContext::new(dir.path())
        .with_env("REGIA_TREE_INHERIT_STDOUT", "1")
        .with_env("REGIA_TREE_CHATTER", "1");
    let mut session = adapter.start_session(ctx).await.unwrap();
    let mut stream = session.take_stream().unwrap();
    session.send(TurnId::new(), TurnInput::new("crash")).await.unwrap();
    let mut guard = None;
    let mut saw_text = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(8), stream.recv())
            .await
            .unwrap()
            .unwrap();
        match event.payload() {
            EventPayload::NativeSessionAssigned { .. } => {
                let (p, d) = process_tree::read_pids(&pids);
                guard = Some(process_tree::TreeGuard(p, d));
            }
            EventPayload::TextDelta { text } if text == "before-crash" => saw_text = true,
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(saw_text);
    let guard = guard.expect("init before crash");
    tokio::time::timeout(Duration::from_secs(8), session.close())
        .await
        .unwrap()
        .unwrap();
    process_tree::assert_stopped_and_reaped(guard.0, guard.1).await;
}

#[tokio::test]
async fn error_result_finishes_once_and_session_accepts_next_turn() {
    use regia_protocol::event::{EventPayload, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    std::fs::write(
        &script,
        json!([
            {"match":"first", "frames":[{"$result":{"subtype":"error_during_execution","is_error":true}}]},
            {"match":"second", "frames":[{"$delta":"ok"}]}
        ])
        .to_string(),
    )
    .unwrap();
    let mut session = script_cli_adapter(&script)
        .start_session(SessionContext::new(dir.path()))
        .await
        .unwrap();
    let mut stream = session.take_stream().unwrap();
    session.send(TurnId::new(), TurnInput::new("first")).await.unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), stream.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(
            event.payload(),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                ..
            }
        ) {
            break;
        }
    }
    session.send(TurnId::new(), TurnInput::new("second")).await.unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), stream.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(
            event.payload(),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Completed,
                ..
            }
        ) {
            break;
        }
    }
    session.close().await.unwrap();
}

// Scenario: force termination may race a graceful close.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn force_terminate_races_close_and_reaps_descendant() {
    use regia_protocol::event::EventPayload;
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("script.json");
    let pids = dir.path().join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    std::fs::write(
        &script,
        json!([{"match":"hello","frames":[{"$delta":"ready"}]}]).to_string(),
    )
    .unwrap();
    let args = vec![
        process_tree::wrapper().display().to_string(),
        pids.display().to_string(),
        scripted_cli().display().to_string(),
        "--script".into(),
        script.display().to_string(),
    ];
    let adapter = ClaudeAdapter::with_program("python3").with_args(args);
    let mut session = adapter.start_session(SessionContext::new(dir.path())).await.unwrap();
    let mut stream = session.take_stream().unwrap();
    session.send(TurnId::new(), TurnInput::new("hello")).await.unwrap();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), stream.recv())
            .await
            .unwrap()
            .unwrap();
        if matches!(event.payload(), EventPayload::NativeSessionAssigned { .. }) {
            break;
        }
    }
    let (parent, descendant) = process_tree::read_pids(&pids);
    let _guard = process_tree::TreeGuard(parent, descendant);
    let (closed, forced) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(session.close(), session.force_terminate())
    })
    .await
    .unwrap();
    closed.unwrap();
    forced.unwrap();
    process_tree::assert_stopped_and_reaped(parent, descendant).await;
}

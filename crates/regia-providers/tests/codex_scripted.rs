//! 用脚本化 App Server 跑完整契约套件与回归测试：不需要网络、登录态或真实 codex。
//!
//! 脚本 CLI 位于 `tests/fixtures/codex/scripted_app_server.py`，按回合脚本输出与真实
//! `codex app-server` 0.169.0 相同形状的帧（响应 / 通知 / 服务端审批请求），因此这里的
//! 断言与 `codex_live.rs` 的 live 检查共用同一套不变式。
//!
//! 时序全部由脚本决定（帧顺序、审批决策、崩溃点、EOF 位置），不用 `sleep` 等状态；
//! 所有跨进程等待都套 `tokio::time::timeout`。

use regia_providers::codex::{CodexAdapter, CodexConfig};
use regia_providers::contract::{
    ContractScenario, ContractSubject, PermissionExpectation, PreparedSubject, ScenarioReport, run_contract,
};
use regia_providers::{Capability, ProviderAdapter};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::Duration;

fn fixture_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex")
}

fn scripted_cli() -> PathBuf {
    fixture_dir().join("scripted_app_server.py")
}

/// 一个用例的脚本与帧日志。
struct Case {
    dir: PathBuf,
    script: PathBuf,
    log: PathBuf,
}

impl Case {
    fn new(root: &Path, name: &str, script: Value) -> Self {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).expect("create case dir");
        let script_path = dir.join("script.json");
        std::fs::write(&script_path, script.to_string()).expect("write script");
        let log = dir.join("frames.jsonl");
        Self {
            dir,
            script: script_path,
            log,
        }
    }

    /// 一个跑脚本 App Server 的 Adapter。
    ///
    /// 用 `sh -c 'exec python3 … "$@"' regia` 作入口：Adapter 追加的 `app-server` 参数
    /// 会进入 `"$@"`，`probe()` 的 `--version` 也一样（脚本对它单独作答）。
    fn adapter(&self) -> CodexAdapter {
        CodexAdapter::with_config(CodexConfig {
            program: "/bin/sh".to_owned(),
            args: vec![
                "-c".to_owned(),
                format!(
                    "exec python3 '{}' --script '{}' --log '{}' \"$@\"",
                    scripted_cli().display(),
                    self.script.display(),
                    self.log.display()
                ),
                "regia".to_owned(),
            ],
            request_timeout: Duration::from_secs(20),
            cancel_confirm_timeout: Duration::from_secs(20),
            ..CodexConfig::default()
        })
    }

    fn cwd(&self) -> PathBuf {
        self.dir.join("cwd")
    }

    /// 脚本记录下的全部帧（`in` = 客户端发给服务端）。
    fn frames(&self) -> Vec<(String, Value)> {
        let text = std::fs::read_to_string(&self.log).unwrap_or_default();
        text.lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| {
                let value: Value = serde_json::from_str(line).expect("log line is JSON");
                (
                    value.get("dir").and_then(Value::as_str).unwrap_or_default().to_owned(),
                    value.get("frame").cloned().unwrap_or(Value::Null),
                )
            })
            .collect()
    }

    /// 等待一条满足条件的出站帧（Adpater 的写入是异步的，日志可能稍后落地）。
    async fn wait_for_sent(&self, predicate: impl Fn(&Value) -> bool) -> Value {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(frame) = self.sent().into_iter().find(|frame| predicate(frame)) {
                return frame;
            }
            if std::time::Instant::now() >= deadline {
                panic!(
                    "timed out waiting for the expected outbound frame; log: {:?}",
                    self.sent()
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// 客户端写给服务端的所有帧。
    fn sent(&self) -> Vec<Value> {
        self.frames()
            .into_iter()
            .filter(|(dir, _)| dir == "in")
            .map(|(_, frame)| frame)
            .collect()
    }
}

fn with_cwd(case: &str, script: Value) -> (tempfile::TempDir, Case) {
    let temp = tempfile::tempdir().expect("tempdir");
    let case = Case::new(temp.path(), case, script);
    std::fs::create_dir_all(case.cwd()).expect("create cwd");
    (temp, case)
}

const WAIT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// 契约套件
// ---------------------------------------------------------------------------

/// 每个契约场景一个脚本；`match` 决定回合与提示词的对应关系。
fn script_for(scenario: ContractScenario) -> Value {
    match scenario {
        ContractScenario::Streaming => json!({
            "turns": [{
                "match": "stream please",
                "frames": [{"delta": "Strea"}, {"delta": "ming "}, {"delta": "incre"}, {"delta": "ments"}]
            }]
        }),
        ContractScenario::MultiTurn => json!({
            "turns": [
                {"match": "first", "frames": [{"delta": "first reply"}]},
                {"match": "second", "frames": [{"delta": "second reply"}]}
            ]
        }),
        ContractScenario::Cancel => json!({
            "turns": [
                {
                    // 回合比 cancel_grace 长：取消必须在回合进行中到达。
                    "match": "long turn",
                    "frames": [
                        {"delta": "a"}, {"sleep": 150},
                        {"delta": "b"}, {"sleep": 150},
                        {"delta": "c"}, {"sleep": 150},
                        {"delta": "d"}, {"sleep": 150},
                        {"delta": "e"}, {"sleep": 150},
                        {"delta": "f"}, {"sleep": 150},
                        {"delta": "g"}, {"sleep": 150},
                        {"delta": "h"}, {"sleep": 150},
                        {"delta": "i"}
                    ]
                },
                {"match": "after cancel", "frames": [{"delta": "after cancel"}]}
            ]
        }),
        ContractScenario::Crash => json!({
            "turns": [{"match": "crash", "frames": [{"delta": "partial"}, {"crash": 3}]}]
        }),
        ContractScenario::Error => json!({
            "turns": [{
                "match": "fail",
                // 致命错误先以 `error` 通知到达（willRetry=false），随后回合以 failed 收尾。
                "frames": [
                    {"delta": "about to fail"},
                    {"error": "scripted failure", "code": "scriptedError"},
                    {"end": "failed"}
                ],
                "end": "failed",
                "error": {"message": "scripted failure", "codexErrorInfo": "scriptedError"}
            }]
        }),
        ContractScenario::Permission => json!({
            "turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 100,
                        "params": {
                            "command": "printf 'hi' > note.txt",
                            "cwd": "/tmp/scripted",
                            "availableDecisions": ["accept", "acceptForSession", "decline", "cancel"]
                        },
                        "on_decision": {
                            "accept": [
                                {"delta": "allowed"},
                                {"write_file": {"path": "note.txt", "content": "hi"}},
                                {
                                    "item_completed": {
                                        "type": "commandExecution",
                                        "id": "exec-approved",
                                        "command": "printf 'hi' > note.txt",
                                        "status": "completed",
                                        "aggregatedOutput": "permission-ok\n",
                                        "exitCode": 0
                                    }
                                }
                            ],
                            "cancel": [{"delta": "denied"}]
                        }
                    }
                }]
            }]
        }),
        ContractScenario::WorkingDirectory => json!({
            "turns": [{"match": "pwd", "frames": [{"pwd": true}]}]
        }),
        ContractScenario::Steering => json!({
            "turns": [{
                "match": "first",
                "frames": [{"delta": "a"}, {"sleep": 100}, {"delta": "b"}, {"sleep": 100}, {"delta": "c"}],
                "on_steer": [{"echo_steer": true}]
            }]
        }),
        ContractScenario::NativeAssignment => json!({
            "turns": [
                {"match": "hello", "frames": [{"delta": "hello"}]},
                {"match": "continue", "frames": [{"delta": "continued"}]}
            ]
        }),
        ContractScenario::UnknownEvent => json!({
            "turns": [{
                "match": "emit something unknown",
                "frames": [
                    {"notify": {"method": "future/event", "params": {"detail": "unmodelled"}}},
                    {"delta": "after unknown"}
                ]
            }]
        }),
        _ => json!({
            "turns": [{"match": "", "frames": [{"delta": "hello"}]}]
        }),
    }
}

#[derive(Debug)]
struct ScriptedSubject {
    root: PathBuf,
    version: Option<String>,
}

impl ContractSubject for ScriptedSubject {
    fn provider_id(&self) -> &str {
        "codex"
    }

    fn cwd(&self) -> PathBuf {
        self.root.clone()
    }

    fn adapter(&self, scenario: ContractScenario) -> Box<dyn ProviderAdapter> {
        let case = Case::new(
            &self.root,
            &format!("scenario-{}", scenario.as_str()),
            script_for(scenario),
        );
        let adapter = case.adapter();
        // 版本显式给定：能力按已验证版本声明，与 live 的 probe 结果一致。
        let mut config = adapter.config().clone();
        config.version = self.version.as_deref().and_then(regia_providers::codex::Version::parse);
        // 会话 cwd 就是契约给的 `cwd()`；脚本进程以它为工作目录启动，`pwd` 帧直接输出它。
        Box::new(CodexAdapter::with_config(config))
    }

    fn supports_scenario(&self, _scenario: ContractScenario) -> bool {
        // 脚本 App Server 能精确注入未知帧与崩溃，也能确认取消与审批。
        true
    }

    fn cancel_grace(&self) -> Duration {
        Duration::from_millis(200)
    }

    fn permission_expectation(&self) -> Option<PermissionExpectation> {
        // 脚本 App Server 在拿到 `accept` 后真的写文件并输出固定片段；拒绝时不写。
        Some(
            PermissionExpectation::new()
                .with_allowed_output("permission-ok")
                .with_allowed_path("note.txt")
                .with_denied_path("note.txt"),
        )
    }

    fn prepare(&self, scenario: ContractScenario) -> PreparedSubject {
        PreparedSubject::new(self.adapter(scenario))
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn codex_contract_against_scripted_app_server() {
    let temp = tempfile::tempdir().expect("tempdir");
    let subject = ScriptedSubject {
        root: temp.path().to_path_buf(),
        version: Some("0.169.0".to_owned()),
    };
    let reports = match run_contract(&subject).await {
        Ok(reports) => reports,
        Err(error) => panic!("scripted codex violated the contract:\n{error}"),
    };
    let failed: Vec<&ScenarioReport> = reports
        .iter()
        .filter(|report| !matches!(report, ScenarioReport::Passed(_)))
        .collect();
    assert!(failed.is_empty(), "unexpected non-passing scenarios: {failed:?}");
}

#[tokio::test]
async fn capabilities_follow_the_verified_version() {
    let temp = tempfile::tempdir().expect("tempdir");
    let case = Case::new(temp.path(), "caps", json!({"turns": []}));
    let base = case.adapter();

    // 未验证版本：不声明 steering（能力矩阵按版本收窄）。
    for expected in [
        Capability::Resume,
        Capability::Cancel,
        Capability::PermissionRequests,
        Capability::Usage,
        Capability::Reasoning,
    ] {
        assert!(base.capabilities().contains(expected), "missing {expected}");
    }
    assert!(!base.capabilities().contains(Capability::Steering));

    // 已验证版本 >= 0.169.0：声明 steering。
    let mut config = base.config().clone();
    config.version = Some(regia_providers::codex::Version::new(0, 169, 0));
    let verified = CodexAdapter::with_config(config);
    assert!(verified.capabilities().contains(Capability::Steering));

    // 更旧的版本：不声明。
    let mut config = base.config().clone();
    config.version = Some(regia_providers::codex::Version::new(0, 168, 9));
    assert!(
        !CodexAdapter::with_config(config)
            .capabilities()
            .contains(Capability::Steering)
    );
}

mod regressions {
    use super::{Case, WAIT, with_cwd};
    use regia_protocol::event::{EventPayload, PermissionDecision, ToolStatus, TurnOutcome};
    use regia_protocol::ids::{PermissionRequestId, TurnId};
    use regia_providers::codex::CodexAdapter;
    use regia_providers::contract::{collect_turn_stream, drain_to_eof};
    use regia_providers::{ProviderAdapter, ProviderError, SessionContext, TurnInput};
    use serde_json::{Value, json};
    use std::time::Duration;

    // -- 辅助 -------------------------------------------------------------

    fn text_of(events: &[regia_providers::AdapterEvent]) -> String {
        events
            .iter()
            .filter_map(|event| match event.payload() {
                EventPayload::TextDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect()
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

    async fn start(adapter: &CodexAdapter, cwd: &std::path::Path) -> regia_providers::Session {
        adapter
            .start_session(SessionContext::new(cwd))
            .await
            .expect("start session")
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancellation_rejected_when_command_queue_is_closed() {
        let (_temp, case) = with_cwd("cancel-after-close", json!({"turns": []}));
        let adapter = case.adapter();
        let session = start(&adapter, &case.cwd()).await;
        session.close().await.unwrap();
        assert!(matches!(
            session.cancel_turn(TurnId::new()).await,
            Err(ProviderError::CancelNotRegistered { .. })
        ));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn oversized_native_frame_before_start_response_reports_overflow() {
        let (_temp, case) = with_cwd(
            "native-frame-overflow",
            json!({"turns": [{"match": "hello", "before_start_response": [
                {"delta": "x".repeat(16_384)}
            ]}]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let stream = session.take_stream().expect("stream");
        stream.set_limits(128, 4096);
        let mut overflow = stream.overflow_receiver();
        let send = session.send(TurnId::new(), TurnInput::new("hello"));
        let _ = tokio::time::timeout(WAIT, send).await.expect("start must not hang");
        tokio::time::timeout(WAIT, overflow.wait_for(Option::is_some))
            .await
            .expect("native overflow must be reported")
            .expect("overflow channel open");
    }

    /// #6：`turn/start` 响应之前到达的旧回合帧（恢复后服务端补发）不得卡住队列。
    ///
    /// 脚本先发出**上一条已结束回合**的 `thread/tokenUsage/updated`，再发 `turn/start` 的
    /// 响应与当前回合的增量。旧用量帧不归属任何进行中的回合，必须被丢弃；否则它会占住
    /// 队首，当前回合的增量与终止事件会被永久卡住（这里会超时）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_frames_before_turn_start_response_do_not_block_the_queue() {
        let (_temp, case) = with_cwd(
            "stale-before-response",
            json!({
                "turns": [{
                    "match": "hello",
                    "before_start_response": [
                        {"notify": {
                            "method": "thread/tokenUsage/updated",
                            "params": {
                                "threadId": "thread-scripted",
                                "turnId": "turn-finished",
                                "tokenUsage": {"last": {"inputTokens": 1, "outputTokens": 1}}
                            }
                        }},
                        {"delta": "before-response"}
                    ],
                    "frames": [{"delta": "current"}]
                }]
            }),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn must not stall behind a stale frame")
            .expect("turn ends");
        let text = text_of(&events);
        assert!(text.contains("current"), "current turn output missing: {text:?}");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
    }

    /// #6：EOF 之前先排空可归属的帧。脚本发完增量后直接关闭 stdout（没有 `turn/completed`）。
    ///
    /// 已到达的增量必须被读出，随后回合以 `Failed` 收尾，且流自行结束。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn frames_before_eof_are_drained_before_the_turn_is_failed() {
        let (_temp, case) = with_cwd(
            "eof-after-frames",
            json!({"turns": [{"match": "hello", "frames": [{"delta": "a"}, {"delta": "b"}, {"close_stdout": true}]}]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends within timeout")
            .expect("turn ends");
        assert_eq!(text_of(&events), "ab", "frames before EOF must be drained");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Failed]);
        let trailing = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT))
            .await
            .expect("stream ends")
            .expect("stream ends");
        assert!(
            !trailing
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::TurnEnd { .. })),
            "no second TurnEnd may follow"
        );
    }

    /// #1：`turn/start` 响应丢失（进程退出）时回合以 Failed 收尾，槽位不泄漏，无第二个 TurnEnd。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn missing_turn_start_response_fails_the_turn_without_leaking_the_slot() {
        let (_temp, case) = with_cwd(
            "no-start-response",
            // `before_start_response` 里崩溃：`turn/start` 永远没有响应。
            json!({"turns": [{"match": "hello", "before_start_response": [{"crash": 5}]}]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        let sent = tokio::time::timeout(WAIT, session.send(turn, TurnInput::new("hello"))).await;
        // 进程在响应前退出：`send` 要么直接报错，要么回合以 Failed 收尾。
        if let Ok(Ok(())) = sent {
            let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
                .await
                .expect("turn ends")
                .expect("turn ends");
            assert_eq!(outcomes(&events), vec![TurnOutcome::Failed]);
        }
        // 之后不可能再有回合：会话已停止。
        let next = TurnId::new();
        assert!(
            session.send(next, TurnInput::new("hello")).await.is_err(),
            "a stopped session must not accept new turns"
        );
    }

    /// #2：取消只有在服务端确认（回合以 `interrupted` 收尾）后才返回 Ok。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_returns_ok_only_after_the_server_confirms() {
        let (_temp, case) = with_cwd(
            "cancel-confirmed",
            json!({"turns": [{
                "match": "long turn",
                "interrupt": {"respond": true, "status": "interrupted"},
                "frames": [{"delta": "a"}, {"sleep": 400}, {"delta": "b"}, {"sleep": 400}, {"delta": "c"}]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("long turn")).await.expect("send");
        // 确定性同步点：首条增量意味着回合已经开始（会话级事件可能先到）。
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("first event")
                .expect("stream open");
            if matches!(event.payload(), EventPayload::TextDelta { .. }) {
                break;
            }
        }

        let cancel = tokio::time::timeout(WAIT, session.cancel_turn(turn))
            .await
            .expect("cancel returns");
        assert_eq!(cancel, Ok(()));

        let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&rest), vec![TurnOutcome::Cancelled]);
        // 重复取消：回合已结束，必须返回结构化错误而不是 Ok。
        match session.cancel_turn(turn).await {
            Err(ProviderError::TurnNotRunning { turn_id }) => assert_eq!(turn_id, turn),
            other => panic!("second cancel must fail with TurnNotRunning, got {other:?}"),
        }
        // 服务端确实收到了 `turn/interrupt`，且带上正确的 turn id。
        let interrupts: Vec<Value> = case
            .sent()
            .into_iter()
            .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("turn/interrupt"))
            .collect();
        assert_eq!(interrupts.len(), 1, "expected exactly one interrupt: {interrupts:?}");
        assert_eq!(interrupts[0]["params"]["turnId"], json!("turn-1"));
    }

    /// #2：中断确认前进程退出 → `cancel_turn` 返回结构化错误，回合以 Failed 结束。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_without_confirmation_crash_reports_error_and_failed_turn_end() {
        let (_temp, case) = with_cwd(
            "cancel-crash",
            json!({"turns": [{
                "match": "long turn",
                // 不确认 interrupt，随后崩溃：取消无法被确认。
                "interrupt": {"respond": false},
                "frames": [{"delta": "a"}, {"sleep": 400}, {"crash": 9}]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("long turn")).await.expect("send");
        let _first = tokio::time::timeout(WAIT, stream.recv())
            .await
            .expect("first event")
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
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Failed]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::Error { .. })),
            "crash must be reported as an Error event"
        );
    }

    /// #1：`turn/start` 回包**之前**的取消，其 future 被丢弃后仍然会发出唯一中断。
    ///
    /// 旧实现把「补发中断」放在取消 future 自己身上：future 被 drop 就再也没人写
    /// `turn/interrupt`，重试又只能等超时，回合最终被标成 `Failed`。现在事务归 Pump，
    /// `turn/start` 回包抵达时由 Pump 补发一次中断。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_cancel_dropped_before_turn_start_still_writes_one_interrupt() {
        let (_temp, case) = with_cwd(
            "dropped-cancel",
            json!({"turns": [{
                "match": "long turn",
                "interrupt": {"respond": true, "status": "interrupted"},
                // 把 `turn/start` 的回包推迟，制造「取消早于原生 id」的真实窗口。
                "before_start_response": [{"delta": "a"}, {"sleep": 400}],
                "frames": [{"sleep": 800}, {"delta": "b"}]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        // 丢弃 `send` 的 future：回合槽位已登记，但原生 id 还没回来。
        {
            let send = session.send(turn, TurnInput::new("long turn"));
            let _ = tokio::time::timeout(Duration::from_millis(60), send).await;
        }
        // 在原生 id 未知时取消，并立刻丢弃这个 future。
        {
            let cancel = session.cancel_turn(turn);
            let _ = tokio::time::timeout(Duration::from_millis(20), cancel).await;
        }
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(
            outcomes(&events),
            vec![TurnOutcome::Cancelled],
            "the transactional cancel must survive a dropped future"
        );
        let interrupts = case
            .sent()
            .into_iter()
            .filter(|frame| frame.get("method").and_then(Value::as_str) == Some("turn/interrupt"))
            .count();
        assert_eq!(interrupts, 1, "exactly one interrupt may be written");
    }

    /// #1：`turn/interrupt` 被服务端拒绝时，并发取消收到**同一个**错误（状态不分裂）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rejected_interrupt_fails_every_waiter_with_the_same_error() {
        let (_temp, case) = with_cwd(
            "cancel-rejected",
            json!({"turns": [{
                "match": "long turn",
                // 服务端明确拒绝中断（JSON-RPC 错误），且回合继续运行。
                "interrupt": {"reject": true},
                "frames": [{"delta": "a"}, {"sleep": 1500}, {"delta": "b"}]
            }]}),
        );
        let mut config = case.adapter().config().clone();
        // 让「中断被拒绝」很快发生：脚本对未配置 respond 的 interrupt 回错误。
        config.cancel_confirm_timeout = Duration::from_secs(20);
        let adapter = CodexAdapter::with_config(config);
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("long turn")).await.expect("send");
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("first event")
                .expect("stream open");
            if matches!(event.payload(), EventPayload::TextDelta { .. }) {
                break;
            }
        }
        let (first, second) = tokio::join!(
            tokio::time::timeout(WAIT, session.cancel_turn(turn)),
            tokio::time::timeout(WAIT, session.cancel_turn(turn)),
        );
        let first = first.expect("first cancel returns");
        let second = second.expect("second cancel returns");
        assert_eq!(
            format!("{first:?}"),
            format!("{second:?}"),
            "concurrent cancels must observe the same verdict: {first:?} vs {second:?}"
        );
        assert!(first.is_err(), "a rejected interrupt is an error, got {first:?}");
    }

    /// #1/#2：调用方 drop `send` 的 future 之后，回合槽位仍属于 Pump。
    ///
    /// 第二次 `send` 必须得到 `TurnInProgress`（而不是第二个回合），随后第一个回合正常结束。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dropping_the_send_future_does_not_leak_the_turn_slot() {
        let (_temp, case) = with_cwd(
            "dropped-send",
            json!({"turns": [{"match": "hello", "frames": [{"sleep": 200}, {"delta": "hello"}]}]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let first = TurnId::new();
        {
            let send = session.send(first, TurnInput::new("hello"));
            let polled = tokio::time::timeout(Duration::from_millis(30), send).await;
            // 超时 = future 被 drop；无论是否已提交，槽位都不能泄漏。
            let _ = polled;
        }
        let second = tokio::time::timeout(WAIT, session.send(TurnId::new(), TurnInput::new("hello"))).await;
        match second {
            Ok(Err(ProviderError::TurnInProgress { turn_id })) => assert_eq!(turn_id, first),
            Ok(Ok(())) => panic!("a second turn must not start while the first is active"),
            other => panic!("unexpected second send result: {other:?}"),
        }
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, first, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
    }

    /// #4：审批响应的 id 与决策值原样送达服务端，`Allow` 走 `accept`。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_response_reaches_the_server_with_the_right_id_and_decision() {
        let (_temp, case) = with_cwd(
            "approval-allow",
            json!({"turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 7,
                        "params": {"command": "ls", "availableDecisions": ["accept", "decline"]},
                        "on_decision": {"accept": [
                            {"item_completed": {"type": "commandExecution", "id": "exec-1",
                                                "status": "completed", "aggregatedOutput": "allowed"}},
                            {"delta": "allowed"}
                        ]}
                    }
                }]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission request within timeout")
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
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&rest), vec![TurnOutcome::Completed]);

        let answers: Vec<Value> = case
            .sent()
            .into_iter()
            .filter(|frame| frame.get("id") == Some(&json!(7)) && frame.get("method").is_none())
            .collect();
        assert_eq!(
            answers.len(),
            1,
            "expected exactly one answer to approval 7: {answers:?}"
        );
        assert_eq!(answers[0]["result"], json!({"decision": "accept"}));
        assert!(
            rest.iter().any(|event| matches!(
                event.payload(),
                EventPayload::ToolUpdate {
                    status: ToolStatus::Completed,
                    ..
                }
            )),
            "accepted command must report a completed tool update"
        );
    }

    /// #4：`AllowForSession` 在服务端没有提供 `acceptForSession` 时报明确错误，请求保持可重选。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn allow_for_session_without_server_support_keeps_the_request_pending() {
        let (_temp, case) = with_cwd(
            "approval-no-session",
            json!({"turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 11,
                        "params": {"command": "ls", "availableDecisions": ["accept", "decline"]},
                        "on_decision": {"accept": [{"delta": "allowed"}]}
                    }
                }]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission request")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        let rejected = session
            .respond_permission(request_id, PermissionDecision::AllowForSession)
            .await;
        assert!(
            matches!(rejected, Err(ProviderError::UnsupportedWithReason { .. })),
            "AllowForSession without server support must not degrade, got {rejected:?}"
        );
        // 请求仍未被决定：改用被允许的 Allow 可以成功，且不会重复写入。
        session
            .respond_permission(request_id, PermissionDecision::Allow)
            .await
            .expect("retry with Allow");
        let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&rest), vec![TurnOutcome::Completed]);
        assert_eq!(
            case.sent()
                .into_iter()
                .filter(|frame| frame.get("id") == Some(&json!(11)) && frame.get("method").is_none())
                .count(),
            1,
            "only the accepted decision may be written to the server"
        );
    }

    /// #4：回合结束后到达的决议必须失败，且不写 `PermissionResolved`、不回应服务端。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn decisions_after_the_turn_ended_are_rejected() {
        let (_temp, case) = with_cwd(
            "approval-expired",
            json!({"turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/fileChange/requestApproval",
                        "id": 21,
                        "params": {"grantRoot": "/tmp/scripted"},
                        // 不等待回应：请求发出后回合继续并结束。
                        "wait": false
                    }
                }, {"delta": "done"}]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission request")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
        match session.respond_permission(request_id, PermissionDecision::Allow).await {
            Err(ProviderError::AlreadyDecided { request_id: got }) => assert_eq!(got, request_id),
            other => panic!("a decision after the turn must fail with AlreadyDecided, got {other:?}"),
        }
        assert!(
            case.sent().into_iter().all(|frame| frame.get("id") != Some(&json!(21))),
            "an expired approval must not be answered"
        );
        // 未决审批随回合失效：不产生 PermissionResolved。
        tokio::time::timeout(WAIT, session.close())
            .await
            .expect("close returns")
            .expect("close");
        let after = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT))
            .await
            .expect("stream ends")
            .expect("stream ends");
        assert!(
            !events
                .iter()
                .chain(after.iter())
                .any(|event| matches!(event.payload(), EventPayload::PermissionResolved { .. })),
            "no PermissionResolved may be emitted for an expired request"
        );
    }

    /// #7：未知的服务端请求必须回 JSON-RPC 错误（不能静默丢弃），并保留为 NativeEvent。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_server_requests_get_a_jsonrpc_error() {
        let (_temp, case) = with_cwd(
            "unknown-request",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"notify": {"method": "item/futureRequest", "params": {}}},
                    {"delta": "hello"}
                ]
            }]}),
        );
        // `notify` 不带 id，不是服务端请求；这里改用带 id 的 approval 路径之外的真实请求，
        // 通过 `approval` 的未知方法来注入。
        let script = json!({"turns": [{
            "match": "hello",
            "frames": [
                {"approval": {"method": "item/unknown/requestApproval", "id": 31, "wait": false}},
                {"delta": "hello"}
            ]
        }]});
        std::fs::write(&case.script, script.to_string()).expect("rewrite script");
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
        assert!(
            events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::NativeEvent { .. })),
            "unknown request must be preserved as a NativeEvent"
        );
        let error = case
            .wait_for_sent(|frame| frame.get("id") == Some(&json!(31)) && frame.get("method").is_none())
            .await;
        assert_eq!(error["error"]["code"], json!(-32601));
    }

    /// #7：带当前 turnId 的未知通知保留回合归属（不是会话级事件）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unknown_notifications_keep_turn_attribution() {
        let (_temp, case) = with_cwd(
            "unknown-notification",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"notify": {"method": "future/notification", "params": {"turnId": "turn-1", "detail": "x"}}},
                    {"delta": "hello"}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        // 其它原生帧（`thread/started`、正文条目回显）也可能是 `NativeEvent`，按方法名定位。
        let (turn_id, raw) = events
            .iter()
            .find_map(|event| match event.payload() {
                EventPayload::NativeEvent { raw, .. } if raw["method"] == json!("future/notification") => {
                    Some((event.turn_id, raw.clone()))
                }
                _ => None,
            })
            .expect("unknown notification must be preserved");
        assert_eq!(turn_id, Some(turn), "unknown notification lost its turn id");
        // 来源必须是原始帧本身（含 RPC 信封），不是包装元数据。
        assert_eq!(raw["jsonrpc"], json!("2.0"));
    }

    /// #7：审批事件的来源必须与收到的 JSON-RPC 请求帧逐值相等（不包一层 Adapter 元数据）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_event_native_is_the_inbound_request_frame() {
        let (_temp, case) = with_cwd(
            "approval-native-fidelity",
            json!({"turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 51,
                        "params": {"command": "ls", "availableDecisions": ["accept", "decline"]},
                        "wait": false
                    }
                }, {"delta": "done"}]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let event = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission request")
                .expect("stream open");
            if matches!(event.payload(), EventPayload::PermissionRequest { .. }) {
                break event;
            }
        };
        let native = event.native.as_ref().expect("approval events carry a native source");
        let raw = &native.raw;
        // 逐值相等：就是服务端发来的请求帧。
        assert_eq!(raw["jsonrpc"], json!("2.0"));
        assert_eq!(raw["id"], json!(51));
        assert_eq!(raw["method"], json!("item/commandExecution/requestApproval"));
        assert_eq!(raw["params"]["command"], json!("ls"));
        assert!(
            raw.get("type").is_none() && raw.get("request").is_none(),
            "the native source must not wrap the frame in adapter metadata: {raw}"
        );
    }

    /// #6：未知字段让整帧降级为原生事件，而不是产出「半懂」的统一事件。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_delta_with_an_unknown_field_is_not_a_text_delta() {
        let (_temp, case) = with_cwd(
            "strict-delta",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"notify": {"method": "item/agentMessage/delta", "params": {
                        "threadId": "thread-scripted", "turnId": "turn-1",
                        "itemId": "msg-1", "delta": "half", "futureField": 1
                    }}},
                    {"delta": "hello"}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        let text = text_of(&events);
        assert!(
            !text.contains("half"),
            "a delta with an unknown field must not be mapped as text: {text:?}"
        );
        // 会话级/条目级原生帧也会以 `NativeEvent` 出现，因此按内容定位**这一帧**。
        let native = events
            .iter()
            .find_map(|event| match event.payload() {
                EventPayload::NativeEvent { raw, .. } if raw["params"]["futureField"] == json!(1) => Some(raw),
                _ => None,
            })
            .expect("the unknown-shaped frame must be preserved");
        assert_eq!(native["params"]["delta"], json!("half"));
    }

    /// #6：`item/started` 即便自称 `completed` 也绝不产生 FileChange。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_started_file_change_never_reports_a_file_change() {
        let (_temp, case) = with_cwd(
            "started-file-change",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"item_started": {
                        "type": "fileChange",
                        "id": "patch-1",
                        "status": "completed",
                        "changes": [{"path": "a.txt", "kind": {"type": "add"}, "diff": "hi"}]
                    }},
                    {"delta": "hello"}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::FileChange { .. })),
            "only item/completed may report a FileChange"
        );
    }

    /// #6：未知 `kind.type` 的 `fileChange` 条目整帧降级，绝不被猜成 Modify。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_unknown_patch_kind_is_not_guessed_as_a_modification() {
        let (_temp, case) = with_cwd(
            "unknown-patch-kind",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"item_completed": {
                        "type": "fileChange",
                        "id": "patch-1",
                        "status": "completed",
                        "changes": [{"path": "a.txt", "kind": {"type": "teleport"}, "diff": "hi"}]
                    }},
                    {"delta": "hello"}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::FileChange { .. })),
            "an unknown patch kind must not be guessed"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::NativeEvent { .. })),
            "the unparsable frame must be preserved verbatim"
        );
    }

    /// #10：被拒绝的文件改动不发 FileChange，只发失败的工具更新。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn declined_file_change_is_a_failed_tool_update_not_a_file_change() {
        let (_temp, case) = with_cwd(
            "declined-file-change",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"item_completed": {
                        "type": "fileChange",
                        "id": "patch-1",
                        "status": "declined",
                        "changes": [{"path": "a.txt", "kind": {"type": "add"}}]
                    }},
                    {"delta": "declined"}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::FileChange { .. })),
            "a declined change must not be reported as FileChange"
        );
        assert!(
            events.iter().any(|event| matches!(
                event.payload(),
                EventPayload::ToolUpdate {
                    status: ToolStatus::Failed,
                    ..
                }
            )),
            "a declined change must be reported as a failed tool update"
        );
    }

    /// #12/#13：恢复后服务端仍会补发旧回合帧；同一会话可继续跑新回合。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_drops_replayed_frames_and_continues_the_thread() {
        let (_temp, case) = with_cwd(
            "resume",
            json!({
                "threadId": "thread-resume",
                "turns": [
                    {"match": "first", "frames": [{"delta": "first"}]},
                    {
                        "match": "second",
                        "before_start_response": [{"notify": {
                            "method": "thread/tokenUsage/updated",
                            "params": {
                                "threadId": "thread-resume",
                                "turnId": "turn-1",
                                "tokenUsage": {"last": {"inputTokens": 2, "outputTokens": 2}}
                            }
                        }}],
                        "frames": [{"delta": "second"}]
                    }
                ]
            }),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let native = session.native_session_id().expect("thread id known at start");
        let mut stream = session.take_stream().expect("stream");
        let first = TurnId::new();
        session.send(first, TurnInput::new("first")).await.expect("send");
        tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, first, WAIT))
            .await
            .expect("first turn")
            .expect("first turn");
        session.close().await.expect("close");
        drop(session);

        let mut resumed = adapter
            .resume_session(SessionContext::new(case.cwd()).resume_from(native.clone()))
            .await
            .expect("resume");
        assert_eq!(resumed.native_session_id(), Some(native));
        let mut stream = resumed.take_stream().expect("stream");
        let second = TurnId::new();
        resumed.send(second, TurnInput::new("second")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, second, WAIT))
            .await
            .expect("second turn must not stall behind a replayed frame")
            .expect("second turn");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);
        assert!(text_of(&events).contains("second"));
    }

    /// #8：`thread/resume` 明确回「找不到线程」才是 `UnknownSession`，并带上被请求的 id；
    /// 失败的恢复必须释放租约（第二次恢复不能变成 `SessionBusy`）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_unknown_thread_reports_the_requested_id_and_releases_the_lease() {
        let (_temp, case) = with_cwd(
            "resume-unknown",
            json!({
                "resumeError": {"code": -32600, "message": "no rollout found for thread id 01a2"},
                "turns": [{"match": "hello", "frames": [{"delta": "hello"}]}]
            }),
        );
        let adapter = case.adapter();
        let requested = regia_protocol::ids::NativeSessionId("01a2-missing-thread".to_owned());
        for attempt in 0..2 {
            let error = adapter
                .resume_session(SessionContext::new(case.cwd()).resume_from(requested.clone()))
                .await
                .expect_err("resume of an unknown thread must fail");
            match error {
                ProviderError::UnknownSession { native_session_id } => assert_eq!(
                    native_session_id, requested.0,
                    "attempt {attempt}: the requested id must be reported, not an empty string"
                ),
                other => panic!("attempt {attempt}: expected UnknownSession, got {other:?}"),
            }
        }
    }

    /// #8：服务端在恢复时返回不同的线程 id 时，持有并最终释放**返回的** id 的租约。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn resume_holds_the_lease_of_the_thread_id_the_server_returned() {
        let (_temp, case) = with_cwd(
            "resume-different-id",
            json!({
                "threadId": "thread-server-side",
                "resumeThreadId": "thread-server-side",
                "turns": [{"match": "hello", "frames": [{"delta": "hello"}]}]
            }),
        );
        let adapter = case.adapter();
        let requested = regia_protocol::ids::NativeSessionId("thread-requested".to_owned());
        let session = adapter
            .resume_session(SessionContext::new(case.cwd()).resume_from(requested.clone()))
            .await
            .expect("resume");
        assert_eq!(
            session.native_session_id(),
            Some(regia_protocol::ids::NativeSessionId("thread-server-side".to_owned())),
            "the session must report the id the server returned"
        );
        // 返回的 id 被占用：同一线程不能再起第二个会话。
        match adapter.start_session(SessionContext::new(case.cwd())).await.err() {
            Some(ProviderError::SessionBusy { native_session_id }) => {
                assert_eq!(native_session_id, "thread-server-side")
            }
            other => panic!("the returned id must be leased, got {other:?}"),
        }
        // 被请求的 id 已释放：另起一个会话（服务端返回它）不会撞上租约。
        session.close().await.expect("close");
        drop(session);
        let reuse = adapter
            .resume_session(SessionContext::new(case.cwd()).resume_from(requested))
            .await
            .expect("the requested id must be released once the session ends");
        reuse.close().await.expect("close");
    }

    /// #5：子进程退出后 `close()` 有上限，不会无限等待。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn close_terminates_even_after_the_process_died() {
        let (_temp, case) = with_cwd(
            "close-after-crash",
            json!({"turns": [{"match": "hello", "frames": [{"crash": 4}]}]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        let _ = tokio::time::timeout(WAIT, session.send(turn, TurnInput::new("hello"))).await;
        let _ = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT)).await;
        tokio::time::timeout(WAIT, session.close())
            .await
            .expect("close must not hang")
            .expect("close");
    }

    /// 版本探测走脚本的 `--version` 分支。
    #[tokio::test]
    async fn probe_reads_the_scripted_version() {
        let temp = tempfile::tempdir().expect("tempdir");
        let case = Case::new(temp.path(), "probe", json!({"turns": []}));
        let adapter = case.adapter();
        let version = ProviderAdapter::probe(&adapter).await.expect("probe");
        assert!(
            version.as_deref().unwrap_or_default().contains("0.169.0"),
            "unexpected probe output: {version:?}"
        );
        assert!(adapter.capabilities().contains(regia_providers::Capability::Steering));
    }

    /// #4/#6：串行审批（第一个被允许后才出现第二个）按顺序回应，请求 id 一一对应。
    ///
    /// 决议写入与后续通知在同一条有序路径上：第二个请求必须等第一个的响应写完之后才被
    /// 处理，且两次响应各带自己的 id。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sequential_approvals_are_answered_with_their_own_ids() {
        let (_temp, case) = with_cwd(
            "approval-chain",
            json!({"turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 51,
                        "params": {"command": "ls", "availableDecisions": ["accept"]},
                        "on_decision": {"accept": [{
                            "approval": {
                                "method": "item/commandExecution/requestApproval",
                                "id": 52,
                                "params": {"command": "pwd", "availableDecisions": ["accept"]},
                                "on_decision": {"accept": [{"delta": "both allowed"}]}
                            }
                        }]}
                    }
                }]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");

        for _ in 0..2 {
            let request_id = loop {
                let event = tokio::time::timeout(WAIT, stream.recv())
                    .await
                    .expect("permission request")
                    .expect("stream open");
                if let EventPayload::PermissionRequest { request_id, tool, .. } = event.payload() {
                    assert_eq!(tool, "command_execution");
                    break *request_id;
                }
            };
            session
                .respond_permission(request_id, PermissionDecision::Allow)
                .await
                .expect("respond");
        }
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Completed]);

        // 两个请求都按顺序被回应，各带自己的 id 与决策。
        let mut answers: Vec<(Value, Value)> = case
            .sent()
            .into_iter()
            .filter(|frame| frame.get("method").is_none() && frame.get("result").is_some())
            .filter_map(|frame| {
                let id = frame.get("id")?.clone();
                Some((id, frame.get("result")?.clone()))
            })
            .collect();
        answers.retain(|(id, _)| *id == json!(51) || *id == json!(52));
        assert_eq!(
            answers,
            vec![
                (json!(51), json!({"decision": "accept"})),
                (json!(52), json!({"decision": "accept"}))
            ],
            "approvals must be answered once each, in order"
        );
    }

    /// 审批请求的 `availableDecisions` 会被解析并在输入里保留（调用方可据此选择）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn approval_input_exposes_available_decisions() {
        let (_temp, case) = with_cwd(
            "approval-decisions",
            json!({"turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 41,
                        "params": {"command": "ls", "availableDecisions": ["accept", "decline"]},
                        "wait": false
                    }
                }, {"delta": "done"}]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let request = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission request")
                .expect("stream open");
            if let EventPayload::PermissionRequest { input, .. } = event.payload() {
                break input.clone();
            }
        };
        assert_eq!(request["available_decisions"], json!(["accept", "decline"]));
        let _ = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT)).await;
        let _ = PermissionRequestId::new();
    }

    /// #3：服务端只提供 `accept` 时，`Deny` 不得擅自降级成 `decline`。
    ///
    /// 旧实现只要拿到 `Deny` 就发 `decline`，即使服务端从未提供过这个决策（脚本里
    /// `availableDecisions: ["accept"]`）。现在必须返回结构化错误、请求保持待决，并且
    /// **不得**写任何回应帧。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deny_is_rejected_when_the_server_offers_only_accept() {
        let (_temp, case) = with_cwd(
            "approval-deny-not-offered",
            json!({"turns": [{
                "match": "need permission",
                "frames": [{
                    "approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 21,
                        "params": {"command": "ls", "availableDecisions": ["accept"]},
                        "on_decision": {"accept": [{"delta": "allowed"}]}
                    }
                }]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("permission request")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        let denied = session.respond_permission(request_id, PermissionDecision::Deny).await;
        assert!(
            matches!(denied, Err(ProviderError::UnsupportedWithReason { .. })),
            "Deny must not be invented when the server offers only accept, got {denied:?}"
        );
        // 没有任何回应帧：服务端从未提供过 decline/cancel。
        assert!(
            case.sent()
                .into_iter()
                .all(|frame| frame.get("id") != Some(&json!(21)) || frame.get("method").is_some()),
            "an unauthorized decision was written to the server: {:?}",
            case.sent()
        );
        // 请求仍可重选：改用被允许的 Allow 才真正写入。
        session
            .respond_permission(request_id, PermissionDecision::Allow)
            .await
            .expect("retry with Allow");
        let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&rest), vec![TurnOutcome::Completed]);
        assert_eq!(
            case.sent()
                .into_iter()
                .filter(|frame| frame.get("id") == Some(&json!(21)) && frame.get("method").is_none())
                .count(),
            1,
            "exactly one (authorized) answer may reach the server"
        );
    }

    /// #5：进程活着但不再读 stdin 时，大帧必须撞上**单帧**写入超时。
    ///
    /// 旧实现没有写入上限：2 MB 的 steering 帧卡在管道里，`turn/steer` 的 RPC 超时之后
    /// 会话仍不收敛，后续写入也被堵住。现在超时即走统一失败收尾：Error + 唯一的
    /// `TurnEnd{Failed}` + 流结束，且 `steer` 返回结构化错误而不是挂住。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stalled_stdin_reader_times_out_the_write_instead_of_hanging() {
        let (_temp, case) = with_cwd(
            "write-timeout",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"delta": "a"},
                    {"stop_reading": {"ms": 4000}},
                    {"sleep": 4000}
                ]
            }]}),
        );
        let mut config = case.adapter().config().clone();
        // 只把写上限调小：其余时序保持真实。
        config.write_timeout = Duration::from_millis(300);
        config.request_timeout = Duration::from_millis(300);
        let adapter = CodexAdapter::with_config(config);
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        // 等到回合确实在跑（首条增量）。
        loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("first event")
                .expect("stream open");
            if matches!(event.payload(), EventPayload::TextDelta { .. }) {
                break;
            }
        }
        // 2 MB 的帧：管道填满后写入方必须超时。
        let huge = "x".repeat(2 * 1024 * 1024);
        let steered = session.steer(turn, TurnInput::new(&huge)).await;
        assert!(
            steered.is_err(),
            "an unwritable frame must fail the steer instead of hanging: {steered:?}"
        );
        let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(
            outcomes(&rest),
            vec![TurnOutcome::Failed],
            "a broken connection must end the turn as Failed"
        );
        // 流随后自行结束，不会再有第二个 TurnEnd。
        let trailing = tokio::time::timeout(WAIT, drain_to_eof(&mut stream, WAIT))
            .await
            .expect("stream ends")
            .expect("stream ends");
        assert!(
            !trailing
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::TurnEnd { .. })),
            "no second TurnEnd may follow"
        );
    }

    // -- 第三轮复审（r3）的四条 major -----------------------------------

    /// r3 major #1：`serverRequest/resolved` 撤回审批后，该审批**立即失效**。
    ///
    /// 0.169.0 中断一个正等审批的回合时先发撤回，再发中断回执与终态。撤回之后即便调用方
    /// 提交 `Allow`，也只能得到结构化错误，且**不写任何帧**（批准一个服务端已放弃的请求
    /// 就是错误成功）。同时必须发出 `PermissionResolved{Deny}` 表示撤回（协议没有「过期」
    /// 枚举，用 Deny 而不是冒充批准）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_withdrawn_approval_can_no_longer_be_approved() {
        let (_temp, case) = with_cwd(
            "withdrawn-approval",
            json!({"turns": [{
                "match": "need permission",
                "frames": [
                    {"approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 41,
                        "params": {"command": "ls", "availableDecisions": ["accept", "cancel"]},
                        "wait": false
                    }},
                    // 服务端撤回该请求：此后审批失效。
                    {"notify": {"method": "serverRequest/resolved", "params": {
                        "threadId": "thread-scripted", "requestId": 41
                    }}},
                    {"sleep": 400}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session
            .send(turn, TurnInput::new("need permission"))
            .await
            .expect("send");
        let (request_id, events) = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("event within timeout")
                .expect("stream open");
            match event.payload() {
                EventPayload::PermissionRequest { request_id, .. } => break (*request_id, Vec::new()),
                EventPayload::PermissionResolved {
                    request_id,
                    decision: PermissionDecision::Deny,
                } => {
                    // 先收到 Deny 再拿到 request：继续读到回合结束再断言。
                    let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
                        .await
                        .expect("turn ends")
                        .expect("turn ends");
                    let answer = session.respond_permission(*request_id, PermissionDecision::Allow).await;
                    assert!(
                        matches!(answer, Err(ProviderError::AlreadyDecided { .. })),
                        "a withdrawn approval must not be approvable, got {answer:?}"
                    );
                    assert!(
                        early_no_answer(&case, 41),
                        "a withdrawn approval must not be answered on the wire"
                    );
                    assert_eq!(
                        outcomes(&rest),
                        vec![TurnOutcome::Completed],
                        "the turn itself still finishes normally"
                    );
                    return;
                }
                _ => {}
            }
        };
        // 还没看到撤回：继续读，直到回合结束。
        let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        let withdrawn = events.iter().chain(rest.iter()).any(|event| {
            matches!(
                event.payload(),
                EventPayload::PermissionResolved {
                    decision: PermissionDecision::Deny,
                    ..
                }
            )
        });
        assert!(
            withdrawn,
            "the withdrawal must be reported as PermissionResolved{{Deny}}"
        );
        assert!(
            !rest.iter().any(|event| matches!(
                event.payload(),
                EventPayload::PermissionResolved {
                    decision: PermissionDecision::Allow,
                    ..
                }
            )),
            "a withdrawn approval must never be reported as Allow"
        );
        let answer = session.respond_permission(request_id, PermissionDecision::Allow).await;
        assert!(
            matches!(answer, Err(ProviderError::AlreadyDecided { .. })),
            "a withdrawn approval must not be approvable, got {answer:?}"
        );
        assert!(
            early_no_answer(&case, 41),
            "nothing may be written back for a withdrawn approval"
        );
    }

    /// 服务端没有收到对 `id` 的任何回应（既没有 result 也没有 error）。
    fn early_no_answer(case: &Case, id: i64) -> bool {
        case.sent()
            .into_iter()
            .all(|frame| !(frame.get("id") == Some(&json!(id)) && frame.get("method").is_none()))
    }

    /// r3 major #1（第二条路径）：中断被接受后，该回合同样不得再有可批准的审批。
    ///
    /// 即使 `serverRequest/resolved` 迟到或丢失，中断确认也一律让该回合的待决审批失效。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn interrupt_receipt_withdraws_the_turn_approvals() {
        let (_temp, case) = with_cwd(
            "interrupt-withdraws",
            json!({"turns": [{
                "match": "long turn",
                "interrupt": {"respond": true, "status": "interrupted"},
                "frames": [
                    {"approval": {
                        "method": "item/commandExecution/requestApproval",
                        "id": 43,
                        "params": {"command": "ls", "availableDecisions": ["accept", "cancel"]},
                        "wait": false
                    }},
                    {"sleep": 400}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("long turn")).await.expect("send");
        let request_id = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("event within timeout")
                .expect("stream open");
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        };
        assert_eq!(
            tokio::time::timeout(WAIT, session.cancel_turn(turn))
                .await
                .expect("cancel returns"),
            Ok(()),
            "the cancel must be confirmed by the server"
        );
        let rest = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&rest), vec![TurnOutcome::Cancelled]);
        let answer = session.respond_permission(request_id, PermissionDecision::Allow).await;
        assert!(
            matches!(answer, Err(ProviderError::AlreadyDecided { .. })),
            "an interrupted turn has no approvable requests left, got {answer:?}"
        );
        assert!(
            early_no_answer(&case, 43),
            "an approval from an interrupted turn must not be written back"
        );
    }

    /// r3 major #2：崩溃前已收到的命令输出必须保留为原生帧（不能丢）。
    ///
    /// 0.169.0 逐块发送命令输出，进程可以在最终 `aggregatedOutput` 之前退出。此时
    /// `item/commandExecution/outputDelta` 是这段输出**唯一**的记录。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn command_output_received_before_a_crash_is_preserved() {
        let (_tool, case) = with_cwd(
            "output-delta-crash",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"notify": {"method": "item/commandExecution/outputDelta", "params": {
                        "threadId": "thread-scripted", "turnId": "turn-1",
                        "itemId": "exec-1", "delta": "chunk-one\n"
                    }}},
                    {"crash": 9}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(outcomes(&events), vec![TurnOutcome::Failed]);
        let preserved = events.iter().find_map(|event| match event.payload() {
            EventPayload::NativeEvent { raw, .. } if raw["method"] == json!("item/commandExecution/outputDelta") => {
                Some((event.turn_id, raw.clone()))
            }
            _ => None,
        });
        let (turn_id, raw) = preserved.expect("the output delta must be preserved as a NativeEvent");
        assert_eq!(raw["params"]["delta"], json!("chunk-one\n"));
        assert_eq!(
            turn_id,
            Some(turn),
            "the preserved output must keep its turn attribution"
        );
    }

    /// r3 major #3：被拒绝的不支持服务端请求保留回合归属（不是会话级事件）。
    ///
    /// 上游会把可关联的请求（例如带当前 `turnId` 的 `mcpServer/elicitation/request`）连同
    /// 当前回合一起发出；拒绝它时丢掉归属，就等于把回合内的信息降级成全局噪声。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_rejected_unsupported_request_keeps_its_turn_attribution() {
        let (_temp, case) = with_cwd(
            "unsupported-attribution",
            json!({"turns": [{
                "match": "hello",
                "frames": [
                    {"approval": {
                        "method": "mcpServer/elicitation/request",
                        "id": 52,
                        "params": {"threadId": "thread-scripted", "turnId": "turn-1",
                                   "serverName": "srv", "message": "pick one"},
                        "wait": false
                    }},
                    {"delta": "hello"}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        let (turn_id, raw) = events
            .iter()
            .find_map(|event| match event.payload() {
                EventPayload::NativeEvent { raw, .. } if raw["id"] == json!(52) => Some((event.turn_id, raw.clone())),
                _ => None,
            })
            .expect("the unsupported request must be preserved as a NativeEvent");
        assert_eq!(
            turn_id,
            Some(turn),
            "a rejected request that carried a turnId must keep its turn attribution"
        );
        assert_eq!(raw["method"], json!("mcpServer/elicitation/request"));
        // 请求仍然被明确拒绝（不是静默丢弃）。
        let error = case
            .wait_for_sent(|frame| frame.get("id") == Some(&json!(52)) && frame.get("method").is_none())
            .await;
        assert_eq!(error["error"]["code"], json!(-32601));
    }

    /// r3 major #4：`NativeSessionAssigned` 的 `native` 是**原始响应信封**。
    ///
    /// `thread/start`（以及共用的 `thread/resume`）的响应帧必须逐值保留，而不是重建一个
    /// 只含 `thread.id` 的对象：`id`、`model`、`modelProvider`、`cwd` 等都在里面。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn native_session_assignment_keeps_the_raw_thread_response() {
        let (_temp, case) = with_cwd(
            "native-assignment-envelope",
            json!({"turns": [{"match": "hello", "frames": [{"delta": "hello"}]}]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("hello")).await.expect("send");
        let assigned = loop {
            let event = tokio::time::timeout(WAIT, stream.recv())
                .await
                .expect("event within timeout")
                .expect("stream open");
            if let EventPayload::NativeSessionAssigned { .. } = event.payload() {
                break event;
            }
        };
        let _ = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        // 脚本日志里 `out` 是**脚本自己发出**的帧（服务端 → 客户端），`in` 是收到的请求。
        let response = case
            .frames()
            .into_iter()
            .find(|(dir, frame)| {
                dir == "out" && frame.get("result").is_some() && frame["result"].get("thread").is_some()
            })
            .map(|(_, frame)| frame)
            .expect("the script must have answered thread/start");
        let native = assigned
            .native
            .as_ref()
            .expect("NativeSessionAssigned must carry its source");
        assert_eq!(
            native.raw, response,
            "the event source must be the raw thread response frame, not a rebuilt object"
        );
        assert_eq!(
            native.raw["result"]["thread"]["model"],
            json!("scripted-model"),
            "the whole thread object must survive"
        );
        assert!(native.raw["id"].is_number(), "the RPC id must be preserved");
    }

    // -- 取消状态机的表驱动测试（minor #5，第二轮要求） --------------------

    /// 一个取消场景：脚本行为 + 期望的终态与 `cancel_turn` 结论。
    struct CancelCase {
        name: &'static str,
        /// 脚本里 `interrupt` 的配置。
        interrupt: serde_json::Value,
        /// 回执到达时回合是否已经结束（终态已发出）。
        expected: TurnOutcome,
        /// `cancel_turn` 是否必须成功。
        cancel_ok: bool,
    }

    /// 表驱动：取消只有在「回执 + `interrupted` 终态」齐备时才提交 `Cancelled`。
    ///
    /// 覆盖四格：回执先/后、回执成功/被拒绝。每一格都断言
    /// **恰好一个** `TurnEnd`，且 `cancel_turn` 的结论与终态一致。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_state_machine_requires_both_the_receipt_and_the_terminal_state() {
        let cases = [
            CancelCase {
                name: "receipt-then-terminal",
                interrupt: json!({"respond": true, "status": "interrupted"}),
                expected: TurnOutcome::Cancelled,
                cancel_ok: true,
            },
            CancelCase {
                name: "terminal-then-receipt",
                // 服务端先把回包压住，让 `turn/completed(interrupted)` 先到。
                interrupt: json!({"respond": true, "status": "interrupted", "delay_ms": 250}),
                expected: TurnOutcome::Cancelled,
                cancel_ok: true,
            },
            CancelCase {
                name: "rejected-receipt",
                interrupt: json!({"reject": true}),
                expected: TurnOutcome::Completed,
                cancel_ok: false,
            },
        ];
        for case in cases {
            let (_temp, c) = with_cwd(
                case.name,
                json!({"turns": [{
                    "match": "long turn",
                    "interrupt": case.interrupt,
                    "frames": [{"delta": "a"}, {"sleep": 600}, {"delta": "b"}]
                }]}),
            );
            let adapter = c.adapter();
            let mut session = start(&adapter, &c.cwd()).await;
            let mut stream = session.take_stream().expect("stream");
            let turn = TurnId::new();
            session.send(turn, TurnInput::new("long turn")).await.expect("send");
            // 确定性同步点：首条增量 = 回合已开始。
            loop {
                let event = tokio::time::timeout(WAIT, stream.recv())
                    .await
                    .expect("first event")
                    .expect("stream open");
                if matches!(event.payload(), EventPayload::TextDelta { .. }) {
                    break;
                }
            }
            let cancel = tokio::time::timeout(WAIT, session.cancel_turn(turn))
                .await
                .expect("cancel returns");
            assert_eq!(
                cancel.is_ok(),
                case.cancel_ok,
                "{}: unexpected cancel verdict {cancel:?}",
                case.name
            );
            let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
                .await
                .expect("turn ends")
                .expect("turn ends");
            let ends = outcomes(&events);
            assert_eq!(
                ends,
                vec![case.expected],
                "{}: a turn must end exactly once with the verdict implied by the server",
                case.name
            );
        }
    }

    /// 回执之前 EOF：不能猜「取消成功」，必须是 `Error` + `Failed`。
    ///
    /// 这是上表「回执缺失」的那一格。脚本**不确认**中断，并在收到中断之后直接关闭 stdout：
    /// 取消事务已经建立、回执永远不来。用 `sleep` 保证取消一定在回合运行中到达（否则
    /// 「回合已经结束」与「取消没被确认」两件事会被混在一起，测试也就不再有意义）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn eof_before_the_interrupt_receipt_fails_instead_of_cancelling() {
        let (_temp, case) = with_cwd(
            "eof-before-receipt",
            json!({"turns": [{
                "match": "long turn",
                // 不确认中断。
                "interrupt": {"respond": false},
                "frames": [
                    {"delta": "a"},
                    // 留出窗口让取消先到；`sleep` 会消费并忽略中断帧，然后 EOF。
                    {"sleep": 600},
                    {"close_stdout": true}
                ]
            }]}),
        );
        let adapter = case.adapter();
        let mut session = start(&adapter, &case.cwd()).await;
        let mut stream = session.take_stream().expect("stream");
        let turn = TurnId::new();
        session.send(turn, TurnInput::new("long turn")).await.expect("send");
        assert!(
            matches!(
                tokio::time::timeout(WAIT, session.cancel_turn(turn))
                    .await
                    .expect("cancel returns"),
                Err(ProviderError::Crashed { .. }) | Err(ProviderError::Unavailable { .. })
            ),
            "a cancel without a receipt must not report success"
        );
        let events = tokio::time::timeout(WAIT, collect_turn_stream(&mut stream, turn, WAIT))
            .await
            .expect("turn ends")
            .expect("turn ends");
        assert_eq!(
            outcomes(&events),
            vec![TurnOutcome::Failed],
            "an unconfirmed cancel must not be reported as Cancelled"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event.payload(), EventPayload::Error { .. })),
            "the missing receipt must be reported as an Error"
        );
    }
}

/// r3 minor #7（steering）：Agent 吐出**自己编的**固定标记、压根没读 `turn/steer` ——
/// 契约必须**失败**。
///
/// 旧契约找的是固定字符串 `steer-marker`，任何猜中它的假 Agent 都能通过。现在标记是每次
/// 由 `TurnId` 现生成的一次性口令，只有真正读过 `turn/steer` 的 Agent 才可能吐出它。这里
/// 用真实的脚本 App Server 跑一遍完整契约，确认这种冒充被拒绝。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_contract_rejects_a_forged_steer_marker() {
    #[derive(Debug)]
    struct PreAckSteer {
        root: PathBuf,
    }

    impl ContractSubject for PreAckSteer {
        fn provider_id(&self) -> &str {
            "codex"
        }

        fn cwd(&self) -> PathBuf {
            self.root.clone()
        }

        fn adapter(&self, scenario: ContractScenario) -> Box<dyn ProviderAdapter> {
            let case = Case::new(
                &self.root,
                &format!("pre-ack-{}", scenario.as_str()),
                // 收到 `turn/steer` 后：吐出固定的旧标记（不是本回合的口令）再回执，
                // 回执之后没有任何输出。
                json!({"turns": [{"frames": [{"steer_forged": "steer-marker"}]}]}),
            );
            let adapter = case.adapter();
            let mut config = adapter.config().clone();
            config.version = regia_providers::codex::Version::parse("0.169.0");
            Box::new(CodexAdapter::with_config(config))
        }

        fn supports_scenario(&self, scenario: ContractScenario) -> bool {
            scenario == ContractScenario::Steering
        }
    }

    let temp = tempfile::tempdir().expect("tempdir");
    let error = match run_contract(&PreAckSteer {
        root: temp.path().to_path_buf(),
    })
    .await
    {
        Ok(reports) => panic!("a forged marker must not satisfy the steering contract: {reports:?}"),
        Err(error) => error,
    };
    let failure = error
        .reports
        .iter()
        .find_map(|report| match report {
            ScenarioReport::Failed(failure) => Some(failure),
            _ => None,
        })
        .expect("the steering scenario must fail");
    assert_eq!(
        failure.check, "steering_delivered",
        "the failure must name the delivery check, got {failure}"
    );
}

#[cfg(target_os = "linux")]
#[path = "support/process_tree.rs"]
mod process_tree;

// Scenario: 关闭时终止并回收 Provider 进程组。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn close_terminates_term_ignoring_descendant() {
    use regia_providers::SessionContext;
    let (_temp, case) = with_cwd("process-group", json!({"turns":[]}));
    let pids = case.dir.join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "python3".into(),
        args: vec![
            process_tree::wrapper().display().to_string(),
            pids.display().to_string(),
            scripted_cli().display().to_string(),
            "--script".into(),
            case.script.display().to_string(),
        ],
        ..CodexConfig::default()
    });
    let session = tokio::time::timeout(WAIT, adapter.start_session(SessionContext::new(case.cwd())))
        .await
        .unwrap()
        .unwrap();
    let (parent, descendant) = process_tree::read_pids(&pids);
    let _guard = process_tree::TreeGuard(parent, descendant);
    tokio::time::timeout(WAIT, session.close()).await.unwrap().unwrap();
    process_tree::assert_stopped_and_reaped(parent, descendant).await;
}

// Scenario: leader 崩溃且孙进程持有 stdout 时仍须终止进程组。
#[cfg(target_os = "linux")]
#[tokio::test]
async fn crashed_leader_with_inherited_stdout_still_kills_descendant() {
    use regia_protocol::event::{EventPayload, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let (_temp, case) = with_cwd(
        "process-group-crash",
        json!({"turns":[{"match":"crash","frames":[{"delta":"before-crash"},{"crash":7}]}]}),
    );
    let pids = case.dir.join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "python3".into(),
        args: vec![
            process_tree::wrapper().display().to_string(),
            pids.display().to_string(),
            scripted_cli().display().to_string(),
            "--script".into(),
            case.script.display().to_string(),
        ],
        ..CodexConfig::default()
    });
    let ctx = SessionContext::new(case.cwd()).with_env("REGIA_TREE_INHERIT_STDOUT", "1");
    let mut session = tokio::time::timeout(WAIT, adapter.start_session(ctx))
        .await
        .unwrap()
        .unwrap();
    let (parent, descendant) = process_tree::read_pids(&pids);
    let _guard = process_tree::TreeGuard(parent, descendant);
    let mut stream = session.take_stream().unwrap();
    session.send(TurnId::new(), TurnInput::new("crash")).await.unwrap();
    let mut saw_text = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(8), stream.recv())
            .await
            .unwrap()
            .unwrap();
        match event.payload() {
            EventPayload::TextDelta { text } if text == "before-crash" => saw_text = true,
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(saw_text);
    tokio::time::timeout(WAIT, session.close()).await.unwrap().unwrap();
    process_tree::assert_stopped_and_reaped(parent, descendant).await;
}

// Scenario: continuous descendant output cannot extend the drain deadline.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn chattering_descendant_cannot_extend_drain_deadline() {
    use regia_protocol::event::{EventPayload, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let (_temp, case) = with_cwd(
        "process-group-crash",
        json!({"turns":[{"match":"crash","frames":[{"delta":"before-crash"},{"crash":7}]}]}),
    );
    let pids = case.dir.join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "python3".into(),
        args: vec![
            process_tree::wrapper().display().to_string(),
            pids.display().to_string(),
            scripted_cli().display().to_string(),
            "--script".into(),
            case.script.display().to_string(),
        ],
        ..CodexConfig::default()
    });
    let ctx = SessionContext::new(case.cwd())
        .with_env("REGIA_TREE_INHERIT_STDOUT", "1")
        .with_env("REGIA_TREE_CHATTER", "1");
    let mut session = tokio::time::timeout(WAIT, adapter.start_session(ctx))
        .await
        .unwrap()
        .unwrap();
    let (parent, descendant) = process_tree::read_pids(&pids);
    let _guard = process_tree::TreeGuard(parent, descendant);
    let mut stream = session.take_stream().unwrap();
    session.send(TurnId::new(), TurnInput::new("crash")).await.unwrap();
    let mut saw_text = false;
    loop {
        let event = tokio::time::timeout(Duration::from_secs(8), stream.recv())
            .await
            .unwrap()
            .unwrap();
        match event.payload() {
            EventPayload::TextDelta { text } if text == "before-crash" => saw_text = true,
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Failed,
                ..
            } => break,
            _ => {}
        }
    }
    assert!(saw_text);
    tokio::time::timeout(WAIT, session.close()).await.unwrap().unwrap();
    process_tree::assert_stopped_and_reaped(parent, descendant).await;
}

#[tokio::test]
async fn start_rpc_error_finishes_once_and_session_accepts_next_turn() {
    use regia_protocol::event::{EventPayload, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    let (_temp, case) = with_cwd(
        "start-rpc-error-reuse",
        json!({"turns":[
            {"match":"first", "start_error":true},
            {"match":"second", "frames":[{"delta":"ok"}]}
        ]}),
    );
    let mut session = case
        .adapter()
        .start_session(SessionContext::new(case.cwd()))
        .await
        .unwrap();
    let mut stream = session.take_stream().unwrap();
    let first = TurnId::new();
    session.send(first, TurnInput::new("first")).await.unwrap();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv()).await.unwrap().unwrap();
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
    let second = TurnId::new();
    session.send(second, TurnInput::new("second")).await.unwrap();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv()).await.unwrap().unwrap();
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

#[tokio::test]
async fn explicit_start_rejection_does_not_emit_terminal_and_slot_is_reusable() {
    use regia_protocol::event::EventPayload;
    use regia_protocol::ids::TurnId;
    use regia_providers::{SessionContext, TurnInput};
    // The review observed this message; -32000 is a simulated code, not a live capture.
    let (_temp, case) = with_cwd(
        "start-explicit-rejection-reuse",
        json!({"turns":[
            {"match":"first", "start_error":{"code":-32000,"message":"turn already in progress"}},
            {"match":"second", "frames":[{"delta":"ok"}]}
        ]}),
    );
    let mut session = case
        .adapter()
        .start_session(SessionContext::new(case.cwd()))
        .await
        .unwrap();
    let mut stream = session.take_stream().unwrap();
    let first = TurnId::new();
    assert!(matches!(
        session.send(first, TurnInput::new("first")).await,
        Err(regia_providers::ProviderError::TurnInProgressUnknown)
    ));
    let second = TurnId::new();
    session.send(second, TurnInput::new("second")).await.unwrap();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv()).await.unwrap().unwrap();
        assert_ne!(event.turn_id, Some(first));
        if matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    session.close().await.unwrap();
}

// Scenario: force termination may race a graceful close.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn force_terminate_races_close_and_reaps_descendant() {
    use regia_providers::SessionContext;
    let (_temp, case) = with_cwd("process-group", json!({"turns":[]}));
    let pids = case.dir.join("pids");
    let _pid_guard = process_tree::PidFileGuard(pids.clone());
    let adapter = CodexAdapter::with_config(CodexConfig {
        program: "python3".into(),
        args: vec![
            process_tree::wrapper().display().to_string(),
            pids.display().to_string(),
            scripted_cli().display().to_string(),
            "--script".into(),
            case.script.display().to_string(),
        ],
        ..CodexConfig::default()
    });
    let session = tokio::time::timeout(WAIT, adapter.start_session(SessionContext::new(case.cwd())))
        .await
        .unwrap()
        .unwrap();
    let (parent, descendant) = process_tree::read_pids(&pids);
    let _guard = process_tree::TreeGuard(parent, descendant);
    let (closed, forced) =
        tokio::time::timeout(WAIT, async { tokio::join!(session.close(), session.force_terminate()) })
            .await
            .unwrap();
    closed.unwrap();
    forced.unwrap();
    process_tree::assert_stopped_and_reaped(parent, descendant).await;
}

#[tokio::test]
async fn duplicate_historical_native_id_is_rejected_without_turn_events() {
    use regia_protocol::event::EventPayload;
    use regia_protocol::ids::TurnId;
    use regia_providers::{ProviderError, SessionContext, TurnInput};
    let (_temp, case) = with_cwd(
        "duplicate-native-id",
        json!({"turns":[
            {"match":"first", "turnId":"same", "frames":[{"delta":"first"}]},
            {"match":"duplicate", "turnId":"same", "frames":[{"delta":"stale"}]},
            {"match":"third", "turnId":"fresh", "frames":[{"delta":"fresh"}]}
        ]}),
    );
    let mut session = case
        .adapter()
        .start_session(SessionContext::new(case.cwd()))
        .await
        .unwrap();
    let mut stream = session.take_stream().unwrap();
    let first = TurnId::new();
    session.send(first, TurnInput::new("first")).await.unwrap();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv()).await.unwrap().unwrap();
        if matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    let duplicate = TurnId::new();
    assert!(matches!(
        session.send(duplicate, TurnInput::new("duplicate")).await,
        Err(ProviderError::TurnInProgressUnknown)
    ));
    let third = TurnId::new();
    session.send(third, TurnInput::new("third")).await.unwrap();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv()).await.unwrap().unwrap();
        assert_ne!(event.turn_id, Some(duplicate));
        if let EventPayload::TextDelta { text } = event.payload() {
            assert_ne!(text, "stale");
        }
        if event.turn_id == Some(third) && matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    session.close().await.unwrap();
}

#[tokio::test]
async fn resumed_session_rejects_ids_returned_in_history() {
    use regia_protocol::event::EventPayload;
    use regia_protocol::ids::{NativeSessionId, TurnId};
    use regia_providers::{ProviderError, SessionContext, TurnInput};
    let (_temp, case) = with_cwd(
        "resume-history",
        json!({
            "resumeTurns":[{"id":"old-native"}],
            "turns":[
                {"match":"duplicate", "turnId":"old-native", "frames":[{"delta":"stale"}]},
                {"match":"fresh", "turnId":"new-native", "frames":[{"delta":"fresh"}]}
            ]
        }),
    );
    let mut session = case
        .adapter()
        .resume_session(SessionContext::new(case.cwd()).resume_from(NativeSessionId("thread-scripted".into())))
        .await
        .unwrap();
    let mut stream = session.take_stream().unwrap();
    let duplicate = TurnId::new();
    assert!(matches!(
        session.send(duplicate, TurnInput::new("duplicate")).await,
        Err(ProviderError::TurnInProgressUnknown)
    ));
    let fresh = TurnId::new();
    session.send(fresh, TurnInput::new("fresh")).await.unwrap();
    loop {
        let event = tokio::time::timeout(WAIT, stream.recv()).await.unwrap().unwrap();
        assert_ne!(event.turn_id, Some(duplicate));
        if let EventPayload::TextDelta { text } = event.payload() {
            assert_ne!(text, "stale");
        }
        if event.turn_id == Some(fresh) && matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            break;
        }
    }
    assert!(
        case.sent()
            .iter()
            .any(|frame| frame["method"] == "thread/resume" && frame["params"]["excludeTurns"] == false)
    );
    session.close().await.unwrap();
}

#[tokio::test]
async fn turn_start_passes_model_and_effort_to_app_server() {
    let (_temp, case) = with_cwd(
        "model-options",
        json!({"turns": [{"match":"hello", "frames":[{"delta":"ok"}]}]}),
    );
    let adapter = case.adapter();
    let session = adapter
        .start_session(regia_providers::SessionContext::new(case.cwd()))
        .await
        .unwrap();
    let mut input = regia_providers::TurnInput::new("hello");
    input.model = Some("custom-model".into());
    input.effort = Some("high".into());
    session.send(regia_protocol::TurnId::new(), input).await.unwrap();
    let request = case.wait_for_sent(|frame| frame["method"] == "turn/start").await;
    assert_eq!(request["params"]["model"], "custom-model");
    assert_eq!(request["params"]["effort"], "high");
    session.close().await.unwrap();
}

#[tokio::test]
async fn model_catalog_comes_from_app_server() {
    let (_temp, case) = with_cwd(
        "model-list",
        json!({"models": [{"model":"test-model","displayName":"Test Model","isDefault":true,"supportedReasoningEfforts":[{"reasoningEffort":"low"},{"reasoningEffort":"high"}],"defaultReasoningEffort":"high"}]}),
    );
    let models = case.adapter().models().await;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "test-model");
    assert_eq!(models[0].display_name.as_deref(), Some("Test Model"));
    assert!(models[0].is_default);
    assert_eq!(models[0].efforts, ["low", "high"]);
    assert_eq!(models[0].default_effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn permission_presets_are_sent_to_codex() {
    for (mode, approval, sandbox) in [
        ("read-only", "never", "readOnly"),
        ("ask", "on-request", "workspaceWrite"),
        ("auto-edit", "never", "workspaceWrite"),
        ("full-access", "never", "dangerFullAccess"),
    ] {
        let (_temp, case) = with_cwd(mode, json!({"turns": [{"match": "hello"}]}));
        let mut context = regia_providers::SessionContext::new(case.cwd());
        context.permission_mode = Some(mode.into());
        let session = case.adapter().start_session(context).await.unwrap();
        let start = case.wait_for_sent(|frame| frame["method"] == "thread/start").await;
        assert_eq!(start["params"]["approvalPolicy"], approval);
        assert_eq!(start["params"]["approvalsReviewer"], "user");
        let expected_sandbox = match mode {
            "read-only" => "read-only",
            "full-access" => "danger-full-access",
            _ => "workspace-write",
        };
        assert_eq!(start["params"]["sandbox"], expected_sandbox);
        let mut input = regia_providers::TurnInput::new("hello");
        input.permission_mode = Some(mode.into());
        session.send(regia_protocol::TurnId::new(), input).await.unwrap();
        let frame = case.wait_for_sent(|frame| frame["method"] == "turn/start").await;
        assert_eq!(frame["params"]["approvalPolicy"], approval);
        assert_eq!(frame["params"]["approvalsReviewer"], "user");
        assert_eq!(frame["params"]["sandboxPolicy"]["type"], sandbox);
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn default_mode_resolves_fresh_native_settings_on_resume() {
    let (_temp, case) = with_cwd(
        "default-mode",
        json!({"threadDefaults": {
            "approvalPolicy": "on-request", "approvalsReviewer": "user",
            "sandbox": {"type": "readOnly", "networkAccess": false}
        }}),
    );
    let mut context = regia_providers::SessionContext::new(case.cwd())
        .resume_from(regia_protocol::NativeSessionId("existing-session".into()));
    context.permission_mode = Some("default".into());
    let session = case.adapter().resume_session(context).await.unwrap();
    let start = case.wait_for_sent(|frame| frame["method"] == "thread/start").await;
    assert_eq!(start["params"]["ephemeral"], true);
    let resume = case.wait_for_sent(|frame| frame["method"] == "thread/resume").await;
    assert_eq!(resume["params"]["approvalPolicy"], "on-request");
    assert_eq!(resume["params"]["approvalsReviewer"], "user");
    assert_eq!(resume["params"]["sandbox"], "read-only");
    session.close().await.unwrap();
}

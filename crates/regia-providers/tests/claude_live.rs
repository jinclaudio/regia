//! Claude Code live 契约测试（任务 5.1 / 5.2 的实测入口）。
//!
//! 只在显式请求时运行，且不触碰用户全局配置：
//!
//! ```text
//! REGIA_LIVE=1 cargo test -p regia-providers --test claude_live -- --ignored --nocapture
//! ```
//!
//! 约束（与任务说明一致）：
//!
//! - 在临时目录里运行，不改 `HOME`、不注入登录态、不覆盖用户权限配置；
//! - 用最便宜最快的模型与最短提示；
//! - 每个场景都会真实启动 `claude`，因此用例标 `#[ignore]`。

use regia_providers::claude::ClaudeAdapter;
use regia_providers::claude::wire::PROVIDER_ID;
use regia_providers::contract::{
    ContractScenario, ContractSubject, PreparedSubject, ScenarioReport, assert_live_contract, live_enabled,
    run_contract,
};
use regia_providers::{Capability, ProviderAdapter};
use std::path::PathBuf;
use std::time::Duration;

/// live 用的最便宜模型。可用 `REGIA_LIVE_MODEL` 覆盖。
fn live_model() -> String {
    std::env::var("REGIA_LIVE_MODEL").unwrap_or_else(|_| "haiku".to_owned())
}

#[derive(Debug)]
struct LiveSubject {
    dir: PathBuf,
    model: String,
}

impl ContractSubject for LiveSubject {
    fn provider_id(&self) -> &str {
        PROVIDER_ID
    }

    fn cwd(&self) -> PathBuf {
        self.dir.clone()
    }

    fn adapter(&self, _scenario: ContractScenario) -> Box<dyn ProviderAdapter> {
        Box::new(ClaudeAdapter::new().with_args(["--model".to_owned(), self.model.clone()]))
    }

    fn supports_scenario(&self, scenario: ContractScenario) -> bool {
        // 由 fixtures / 脚本 CLI 覆盖的场景：
        // - UnknownEvent：无法让真实模型稳定产出未知帧；
        // - Crash / Error：无法在指定时刻杀死或让 CLI 出错；
        // - Steering：能力未声明；
        // - Permission：通用契约用固定提示词，真实模型不保证一定调用需要审批的工具，
        //   因此权限通路由下面的 `claude_live_permission_and_resume` 定向验证。
        !matches!(
            scenario,
            ContractScenario::UnknownEvent
                | ContractScenario::Steering
                | ContractScenario::Crash
                | ContractScenario::Error
                | ContractScenario::Permission
        )
    }

    fn cancel_grace(&self) -> Duration {
        // 真实回合需要更久才会开始输出。
        Duration::from_millis(2_500)
    }

    fn prepare(&self, scenario: ContractScenario) -> PreparedSubject {
        PreparedSubject::new(self.adapter(scenario))
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(180)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REGIA_LIVE=1 and an installed, logged-in claude CLI"]
async fn claude_live_contract() {
    assert!(live_enabled(), "set REGIA_LIVE=1 to run live provider tests");
    let dir = tempfile::tempdir().expect("tempdir");
    let subject = LiveSubject {
        dir: dir.path().to_path_buf(),
        model: live_model(),
    };
    // 先确认 CLI 可用，失败时给出明确原因而不是超时。
    let adapter = ClaudeAdapter::new();
    let version = ProviderAdapter::probe(&adapter).await.expect("claude --version");
    eprintln!("live claude: {version:?} model={}", subject.model);
    assert_live_contract(&subject).await;
}

/// 逐场景报告（`--nocapture` 时可见），便于排查 live 失败。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires REGIA_LIVE=1 and an installed, logged-in claude CLI"]
async fn claude_live_contract_report() {
    assert!(live_enabled(), "set REGIA_LIVE=1 to run live provider tests");
    let dir = tempfile::tempdir().expect("tempdir");
    let subject = LiveSubject {
        dir: dir.path().to_path_buf(),
        model: live_model(),
    };
    match run_contract(&subject).await {
        Ok(reports) => {
            for report in reports {
                eprintln!("{report}");
                assert!(
                    matches!(report, ScenarioReport::Passed(_) | ScenarioReport::Skipped(_)),
                    "unexpected report"
                );
            }
        }
        Err(error) => panic!("live claude violated the contract:\n{error}"),
    }
}

/// 只验证最便宜的一条路径：真实会话产出增量文本并以 completed 结束。
///
/// 适合在完整 live 套件之前先确认登录态与环境可用。
#[tokio::test]
#[ignore = "requires REGIA_LIVE=1 and an installed, logged-in claude CLI"]
async fn claude_live_smoke() {
    assert!(live_enabled(), "set REGIA_LIVE=1 to run live provider tests");
    use regia_protocol::event::EventPayload;
    use regia_protocol::ids::TurnId;
    use regia_providers::contract::collect_turn;
    use regia_providers::{SessionContext, TurnInput};

    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = ClaudeAdapter::new().with_args(["--model".to_owned(), live_model()]);
    assert!(ProviderAdapter::capabilities(&adapter).contains(Capability::PermissionRequests));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new("Reply with exactly: pong"))
        .await
        .expect("send");
    let events = collect_turn(&mut session, turn, Duration::from_secs(120))
        .await
        .expect("turn completes");
    let text: String = events
        .iter()
        .filter_map(|event| match event.payload() {
            EventPayload::TextDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(text.to_lowercase().contains("pong"), "unexpected reply: {text:?}");
    let _ = session.close().await;
}

/// 定向验证 5.2 的三条通路：权限请求（允许 / 拒绝）、取消后再继续、`--resume` 恢复。
///
/// 通用契约用固定提示词，真实模型不一定调用需要审批的工具，因此权限与恢复在这里用
/// 明确要求调用工具的提示词验证；所有会话都在临时目录里，且不改任何全局配置。
#[tokio::test]
#[ignore = "requires REGIA_LIVE=1 and an installed, logged-in claude CLI"]
async fn claude_live_permission_and_resume() {
    assert!(live_enabled(), "set REGIA_LIVE=1 to run live provider tests");
    use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
    use regia_protocol::ids::TurnId;
    use regia_providers::contract::collect_turn;
    use regia_providers::{SessionContext, TurnInput};

    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = ClaudeAdapter::new().with_args(["--model".to_owned(), live_model()]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");

    // 1) 权限：要求模型写文件，等待 can_use_tool，允许后回合完成且文件存在。
    let turn = TurnId::new();
    session
        .send(
            turn,
            TurnInput::new("Use the Write tool to create live-permission.txt containing exactly: ok"),
        )
        .await
        .expect("send");
    let request = wait_for_permission(&mut session, turn).await;
    session
        .respond_permission(request, PermissionDecision::Allow)
        .await
        .expect("allow");
    let events = collect_turn(&mut session, turn, Duration::from_secs(120))
        .await
        .expect("turn completes after allow");
    assert!(events.iter().any(|event| matches!(
        event.payload(),
        EventPayload::PermissionResolved {
            decision: PermissionDecision::Allow,
            ..
        }
    )));
    assert!(matches!(
        events.iter().find_map(|event| match event.payload() {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        }),
        Some(TurnOutcome::Completed)
    ));
    assert!(
        dir.path().join("live-permission.txt").is_file(),
        "allowed write must happen"
    );
    // 确认成功的原生工具结果必须映射为 FileChange（本轮 #5）。
    let change = events
        .iter()
        .find_map(|event| match event.payload() {
            EventPayload::FileChange { path, kind } => Some((path.clone(), *kind)),
            _ => None,
        })
        .expect("an allowed write must report FileChange");
    assert!(
        change.0.ends_with("live-permission.txt"),
        "unexpected path {:?}",
        change.0
    );
    assert_eq!(change.1, regia_protocol::event::FileChangeKind::Add);

    // 2) 拒绝：要求模型写另一个文件，拒绝后文件不存在，且回合仍以 completed 收场
    //    （CLI 把拒绝作为 tool_result 交给模型，模型继续把回合答完）。
    let deny_turn = TurnId::new();
    session
        .send(
            deny_turn,
            TurnInput::new("Use the Write tool to create live-denied.txt containing exactly: ok"),
        )
        .await
        .expect("send");
    let request = wait_for_permission(&mut session, deny_turn).await;
    session
        .respond_permission(request, PermissionDecision::Deny)
        .await
        .expect("deny");
    let events = collect_turn(&mut session, deny_turn, Duration::from_secs(120))
        .await
        .expect("turn completes after deny");
    assert!(events.iter().any(|event| matches!(
        event.payload(),
        EventPayload::PermissionResolved {
            decision: PermissionDecision::Deny,
            ..
        }
    )));
    assert!(matches!(
        events.iter().find_map(|event| match event.payload() {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        }),
        Some(TurnOutcome::Completed)
    ));
    assert!(
        !dir.path().join("live-denied.txt").exists(),
        "denied write must not happen"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event.payload(), EventPayload::FileChange { .. })),
        "a denied write must not report FileChange"
    );

    // 3) 取消：第二个回合中途取消，回合以 cancelled 结束，会话仍可继续。
    let cancel_turn = TurnId::new();
    session
        .send(
            cancel_turn,
            TurnInput::new("Count from 1 to 400, one number per line with a remark each."),
        )
        .await
        .expect("send");
    tokio::time::sleep(Duration::from_millis(3_000)).await;
    session.cancel().await.expect("cancel accepted");
    let events = collect_turn(&mut session, cancel_turn, Duration::from_secs(120))
        .await
        .expect("cancelled turn still ends");
    assert!(matches!(
        events.iter().find_map(|event| match event.payload() {
            EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
            _ => None,
        }),
        Some(TurnOutcome::Cancelled)
    ));
    let after = TurnId::new();
    session
        .send(after, TurnInput::new("Reply with exactly: still-alive"))
        .await
        .expect("session still usable after cancel");
    collect_turn(&mut session, after, Duration::from_secs(120))
        .await
        .expect("post-cancel turn completes");

    // 4) 恢复：关闭进程后用原生 id 继续，模型仍记得上一轮内容。
    let native = session.native_session_id().expect("native session id assigned");
    session.close().await.expect("close");

    let mut resumed = adapter
        .resume_session(SessionContext::new(dir.path()).resume_from(native.clone()))
        .await
        .expect("resume session");
    assert_eq!(resumed.native_session_id().as_ref(), Some(&native));
    let recall = TurnId::new();
    resumed
        .send(
            recall,
            TurnInput::new("What file did I ask you to create at the start? Answer with just the file name."),
        )
        .await
        .expect("send on resumed session");
    let events = collect_turn(&mut resumed, recall, Duration::from_secs(120))
        .await
        .expect("resumed turn completes");
    let text: String = events
        .iter()
        .filter_map(|event| match event.payload() {
            EventPayload::TextDelta { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert!(
        text.contains("live-permission.txt"),
        "resumed session must remember earlier context, got {text:?}"
    );
    let _ = resumed.close().await;
}

async fn wait_for_permission(
    session: &mut regia_providers::Session,
    turn: regia_protocol::ids::TurnId,
) -> regia_protocol::ids::PermissionRequestId {
    use regia_protocol::event::EventPayload;
    let stream = session.subscribe();
    loop {
        let event = tokio::time::timeout(Duration::from_secs(150), stream.recv())
            .await
            .expect("permission request within timeout")
            .expect("stream open");
        if let EventPayload::PermissionRequest { request_id, .. } = event.payload()
            && event.turn_id == Some(turn)
        {
            return *request_id;
        }
    }
}

/// 第四轮 #1（真机）：中断一个正等待审批的回合后，该审批立即失效。
///
/// 真机顺序：`can_use_tool` → 我们 `interrupt` → CLI 发 `control_cancel_request`
/// （同一 request_id）→ `result/error_during_execution`。撤回后提交 `Allow` 必须是
/// 结构化错误，绝不能返回 `Ok`，也绝不能写回批准（文件因此不会出现）。
#[tokio::test]
#[ignore = "requires REGIA_LIVE=1 and an installed, logged-in claude CLI"]
async fn claude_live_withdrawn_approval_cannot_be_allowed() {
    assert!(live_enabled(), "set REGIA_LIVE=1 to run live provider tests");
    use regia_protocol::event::{EventPayload, PermissionDecision};
    use regia_protocol::ids::TurnId;
    use regia_providers::contract::collect_turn;
    use regia_providers::{SessionContext, TurnInput};

    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = ClaudeAdapter::new().with_args(["--model".to_owned(), live_model()]);
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start session");

    let turn = TurnId::new();
    session
        .send(
            turn,
            TurnInput::new("Use the Write tool to create live-withdrawn.txt containing exactly: ok"),
        )
        .await
        .expect("send");
    let request = wait_for_permission(&mut session, turn).await;

    // 中断这个正等待审批的回合：CLI 会撤回该审批（control_cancel_request）。
    session.cancel().await.expect("cancel accepted");

    // 撤回必须先变成一个结构化事件，且绝不是 Allow。
    let stream = session.subscribe();
    let deadline = Duration::from_secs(60);
    let resolved = tokio::time::timeout(deadline, async {
        loop {
            let event = stream.recv().await.expect("stream open");
            if let EventPayload::PermissionResolved { request_id, decision } = event.payload()
                && *request_id == request
            {
                return *decision;
            }
        }
    })
    .await
    .expect("the interrupted approval must be resolved by a withdrawal");
    assert_eq!(
        resolved,
        PermissionDecision::Deny,
        "a withdrawn approval must never be reported as allowed"
    );

    let error = session
        .respond_permission(request, PermissionDecision::Allow)
        .await
        .expect_err("a withdrawn approval must not be answerable");
    assert!(
        matches!(error, regia_providers::ProviderError::AlreadyDecided { .. }),
        "unexpected error: {error:?}"
    );

    let events = collect_turn(&mut session, turn, Duration::from_secs(120))
        .await
        .expect("interrupted turn still ends");
    assert!(
        events.iter().all(|event| !matches!(
            event.payload(),
            EventPayload::PermissionResolved {
                decision: PermissionDecision::Allow,
                ..
            }
        )),
        "no Allow may ever be announced for a withdrawn approval"
    );
    assert!(
        !dir.path().join("live-withdrawn.txt").exists(),
        "the withdrawn write must not happen"
    );
    let _ = session.close().await;
}

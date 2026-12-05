//! fake Adapter 的边界测试：子进程真实运行（进程环境）、取消竞态、CLI 场景复用。

use regia_protocol::event::EventPayload;
use regia_protocol::ids::TurnId;
use regia_providers::contract::{ContractScenario, ContractSubject, FakeSubject, ScenarioReport, assert_fake_contract};
use regia_providers::fake::{FakeAdapter, FakePlan, ScriptStep};
use regia_providers::{ProviderAdapter, ProviderError, SessionContext};
use std::time::Duration;

#[tokio::test]
async fn fake_agent_reports_the_session_directory_through_the_adapter() {
    // 工作目录必须经由 Adapter 的输出断言，而不是绕过 Adapter 直接起一个子进程。
    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = FakeAdapter::new().with_plan(FakePlan::new(vec![ScriptStep::EchoCwd]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start");
    let turn = TurnId::new();
    session.send(turn, "pwd").await.expect("send");
    let events = regia_providers::contract::collect_turn(&mut session, turn, Duration::from_secs(5))
        .await
        .expect("collect");
    let expected = dir.path().to_string_lossy().into_owned();
    assert!(
        events.iter().any(|e| matches!(
            e.payload(),
            EventPayload::TextDelta { text } if text == &expected
        )),
        "expected the agent output to be the session cwd {expected}"
    );
}

#[tokio::test]
async fn cancel_from_idle_returns_no_active_turn() {
    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = FakeAdapter::new().with_plan(FakePlan::text("ok"));
    let session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start");
    assert!(matches!(session.cancel().await, Err(ProviderError::NoActiveTurn)));
}

#[tokio::test]
async fn second_send_during_turn_is_rejected_with_turn_in_progress() {
    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = FakeAdapter::new()
        .with_tail_delay(Duration::from_millis(100))
        .with_plan(FakePlan::text("slow"));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start");
    let turn = TurnId::new();
    session.send(turn, "first").await.expect("send");
    match session.send(TurnId::new(), "second").await {
        Err(ProviderError::TurnInProgress { turn_id }) => assert_eq!(turn_id, turn),
        other => panic!("expected TurnInProgress, got {other:?}"),
    }
    session.cancel().await.expect("cancel");
    let stream = session.subscribe();
    while let Some(event) = stream.recv().await {
        if matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            break;
        }
    }
}

#[tokio::test]
async fn contract_subject_can_skip_scenarios_it_cannot_trigger() {
    #[derive(Debug)]
    struct NoCrash(FakeSubject);

    impl ContractSubject for NoCrash {
        fn provider_id(&self) -> &str {
            self.0.provider_id()
        }
        fn cwd(&self) -> std::path::PathBuf {
            self.0.cwd()
        }
        fn adapter(&self, scenario: ContractScenario) -> Box<dyn ProviderAdapter> {
            self.0.adapter(scenario)
        }
        fn supports_scenario(&self, scenario: ContractScenario) -> bool {
            scenario != ContractScenario::Crash
        }
    }

    let dir = tempfile::tempdir().expect("tempdir");
    let reports = regia_providers::contract::run_contract(&NoCrash(FakeSubject::new(dir.path())))
        .await
        .expect("contract");
    assert!(
        reports
            .iter()
            .any(|r| matches!(r, ScenarioReport::Skipped(ContractScenario::Crash)))
    );
}

#[tokio::test]
async fn contract_reports_every_scenario() {
    let reports = assert_fake_contract().await.expect("contract");
    let scenarios: Vec<_> = reports
        .iter()
        .map(|r| match r {
            ScenarioReport::Passed(s) | ScenarioReport::Skipped(s) => *s,
            ScenarioReport::Failed(f) => f.scenario,
        })
        .collect();
    for scenario in ContractScenario::ALL {
        assert!(scenarios.contains(&scenario), "missing {scenario:?}");
    }
}

#[tokio::test]
async fn every_script_step_reaches_the_event_stream() {
    // 每种脚本步骤都必须经由 Adapter 出现在事件流里（而不是只做单元级的负载转换）。
    let dir = tempfile::tempdir().expect("tempdir");
    let adapter = FakeAdapter::new().with_plan(FakePlan::new(vec![
        ScriptStep::text("t"),
        ScriptStep::Reasoning("r".to_owned()),
        ScriptStep::tool_call("c", "Bash", serde_json::json!({"cmd": "ls"})),
        ScriptStep::ToolUpdate {
            call_id: "c".to_owned(),
            status: regia_protocol::event::ToolStatus::Failed,
            output: Some("boom".to_owned()),
        },
        ScriptStep::FileChange {
            path: "a".to_owned(),
            kind: regia_protocol::event::FileChangeKind::Add,
        },
        ScriptStep::Usage {
            input_tokens: Some(1),
            output_tokens: None,
            cost_usd: Some(0.5),
        },
        ScriptStep::Error {
            code: "x".to_owned(),
            detail: None,
        },
        ScriptStep::Native(serde_json::json!({"type": "n"})),
        ScriptStep::EchoCwd,
    ]));
    let mut session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start");
    let turn = TurnId::new();
    session.send(turn, "all steps").await.expect("send");
    let events = regia_providers::contract::collect_turn(&mut session, turn, Duration::from_secs(5))
        .await
        .expect("collect");
    let has = |pred: &dyn Fn(&EventPayload) -> bool| events.iter().any(|e| pred(e.payload()));
    assert!(has(&|p| matches!(p, EventPayload::TextDelta { .. })));
    assert!(has(&|p| matches!(p, EventPayload::Reasoning { .. })));
    assert!(has(&|p| matches!(p, EventPayload::ToolCall { .. })));
    assert!(has(&|p| matches!(p, EventPayload::ToolUpdate { .. })));
    assert!(has(&|p| matches!(p, EventPayload::FileChange { .. })));
    assert!(has(&|p| matches!(p, EventPayload::Usage { .. })));
    assert!(has(&|p| matches!(p, EventPayload::Error { .. })));
    assert!(has(&|p| matches!(p, EventPayload::NativeEvent { .. })));
    assert!(has(&|p| matches!(p, EventPayload::TurnEnd { .. })));
    // 每个事件都带原生来源，且都属于本回合。
    for event in &events {
        assert!(
            event.native.is_some(),
            "missing native source for {:?}",
            event.payload()
        );
        assert!(event.turn_id == Some(turn) || event.turn_id.is_none());
    }
}

#[tokio::test]
async fn adapter_is_object_safe_for_arc_dyn_management() {
    use std::sync::Arc;

    let adapter: Arc<dyn ProviderAdapter> = Arc::new(FakeAdapter::new());
    assert_eq!(adapter.id(), "fake");
    assert!(adapter.capabilities().contains(regia_providers::Capability::Cancel));

    // core 需要把 Adapter 跨线程共享。
    fn assert_send_sync<T: Send + Sync + ?Sized>(_value: &T) {}
    assert_send_sync(&adapter);

    let dir = tempfile::tempdir().expect("tempdir");
    let session = adapter
        .start_session(SessionContext::new(dir.path()))
        .await
        .expect("start");
    // 默认模拟 Claude Code：原生会话 id 在首轮输出后才分配。
    assert!(session.native_session_id().is_none());
}

#[test]
fn capability_wire_format_matches_provider_list_strings() {
    use regia_providers::{Capabilities, Capability};

    let caps = Capabilities::new([Capability::Resume, Capability::Cancel, Capability::PermissionRequests]);
    assert_eq!(
        caps.to_strings(),
        vec![
            "cancel".to_owned(),
            "permission_requests".to_owned(),
            "resume".to_owned()
        ]
    );
    // provider.list 的 provider info 也能直接承载这些字符串。
    let info = regia_protocol::methods::ProviderInfo {
        permission_modes: Vec::new(),
        models: Vec::new(),
        id: "fake".to_owned(),
        available: true,
        version: None,
        capabilities: caps.to_strings(),
        unavailable_reason: None,
    };
    let json = serde_json::to_value(&info).expect("serialize");
    assert_eq!(json["capabilities"][0], "cancel");
    assert_eq!(Capabilities::full().iter().count(), Capability::ALL.len());
}

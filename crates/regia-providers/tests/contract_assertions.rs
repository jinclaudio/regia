//! 契约套件断言的自我验证：这些断言本身必须能识别违约，而不是恒真。
//!
//! 「每回合恰好一个 TurnEnd」在受控关闭后、按回合计数；这里直接喂合成事件，证明
//! 重复终止事件与会话级 TurnEnd 都会让断言失败。

use regia_protocol::event::{Event, EventPayload, TurnOutcome};
use regia_protocol::ids::TurnId;
use regia_providers::AdapterEvent;
use regia_providers::contract::{assert_one_turn_end_per_turn, assert_single_turn_end};

fn end(turn: Option<TurnId>) -> AdapterEvent {
    AdapterEvent::new(
        turn,
        EventPayload::TurnEnd {
            outcome: TurnOutcome::Completed,
            reason: None,
        },
        None,
    )
}

fn delta(turn: TurnId, text: &str) -> AdapterEvent {
    AdapterEvent::for_turn(turn, EventPayload::TextDelta { text: text.to_owned() }, None)
}

#[test]
fn one_turn_end_per_turn_passes_for_two_turns() {
    let a = TurnId::new();
    let b = TurnId::new();
    let events = [delta(a, "a"), end(Some(a)), delta(b, "b"), end(Some(b))];
    assert!(assert_one_turn_end_per_turn(&events).is_ok());
}

#[test]
fn duplicate_turn_end_for_the_last_turn_fails() {
    let a = TurnId::new();
    let b = TurnId::new();
    // 关闭时又补发一个 TurnEnd（最后一个回合多发终止事件）。
    let events = [delta(a, "a"), end(Some(a)), delta(b, "b"), end(Some(b)), end(Some(b))];
    let result = assert_one_turn_end_per_turn(&events);
    assert!(result.is_err(), "duplicate TurnEnd must fail the assertion");
    assert_eq!(result.unwrap_err().0, "turn_end_unique");
}

#[test]
fn duplicate_turn_end_for_a_crashed_turn_fails() {
    let a = TurnId::new();
    let events = [end(Some(a)), end(Some(a))];
    let result = assert_one_turn_end_per_turn(&events);
    assert!(result.is_err(), "a crashed turn must not end twice");
}

#[test]
fn session_level_turn_end_fails() {
    let a = TurnId::new();
    let events = [end(Some(a)), end(None)];
    let result = assert_one_turn_end_per_turn(&events);
    assert!(result.is_err(), "TurnEnd must always be attributed to a turn");
    assert_eq!(result.unwrap_err().0, "turn_end_attribution");
}

#[test]
fn single_turn_end_helper_rejects_two_ends_and_non_final_end() {
    let a = TurnId::new();
    let two = [end(Some(a)), end(Some(a))];
    assert_eq!(assert_single_turn_end(&two).unwrap_err().0, "turn_end_unique");

    let not_final = [end(Some(a)), delta(a, "late")];
    assert_eq!(assert_single_turn_end(&not_final).unwrap_err().0, "turn_end_last");
}

#[test]
fn drain_to_eof_returns_events_then_terminates() {
    use tokio::time::Duration;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let (channel, mut stream) = regia_providers::EventChannel::pair();
        let a = TurnId::new();
        assert!(channel.send(delta(a, "x")), "send");
        assert!(channel.send(end(Some(a))), "send");
        drop(channel);
        let events = regia_providers::contract::drain_to_eof(&mut stream, Duration::from_secs(5))
            .await
            .expect("drain");
        assert_eq!(events.len(), 2);
        // EOF 是终态。
        assert!(
            tokio::time::timeout(Duration::from_millis(100), stream.recv())
                .await
                .expect("recv after EOF must return")
                .is_none()
        );
        let _: Option<Event> = None;
    });
}

// ---------------------------------------------------------------------------
// 审批契约的负向对照：这些断言必须能识破「假通过」。
//
// 旧检查把**所有** `ToolUpdate.output` 拼起来找标记，于是「带标记的失败更新」和「审批前
// 就产出的旧输出」都能让契约通过。
// ---------------------------------------------------------------------------

use regia_protocol::event::ToolStatus;
use regia_protocol::ids::PermissionRequestId;
use regia_providers::contract::check_approved_output;

fn resolved(request_id: PermissionRequestId) -> AdapterEvent {
    AdapterEvent::session_level(
        EventPayload::PermissionResolved {
            request_id,
            decision: regia_protocol::event::PermissionDecision::Allow,
        },
        None,
    )
}

fn update(call: &str, status: ToolStatus, output: Option<&str>) -> AdapterEvent {
    AdapterEvent::session_level(
        EventPayload::ToolUpdate {
            call_id: call.to_owned(),
            status,
            output: output.map(str::to_owned),
        },
        None,
    )
}

/// 获批调用真的以 `Completed` 收尾：通过。
#[test]
fn approved_output_passes_when_the_approved_call_completed() {
    let events = [
        resolved(PermissionRequestId::new()),
        update("exec-1", ToolStatus::Completed, Some("permission-ok\n")),
    ];
    assert!(check_approved_output(&events, "permission-ok").is_ok());
}

/// 负向对照 1：只有**失败**更新带标记 —— 必须失败（旧检查会通过）。
#[test]
fn approved_output_fails_for_a_marked_failure() {
    let events = [
        resolved(PermissionRequestId::new()),
        update("exec-1", ToolStatus::Failed, Some("permission-ok")),
    ];
    let error = check_approved_output(&events, "permission-ok").expect_err("a failure is not a result");
    assert_eq!(error.0, "permission_allowed_output");
}

/// 负向对照 2：标记来自审批**之前**就已经结束的调用 —— 必须失败。
#[test]
fn approved_output_fails_for_an_unrelated_earlier_output() {
    let events = [
        update("exec-old", ToolStatus::Completed, Some("permission-ok")),
        resolved(PermissionRequestId::new()),
    ];
    let error = check_approved_output(&events, "permission-ok").expect_err("earlier output is unrelated");
    assert_eq!(error.0, "permission_allowed_output");
}

/// 负向对照 3：完全没有 `PermissionResolved(Allow)` —— 必须失败（不能只凭工具输出）。
#[test]
fn approved_output_fails_without_an_allow_resolution() {
    let events = [update("exec-1", ToolStatus::Completed, Some("permission-ok"))];
    let error = check_approved_output(&events, "permission-ok").expect_err("no approval happened");
    assert_eq!(error.0, "permission_allowed_output");
}

// ---------------------------------------------------------------------------
// minor #7（r3）的负向对照：审批结果必须绑定**被批准的那个调用**，
// steering 必须证明**本次**输入被交付。
//
// 两个探针都曾通过旧断言：
// 1. 一条无关调用在审批决议之后完成，输出里带目标标记；
// 2. Agent 在 `turn/steer` 回包**之前**就吐出标记，回包之后什么都没做。
// ---------------------------------------------------------------------------

fn request(request_id: PermissionRequestId, input: serde_json::Value) -> AdapterEvent {
    AdapterEvent::session_level(
        EventPayload::PermissionRequest {
            request_id,
            tool: "command_execution".to_owned(),
            input,
        },
        None,
    )
}

/// 正例：获批调用（原生 `item_id`）自己完成并带标记 —— 通过。
#[test]
fn approved_output_passes_when_the_approved_call_id_completed() {
    let id = PermissionRequestId::new();
    let events = [
        request(id, serde_json::json!({"item_id": "exec-approved"})),
        resolved(id),
        update("exec-approved", ToolStatus::Completed, Some("permission-ok")),
    ];
    assert!(check_approved_output(&events, "permission-ok").is_ok());
}

/// 负向对照 4（复审 minor #7）：**无关**调用在决议之后完成并带标记 —— 必须失败。
#[test]
fn approved_output_fails_when_an_unrelated_call_completed_later() {
    let id = PermissionRequestId::new();
    let events = [
        request(id, serde_json::json!({"item_id": "exec-approved"})),
        resolved(id),
        update("exec-unrelated", ToolStatus::Completed, Some("permission-ok")),
    ];
    let error = check_approved_output(&events, "permission-ok")
        .expect_err("an unrelated call completing after the resolution is not the approved call");
    assert_eq!(error.0, "permission_allowed_output");
}

/// 负向对照 5：批准的是 A，A 自己失败了，B 带标记完成 —— 必须失败。
#[test]
fn approved_output_fails_when_the_approved_call_failed() {
    let id = PermissionRequestId::new();
    let events = [
        request(id, serde_json::json!({"item_id": "exec-approved"})),
        resolved(id),
        update("exec-approved", ToolStatus::Failed, Some("permission-ok")),
        update("exec-other", ToolStatus::Completed, Some("permission-ok")),
    ];
    assert!(
        check_approved_output(&events, "permission-ok").is_err(),
        "another call's output must not stand in for the approved call"
    );
}

/// 取不到原生调用 id 时（Claude 的审批输入没有 item id）退回原规则，不误报。
#[test]
fn approved_output_falls_back_when_no_native_call_id_is_available() {
    let id = PermissionRequestId::new();
    let events = [
        request(id, serde_json::json!({"file_path": "/tmp/x"})),
        resolved(id),
        update("toolu_1", ToolStatus::Completed, Some("permission-ok")),
    ];
    assert!(check_approved_output(&events, "permission-ok").is_ok());
}

/// steering 负向对照：标记只在提交**之前**出现 —— 必须失败。
#[test]
fn steered_text_before_the_steer_does_not_count_as_delivery() {
    use regia_providers::contract::check_steered_text;
    let error = check_steered_text("regia-steer-abc", "", "regia-steer-abc")
        .expect_err("output produced before the steer is not proof of delivery");
    assert_eq!(error.0, "steering_delivered");
}

/// steering 正例：提交之后回显了本次口令 —— 通过（无论是否也在之前出现过）。
#[test]
fn steered_text_after_the_steer_proves_delivery() {
    use regia_providers::contract::check_steered_text;
    assert!(check_steered_text("", "regia-steer-abc", "regia-steer-abc").is_ok());
    assert!(check_steered_text("regia-steer-abc", "regia-steer-abc", "regia-steer-abc").is_ok());
}

/// steering 负向对照：Agent 只回显了**旧口令**（或别的字符串），提交之后没有本次口令。
#[test]
fn steered_text_of_a_previous_token_is_not_delivery() {
    use regia_providers::contract::check_steered_text;
    let error = check_steered_text("", "regia-steer-old", "regia-steer-new")
        .expect_err("a different token is not this steer's input");
    assert_eq!(error.0, "steering_delivered");
}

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

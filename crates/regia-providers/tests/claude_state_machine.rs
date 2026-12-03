//! 回合生命周期状态机的表驱动测试。
//!
//! 审查要求「覆盖每个 (状态, 输入) 组合」。这里把 [`Translator`] 的五个生命周期入口
//! （`begin_turn` / `begin_cancel` / `on_frame`(result|control_response|delta) /
//! `on_receipt_timeout` / `on_eof`）压成一张 `(初始状态, 输入, 期望快照)` 表：
//!
//! - **状态**由 [`Translator`] 的公开观测面完整描述：`active_turn()`、
//!   `awaiting_receipt()`、`cancel_status()`，加上本步产生的事件；
//! - **输入**列用 [`Step`]，一步就是一次真实入口调用；
//! - **期望**列同时断言「本步产生的 `TurnEnd`」「会话级错误数」「本步返回值」，
//!   因此任何「多一个 `TurnEnd`」「把失败粉饰成取消」「提前开放槽位」都会被抓住。
//!
//! 表中同时覆盖三条硬不变量：
//!
//! 1. 一个回合恰好一个 `TurnEnd`（含 `result` 已提交但回执未到的 `Unwinding` 里进程退出）；
//! 2. 槽位只在「result 已提交」且「interrupt 回执已到」后释放；
//! 3. 迟到帧归属最近结束的回合，绝不落到下一回合。

use regia_protocol::event::{EventPayload, TurnOutcome};
use regia_protocol::ids::TurnId;
use regia_providers::ProviderError;
use regia_providers::claude::Translator;
use regia_providers::claude::translate::CancelStatus;
use serde_json::{Value, json};

/// 表里用下标代替裸 `TurnId`，断言打印更可读。
const A: usize = 0;
const B: usize = 1;

/// 槽位状态的可观测投影。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Idle,
    Running(usize),
    Unwinding(usize),
}

/// 一次入口调用。
#[derive(Clone, Copy, Debug)]
enum Step {
    Begin(usize),
    CancelTurn(usize),
    CancelActive,
    /// 与当前 interrupt 的 `request_id` 匹配、`subtype: "success"` 的回执。
    Ack,
    /// 与当前 interrupt 匹配但 `subtype: "error"` 的回执（CLI 拒绝中断）。
    AckError,
    /// 别人的 `request_id`：不得改变任何状态。
    ForeignAck,
    /// 把 interrupt 帧原样回抄的回显帧（不是回执）。
    Echo,
    ResultSuccess,
    ResultMaxTurns,
    /// `is_error` + `error_during_execution` + `terminal_reason: aborted_streaming`。
    ResultAborted,
    /// 普通 `error_during_execution`：不足以证明中断。
    ResultErrorDuringExecution,
    Delta,
    ReceiptTimeout,
    Eof,
}

/// 一步产生的可观测副作用（最后一步用它断言返回值）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Effect {
    None,
    SendOk,
    SendInProgress(usize),
    CancelOk,
    CancelNotRunning(usize),
    CancelNoActiveTurn,
    /// 一条文本增量（括号里是归属回合）。
    Text(Option<usize>),
}

/// 一步的观测结果：`(效果, 回合终点, 会话级错误码, 回合级错误码)`。
type StepReport = (
    Effect,
    Vec<(usize, TurnOutcome)>,
    Vec<&'static str>,
    Vec<(usize, &'static str)>,
);

/// 一步产生的回合终点与错误（内部累积用）。
#[derive(Default)]
struct Observed {
    ends: Vec<(usize, TurnOutcome)>,
    session_errors: Vec<&'static str>,
    turn_errors: Vec<(usize, &'static str)>,
}

impl Observed {
    fn into_report(self, effect: Effect) -> StepReport {
        (effect, self.ends, self.session_errors, self.turn_errors)
    }
}

/// 一行期望。
struct Expect {
    slot: Slot,
    awaiting: bool,
    /// 本步为该回合产生的 `TurnEnd`（含重复，用于抓「第二个 TurnEnd」）。
    ends: Vec<(usize, TurnOutcome)>,
    /// 本步产生的会话级错误码（`turn_id == None`）。
    session_errors: Vec<&'static str>,
    /// 本步产生的回合级错误码（`Some(turn)`）。
    turn_errors: Vec<(usize, &'static str)>,
    effect: Effect,
}

fn expect(slot: Slot) -> Expect {
    Expect {
        slot,
        awaiting: matches!(slot, Slot::Unwinding(_)),
        ends: Vec::new(),
        session_errors: Vec::new(),
        turn_errors: Vec::new(),
        effect: Effect::None,
    }
}

/// 把一批 `Output` 归约成断言用的三元组。
fn absorb(
    turns: &[TurnId],
    outputs: Vec<regia_providers::claude::Output>,
    ends: &mut Vec<(usize, TurnOutcome)>,
    session_errors: &mut Vec<&'static str>,
    turn_errors: &mut Vec<(usize, &'static str)>,
) {
    let index_of = |turn: TurnId| {
        turns
            .iter()
            .position(|candidate| *candidate == turn)
            .unwrap_or_else(|| panic!("unknown turn id {turn}"))
    };
    for output in outputs {
        let regia_providers::claude::Output::Event(event) = output else {
            continue;
        };
        match event.payload() {
            EventPayload::TurnEnd { outcome, .. } => {
                let index = index_of(event.turn_id.expect("TurnEnd is attributed to a turn"));
                ends.push((index, *outcome));
            }
            EventPayload::Error { code, .. } => match event.turn_id {
                Some(turn) => turn_errors.push((index_of(turn), leak(code))),
                None => session_errors.push(leak(code)),
            },
            _ => {}
        }
    }
}

/// 驱动：把 [`Step`] 翻译成真实调用，并记录本步产生的事件。
struct Rig {
    translator: Translator,
    turns: Vec<TurnId>,
    /// 每个回合最近一次 interrupt 的 `request_id`。
    interrupts: Vec<Option<String>>,
}

impl Rig {
    fn new() -> Self {
        Self {
            translator: Translator::new(),
            turns: vec![TurnId::new(), TurnId::new()],
            interrupts: vec![None, None],
        }
    }

    fn id(&self, index: usize) -> TurnId {
        self.turns[index]
    }

    fn index_of(&self, turn: TurnId) -> usize {
        self.turns
            .iter()
            .position(|candidate| *candidate == turn)
            .unwrap_or_else(|| panic!("unknown turn id {turn}"))
    }

    fn slot(&self) -> Slot {
        match self.translator.active_turn() {
            None => Slot::Idle,
            Some(turn) => {
                let index = self.index_of(turn);
                if self.translator.awaiting_receipt() {
                    Slot::Unwinding(index)
                } else {
                    Slot::Running(index)
                }
            }
        }
    }

    /// 执行一步，返回本步的观测结果。
    fn run(&mut self, step: Step) -> StepReport {
        let mut observed = Observed::default();
        let mut effect = Effect::None;

        match step {
            Step::Begin(index) => {
                let turn = self.id(index);
                match self.translator.begin_turn(turn) {
                    Ok(()) => effect = Effect::SendOk,
                    Err(ProviderError::TurnInProgress { turn_id }) => {
                        effect = Effect::SendInProgress(self.index_of(turn_id));
                    }
                    Err(error) => panic!("unexpected begin_turn error: {error:?}"),
                }
            }
            Step::CancelTurn(index) => {
                let turn = self.id(index);
                match self.translator.begin_cancel(Some(turn)) {
                    Ok(start) => {
                        if let Some(frame) = start.frame {
                            self.interrupts[index] = Some(frame["request_id"].as_str().expect("request id").to_owned());
                        }
                        effect = Effect::CancelOk;
                    }
                    Err(ProviderError::TurnNotRunning { turn_id }) => {
                        effect = Effect::CancelNotRunning(self.index_of(turn_id));
                    }
                    Err(error) => panic!("unexpected begin_cancel error: {error:?}"),
                }
            }
            Step::CancelActive => match self.translator.begin_cancel(None) {
                Ok(start) => {
                    if let Some(frame) = start.frame {
                        let slot = self.slot();
                        if let Slot::Running(index) | Slot::Unwinding(index) = slot {
                            self.interrupts[index] = Some(frame["request_id"].as_str().expect("request id").to_owned());
                        }
                    }
                    effect = Effect::CancelOk;
                }
                Err(ProviderError::NoActiveTurn) => effect = Effect::CancelNoActiveTurn,
                Err(error) => panic!("unexpected begin_cancel error: {error:?}"),
            },
            Step::Ack | Step::AckError => {
                let request_id = self
                    .interrupts
                    .iter()
                    .filter_map(|id| id.clone())
                    .next_back()
                    .expect("an interrupt was requested before acknowledging");
                let subtype = if matches!(step, Step::Ack) { "success" } else { "error" };
                absorb(
                    &self.turns,
                    self.translator.on_frame(json!({
                        "type": "control_response",
                        "response": {"subtype": subtype, "request_id": request_id, "response": {}}
                    })),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::ForeignAck => {
                absorb(
                    &self.turns,
                    self.translator.on_frame(json!({
                        "type": "control_response",
                        "response": {"subtype": "success", "request_id": "regia-interrupt-someone-else", "response": {}}
                    })),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::Echo => {
                let request_id = self
                    .interrupts
                    .iter()
                    .filter_map(|id| id.clone())
                    .next_back()
                    .expect("an interrupt was requested before echoing");
                // 回显：把我们的 control_request 原样再送回来。
                absorb(
                    &self.turns,
                    self.translator.on_frame(json!({
                        "type": "control_request",
                        "request_id": request_id,
                        "request": {"subtype": "interrupt"},
                    })),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::ResultSuccess => {
                absorb(
                    &self.turns,
                    self.translator.on_frame(json!({
                        "type": "result", "subtype": "success", "is_error": false,
                        "usage": {"input_tokens": 1, "output_tokens": 2}
                    })),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::ResultMaxTurns => {
                absorb(
                    &self.turns,
                    self.translator.on_frame(json!({
                        "type": "result", "subtype": "error_max_turns", "is_error": true,
                        "terminal_reason": "max_turns"
                    })),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::ResultAborted => {
                absorb(
                    &self.turns,
                    self.translator.on_frame(json!({
                        "type": "result", "subtype": "error_during_execution", "is_error": true,
                        "terminal_reason": "aborted_streaming"
                    })),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::ResultErrorDuringExecution => {
                absorb(
                    &self.turns,
                    self.translator.on_frame(json!({
                        "type": "result", "subtype": "error_during_execution", "is_error": true
                    })),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::Delta => {
                let outputs = self.translator.on_frame(json!({
                    "type": "stream_event",
                    "event": {
                        "type": "content_block_delta",
                        "index": 0,
                        "delta": {"type": "text_delta", "text": "x"}
                    }
                }));
                for output in outputs {
                    if let regia_providers::claude::Output::Event(event) = output
                        && let EventPayload::TextDelta { .. } = event.payload()
                    {
                        effect = Effect::Text(event.turn_id.map(|turn| self.index_of(turn)));
                    }
                }
            }
            Step::ReceiptTimeout => {
                absorb(
                    &self.turns,
                    self.translator.on_receipt_timeout(),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
            Step::Eof => {
                absorb(
                    &self.turns,
                    self.translator.on_eof(Some(7)),
                    &mut observed.ends,
                    &mut observed.session_errors,
                    &mut observed.turn_errors,
                );
            }
        }
        observed.into_report(effect)
    }
}

/// `ErrorPayload` 的 `code` 是 `String`：这里为断言借一份 `'static` 副本。
fn leak(code: &str) -> &'static str {
    match code {
        "agent_crashed" => "agent_crashed",
        "interrupt_unacknowledged" => "interrupt_unacknowledged",
        other => Box::leak(other.to_owned().into_boxed_str()),
    }
}

#[test]
fn lifecycle_transition_table() {
    // (说明, 前置步骤, 被测步骤, 期望)
    let cases: Vec<(&str, Vec<Step>, Step, Expect)> = vec![
        // ---------- Idle ----------
        (
            "Idle + begin_turn(A) → Running(A)",
            vec![],
            Step::Begin(A),
            Expect {
                effect: Effect::SendOk,
                ..expect(Slot::Running(A))
            },
        ),
        (
            "Idle + cancel(None) → NoActiveTurn",
            vec![],
            Step::CancelActive,
            Expect {
                effect: Effect::CancelNoActiveTurn,
                ..expect(Slot::Idle)
            },
        ),
        (
            "Idle + cancel(A) → TurnNotRunning",
            vec![],
            Step::CancelTurn(A),
            Expect {
                effect: Effect::CancelNotRunning(A),
                ..expect(Slot::Idle)
            },
        ),
        (
            "Idle + 迟到 result → 无 TurnEnd（绝不凭空造终点）",
            vec![],
            Step::ResultSuccess,
            expect(Slot::Idle),
        ),
        (
            "Idle + 迟到 delta → 无归属（还没有任何已结束回合）",
            vec![],
            Step::Delta,
            Expect {
                effect: Effect::Text(None),
                ..expect(Slot::Idle)
            },
        ),
        ("Idle + eof → 不制造终点", vec![], Step::Eof, expect(Slot::Idle)),
        (
            "Idle + 回执超时 → 不制造错误（没有在途回执）",
            vec![],
            Step::ReceiptTimeout,
            expect(Slot::Idle),
        ),
        // ---------- Running(A)，无中断 ----------
        (
            "Running(A) + begin_turn(B) → TurnInProgress(A)",
            vec![Step::Begin(A)],
            Step::Begin(B),
            Expect {
                effect: Effect::SendInProgress(A),
                ..expect(Slot::Running(A))
            },
        ),
        (
            "Running(A) + result(success) → Idle + TurnEnd{Completed}",
            vec![Step::Begin(A)],
            Step::ResultSuccess,
            Expect {
                ends: vec![(A, TurnOutcome::Completed)],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Running(A) + result(error_max_turns) → Idle + TurnEnd{Failed}",
            vec![Step::Begin(A)],
            Step::ResultMaxTurns,
            Expect {
                ends: vec![(A, TurnOutcome::Failed)],
                turn_errors: vec![(A, "claude_result_error")],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Running(A) + eof → Error(agent_crashed) + 唯一 TurnEnd{Failed}",
            vec![Step::Begin(A)],
            Step::Eof,
            Expect {
                ends: vec![(A, TurnOutcome::Failed)],
                turn_errors: vec![(A, "agent_crashed")],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Running(A) + 别人的回执 → 不变",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::ForeignAck,
            expect(Slot::Running(A)),
        ),
        // ---------- Running(A)，中断在途、无回执 ----------
        (
            "Running(A, irq) + begin_turn(B) → TurnInProgress(A)",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::Begin(B),
            Expect {
                effect: Effect::SendInProgress(A),
                ..expect(Slot::Running(A))
            },
        ),
        (
            "Running(A, irq) + 重复 cancel → 幂等（不再写 interrupt）",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::CancelTurn(A),
            Expect {
                effect: Effect::CancelOk,
                ..expect(Slot::Running(A))
            },
        ),
        (
            "Running(A, irq) + 回显（非回执）→ 不确认",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::Echo,
            expect(Slot::Running(A)),
        ),
        (
            "Running(A, irq) + result(success) 无回执 → Unwinding + Completed（不是 Cancelled）",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::ResultSuccess,
            Expect {
                ends: vec![(A, TurnOutcome::Completed)],
                ..expect(Slot::Unwinding(A))
            },
        ),
        (
            "Running(A, irq) + result(error_max_turns) 无回执 → Unwinding + Failed",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::ResultMaxTurns,
            Expect {
                ends: vec![(A, TurnOutcome::Failed)],
                turn_errors: vec![(A, "claude_result_error")],
                ..expect(Slot::Unwinding(A))
            },
        ),
        (
            "Running(A, irq) + 普通 error_during_execution 无回执 → Unwinding + Failed",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::ResultErrorDuringExecution,
            Expect {
                ends: vec![(A, TurnOutcome::Failed)],
                turn_errors: vec![(A, "claude_result_error")],
                ..expect(Slot::Unwinding(A))
            },
        ),
        (
            "Running(A, irq) + 回执 error → Rejected（仍在运行）",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::AckError,
            expect(Slot::Running(A)),
        ),
        (
            "Running(A, irq) + 回执 error 后可重发一次 interrupt",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::AckError],
            Step::CancelTurn(A),
            Expect {
                effect: Effect::CancelOk,
                ..expect(Slot::Running(A))
            },
        ),
        (
            "Running(A, irq 已确认) + result(aborted) → Idle + Cancelled",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::Ack],
            Step::ResultAborted,
            Expect {
                ends: vec![(A, TurnOutcome::Cancelled)],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Running(A, irq 已确认) + result(success) → Idle + Completed（不伪装取消）",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::Ack],
            Step::ResultSuccess,
            Expect {
                ends: vec![(A, TurnOutcome::Completed)],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Running(A, irq 已确认) + 普通 error_during_execution → Idle + Failed",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::Ack],
            Step::ResultErrorDuringExecution,
            Expect {
                ends: vec![(A, TurnOutcome::Failed)],
                turn_errors: vec![(A, "claude_result_error")],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Running(A, irq 已确认) + eof → 仍是 Failed（崩溃不粉饰成取消）",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::Ack],
            Step::Eof,
            Expect {
                ends: vec![(A, TurnOutcome::Failed)],
                turn_errors: vec![(A, "agent_crashed")],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Running(A, irq) + cancel(B) → TurnNotRunning(B)",
            vec![Step::Begin(A), Step::CancelTurn(A)],
            Step::CancelTurn(B),
            Expect {
                effect: Effect::CancelNotRunning(B),
                ..expect(Slot::Running(A))
            },
        ),
        // ---------- Unwinding(A)：result 已提交、回执未到 ----------
        (
            "Unwinding(A) + begin_turn(B) → TurnInProgress(A)",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::Begin(B),
            Expect {
                effect: Effect::SendInProgress(A),
                ..expect(Slot::Unwinding(A))
            },
        ),
        (
            "Unwinding(A) + cancel(A) → TurnNotRunning（取消已太晚）",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::CancelTurn(A),
            Expect {
                effect: Effect::CancelNotRunning(A),
                ..expect(Slot::Unwinding(A))
            },
        ),
        (
            "Unwinding(A) + 迟到回执 → Idle（释放槽位，不改终态）",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::Ack,
            expect(Slot::Idle),
        ),
        (
            "Unwinding(A) + 别人的回执 → 仍占用槽位",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::ForeignAck,
            expect(Slot::Unwinding(A)),
        ),
        (
            "Unwinding(A) + 回执超时 → 会话级错误，无第二个 TurnEnd",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::ReceiptTimeout,
            Expect {
                session_errors: vec!["interrupt_unacknowledged"],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Unwinding(A) + eof → 会话级 agent_crashed，无第二个 TurnEnd",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::Eof,
            Expect {
                session_errors: vec!["agent_crashed"],
                ..expect(Slot::Idle)
            },
        ),
        (
            "Unwinding(A) + 迟到 result → 无第二个 TurnEnd",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::ResultSuccess,
            expect(Slot::Unwinding(A)),
        ),
        (
            "Unwinding(A) + 迟到 delta → 归属 A",
            vec![Step::Begin(A), Step::CancelTurn(A), Step::ResultSuccess],
            Step::Delta,
            Expect {
                effect: Effect::Text(Some(A)),
                ..expect(Slot::Unwinding(A))
            },
        ),
        // ---------- Idle（A 已结束，B 未开始）----------
        (
            "Idle(A 刚结束) + begin_turn(B) → Running(B)",
            vec![Step::Begin(A), Step::ResultSuccess],
            Step::Begin(B),
            Expect {
                effect: Effect::SendOk,
                ..expect(Slot::Running(B))
            },
        ),
        (
            "Idle(A 刚结束) + 迟到 delta → 归属 A，不归 B",
            vec![Step::Begin(A), Step::ResultSuccess],
            Step::Delta,
            Expect {
                effect: Effect::Text(Some(A)),
                ..expect(Slot::Idle)
            },
        ),
        (
            "B 运行中 + 迟到 delta → 归属 B（当前回合优先）",
            vec![Step::Begin(A), Step::ResultSuccess, Step::Begin(B)],
            Step::Delta,
            Expect {
                effect: Effect::Text(Some(B)),
                ..expect(Slot::Running(B))
            },
        ),
        (
            "Idle(A 刚结束) + 迟到 result → 无第二个 TurnEnd，且不开放错误",
            vec![Step::Begin(A), Step::ResultSuccess],
            Step::ResultSuccess,
            expect(Slot::Idle),
        ),
        (
            "Idle(A 刚结束) + cancel(A) → TurnNotRunning",
            vec![Step::Begin(A), Step::ResultSuccess],
            Step::CancelTurn(A),
            Expect {
                effect: Effect::CancelNotRunning(A),
                ..expect(Slot::Idle)
            },
        ),
    ];

    for (name, setup, step, expected) in cases {
        let mut rig = Rig::new();
        for setup_step in &setup {
            rig.run(*setup_step);
        }
        let (effect, ends, session_errors, turn_errors) = rig.run(step);
        assert_eq!(rig.slot(), expected.slot, "{name}: slot after {step:?}");
        assert_eq!(
            rig.translator.awaiting_receipt(),
            expected.awaiting,
            "{name}: awaiting_receipt"
        );
        assert_eq!(ends, expected.ends, "{name}: TurnEnd set after {step:?}");
        assert_eq!(session_errors, expected.session_errors, "{name}: session-level errors");
        assert_eq!(turn_errors, expected.turn_errors, "{name}: turn-level errors");
        assert_eq!(effect, expected.effect, "{name}: effect of {step:?}");
    }
}

/// 取消状态机与槽位状态机必须一起演进：`cancel_status` 的每个取值都对应一种可解释的
/// 槽位状态，且只有 `Cancelled` 允许 `cancel_turn` 返回 `Ok`。
#[test]
fn cancel_status_matches_the_slot() {
    let mut rig = Rig::new();
    rig.run(Step::Begin(A));
    assert_eq!(rig.translator.cancel_status(rig.id(A)), CancelStatus::Unknown);

    rig.run(Step::CancelTurn(A));
    assert_eq!(rig.translator.cancel_status(rig.id(A)), CancelStatus::Pending);

    // 回执不是确认。
    rig.run(Step::Ack);
    assert_eq!(rig.translator.cancel_status(rig.id(A)), CancelStatus::Pending);

    rig.run(Step::ResultAborted);
    assert_eq!(rig.translator.cancel_status(rig.id(A)), CancelStatus::Cancelled);
    assert_eq!(rig.slot(), Slot::Idle, "cancelled turn releases the slot at once");

    // 回执 success 但回合自然完成：Finished，绝不 Cancelled。
    rig.run(Step::Begin(B));
    rig.run(Step::CancelTurn(B));
    rig.run(Step::Ack);
    rig.run(Step::ResultSuccess);
    assert_eq!(
        rig.translator.cancel_status(rig.id(B)),
        CancelStatus::Finished(TurnOutcome::Completed)
    );
}

/// 回执 error + 回合仍运行 → `Rejected`；随后进程退出 → 崩溃，仍然不是取消。
#[test]
fn rejected_interrupt_then_crash_is_reported_as_crashed() {
    let mut rig = Rig::new();
    rig.run(Step::Begin(A));
    rig.run(Step::CancelTurn(A));
    rig.run(Step::AckError);
    assert_eq!(rig.translator.cancel_status(rig.id(A)), CancelStatus::Rejected);
    rig.run(Step::Eof);
    assert_eq!(rig.translator.cancel_status(rig.id(A)), CancelStatus::Crashed);
}

/// 一个回合恰好一个 `TurnEnd`：把整条「中断 → 回执 → 结果 → 迟到帧 → EOF」链路跑一遍，
/// 统计所有终点，数量必须是 1。
#[test]
fn exactly_one_turn_end_per_turn_across_the_whole_flow() {
    let mut rig = Rig::new();
    rig.run(Step::Begin(A));
    rig.run(Step::CancelTurn(A));
    let (_, ends, _, _) = rig.run(Step::ResultAborted);
    assert_eq!(ends.len(), 1);
    // 结果之后的每一帧都不得再造终点。
    for step in [Step::Delta, Step::Ack, Step::Ack, Step::ResultSuccess, Step::Eof] {
        let (_, ends, _, _) = rig.run(step);
        assert!(ends.is_empty(), "{step:?} produced a duplicate TurnEnd: {ends:?}");
    }
}

/// 中断帧的形状：`control_request` + `interrupt`，带稳定的 `request_id`。
#[test]
fn interrupt_frame_is_a_control_request_for_the_original_turn() {
    let mut translator = Translator::new();
    let turn = TurnId::new();
    translator.begin_turn(turn).unwrap();
    let start = translator.begin_cancel(Some(turn)).expect("cancel accepted");
    assert_eq!(start.turn_id, turn);
    let frame: &Value = start.frame.as_ref().expect("interrupt frame");
    assert_eq!(frame["type"], "control_request");
    assert_eq!(frame["request"]["subtype"], "interrupt");
    assert!(frame["request_id"].as_str().is_some_and(|id| !id.is_empty()));
}

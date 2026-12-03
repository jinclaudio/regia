//! 可复用契约测试套件。
//!
//! 每个 Adapter 都应当通过同一套断言：创建会话、发送、流式增量、每回合恰好一个 TurnEnd
//! （含取消、崩溃、错误路径）、回合归属、取消、进程崩溃后 `failed` 的 TurnEnd、steering、
//! 原生会话 id 的延迟分配、每条路径上的原生来源、unsupported 能力。
//!
//! 套件用 [`ContractSubject`] 描述被测对象：每个检查都通过 `adapter(scenario)` 拿到一个
//! **全新的** Adapter（fake 的脚本按发送顺序消费，跨检查复用会串味；真实 Adapter 也可以
//! 为崩溃场景返回带测试钩子的实例）。场景由 [`ContractScenario`] 给出：
//!
//! - 「每回合恰好一个 TurnEnd」在受控关闭（`close`）后读到 EOF，再按回合计数，因此
//!   最后一个回合或崩溃回合多发终止事件都会失败（见 [`assert_one_turn_end_per_turn`]）；
//! - 流式场景支持生产端闸门（[`ContractSubject::prepare`]），闸门关着时回合不得结束，
//!   以此证明增量不是批量缓冲；
//! - 真实 Adapter 的 live 测试用 `#[ignore]` 标注，并以 [`live_enabled`]（`REGIA_LIVE=1`）守护；
//! - 无法自动触发的场景通过 [`ContractSubject::supports_scenario`] 声明跳过。
//!
//! fake 的参考实现见 [`FakeSubject`] 与 [`assert_fake_contract`]。

use crate::fake::{FakeAdapter, FakePlan, ScriptStep, StreamGate};
use crate::{
    AdapterEvent, Capabilities, Capability, ProviderAdapter, ProviderError, Session, SessionContext, TurnInput,
};
use regia_protocol::event::{EventPayload, PermissionDecision, TurnOutcome};
use regia_protocol::ids::{NativeSessionId, PermissionRequestId, TurnId};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// 单条断言的等待上限。live Adapter 可能较慢，因此比单元测试宽松。
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(60);

/// 真实 Adapter 的 live 测试是否启用（`REGIA_LIVE=1`）。
pub fn live_enabled() -> bool {
    matches!(std::env::var("REGIA_LIVE").as_deref(), Ok("1"))
}

/// 契约场景。每个场景使用独立的 Adapter 与会话。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContractScenario {
    /// 创建、发送、正常完成。
    Basic,
    /// 流式输出至少一个增量。
    Streaming,
    /// 同一会话连续两个回合。
    MultiTurn,
    /// 回合进行中取消，之后继续使用。
    Cancel,
    /// Agent 进程在回合中退出。
    Crash,
    /// 回合内错误（非崩溃）。
    Error,
    /// 权限请求与单次决议。
    Permission,
    /// 只声明基本能力，所有可选能力调用返回 unsupported。
    MinimalCapabilities,
    /// Agent 在会话工作目录中执行 `pwd`，输出应为该目录。
    WorkingDirectory,
    /// 未声明 steering：回合中的追加输入不得伪装成已插入。
    UnsupportedSteering,
    /// 声明了 steering：输入真正进入脚本，回合不匹配时返回结构化错误。
    Steering,
    /// 首轮输出后才分配原生会话 id：发出会话级事件并可 `resume_session`。
    NativeAssignment,
    /// Agent 输出 Adapter 不认识的事件：产生 NativeEvent，会话不中断。
    ///
    /// 需要测试钩子才能稳定触发；默认跳过，由 Adapter 明确声明支持。
    UnknownEvent,
}

impl ContractScenario {
    /// 全部场景。
    pub const ALL: [ContractScenario; 13] = [
        ContractScenario::Basic,
        ContractScenario::Streaming,
        ContractScenario::MultiTurn,
        ContractScenario::Cancel,
        ContractScenario::Crash,
        ContractScenario::Error,
        ContractScenario::Permission,
        ContractScenario::MinimalCapabilities,
        ContractScenario::WorkingDirectory,
        ContractScenario::UnsupportedSteering,
        ContractScenario::Steering,
        ContractScenario::NativeAssignment,
        ContractScenario::UnknownEvent,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ContractScenario::Basic => "basic",
            ContractScenario::Streaming => "streaming",
            ContractScenario::MultiTurn => "multi_turn",
            ContractScenario::Cancel => "cancel",
            ContractScenario::Crash => "crash",
            ContractScenario::Error => "error",
            ContractScenario::Permission => "permission",
            ContractScenario::MinimalCapabilities => "minimal_capabilities",
            ContractScenario::WorkingDirectory => "working_directory",
            ContractScenario::UnsupportedSteering => "unsupported_steering",
            ContractScenario::Steering => "steering",
            ContractScenario::NativeAssignment => "native_assignment",
            ContractScenario::UnknownEvent => "unknown_event",
        }
    }
}

/// 契约测试失败。
#[derive(Debug, Clone, PartialEq)]
pub struct ContractFailure {
    pub scenario: ContractScenario,
    pub check: &'static str,
    pub detail: String,
}

impl std::fmt::Display for ContractFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}/{}] {}", self.scenario.as_str(), self.check, self.detail)
    }
}

impl std::error::Error for ContractFailure {}

type CheckResult = Result<(), (&'static str, String)>;

fn fail(check: &'static str, detail: impl Into<String>) -> CheckResult {
    Err((check, detail.into()))
}

/// 被测对象。实现者通常把 Adapter 的构造参数（CLI 路径、环境）保存在结构体里。
pub trait ContractSubject: Send + Sync + std::fmt::Debug {
    /// Provider id（`fake`、`claude-code`、`codex`）。
    fn provider_id(&self) -> &str;

    /// 会话工作目录。
    fn cwd(&self) -> PathBuf;

    /// 为场景创建全新的 Adapter。
    fn adapter(&self, scenario: ContractScenario) -> Box<dyn ProviderAdapter>;

    /// 场景是否可自动触发；返回 false 的检查会被跳过（记录为 skipped）。
    ///
    /// 需要注入故障的钩子（`UnknownEvent`）默认跳过；fake 显式打开。
    fn supports_scenario(&self, scenario: ContractScenario) -> bool {
        scenario != ContractScenario::UnknownEvent
    }

    /// 取消前的等待：让 Adapter 真正进入回合。真实 CLI 通常需要更久。
    fn cancel_grace(&self) -> Duration {
        Duration::from_millis(20)
    }

    /// 回合内每一步之间的可控停顿，用于证明流式增量在 TurnEnd 之前到达。
    /// 返回 `None` 表示被测对象无法注入停顿（此时仍然断言增量先于 TurnEnd）。
    fn step_delay(&self) -> Option<Duration> {
        None
    }

    /// 连同测试钩子一起准备被测对象（可选）。
    ///
    /// 默认只用 [`ContractSubject::adapter`]；能注入生产端停顿的 Adapter（fake）覆盖本方法，
    /// 返回同一个实例使用的 [`crate::fake::StreamGate`]，用于证明流式增量不是批量缓冲。
    /// 真实 Adapter 没有等价钩子时保持默认实现，流式场景退化为「首段先于 TurnEnd」的断言。
    fn prepare(&self, scenario: ContractScenario) -> PreparedSubject {
        PreparedSubject::new(self.adapter(scenario))
    }

    /// 单个场景的等待上限。
    fn timeout(&self) -> Duration {
        DEFAULT_TIMEOUT
    }
}

/// 一个场景的被测对象：Adapter 实例，外加可选的测试钩子。
pub struct PreparedSubject {
    pub adapter: Box<dyn ProviderAdapter>,
    /// 生产端闸门：Adapter 发出首段文本后暂停，直到调用方放行。
    pub gate: Option<Arc<StreamGate>>,
}

impl PreparedSubject {
    pub fn new(adapter: Box<dyn ProviderAdapter>) -> Self {
        Self { adapter, gate: None }
    }

    pub fn with_gate(adapter: Box<dyn ProviderAdapter>, gate: Option<Arc<StreamGate>>) -> Self {
        Self { adapter, gate }
    }
}

/// 一个场景的执行结果。
#[derive(Debug, Clone, PartialEq)]
pub enum ScenarioReport {
    Passed(ContractScenario),
    Skipped(ContractScenario),
    Failed(ContractFailure),
}

impl std::fmt::Display for ScenarioReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ScenarioReport::Passed(s) => write!(f, "passed: {}", s.as_str()),
            ScenarioReport::Skipped(s) => write!(f, "skipped: {}", s.as_str()),
            ScenarioReport::Failed(failure) => {
                f.write_str("failed: ")?;
                std::fmt::Display::fmt(failure, f)
            }
        }
    }
}

/// 运行全部场景。返回每个场景的报告；任何失败都会使整体返回 `Err`（保留全部报告）。
pub async fn run_contract(subject: &dyn ContractSubject) -> Result<Vec<ScenarioReport>, ContractError> {
    let mut reports = Vec::new();
    for scenario in ContractScenario::ALL {
        if !subject.supports_scenario(scenario) {
            reports.push(ScenarioReport::Skipped(scenario));
            continue;
        }
        let prepared = subject.prepare(scenario);
        let target = ContractTarget {
            adapter: prepared.adapter.as_ref(),
            cwd: subject.cwd(),
            cancel_grace: subject.cancel_grace(),
            step_delay: subject.step_delay(),
            timeout: subject.timeout(),
            gate: prepared.gate,
        };
        match run_scenario(scenario, &target).await {
            Ok(()) => reports.push(ScenarioReport::Passed(scenario)),
            Err((check, detail)) => {
                let failure = ContractFailure {
                    scenario,
                    check,
                    detail,
                };
                reports.push(ScenarioReport::Failed(failure));
            }
        }
    }
    if reports.iter().any(|r| matches!(r, ScenarioReport::Failed(_))) {
        return Err(ContractError { reports });
    }
    Ok(reports)
}

/// 契约测试的整体结果。
#[derive(Debug, Clone, PartialEq)]
pub struct ContractError {
    pub reports: Vec<ScenarioReport>,
}

impl std::fmt::Display for ContractError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let failures: Vec<_> = self
            .reports
            .iter()
            .filter(|r| matches!(r, ScenarioReport::Failed(_)))
            .collect();
        writeln!(f, "{} contract scenario(s) failed", failures.len())?;
        for report in failures {
            writeln!(f, "  {report}")?;
        }
        Ok(())
    }
}

impl std::error::Error for ContractError {}

/// 场景内的测试目标。
pub struct ContractTarget<'a> {
    pub adapter: &'a dyn ProviderAdapter,
    pub cwd: PathBuf,
    cancel_grace: Duration,
    step_delay: Option<Duration>,
    timeout: Duration,
    gate: Option<Arc<StreamGate>>,
}

impl ContractTarget<'_> {
    /// 被测对象提供的步间停顿（见 [`ContractSubject::step_delay`]）。
    pub fn step_delay(&self) -> Option<Duration> {
        self.step_delay
    }

    /// 被测对象提供的生产端闸门（见 [`ContractSubject::prepare`]）。
    pub fn gate(&self) -> Option<Arc<StreamGate>> {
        self.gate.clone()
    }
}

impl ContractTarget<'_> {
    fn context(&self) -> SessionContext {
        SessionContext::new(self.cwd.clone())
    }

    async fn start(&self) -> Result<Session, ProviderError> {
        self.adapter.start_session(self.context()).await
    }
}

async fn run_scenario(scenario: ContractScenario, target: &ContractTarget<'_>) -> CheckResult {
    match scenario {
        ContractScenario::Basic => check_session_create_and_send(target).await,
        ContractScenario::Streaming => check_streaming_increments(target).await,
        ContractScenario::MultiTurn => check_exactly_one_turn_end(target).await,
        ContractScenario::Cancel => check_cancel(target).await,
        ContractScenario::Crash => check_crash_yields_failed_turn_end(target).await,
        ContractScenario::Error => check_error_path_single_turn_end(target).await,
        ContractScenario::Permission => check_permission_flow(target).await,
        ContractScenario::MinimalCapabilities => check_unsupported_capabilities(target).await,
        ContractScenario::WorkingDirectory => check_working_directory(target).await,
        ContractScenario::UnsupportedSteering => check_unsupported_steering(target).await,
        ContractScenario::Steering => check_steering(target).await,
        ContractScenario::NativeAssignment => check_native_assignment(target).await,
        ContractScenario::UnknownEvent => check_unknown_event(target).await,
    }
}

/// 收集一个回合的全部事件，直到该回合的 TurnEnd；超时或流关闭都算失败。
///
/// 会话级事件（`turn_id == None`，例如原生会话 id 分配）允许出现在任意位置；属于其它
/// 回合的事件视为违约（串行化失败）。
pub async fn collect_turn(
    session: &mut Session,
    turn: TurnId,
    timeout: Duration,
) -> Result<Vec<AdapterEvent>, (&'static str, String)> {
    collect_turn_stream(session.subscribe(), turn, timeout).await
}

/// 同 [`collect_turn`]，但直接使用已取出的 [`crate::EventStream`]（`take_stream` 之后）。
pub async fn collect_turn_stream(
    stream: &mut crate::EventStream,
    turn: TurnId,
    timeout: Duration,
) -> Result<Vec<AdapterEvent>, (&'static str, String)> {
    let mut events = Vec::new();
    loop {
        let next = tokio::time::timeout(timeout, stream.recv())
            .await
            .map_err(|_| ("turn_timeout", format!("no event within {timeout:?} for turn {turn}")))?;
        let Some(event) = next else {
            return Err((
                "stream_closed",
                format!("event stream closed before TurnEnd for turn {turn}"),
            ));
        };
        if let Some(other) = event.turn_id
            && other != turn
        {
            return Err((
                "foreign_turn_event",
                format!("event for turn {other} arrived while collecting turn {turn}"),
            ));
        }
        let is_end = event.turn_id == Some(turn) && matches!(event.payload(), EventPayload::TurnEnd { .. });
        events.push(event);
        if is_end {
            return Ok(events);
        }
    }
}

/// 断言事件归属正确：每个事件要么属于 `turn`，要么是会话级事件。
pub fn assert_turn_attribution(events: &[AdapterEvent], turn: TurnId) -> CheckResult {
    if let Some(bad) = events.iter().find(|e| e.turn_id.is_some_and(|id| id != turn)) {
        return fail(
            "turn_attribution",
            format!(
                "event {:?} is attributed to {:?}, expected {turn}",
                bad.payload(),
                bad.turn_id
            ),
        );
    }
    Ok(())
}

/// 断言每个统一事件都能关联到来源原生事件。
///
/// spec「统一事件」要求：每个统一事件 MUST 能关联到其来源原生事件。Adapter 对合成事件
/// （例如进程退出产生的 TurnEnd）也应附带触发它的原生帧/退出码。
pub fn assert_native_sources(events: &[AdapterEvent]) -> CheckResult {
    if let Some(missing) = events.iter().find(|e| e.native.is_none()) {
        return fail(
            "native_source",
            format!("unified event {:?} has no native source", missing.payload()),
        );
    }
    Ok(())
}

/// 断言未知原生事件的来源就是原始帧本身（而不是 Adapter 的包装元数据）。
pub fn assert_native_is_raw_frame(events: &[AdapterEvent]) -> CheckResult {
    for event in events {
        if let EventPayload::NativeEvent { raw, .. } = event.payload() {
            match &event.native {
                Some(native) if &native.raw == raw => {}
                other => {
                    return fail(
                        "native_raw_frame",
                        format!("NativeEvent source must be the raw frame, got {other:?}"),
                    );
                }
            }
        }
    }
    Ok(())
}

/// 读到 EOF 为止的全部事件。超时视为失败：受控关闭后流必须自行结束。
///
/// EOF（`recv()` 返回 `None`）是终态：函数返回后再调用 `recv` 仍必须立刻返回 `None`。
pub async fn drain_to_eof(
    stream: &mut crate::EventStream,
    timeout: Duration,
) -> Result<Vec<AdapterEvent>, (&'static str, String)> {
    let mut events = Vec::new();
    loop {
        let next = tokio::time::timeout(timeout, stream.recv())
            .await
            .map_err(|_| ("eof_timeout", format!("stream did not end within {timeout:?}")))?;
        match next {
            Some(event) => events.push(event),
            None => return Ok(events),
        }
    }
}

/// 受控关闭会话，然后读到 EOF 并返回期间的全部事件。
///
/// 「受控关闭」= `Session::close()`：后台任务先写完终止输出再 drop 发送端，因此终止事件
/// 一定在 EOF 之前到达；读完后再 `recv()` 仍然立即返回 `None`。
pub async fn close_and_drain(
    session: &mut Session,
    timeout: Duration,
) -> Result<Vec<AdapterEvent>, (&'static str, String)> {
    session.close().await.map_err(|e| ("close", e.to_string()))?;
    let events = drain_to_eof(session.subscribe(), timeout).await?;
    // EOF 之后不得再出现事件。
    let after = tokio::time::timeout(timeout, session.subscribe().recv())
        .await
        .map_err(|_| {
            (
                "eof_not_terminal",
                "recv after EOF blocked instead of returning None".to_owned(),
            )
        })?;
    if after.is_some() {
        return Err((
            "eof_not_terminal",
            "an event appeared after the stream reported EOF".to_owned(),
        ));
    }
    Ok(events)
}

/// 按回合统计 TurnEnd：每个回合必须恰好一个，且 TurnEnd 必须归属某个回合。
pub fn assert_one_turn_end_per_turn(events: &[AdapterEvent]) -> CheckResult {
    let mut counts: std::collections::BTreeMap<TurnId, usize> = std::collections::BTreeMap::new();
    for event in events {
        if !matches!(event.payload(), EventPayload::TurnEnd { .. }) {
            continue;
        }
        let Some(turn_id) = event.turn_id else {
            return fail(
                "turn_end_attribution",
                "TurnEnd arrived without a turn_id (session-level)",
            );
        };
        *counts.entry(turn_id).or_default() += 1;
    }
    if let Some((turn, count)) = counts.iter().find(|(_, count)| **count != 1) {
        return fail(
            "turn_end_unique",
            format!("turn {turn} has {count} TurnEnd events; every turn must end exactly once (counts: {counts:?})"),
        );
    }
    Ok(())
}

/// 断言事件序列中恰好一个 TurnEnd 且在末尾。
pub fn assert_single_turn_end(events: &[AdapterEvent]) -> CheckResult {
    let ends = events
        .iter()
        .filter(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }))
        .count();
    if ends != 1 {
        return fail("turn_end_unique", format!("expected exactly one TurnEnd, found {ends}"));
    }
    if !matches!(events.last().map(|e| e.payload()), Some(EventPayload::TurnEnd { .. })) {
        return fail("turn_end_last", "TurnEnd is not the final event");
    }
    Ok(())
}

fn turn_end_outcome(events: &[AdapterEvent]) -> Option<TurnOutcome> {
    events.iter().find_map(|e| match e.payload() {
        EventPayload::TurnEnd { outcome, .. } => Some(*outcome),
        _ => None,
    })
}

async fn send_and_collect(
    session: &mut Session,
    text: &str,
    timeout: Duration,
) -> Result<Vec<AdapterEvent>, (&'static str, String)> {
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new(text))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    let events = collect_turn(session, turn, timeout).await?;
    assert_turn_attribution(&events, turn)?;
    assert_single_turn_end(&events)?;
    // 每条路径都必须能追溯到原生来源。
    assert_native_sources(&events)?;
    assert_native_is_raw_frame(&events)?;
    Ok(events)
}

/// 创建会话并发送一条消息，回合正常结束并产生输出。
async fn check_session_create_and_send(target: &ContractTarget<'_>) -> CheckResult {
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    if session.cwd() != &target.cwd {
        return fail(
            "session_cwd",
            format!("session cwd {:?} != {:?}", session.cwd(), target.cwd),
        );
    }
    let events = send_and_collect(&mut session, "hello", target.timeout).await?;
    if !events.iter().any(|e| {
        matches!(
            e.payload(),
            EventPayload::TextDelta { .. } | EventPayload::ToolCall { .. }
        )
    }) {
        return fail("turn_output", "turn produced no TextDelta or ToolCall");
    }
    if !matches!(turn_end_outcome(&events), Some(TurnOutcome::Completed)) {
        return fail("basic_outcome", "expected completed TurnEnd");
    }
    assert_native_sources(&events)?;
    Ok(())
}

/// 流式输出：在 TurnEnd 之前就能收到至少一条 TextDelta（不是一次性整块）。
///
/// 被测对象能注入生产端闸门时（[`ContractSubject::prepare`]），断言更严格：闸门未放行
/// 之前只可能读到已发出的首段文本，回合不可能结束；消费者读到首段后放行，生产端才继续。
async fn check_streaming_increments(target: &ContractTarget<'_>) -> CheckResult {
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new("stream please"))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    let stream = session.subscribe();
    // 在整回合完成之前先读到第一条 TextDelta。
    let first = loop {
        let event = tokio::time::timeout(target.timeout, stream.recv())
            .await
            .map_err(|_| ("streaming_timeout", "no streaming event".to_owned()))?
            .ok_or_else(|| ("streaming_closed", "stream closed".to_owned()))?;
        match event.payload() {
            EventPayload::TurnEnd { .. } => {
                return fail("streaming", "TurnEnd arrived before any TextDelta");
            }
            EventPayload::TextDelta { .. } => break event,
            _ => {}
        }
    };
    if first.turn_id != Some(turn) {
        return fail(
            "streaming_attribution",
            format!("TextDelta attributed to {:?}, expected {turn}", first.turn_id),
        );
    }
    if let Some(gate) = target.gate() {
        // 闸门仍关着：生产端只能停在这里，回合不得结束，也不得把剩余增量一次性送出。
        let blocked = tokio::time::timeout(Duration::from_millis(50), stream.recv()).await;
        match blocked {
            Err(_) => {}
            Ok(Some(event)) if matches!(event.payload(), EventPayload::TurnEnd { .. }) => {
                return fail(
                    "streaming_buffered",
                    "turn ended while the producer gate was still closed (increments were buffered)",
                );
            }
            Ok(other) => {
                return fail(
                    "streaming_buffered",
                    format!("producer continued past the gate before release: {other:?}"),
                );
            }
        }
        gate.release();
    }
    let rest = collect_turn(&mut session, turn, target.timeout).await?;
    assert_turn_attribution(&rest, turn)?;
    assert_single_turn_end(&rest)?;
    assert_native_sources(std::slice::from_ref(&first))?;
    Ok(())
}

/// 连续两个回合各自以唯一 TurnEnd 结束；受控关闭后读到 EOF，再按回合计数。
///
/// 最后一个回合多发终止事件（例如关闭时又补一个 TurnEnd）会让计数检查失败，因为计数是
/// 在关闭并读到 EOF 之后、对整条事件流做的。
async fn check_exactly_one_turn_end(target: &ContractTarget<'_>) -> CheckResult {
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let mut stream = session
        .take_stream()
        .ok_or(("stream", "stream already taken".to_owned()))?;
    let turn_a = TurnId::new();
    session
        .send(turn_a, TurnInput::new("first"))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    let first = collect_turn_stream(&mut stream, turn_a, target.timeout).await?;
    let turn_b = TurnId::new();
    session
        .send(turn_b, TurnInput::new("second"))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    let second = collect_turn_stream(&mut stream, turn_b, target.timeout).await?;

    // 受控关闭：读到 EOF，逐回合统计终止事件。
    session.close().await.map_err(|e| ("close", e.to_string()))?;
    let trailing = drain_to_eof(&mut stream, target.timeout).await?;
    let after = tokio::time::timeout(target.timeout, stream.recv())
        .await
        .map_err(|_| ("eof_not_terminal", "recv after EOF blocked".to_owned()))?;
    if after.is_some() {
        return fail("eof_not_terminal", "an event appeared after EOF");
    }
    assert_turn_attribution(&trailing, turn_b)?;
    assert_turn_attribution(&first, turn_a)?;
    assert_turn_attribution(&second, turn_b)?;
    assert_single_turn_end(&first)?;
    assert_single_turn_end(&second)?;
    let mut combined = first.clone();
    combined.extend(second.clone());
    combined.extend(trailing);
    assert_one_turn_end_per_turn(&combined)?;
    // 必须真的有两个回合，避免空集合通过。
    let turns: std::collections::BTreeSet<_> = combined
        .iter()
        .filter_map(|e| {
            if matches!(e.payload(), EventPayload::TurnEnd { .. }) {
                e.turn_id
            } else {
                None
            }
        })
        .collect();
    if turns.len() != 2 {
        return fail(
            "multi_turn_ends",
            format!("expected exactly two turns with TurnEnd, found {turns:?}"),
        );
    }
    // 两回合的事件不得相互混入；每回合的终止事件只能来自自己。
    let first_end = first
        .iter()
        .filter(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }));
    let second_end = second
        .iter()
        .filter(|e| matches!(e.payload(), EventPayload::TurnEnd { .. }));
    if first_end.count() != 1 || second_end.count() != 1 {
        return fail("multi_turn_ends", "each turn must contribute exactly one TurnEnd");
    }
    for (label, events) in [("first", &first), ("second", &second)] {
        if matches!(turn_end_outcome(events), Some(TurnOutcome::Interrupted)) {
            return fail("multi_turn_interrupted", format!("{label} turn ended as interrupted"));
        }
    }
    Ok(())
}

/// 取消：回合以 cancelled 结束，会话仍可继续。
async fn check_cancel(target: &ContractTarget<'_>) -> CheckResult {
    // 未声明取消能力的 Adapter 不适用于本场景；能力门控本身由 unsupported 场景覆盖。
    if !target.adapter.capabilities().contains(Capability::Cancel) {
        return Ok(());
    }
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new("long turn"))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    // 给 Adapter 时间进入回合。
    tokio::time::sleep(target.cancel_grace).await;
    session.cancel().await.map_err(|e| ("cancel", e.to_string()))?;
    let events = collect_turn(&mut session, turn, target.timeout).await?;
    assert_turn_attribution(&events, turn)?;
    assert_single_turn_end(&events)?;
    // 取消产生的输出与 TurnEnd 也必须带原生来源。
    assert_native_sources(&events)?;
    match turn_end_outcome(&events) {
        Some(TurnOutcome::Cancelled) => {}
        other => return fail("cancel_outcome", format!("expected cancelled TurnEnd, got {other:?}")),
    }
    send_and_collect(&mut session, "after cancel", target.timeout).await?;
    Ok(())
}

/// Agent 崩溃：必须有 Error 事件，且恰好一个 `TurnEnd { outcome: Failed }`。
///
/// 崩溃是失败而不是「被中断」：`Interrupted` 只在 daemon 重启等外部中断时使用。
/// 崩溃后受控关闭并读到 EOF，再按回合计数：崩溃回合多发终止事件必须失败。
async fn check_crash_yields_failed_turn_end(target: &ContractTarget<'_>) -> CheckResult {
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let events = send_and_collect(&mut session, "crash", target.timeout).await?;
    assert_native_sources(&events)?;
    let errors = events
        .iter()
        .filter(|e| matches!(e.payload(), EventPayload::Error { .. }))
        .count();
    if errors == 0 {
        return fail("crash_error", "expected an Error event before TurnEnd");
    }
    match turn_end_outcome(&events) {
        Some(TurnOutcome::Failed) => {}
        other => {
            return fail("crash_outcome", format!("expected failed TurnEnd, got {other:?}"));
        }
    }
    // 崩溃之后关闭：流必须结束且不得再补发任何终止事件。
    let mut all = events;
    all.extend(close_and_drain(&mut session, target.timeout).await?);
    assert_one_turn_end_per_turn(&all)?;
    Ok(())
}

/// 错误路径：Error 事件后仍有唯一 TurnEnd。
async fn check_error_path_single_turn_end(target: &ContractTarget<'_>) -> CheckResult {
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let events = send_and_collect(&mut session, "fail", target.timeout).await?;
    assert_native_sources(&events)?;
    if !events.iter().any(|e| matches!(e.payload(), EventPayload::Error { .. })) {
        return fail("error_event", "expected an Error event");
    }
    match turn_end_outcome(&events) {
        Some(TurnOutcome::Failed | TurnOutcome::Interrupted | TurnOutcome::Completed) => {}
        other => return fail("error_outcome", format!("unexpected TurnEnd {other:?}")),
    }
    Ok(())
}

/// 权限请求：回应前挂起，允许后继续，重复回应返回 `AlreadyDecided`。
async fn check_permission_flow(target: &ContractTarget<'_>) -> CheckResult {
    if !target.adapter.capabilities().contains(Capability::PermissionRequests) {
        return fail(
            "permission_capability",
            "permission scenario requires permission_requests capability",
        );
    }
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new("need permission"))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    let request_id = {
        let stream = session.subscribe();
        loop {
            let event = tokio::time::timeout(target.timeout, stream.recv())
                .await
                .map_err(|_| ("permission_timeout", "no PermissionRequest".to_owned()))?
                .ok_or_else(|| ("permission_stream", "stream closed".to_owned()))?;
            if let EventPayload::PermissionRequest { request_id, .. } = event.payload() {
                break *request_id;
            }
        }
    };
    session
        .respond_permission(request_id, PermissionDecision::Allow)
        .await
        .map_err(|e| ("respond", e.to_string()))?;
    match session.respond_permission(request_id, PermissionDecision::Deny).await {
        Err(ProviderError::AlreadyDecided { .. }) => {}
        other => {
            return fail(
                "already_decided",
                format!("second respond must return AlreadyDecided, got {other:?}"),
            );
        }
    }
    let events = collect_turn(&mut session, turn, target.timeout).await?;
    assert_turn_attribution(&events, turn)?;
    assert_single_turn_end(&events)?;
    assert_native_sources(&events)?;
    if !events.iter().any(|e| {
        matches!(
            e.payload(),
            EventPayload::PermissionResolved {
                decision: PermissionDecision::Allow,
                ..
            }
        )
    }) {
        return fail("permission_resolved", "missing PermissionResolved(allow)");
    }
    // 回合终止后请求失效：再次回应必须返回结构化错误，且不会写入新的决议事件。
    match session.respond_permission(request_id, PermissionDecision::Deny).await {
        Err(ProviderError::AlreadyDecided { request_id: id }) if id == request_id => {}
        other => {
            return fail(
                "permission_expired",
                format!("responding after turn end must fail with AlreadyDecided, got {other:?}"),
            );
        }
    }
    Ok(())
}

/// 未声明能力必须返回 `Unsupported`，不得静默模拟。
async fn check_unsupported_capabilities(target: &ContractTarget<'_>) -> CheckResult {
    let caps = target.adapter.capabilities();
    let session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    if !caps.contains(Capability::Cancel) {
        match session.cancel().await {
            Err(ProviderError::Unsupported {
                capability: Capability::Cancel,
            }) => {}
            other => {
                return fail(
                    "unsupported_cancel",
                    format!("expected Unsupported(cancel), got {other:?}"),
                );
            }
        }
    }
    if !caps.contains(Capability::PermissionRequests) {
        match session
            .respond_permission(PermissionRequestId::new(), PermissionDecision::Allow)
            .await
        {
            Err(ProviderError::Unsupported {
                capability: Capability::PermissionRequests,
            }) => {}
            other => {
                return fail(
                    "unsupported_permission",
                    format!("expected Unsupported(permission_requests), got {other:?}"),
                );
            }
        }
    }
    if !caps.contains(Capability::Resume) {
        let ctx = target.context().resume_from(NativeSessionId("native-1".to_owned()));
        match target.adapter.resume_session(ctx).await {
            Err(ProviderError::Unsupported {
                capability: Capability::Resume,
            }) => {}
            _ => {
                return fail("unsupported_resume", "expected Unsupported(resume) from resume_session");
            }
        }
    }
    // 能力字符串与集合一致，`resume` 声明时必须有原生会话 id。
    let caps: Capabilities = target.adapter.capabilities();
    if caps.to_strings().len() != caps.iter().count() {
        return fail("capabilities", "capability list contains duplicates");
    }
    // `resume` 声明的原生会话 id 可能是首轮后才分配（见 NativeAssignment 场景），
    // 因此这里不要求建立会话时就已经可用。
    Ok(())
}

/// 进程环境：Agent 在会话工作目录中执行 `pwd`，输出即该目录。
///
/// 真实 Adapter 需要模型实际调用 shell；fake 用 [`ScriptStep::EchoCwd`] 精确模拟。
async fn check_working_directory(target: &ContractTarget<'_>) -> CheckResult {
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    if session.cwd() != &target.cwd {
        return fail("cwd", format!("expected cwd {:?}, got {:?}", target.cwd, session.cwd()));
    }
    let events = send_and_collect(
        &mut session,
        "run `pwd` in the working directory and show its output",
        target.timeout,
    )
    .await?;
    // 只认 Agent 自己的输出：工具调用参数里出现路径不算（那是我们发出去的输入）。
    let expected = target.cwd.to_string_lossy();
    let seen = events.iter().any(|e| match e.payload() {
        EventPayload::TextDelta { text } => text.contains(expected.as_ref()),
        EventPayload::ToolUpdate { output, .. } => output.as_deref().is_some_and(|o| o.contains(expected.as_ref())),
        _ => false,
    });
    if !seen {
        return fail(
            "working_directory",
            format!("no event shows the session cwd {expected:?}"),
        );
    }
    Ok(())
}

/// 未声明 steering：进行中的追加输入必须返回 `unsupported`，且不能产生伪装的插入事件。
async fn check_unsupported_steering(target: &ContractTarget<'_>) -> CheckResult {
    if target.adapter.capabilities().contains(Capability::Steering) {
        // 声明了 steering 的 Adapter 走真实插入路径，不在本场景断言 unsupported。
        return Ok(());
    }
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new("long turn"))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    match session.steer(turn, TurnInput::new("insert this")).await {
        Err(ProviderError::Unsupported {
            capability: Capability::Steering,
        }) => {}
        other => {
            return fail(
                "unsupported_steering",
                format!("expected Unsupported(steering), got {other:?}"),
            );
        }
    }
    let _ = session.cancel().await;
    let _ = collect_turn(&mut session, turn, target.timeout).await;
    Ok(())
}

/// 声明了 steering：输入被真正交付给 Agent（后续输出反映内容），回合不匹配时报结构化错误。
async fn check_steering(target: &ContractTarget<'_>) -> CheckResult {
    if !target.adapter.capabilities().contains(Capability::Steering) {
        // 未声明 steering 的 Adapter 由 UnsupportedSteering 场景覆盖。
        return Ok(());
    }
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new("first"))
        .await
        .map_err(|e| ("send", e.to_string()))?;

    // 目标回合不是当前回合：必须返回结构化错误，且不能把输入塞进当前回合。
    let stranger = TurnId::new();
    match session.steer(stranger, TurnInput::new("wrong turn")).await {
        Err(ProviderError::TurnMismatch { expected, active }) => {
            if expected != stranger || active != turn {
                return fail(
                    "steering_mismatch",
                    format!("unexpected mismatch payload: expected {expected}, active {active}"),
                );
            }
        }
        other => {
            return fail("steering_mismatch", format!("expected TurnMismatch, got {other:?}"));
        }
    }

    // 正确的回合：输入被接受，并在后续输出中真正体现。
    session
        .steer(turn, TurnInput::new("steer-marker"))
        .await
        .map_err(|e| ("steer", e.to_string()))?;
    let events = collect_turn(&mut session, turn, target.timeout).await?;
    assert_turn_attribution(&events, turn)?;
    assert_single_turn_end(&events)?;
    let echoed = events.iter().any(|e| match e.payload() {
        EventPayload::TextDelta { text } => text.contains("steer-marker"),
        _ => false,
    });
    if !echoed {
        return fail(
            "steering_delivered",
            "steered input never showed up in turn output (input was not actually delivered)",
        );
    }
    if events.iter().any(|e| {
        matches!(
            e.payload(),
            EventPayload::TurnEnd {
                outcome: TurnOutcome::Cancelled,
                ..
            }
        )
    }) {
        return fail("steering_cancelled", "turn was cancelled instead of completing");
    }

    // 回合结束后再用同一 turn id steer：必须返回 TurnNotRunning。
    match session.steer(turn, TurnInput::new("too late")).await {
        Err(ProviderError::TurnNotRunning { turn_id }) if turn_id == turn => {}
        other => {
            return fail(
                "steering_finished",
                format!("steering a finished turn must fail with TurnNotRunning, got {other:?}"),
            );
        }
    }
    Ok(())
}

/// 首轮输出后才分配原生会话 id：会话级事件携带 id，且可用它恢复同一会话。
async fn check_native_assignment(target: &ContractTarget<'_>) -> CheckResult {
    if !target.adapter.capabilities().contains(Capability::Resume) {
        return Ok(());
    }
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let turn = TurnId::new();
    session
        .send(turn, TurnInput::new("hello"))
        .await
        .map_err(|e| ("send", e.to_string()))?;
    let events = collect_turn(&mut session, turn, target.timeout).await?;
    assert_single_turn_end(&events)?;

    // 分配事件必须是会话级的（不属于任何回合），并携带原生会话 id。
    let assigned: Vec<NativeSessionId> = events
        .iter()
        .filter_map(|e| match e.payload() {
            EventPayload::NativeSessionAssigned { native_session_id } => {
                if e.turn_id.is_some() {
                    return None;
                }
                Some(native_session_id.clone())
            }
            _ => None,
        })
        .collect();
    if assigned.len() != 1 {
        return fail(
            "native_assigned_once",
            format!(
                "expected exactly one attributed session-level NativeSessionAssigned, found {}",
                assigned.len()
            ),
        );
    }
    let assigned = assigned.into_iter().next().expect("checked length");
    if session.native_session_id().as_ref() != Some(&assigned) {
        return fail(
            "native_assigned_query",
            format!(
                "Session::native_session_id() {:?} != assigned {assigned:?}",
                session.native_session_id()
            ),
        );
    }

    // 同一原生会话同一时刻只有一个活跃 worker：必须先释放旧会话的租约，再恢复。
    session
        .close()
        .await
        .map_err(|e| ("close_before_resume", e.to_string()))?;

    // 用同一 id 恢复：会话可用，并能继续下一轮（不是新会话）。
    let ctx = target.context().resume_from(assigned.clone());
    let mut resumed = target
        .adapter
        .resume_session(ctx)
        .await
        .map_err(|e| ("resume", e.to_string()))?;
    if resumed.native_session_id().as_ref() != Some(&assigned) {
        return fail("resume_id", "resumed session did not keep the native id");
    }
    send_and_collect(&mut resumed, "continue", target.timeout).await?;
    Ok(())
}

/// 未知事件必须作为 NativeEvent 保留，会话不中断并正常结束。
async fn check_unknown_event(target: &ContractTarget<'_>) -> CheckResult {
    let mut session = target.start().await.map_err(|e| ("start_session", e.to_string()))?;
    let events = send_and_collect(&mut session, "emit something unknown", target.timeout).await?;
    if !events
        .iter()
        .any(|e| matches!(e.payload(), EventPayload::NativeEvent { .. }))
    {
        return fail("unknown_event", "expected a NativeEvent");
    }
    // 来源必须是原始帧本身，不能是 Adapter 的包装元数据。
    assert_native_is_raw_frame(&events)?;
    assert_native_sources(&events)?;
    if !matches!(turn_end_outcome(&events), Some(TurnOutcome::Completed)) {
        return fail("unknown_event_outcome", "unknown native event must not fail the turn");
    }
    Ok(())
}

/// 真实 Adapter 的 live 测试入口。
///
/// 典型用法（Claude Code / Codex，见任务 5.x）：
///
/// ```no_run
/// # use regia_providers::contract::{assert_live_contract, ContractSubject};
/// #[tokio::test]
/// #[ignore = "requires REGIA_LIVE=1 and an installed, logged-in CLI"]
/// async fn claude_code_live_contract() {
///     let subject = todo!("construct a ContractSubject wrapping the real adapter");
///     assert_live_contract(&subject).await;
/// }
/// ```
///
/// 未设置 `REGIA_LIVE=1` 时直接失败，避免被误当作离线测试运行。
///
/// 真实 Adapter 的等价钩子说明：
/// - [`ContractSubject::step_delay`]：能控制步间节奏的 Adapter 返回实际停顿；CLI 类 Adapter
///   用人为延迟（例如发送后等待首帧）代替，无法控制时返回 `None`。
/// - [`ContractSubject::prepare`]：能注入「首段后暂停」的 Adapter 返回 [`StreamGate`]，
///   流式场景因此断言「闸门关着时回合不会结束」；没有等价钩子的真实 Adapter 保持默认实现，
///   流式场景退化为「首段先于 TurnEnd」，不会跳过该场景。
/// - 无法自动触发的场景（`UnknownEvent` 等）通过 [`ContractSubject::supports_scenario`]
///   声明跳过，报告里记为 `Skipped`，而不是静默略过。
pub async fn assert_live_contract(subject: &dyn ContractSubject) {
    assert!(live_enabled(), "live provider contract tests require REGIA_LIVE=1");
    if let Err(error) = run_contract(subject).await {
        panic!("provider {} violated the contract:\n{error}", subject.provider_id());
    }
}

/// fake 的契约测试对象：按场景构造全新的脚本化 Adapter。
#[derive(Debug, Clone)]
pub struct FakeSubject {
    cwd: PathBuf,
}

impl FakeSubject {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self { cwd: cwd.into() }
    }
}

impl ContractSubject for FakeSubject {
    fn provider_id(&self) -> &str {
        "fake"
    }

    fn cwd(&self) -> PathBuf {
        self.cwd.clone()
    }

    fn supports_scenario(&self, _scenario: ContractScenario) -> bool {
        // fake 能精确注入未知事件与任何故障路径。
        true
    }

    fn step_delay(&self) -> Option<Duration> {
        // fake 可以精确控制步间停顿，用来证明流式增量先于 TurnEnd 到达。
        Some(Duration::from_millis(5))
    }

    fn prepare(&self, scenario: ContractScenario) -> PreparedSubject {
        if scenario == ContractScenario::Streaming {
            // 生产端闸门：证明增量不是批量缓冲（闸门关着时回合不可能结束）。
            let gate = StreamGate::new();
            let adapter = FakeAdapter::new()
                .with_stream_gate(gate.clone())
                .with_plan(FakePlan::chunks(["a", "b", "c"]));
            return PreparedSubject::with_gate(Box::new(adapter), Some(gate));
        }
        PreparedSubject::new(self.adapter(scenario))
    }

    fn adapter(&self, scenario: ContractScenario) -> Box<dyn ProviderAdapter> {
        let adapter = match scenario {
            ContractScenario::Basic => FakeAdapter::new().with_plan(FakePlan::text("hello")),
            ContractScenario::Streaming => FakeAdapter::new().with_plan(FakePlan::chunks(["a", "b", "c"])),
            ContractScenario::MultiTurn => {
                FakeAdapter::new().with_plans([FakePlan::text("first reply"), FakePlan::text("second reply")])
            }
            ContractScenario::Cancel => FakeAdapter::new()
                .with_step_delay(Duration::from_millis(10))
                .with_plans([
                    FakePlan::chunks(["a", "b", "c", "d", "e", "f", "g", "h", "i", "j"]),
                    FakePlan::text("after cancel"),
                ]),
            ContractScenario::Crash => FakeAdapter::new().with_plan(FakePlan::crash(1)),
            ContractScenario::Error => FakeAdapter::new().with_plan(FakePlan::fail("fake_error")),
            ContractScenario::Permission => FakeAdapter::new().with_plan(
                FakePlan::permission("Bash", serde_json::json!({"cmd": "ls"}))
                    .with_on_allow(vec![ScriptStep::Text("allowed".to_owned())])
                    .with_on_deny(vec![ScriptStep::Text("denied".to_owned())]),
            ),
            ContractScenario::MinimalCapabilities => FakeAdapter::new()
                .with_capabilities(Capabilities::none())
                .with_plan(FakePlan::text("hi")),
            ContractScenario::WorkingDirectory => {
                FakeAdapter::new().with_plan(FakePlan::new(vec![ScriptStep::EchoCwd]))
            }
            ContractScenario::UnsupportedSteering => {
                FakeAdapter::new().with_plan(FakePlan::chunks(["a", "b", "c", "d"]))
            }
            ContractScenario::Steering => FakeAdapter::new()
                .with_capabilities(Capabilities::new([
                    Capability::Resume,
                    Capability::Cancel,
                    Capability::Steering,
                ]))
                .with_step_delay(Duration::from_millis(20))
                .with_plans([
                    FakePlan::chunks(["a", "b", "c", "d", "e", "f", "g", "h"]),
                    FakePlan::text("after steering"),
                ]),
            // 默认配置即「首轮输出后才分配原生会话 id」。
            ContractScenario::NativeAssignment => FakeAdapter::new()
                .with_plan(FakePlan::text("hello"))
                .with_plan(FakePlan::text("continue")),
            ContractScenario::UnknownEvent => FakeAdapter::new().with_plan(FakePlan::new(vec![ScriptStep::Native(
                serde_json::json!({"type": "future_event", "x": 1}),
            )])),
        };
        Box::new(adapter)
    }
}

/// 用 fake 跑完整契约套件。
pub async fn assert_fake_contract() -> Result<Vec<ScenarioReport>, ContractError> {
    // 临时目录由调用方提供，库本身不依赖 tempfile。
    let cwd = std::env::temp_dir();
    run_contract(&FakeSubject::new(cwd)).await
}

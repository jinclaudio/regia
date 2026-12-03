//! 脚本化 fake Adapter，供 core、daemon 与 UI 测试复用。
//!
//! 可编排：流式文本、推理、工具调用/更新、权限请求（等待回应，且区分
//! `Allow`/`AllowForSession`/`Deny`，支持嵌套审批）、文件变更、用量、错误、回合结果、
//! Agent 进程崩溃、取消、steering，以及「首轮输出后才分配原生会话 id」的恢复流程。
//!
//! 关键语义（与契约一致）：
//!
//! - 每个事件都带类型化的回合归属；会话级事件（原生会话 id 分配）为 `None`。
//! - 同一会话的回合串行执行：一个回合的 TurnEnd 一定先于下一回合的任何事件入队。
//! - 每个事件都带来源原生帧，且原生帧始终是**结构化 JSON**（工具输入保持对象），
//!   存储层才能按字段名脱敏。
//! - 「取消是否被接受」与「回合最终提交哪个终态」在同一把锁内决定：`cancel_turn`
//!   返回 `Ok` 后该回合不可能再以 `Completed` 结束。
//! - steering 队列的取走与关闭接收是同一个临界区：`steer` 返回 `Ok` 的输入必定出现在
//!   回合输出里。
//! - 同一原生会话 id 只有一份独占租约；第二个 `resume_session` 返回 `SessionBusy`。
//! - 事件流的 EOF 只由后台任务 drop 发送端触发：终止事件一定先于 `None` 到达消费者。
//!
//! ```no_run
//! use regia_providers::fake::{FakeAdapter, FakePlan};
//! use regia_providers::{ProviderAdapter, SessionContext};
//! # async fn demo() -> Result<(), Box<dyn std::error::Error>> {
//! let adapter = FakeAdapter::new().with_plan(FakePlan::text("hi"));
//! let mut session = adapter.start_session(SessionContext::new(".")).await?;
//! session.send(regia_protocol::ids::TurnId::new(), "hello").await?;
//! # Ok(()) }
//! ```

use crate::event::{AdapterEvent, NativeEvent};
use crate::session::SessionDriver;
use crate::stream::{EventChannel, StreamControl};
use crate::{Capabilities, Capability, ProviderAdapter, ProviderError, Session, SessionContext, TurnInput};
use async_trait::async_trait;
use regia_protocol::event::{EventPayload, FileChangeKind, PermissionDecision, ToolStatus, TurnOutcome};
use regia_protocol::ids::{NativeSessionId, PermissionRequestId, TurnId};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, mpsc};

const FAKE_PROVIDER: &str = "fake";

/// 允许的审批嵌套深度（例如「审批分支里再请求审批」）。超过后不再展开分支，
/// 避免脚本自引用导致无限递归。
const MAX_PERMISSION_DEPTH: usize = 8;

/// 会话租约令牌，进程内单调递增。
static NEXT_LEASE: AtomicU64 = AtomicU64::new(1);

fn next_lease() -> u64 {
    NEXT_LEASE.fetch_add(1, Ordering::Relaxed)
}

/// 测试用的生产端闸门：worker 发出第一段文本后停下，直到消费者显式 [`StreamGate::release`]。
///
/// 契约套件用它证明流式增量不是批量缓冲：闸门未放行时回合不可能结束。
#[derive(Debug)]
pub struct StreamGate {
    release: Notify,
    armed: AtomicBool,
}

impl Default for StreamGate {
    fn default() -> Self {
        Self {
            release: Notify::new(),
            armed: AtomicBool::new(true),
        }
    }
}

impl StreamGate {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            release: Notify::new(),
            armed: AtomicBool::new(true),
        })
    }

    /// 放行生产端。可重复调用（`notify_one` 会保留一个许可）。
    pub fn release(&self) {
        self.armed.store(false, Ordering::SeqCst);
        self.release.notify_one();
    }

    fn is_armed(&self) -> bool {
        self.armed.load(Ordering::SeqCst)
    }
}

/// 脚本中的一步输出。
#[derive(Debug, Clone, PartialEq)]
pub enum ScriptStep {
    Text(String),
    Reasoning(String),
    ToolCall {
        call_id: String,
        tool: String,
        input: Value,
    },
    ToolUpdate {
        call_id: String,
        status: ToolStatus,
        output: Option<String>,
    },
    /// 权限请求；请求 id 在发出时生成，本回合会等待回应后才继续。
    ///
    /// 步骤自带的 `on_allow` / `on_deny` 优先于 [`FakePlan`] 的同名分支，可用于
    /// 「审批分支里再次请求审批」的嵌套场景；两者都为空时退回计划级分支。
    Permission {
        tool: String,
        input: Value,
        on_allow: Vec<ScriptStep>,
        on_deny: Vec<ScriptStep>,
    },
    FileChange {
        path: String,
        kind: FileChangeKind,
    },
    Usage {
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost_usd: Option<f64>,
    },
    /// 回合中的错误（机器码）。
    Error {
        code: String,
        detail: Option<String>,
    },
    /// Adapter 不认识的原生帧，原样保留。
    Native(Value),
    /// 模拟 Agent 在会话工作目录执行 `pwd`：输出该目录。
    EchoCwd,
}

impl ScriptStep {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }

    pub fn tool_call(call_id: impl Into<String>, tool: impl Into<String>, input: Value) -> Self {
        Self::ToolCall {
            call_id: call_id.into(),
            tool: tool.into(),
            input,
        }
    }

    pub fn permission(tool: impl Into<String>, input: Value) -> Self {
        Self::Permission {
            tool: tool.into(),
            input,
            on_allow: Vec::new(),
            on_deny: Vec::new(),
        }
    }

    /// 带自身审批分支的权限请求（分支里可以再请求审批）。
    pub fn permission_with(
        tool: impl Into<String>,
        input: Value,
        on_allow: Vec<ScriptStep>,
        on_deny: Vec<ScriptStep>,
    ) -> Self {
        Self::Permission {
            tool: tool.into(),
            input,
            on_allow,
            on_deny,
        }
    }
}

/// 回合的结果策略。
#[derive(Debug, Clone, PartialEq)]
pub enum TurnBehavior {
    /// 正常完成。
    Complete,
    /// 正常完成但带原因。
    CompleteWithReason(String),
    /// 回合失败：追加一条 Error，再以 failed 结束。
    Fail { code: String, detail: Option<String> },
}

/// 一次发送的脚本。
#[derive(Debug, Clone, PartialEq)]
pub struct FakePlan {
    pub steps: Vec<ScriptStep>,
    pub behavior: TurnBehavior,
    /// 在第 `n` 步输出后 Agent 进程崩溃（`Some(0)` 表示发送后立即崩溃）。
    /// 崩溃总是产生 Error 与 failed 的 TurnEnd，之后会话不可用。
    pub crash_at: Option<usize>,
    /// 权限被允许（含 `AllowForSession`）后追加的步骤。
    pub on_allow: Vec<ScriptStep>,
    /// 权限被拒绝后追加的步骤。
    pub on_deny: Vec<ScriptStep>,
}

impl Default for FakePlan {
    fn default() -> Self {
        Self::text("ok")
    }
}

impl FakePlan {
    pub fn new(steps: Vec<ScriptStep>) -> Self {
        Self {
            steps,
            behavior: TurnBehavior::Complete,
            crash_at: None,
            on_allow: Vec::new(),
            on_deny: Vec::new(),
        }
    }

    /// 一次流式文本回合。
    pub fn text(text: impl Into<String>) -> Self {
        Self::new(vec![ScriptStep::Text(text.into())])
    }

    /// 多段流式文本。
    pub fn chunks<I, S>(chunks: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::new(chunks.into_iter().map(|c| ScriptStep::Text(c.into())).collect())
    }

    /// 回合进行到第 `after_steps` 步后 Agent 进程崩溃。
    pub fn crash(after_steps: usize) -> Self {
        Self {
            steps: vec![ScriptStep::Text("partial".to_owned())],
            behavior: TurnBehavior::Complete,
            crash_at: Some(after_steps),
            on_allow: Vec::new(),
            on_deny: Vec::new(),
        }
    }

    /// 回合失败。
    pub fn fail(code: impl Into<String>) -> Self {
        Self {
            steps: Vec::new(),
            behavior: TurnBehavior::Fail {
                code: code.into(),
                detail: Some("fake failure".to_owned()),
            },
            crash_at: None,
            on_allow: Vec::new(),
            on_deny: Vec::new(),
        }
    }

    /// 权限请求回合：回应允许/拒绝后分别追加步骤再结束。
    pub fn permission(tool: impl Into<String>, input: Value) -> Self {
        Self::new(vec![ScriptStep::permission(tool, input)])
    }

    pub fn with_behavior(mut self, behavior: TurnBehavior) -> Self {
        self.behavior = behavior;
        self
    }

    pub fn with_on_allow(mut self, steps: Vec<ScriptStep>) -> Self {
        self.on_allow = steps;
        self
    }

    pub fn with_on_deny(mut self, steps: Vec<ScriptStep>) -> Self {
        self.on_deny = steps;
        self
    }
}

/// fake Adapter 的配置。
#[derive(Debug, Clone)]
pub struct FakeConfig {
    pub capabilities: Capabilities,
    /// 每次 `send` 按顺序消费的脚本；耗尽后用 `fallback`。
    pub plans: Vec<FakePlan>,
    /// 取消时追加输出的步骤（之后总是发 cancelled 的 TurnEnd）。
    pub cancel_steps: Vec<ScriptStep>,
    /// 每步之间的间隔。
    pub step_delay: Duration,
    /// 最后一步与 TurnEnd 之间的间隔。
    pub tail_delay: Duration,
    /// `plans` 耗尽后每回合使用的文本。
    pub fallback_text: String,
    /// 是否模拟「首轮输出后才分配原生会话 id」。
    pub assign_native_id_late: bool,
    /// 流式测试闸门：发出首段文本后暂停，直到消费者放行。
    pub gate: Option<Arc<StreamGate>>,
}

impl Default for FakeConfig {
    fn default() -> Self {
        Self {
            capabilities: Capabilities::new([
                Capability::Resume,
                Capability::Cancel,
                Capability::PermissionRequests,
                Capability::Reasoning,
                Capability::Usage,
            ]),
            plans: Vec::new(),
            cancel_steps: vec![ScriptStep::Text("[cancelled]".to_owned())],
            step_delay: Duration::ZERO,
            tail_delay: Duration::ZERO,
            fallback_text: "ok".to_owned(),
            assign_native_id_late: true,
            gate: None,
        }
    }
}

/// 可恢复的原生会话状态。
#[derive(Debug, Clone, Default)]
struct PersistedSession {
    next_plan: usize,
    /// 独占租约的持有者；`None` 表示空闲。同一 id 同时只能有一个活跃会话。
    lease: Option<u64>,
}

type ResumeStore = Arc<Mutex<HashMap<NativeSessionId, PersistedSession>>>;

/// 脚本化 Adapter。
#[derive(Debug, Clone, Default)]
pub struct FakeAdapter {
    config: FakeConfig,
    store: ResumeStore,
}

impl FakeAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_config(config: FakeConfig) -> Self {
        Self {
            config,
            store: ResumeStore::default(),
        }
    }

    pub fn config(&self) -> &FakeConfig {
        &self.config
    }

    /// 覆盖能力声明。
    pub fn with_capabilities(mut self, capabilities: Capabilities) -> Self {
        self.config.capabilities = capabilities;
        self
    }

    /// 追加一个回合脚本（按发送顺序消费）。
    pub fn with_plan(mut self, plan: FakePlan) -> Self {
        self.config.plans.push(plan);
        self
    }

    pub fn with_plans(mut self, plans: impl IntoIterator<Item = FakePlan>) -> Self {
        self.config.plans.extend(plans);
        self
    }

    pub fn with_cancel_steps(mut self, steps: Vec<ScriptStep>) -> Self {
        self.config.cancel_steps = steps;
        self
    }

    pub fn with_step_delay(mut self, delay: Duration) -> Self {
        self.config.step_delay = delay;
        self
    }

    pub fn with_tail_delay(mut self, delay: Duration) -> Self {
        self.config.tail_delay = delay;
        self
    }

    pub fn with_fallback_text(mut self, text: impl Into<String>) -> Self {
        self.config.fallback_text = text.into();
        self
    }

    /// 会话建立时立即给出原生会话 id（默认是首轮输出后才分配）。
    pub fn with_immediate_native_id(mut self) -> Self {
        self.config.assign_native_id_late = false;
        self
    }

    /// 挂上生产端闸门：发出首段文本后暂停，直到消费者放行。
    pub fn with_stream_gate(mut self, gate: Arc<StreamGate>) -> Self {
        self.config.gate = Some(gate);
        self
    }

    fn session_with_token(
        self: &Arc<Self>,
        ctx: SessionContext,
        id: Option<NativeSessionId>,
        next_plan: usize,
        token: u64,
    ) -> Session {
        let (channel, stream) = EventChannel::pair();
        let control = stream.control();
        let cwd = ctx.cwd.to_string_lossy().into_owned();
        let shared = Arc::new(Mutex::new(FakeShared {
            native_id: id.clone(),
            capabilities: self.config.capabilities.clone(),
            permission_wakeup: Arc::new(Notify::new()),
            ..FakeShared::default()
        }));
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let worker = FakeWorker {
            adapter: self.clone(),
            channel: channel.clone(),
            control: control.clone(),
            shared: shared.clone(),
            token,
            next_plan,
            cwd,
            gate: self.config.gate.clone(),
            current_plan: None,
        };
        let handle = tokio::spawn(async move { worker.run(cmd_rx).await });
        let driver = Arc::new(FakeSession {
            shared,
            cmd_tx,
            handle: Mutex::new(Some(handle)),
            control,
        });
        Session::new(driver, stream.with_provider(FAKE_PROVIDER), ctx.cwd)
    }

    /// 只有仍持有租约的 worker 才能推进保存的脚本进度，旧 worker 的迟到写入会被忽略。
    fn save_progress(&self, token: u64, id: &NativeSessionId, next_plan: usize) {
        let mut store = self.store.lock().expect("fake store poisoned");
        if let Some(entry) = store.get_mut(id)
            && entry.lease == Some(token)
        {
            entry.next_plan = next_plan;
        }
    }

    /// 释放租约。会话关闭、崩溃退出或丢弃后台任务时调用。
    fn release_lease(&self, token: u64, id: &NativeSessionId) {
        let mut store = self.store.lock().expect("fake store poisoned");
        if let Some(entry) = store.get_mut(id)
            && entry.lease == Some(token)
        {
            entry.lease = None;
        }
    }
}

#[async_trait]
impl ProviderAdapter for FakeAdapter {
    fn id(&self) -> &'static str {
        FAKE_PROVIDER
    }

    fn capabilities(&self) -> Capabilities {
        self.config.capabilities.clone()
    }

    async fn start_session(&self, ctx: SessionContext) -> Result<Session, ProviderError> {
        if !ctx.cwd.is_dir() {
            return Err(ProviderError::Unavailable {
                detail: format!("cwd is not a directory: {}", ctx.cwd.display()),
            });
        }
        // Adapter 需要在内部共享 resume store，因此以 Arc 形式借用自身配置。
        let adapter = Arc::new(FakeAdapter {
            config: self.config.clone(),
            store: self.store.clone(),
        });
        let token = next_lease();
        let initial_id = if self.config.assign_native_id_late {
            None
        } else {
            let id = NativeSessionId(format!("fake-{}", TurnId::new()));
            self.store.lock().expect("fake store poisoned").insert(
                id.clone(),
                PersistedSession {
                    next_plan: 0,
                    lease: Some(token),
                },
            );
            Some(id)
        };
        Ok(adapter.session_with_token(ctx, initial_id, 0, token))
    }

    async fn resume_session(&self, ctx: SessionContext) -> Result<Session, ProviderError> {
        if !self.config.capabilities.contains(Capability::Resume) {
            return Err(ProviderError::Unsupported {
                capability: Capability::Resume,
            });
        }
        let Some(id) = ctx.resume.clone() else {
            return Err(crate::adapter::missing_resume_id());
        };
        let token = next_lease();
        let next_plan = {
            let mut store = self.store.lock().expect("fake store poisoned");
            let Some(persisted) = store.get_mut(&id) else {
                return Err(ProviderError::UnknownSession {
                    native_session_id: id.0,
                });
            };
            // 独占租约：上一个会话还没关闭时拒绝恢复，绝不共享同一个原生会话。
            if persisted.lease.is_some() {
                return Err(ProviderError::SessionBusy {
                    native_session_id: id.0,
                });
            }
            persisted.lease = Some(token);
            persisted.next_plan
        };
        let adapter = Arc::new(FakeAdapter {
            config: self.config.clone(),
            store: self.store.clone(),
        });
        Ok(adapter.session_with_token(ctx, Some(id), next_plan, token))
    }
}

/// 会话共享状态：方法侧与后台任务通过它协调。
#[derive(Debug, Default)]
struct FakeShared {
    /// 会话能力（Adapter 可按会话收窄）。
    capabilities: Capabilities,
    native_id: Option<NativeSessionId>,
    active: Option<ActiveTurn>,
    /// 未决权限请求 → 所属回合与回应。
    pending: HashMap<PermissionRequestId, PendingPermission>,
    /// 唤醒等待审批的 worker；与 `pending` 在同一把锁下读写。
    permission_wakeup: Arc<Notify>,
    /// 本回合已交付的 steering 输入，回合末尾作为输出回显。
    steered: Vec<String>,
    /// Agent 进程已退出（崩溃 / 已关闭）。
    stopped: bool,
}

#[derive(Debug)]
struct ActiveTurn {
    turn_id: TurnId,
    /// 唤醒挂起的 worker（等待审批、步间停顿）。
    cancel: Arc<Notify>,
    /// 取消请求。与终态提交在同一把锁内读写，因此不存在「取消已接受但回合照样完成」。
    cancel_requested: bool,
    /// 是否仍接受 steering。worker 取走输入时置 `false`（同一次临界区）。
    accepting_steer: bool,
}

#[derive(Debug)]
struct PendingPermission {
    turn_id: TurnId,
    decision: Option<PermissionDecision>,
}

/// 后台任务的指令。只有「开始回合」和「关闭」需要排队，其余交互走共享状态。
#[derive(Debug)]
enum FakeCommand {
    Send { turn_id: TurnId, input: TurnInput },
    Close,
}

/// 执行器在一步脚本后的走向。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TurnFlow {
    Continue,
    Cancelled,
    Closed,
    Crashed,
}

/// 停顿的结果：正常到时，或被取消/关闭唤醒。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pause {
    Elapsed,
    Cancelled,
    Closed,
}

/// 一次性提交的终止决策（在锁内决定，锁外发事件）。
#[derive(Debug, Clone)]
struct Committed {
    outcome: TurnOutcome,
    reason: Option<String>,
    /// 是否因为收到取消请求而改为取消。
    cancelled: bool,
}

/// 串行执行回合的后台任务：保证 TurnEnd 先于下一回合的任何事件。
struct FakeWorker {
    adapter: Arc<FakeAdapter>,
    channel: EventChannel,
    control: StreamControl,
    shared: Arc<Mutex<FakeShared>>,
    token: u64,
    next_plan: usize,
    cwd: String,
    gate: Option<Arc<StreamGate>>,
    /// 当前回合的脚本，用于取审批分支（含嵌套审批）。
    current_plan: Option<FakePlan>,
}

impl FakeWorker {
    async fn run(mut self, mut cmds: mpsc::UnboundedReceiver<FakeCommand>) {
        loop {
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    None => {
                        self.shutdown();
                        break;
                    }
                    Some(FakeCommand::Close) => break,
                    Some(FakeCommand::Send { turn_id, input }) => {
                        self.run_turn(turn_id, input).await;
                    }
                },
                // 会话已关闭（`Session::close` / `Session` 被丢弃）。
                () = self.control.close_requested() => break,
                // 读取端被丢弃：没有消费者，后台任务必须自行退出。
                () = self.channel.wait_closed() => break,
            }
        }
        // 先发出终止输出（若仍有进行中的回合），再释放租约；随后 `self` 被释放，
        // `channel` 在这里 drop，队列才真正结束，消费者读到 EOF。
        self.shutdown();
        self.finish_lease();
        // `channel` 随 `self` 一起 drop：这是流结束的唯一来源。
    }

    fn config(&self) -> &FakeConfig {
        &self.adapter.config
    }

    /// 统一构造带来源的事件：所有输出都必须经过这里。
    fn emit(&self, turn_id: Option<TurnId>, payload: EventPayload, native: Value) -> bool {
        self.channel.send(AdapterEvent::new(
            turn_id,
            payload,
            Some(NativeEvent::new(FAKE_PROVIDER, native)),
        ))
    }

    fn emit_unmapped(&self, turn_id: Option<TurnId>, raw: Value) -> bool {
        self.channel.send(AdapterEvent::unmapped(turn_id, FAKE_PROVIDER, raw))
    }

    /// 关闭 / 丢弃会话：标记退出，并把进行中的回合以 cancelled 收尾。
    fn shutdown(&self) {
        {
            let mut state = self.shared.lock().expect("fake state poisoned");
            state.stopped = true;
        }
        let active = {
            let state = self.shared.lock().expect("fake state poisoned");
            state.active.as_ref().map(|active| active.turn_id)
        };
        if let Some(turn_id) = active {
            // 显式 close / 丢弃会话：进行中的回合以 cancelled 收尾（interrupted 保留给
            // daemon 重启等外部中断，由 core 写入）。已接受的 steering 也要先回显。
            self.flush_steering(turn_id);
            self.finish(turn_id, TurnOutcome::Cancelled, Some("session closed".to_owned()), true);
        }
        self.persist_progress();
    }

    fn finish_lease(&self) {
        let id = {
            let state = self.shared.lock().expect("fake state poisoned");
            state.native_id.clone()
        };
        if let Some(id) = id {
            self.adapter.release_lease(self.token, &id);
        }
    }

    // ---- 共享状态助手 ----

    fn is_cancel_requested(&self, turn_id: TurnId) -> bool {
        let state = self.shared.lock().expect("fake state poisoned");
        state
            .active
            .as_ref()
            .is_some_and(|active| active.turn_id == turn_id && active.cancel_requested)
    }

    fn is_closing(&self) -> bool {
        self.control.is_close_requested() || self.channel.is_closed()
    }

    /// 取消 vs 关闭：关闭优先（外部中断），其次才是用户取消。
    fn abort_kind(&self, turn_id: TurnId) -> Option<Pause> {
        if self.is_closing() {
            return Some(Pause::Closed);
        }
        if self.is_cancel_requested(turn_id) {
            return Some(Pause::Cancelled);
        }
        None
    }

    /// 在锁内决定并标记终止。返回 `None` 表示该回合已经不活跃（已提交或从不属于本会话）。
    ///
    /// 取消请求与终态提交使用同一把锁：`cancel_turn` 返回 `Ok` 之后，这里必定看到
    /// `cancel_requested` 并把 `Completed` 改判为取消，因而不会出现「取消成功但回合完成」。
    fn commit(
        &self,
        turn_id: TurnId,
        outcome: TurnOutcome,
        reason: Option<String>,
        allow_cancel_override: bool,
    ) -> Option<Committed> {
        let mut state = self.shared.lock().expect("fake state poisoned");
        let active = state.active.as_ref()?;
        if active.turn_id != turn_id {
            return None;
        }
        let cancelled = allow_cancel_override && active.cancel_requested;
        let (outcome, reason) = if cancelled {
            (TurnOutcome::Cancelled, Some("cancelled".to_owned()))
        } else {
            (outcome, reason)
        };
        state.pending.retain(|_, pending| pending.turn_id != turn_id);
        state.steered.clear();
        state.active = None;
        Some(Committed {
            outcome,
            reason,
            cancelled,
        })
    }

    fn emit_end(&self, turn_id: TurnId, committed: &Committed) {
        let raw = json!({
            "type": "fake_turn_end",
            "outcome": committed.outcome,
            "reason": committed.reason,
        });
        self.emit(
            Some(turn_id),
            EventPayload::TurnEnd {
                outcome: committed.outcome,
                reason: committed.reason.clone(),
            },
            raw,
        );
    }

    fn finish(&self, turn_id: TurnId, outcome: TurnOutcome, reason: Option<String>, cancel_steps: bool) {
        let Some(committed) = self.commit(turn_id, outcome, reason, cancel_steps) else {
            return;
        };
        if committed.cancelled && cancel_steps {
            self.emit_cancelled(turn_id);
        }
        self.emit_end(turn_id, &committed);
        self.persist_progress();
    }

    fn emit_cancelled(&self, turn_id: TurnId) {
        for (index, step) in self.config().cancel_steps.iter().enumerate() {
            self.emit_step(turn_id, step, index);
        }
    }

    /// 原生帧保持结构化 JSON（工具输入与审批输入不被拼成字符串），存储层才能按字段脱敏。
    fn payload_for(&self, step: &ScriptStep, index: usize) -> (EventPayload, Value) {
        match step {
            ScriptStep::Text(text) => (
                EventPayload::TextDelta { text: text.clone() },
                json!({"type": "fake_text", "text": text, "index": index}),
            ),
            ScriptStep::Reasoning(text) => (
                EventPayload::Reasoning { text: text.clone() },
                json!({"type": "fake_reasoning", "text": text, "index": index}),
            ),
            ScriptStep::ToolCall { call_id, tool, input } => (
                EventPayload::ToolCall {
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    input: input.clone(),
                },
                json!({
                    "type": "fake_tool_call",
                    "call_id": call_id,
                    "tool": tool,
                    "input": input,
                    "index": index,
                }),
            ),
            ScriptStep::ToolUpdate {
                call_id,
                status,
                output,
            } => (
                EventPayload::ToolUpdate {
                    call_id: call_id.clone(),
                    status: *status,
                    output: output.clone(),
                },
                json!({
                    "type": "fake_tool_update",
                    "call_id": call_id,
                    "status": status,
                    "output": output,
                    "index": index,
                }),
            ),
            // 权限请求单独处理（需要分配 id 并登记未决表），见 `emit_permission`。
            ScriptStep::Permission { tool, input, .. } => (
                EventPayload::PermissionRequest {
                    request_id: PermissionRequestId::new(),
                    tool: tool.clone(),
                    input: input.clone(),
                },
                json!({
                    "type": "fake_permission_request",
                    "tool": tool,
                    "input": input,
                    "index": index,
                }),
            ),
            ScriptStep::FileChange { path, kind } => (
                EventPayload::FileChange {
                    path: path.clone(),
                    kind: *kind,
                },
                json!({"type": "fake_file_change", "path": path, "kind": kind, "index": index}),
            ),
            ScriptStep::Usage {
                input_tokens,
                output_tokens,
                cost_usd,
            } => (
                EventPayload::Usage {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cost_usd: *cost_usd,
                },
                json!({
                    "type": "fake_usage",
                    "input_tokens": input_tokens,
                    "output_tokens": output_tokens,
                    "cost_usd": cost_usd,
                    "index": index,
                }),
            ),
            ScriptStep::Error { code, detail } => (
                EventPayload::Error {
                    code: code.clone(),
                    detail: detail.clone(),
                },
                json!({"type": "fake_error", "code": code, "detail": detail, "index": index}),
            ),
            ScriptStep::EchoCwd => (
                EventPayload::TextDelta { text: self.cwd.clone() },
                json!({"type": "fake_pwd", "cwd": self.cwd, "index": index}),
            ),
            ScriptStep::Native(raw) => (
                EventPayload::NativeEvent {
                    provider: FAKE_PROVIDER.to_owned(),
                    raw: raw.clone(),
                },
                raw.clone(),
            ),
        }
    }

    /// 输出一步脚本；返回 `false` 表示流已关闭。审批步骤只发请求，不在此等待。
    fn emit_step(&self, turn_id: TurnId, step: &ScriptStep, index: usize) -> bool {
        if let ScriptStep::Native(raw) = step {
            // 未知原生帧：来源就是原始帧本身。
            return self.emit_unmapped(Some(turn_id), raw.clone());
        }
        if let ScriptStep::Permission { tool, input, .. } = step {
            self.emit_permission(turn_id, tool, input, index);
            return !self.channel.is_closed();
        }
        let (payload, raw) = self.payload_for(step, index);
        self.emit(Some(turn_id), payload, raw)
    }

    /// 分配全局唯一请求 id、登记未决表并发出权限请求。
    fn emit_permission(&self, turn_id: TurnId, tool: &str, input: &Value, index: usize) -> PermissionRequestId {
        let request_id = PermissionRequestId::new();
        {
            let mut state = self.shared.lock().expect("fake state poisoned");
            // 只给仍活跃且未被取消的回合登记；已终止回合的请求立即过期。
            let register = state
                .active
                .as_ref()
                .is_some_and(|active| active.turn_id == turn_id && !active.cancel_requested);
            if register {
                state.pending.insert(
                    request_id,
                    PendingPermission {
                        turn_id,
                        decision: None,
                    },
                );
            }
        }
        let raw = json!({
            "type": "fake_permission_request",
            "request_id": request_id,
            "tool": tool,
            "input": input,
            "index": index,
        });
        self.emit(
            Some(turn_id),
            EventPayload::PermissionRequest {
                request_id,
                tool: tool.to_owned(),
                input: input.clone(),
            },
            raw,
        );
        request_id
    }

    /// 步间停顿。关闭优先于取消；`delay == 0` 时只检查一次状态。
    async fn pause(&self, delay: Duration, turn_id: TurnId, cancel: &Notify) -> Pause {
        if let Some(abort) = self.abort_kind(turn_id) {
            return abort;
        }
        if delay.is_zero() {
            return Pause::Elapsed;
        }
        tokio::select! {
            () = tokio::time::sleep(delay) => {
                self.abort_kind(turn_id).unwrap_or(Pause::Elapsed)
            }
            () = cancel.notified() => self.abort_kind(turn_id).unwrap_or(Pause::Elapsed),
            () = self.control.close_requested() => Pause::Closed,
            () = self.channel.wait_closed() => Pause::Closed,
        }
    }

    /// 等待权限决定。`Ok(None)` 表示请求已随回合终止失效。
    async fn wait_permission(
        &self,
        request_id: PermissionRequestId,
        turn_id: TurnId,
        cancel: &Notify,
    ) -> Result<Option<PermissionDecision>, Pause> {
        loop {
            let wakeup = {
                let state = self.shared.lock().expect("fake state poisoned");
                match state.pending.get(&request_id) {
                    None => return Ok(None),
                    Some(pending) if pending.turn_id != turn_id => return Ok(None),
                    Some(pending) => match pending.decision {
                        Some(decision) => return Ok(Some(decision)),
                        None => state.permission_wakeup.clone(),
                    },
                }
            };
            if let Some(abort) = self.abort_kind(turn_id) {
                return Err(abort);
            }
            // 用 Notify 唤醒而不是轮询：respond_permission 在同一把锁内置位后通知。
            tokio::select! {
                () = wakeup.notified() => {}
                () = cancel.notified() => {}
                () = self.control.close_requested() => return Err(Pause::Closed),
                () = self.channel.wait_closed() => return Err(Pause::Closed),
            }
        }
    }

    /// 统一执行器：顶层步骤与审批分支走同一条路径，分支里的权限请求同样等待回应。
    async fn run_steps(
        &mut self,
        turn_id: TurnId,
        steps: &[ScriptStep],
        cancel: &Notify,
        depth: usize,
        crash_at: Option<usize>,
    ) -> TurnFlow {
        for (index, step) in steps.iter().enumerate() {
            match self.pause(self.config().step_delay, turn_id, cancel).await {
                Pause::Elapsed => {}
                Pause::Cancelled => return TurnFlow::Cancelled,
                Pause::Closed => return TurnFlow::Closed,
            }
            let request_id = if let ScriptStep::Permission { tool, input, .. } = step {
                Some(self.emit_permission(turn_id, tool, input, index))
            } else {
                if !self.emit_step(turn_id, step, index) {
                    return TurnFlow::Closed;
                }
                None
            };
            // 首段文本后按闸门暂停：证明增量先于 TurnEnd 到达消费者。
            if matches!(step, ScriptStep::Text(_))
                && let Some(gate) = self.gate.clone().filter(|gate| gate.is_armed())
            {
                tokio::select! {
                    () = gate.release.notified() => {}
                    () = cancel.notified() => {}
                    () = self.control.close_requested() => return TurnFlow::Closed,
                    () = self.channel.wait_closed() => return TurnFlow::Closed,
                }
            }
            if crash_at == Some(index + 1) {
                return TurnFlow::Crashed;
            }
            let Some(request_id) = request_id else {
                continue;
            };
            let decision = match self.wait_permission(request_id, turn_id, cancel).await {
                Ok(decision) => decision,
                Err(Pause::Cancelled) => return TurnFlow::Cancelled,
                Err(_) => return TurnFlow::Closed,
            };
            let Some(decision) = decision else {
                continue;
            };
            // 原样回传用户的选择（允许 / 本会话允许 / 拒绝），不降级。
            let raw = json!({
                "type": "fake_permission_resolved",
                "request_id": request_id,
                "decision": decision,
            });
            self.emit(
                Some(turn_id),
                EventPayload::PermissionResolved { request_id, decision },
                raw,
            );
            // 审批分支与顶层走同一条执行器：分支里的权限请求同样等待回应。
            let step_branch = match step {
                ScriptStep::Permission { on_allow, on_deny, .. } => Some(match decision {
                    PermissionDecision::Deny => on_deny,
                    PermissionDecision::Allow | PermissionDecision::AllowForSession => on_allow,
                }),
                _ => None,
            };
            let plan_branch = self.current_plan.as_ref().map(|plan| match decision {
                PermissionDecision::Deny => &plan.on_deny,
                PermissionDecision::Allow | PermissionDecision::AllowForSession => &plan.on_allow,
            });
            let branch = match step_branch {
                Some(branch) if !branch.is_empty() => branch.clone(),
                _ => plan_branch.cloned().unwrap_or_default(),
            };
            // 脚本自引用时停止展开，避免无限递归。
            if depth < MAX_PERMISSION_DEPTH && !branch.is_empty() {
                match Box::pin(self.run_steps(turn_id, &branch, cancel, depth + 1, None)).await {
                    TurnFlow::Continue => {}
                    other => return other,
                }
            }
        }
        TurnFlow::Continue
    }

    async fn run_turn(&mut self, turn_id: TurnId, input: TurnInput) {
        // 首轮输出前分配原生会话 id（模拟 Claude Code 的行为）。
        let assigned = {
            let mut state = self.shared.lock().expect("fake state poisoned");
            if state.native_id.is_none() {
                let id = NativeSessionId(format!("fake-{}", turn_id));
                state.native_id = Some(id.clone());
                Some(id)
            } else {
                None
            }
        };
        if let Some(id) = assigned {
            // 会话首次拿到 id 时为它建立租约并保存初始进度。
            self.adapter.store.lock().expect("fake store poisoned").insert(
                id.clone(),
                PersistedSession {
                    next_plan: self.next_plan,
                    lease: Some(self.token),
                },
            );
            let raw = json!({"type": "fake_session_init", "session_id": id});
            self.channel
                .send(AdapterEvent::native_session_assigned(id, FAKE_PROVIDER, raw));
        }

        let _ = input;
        let plan = self
            .adapter
            .config
            .plans
            .get(self.next_plan)
            .cloned()
            .unwrap_or_else(|| FakePlan::text(self.adapter.config.fallback_text.clone()));
        self.next_plan += 1;
        self.current_plan = Some(plan.clone());

        let cancel = {
            let state = self.shared.lock().expect("fake state poisoned");
            match &state.active {
                Some(active) if active.turn_id == turn_id => active.cancel.clone(),
                _ => {
                    // 已无进行中的回合（例如接收端在排队后丢弃）；直接结束。
                    drop(state);
                    self.finish(turn_id, TurnOutcome::Cancelled, Some("cancelled".to_owned()), true);
                    return;
                }
            }
        };

        if plan.crash_at == Some(0) {
            self.crash(turn_id);
            return;
        }

        match self.run_steps(turn_id, &plan.steps, &cancel, 0, plan.crash_at).await {
            TurnFlow::Continue => {}
            TurnFlow::Cancelled => {
                // 已接受（steer 返回 Ok）的输入即使在取消路径上也必须被消费并回显。
                self.flush_steering(turn_id);
                self.finish(turn_id, TurnOutcome::Cancelled, Some("cancelled".to_owned()), true);
                return;
            }
            TurnFlow::Closed => {
                self.flush_steering(turn_id);
                self.finish(turn_id, TurnOutcome::Cancelled, Some("session closed".to_owned()), true);
                return;
            }
            TurnFlow::Crashed => {
                self.flush_steering(turn_id);
                self.crash(turn_id);
                return;
            }
        }

        // 交付过的 steering 输入必须真正被脚本消费：取走与关闭接收是同一个临界区。
        self.flush_steering(turn_id);

        match self.pause(self.config().tail_delay, turn_id, &cancel).await {
            Pause::Elapsed => {}
            Pause::Cancelled => {
                self.flush_steering(turn_id);
                self.finish(turn_id, TurnOutcome::Cancelled, Some("cancelled".to_owned()), true);
                return;
            }
            Pause::Closed => {
                self.flush_steering(turn_id);
                self.finish(turn_id, TurnOutcome::Cancelled, Some("session closed".to_owned()), true);
                return;
            }
        }

        let outcome = match &plan.behavior {
            TurnBehavior::Complete => TurnOutcome::Completed,
            TurnBehavior::CompleteWithReason(reason) => {
                self.finish(turn_id, TurnOutcome::Completed, Some(reason.clone()), true);
                return;
            }
            TurnBehavior::Fail { code, detail } => {
                let raw = json!({"type": "fake_error", "code": code, "detail": detail});
                self.emit(
                    Some(turn_id),
                    EventPayload::Error {
                        code: code.clone(),
                        detail: detail.clone(),
                    },
                    raw,
                );
                TurnOutcome::Failed
            }
        };
        let reason = match &plan.behavior {
            TurnBehavior::Fail { detail, .. } => detail.clone(),
            _ => None,
        };
        self.finish(turn_id, outcome, reason, true);
    }

    fn crash(&self, turn_id: TurnId) {
        let raw = json!({"type": "fake_error", "code": "agent_crashed"});
        self.emit(
            Some(turn_id),
            EventPayload::Error {
                code: "agent_crashed".to_owned(),
                detail: Some("fake crash".to_owned()),
            },
            raw,
        );
        // 崩溃以 failed 结束（取消请求不会把崩溃改判成取消），之后会话不可用。
        let Some(committed) = self.commit(turn_id, TurnOutcome::Failed, Some("fake crash".to_owned()), false) else {
            return;
        };
        let mut state = self.shared.lock().expect("fake state poisoned");
        state.stopped = true;
        drop(state);
        self.emit_end(turn_id, &committed);
        self.persist_progress();
    }

    /// 取走 steering 输入、关闭接收（同一个临界区）并把它们作为输出回显。
    ///
    /// 之后 `steer` 返回 `TurnNotRunning`，因此「`steer` 返回 `Ok`」与「输入被消费」
    /// 是同一个承诺；所有结束路径（完成/取消/关闭/崩溃）都经过这里。
    fn flush_steering(&self, turn_id: TurnId) {
        let steered = {
            let mut state = self.shared.lock().expect("fake state poisoned");
            match state.active.as_mut() {
                Some(active) if active.turn_id == turn_id => {
                    active.accepting_steer = false;
                    std::mem::take(&mut state.steered)
                }
                _ => Vec::new(),
            }
        };
        for text in steered {
            let raw = json!({"type": "fake_steer_echo", "text": text});
            self.emit(Some(turn_id), EventPayload::TextDelta { text: text.clone() }, raw);
        }
    }

    fn persist_progress(&self) {
        let id = {
            let state = self.shared.lock().expect("fake state poisoned");
            state.native_id.clone()
        };
        if let Some(id) = id {
            self.adapter.save_progress(self.token, &id, self.next_plan);
        }
    }
}

/// fake 的会话驱动：把请求交给后台任务，并通过共享状态完成其余交互。
///
/// 所有状态转换（取消请求 vs 终态提交、steering 入队 vs 关闭接收）都在
/// [`FakeShared`] 的同一把锁内完成，因此对外可见的返回值与实际结果一致。
#[derive(Debug)]
struct FakeSession {
    shared: Arc<Mutex<FakeShared>>,
    cmd_tx: mpsc::UnboundedSender<FakeCommand>,
    handle: Mutex<Option<tokio::task::JoinHandle<()>>>,
    control: StreamControl,
}

#[async_trait]
impl SessionDriver for FakeSession {
    fn capabilities(&self) -> Capabilities {
        // 会话能力来自 Adapter；worker 与 adapter 共享同一 config。
        self.shared.lock().expect("fake state poisoned").capabilities.clone()
    }

    fn native_session_id(&self) -> Option<NativeSessionId> {
        self.shared.lock().expect("fake state poisoned").native_id.clone()
    }

    async fn send(&self, turn_id: TurnId, input: TurnInput) -> Result<(), ProviderError> {
        {
            let mut state = self.shared.lock().expect("fake state poisoned");
            if state.stopped {
                return Err(ProviderError::Unavailable {
                    detail: "fake agent process exited".to_owned(),
                });
            }
            if let Some(active) = &state.active {
                return Err(ProviderError::TurnInProgress {
                    turn_id: active.turn_id,
                });
            }
            state.active = Some(ActiveTurn {
                turn_id,
                cancel: Arc::new(Notify::new()),
                cancel_requested: false,
                accepting_steer: true,
            });
            state.steered.clear();
        }
        if let Err(error) = self.cmd_tx.send(FakeCommand::Send { turn_id, input }) {
            // 后台任务已退出：撤回刚刚登记的回合槽位，避免会话永久处于「进行中」。
            let mut state = self.shared.lock().expect("fake state poisoned");
            if state.active.as_ref().map(|active| active.turn_id) == Some(turn_id) {
                state.active = None;
            }
            drop(error);
            return Err(ProviderError::Unavailable {
                detail: "fake worker exited".to_owned(),
            });
        }
        Ok(())
    }

    /// 取消请求与终态提交在同一把锁内决定：返回 `Ok` 的回合必然以取消/中断结束，
    /// 已提交终止的回合返回 `TurnNotRunning`。
    async fn cancel(&self, turn_id: Option<TurnId>) -> Result<(), ProviderError> {
        let mut state = self.shared.lock().expect("fake state poisoned");
        let Some(active) = state.active.as_mut() else {
            if let Some(expected) = turn_id {
                return Err(ProviderError::TurnNotRunning { turn_id: expected });
            }
            return Err(ProviderError::NoActiveTurn);
        };
        if let Some(expected) = turn_id
            && expected != active.turn_id
        {
            return Err(ProviderError::TurnNotRunning { turn_id: expected });
        }
        if active.cancel_requested {
            // 幂等：同一回合重复取消仍然成功（回合必然取消）。
            return Ok(());
        }
        active.cancel_requested = true;
        active.accepting_steer = false;
        let wake = active.cancel.clone();
        drop(state);
        // 锁外唤醒：worker 醒来后会重新加锁，看到 `cancel_requested` 并以取消收尾。
        wake.notify_one();
        Ok(())
    }

    async fn steer(&self, expected_turn: TurnId, input: TurnInput) -> Result<(), ProviderError> {
        let mut state = self.shared.lock().expect("fake state poisoned");
        match state.active.as_mut() {
            None => Err(ProviderError::TurnNotRunning { turn_id: expected_turn }),
            Some(active) if active.turn_id != expected_turn => Err(ProviderError::TurnMismatch {
                expected: expected_turn,
                active: active.turn_id,
            }),
            Some(active) if !active.accepting_steer => Err(ProviderError::TurnNotRunning { turn_id: expected_turn }),
            Some(_) => {
                // 入队与「仍接受 steering」的判定在同一把锁内；worker 取走时会在同一把锁
                // 内关闭接收，因此返回 `Ok` 的输入一定会出现在回合输出里。
                state.steered.push(input.text);
                Ok(())
            }
        }
    }

    async fn respond_permission(
        &self,
        request_id: PermissionRequestId,
        decision: PermissionDecision,
    ) -> Result<(), ProviderError> {
        let mut state = self.shared.lock().expect("fake state poisoned");
        let wakeup = state.permission_wakeup.clone();
        match state.pending.get_mut(&request_id) {
            None => Err(ProviderError::AlreadyDecided { request_id }),
            Some(pending) if pending.decision.is_some() => Err(ProviderError::AlreadyDecided { request_id }),
            Some(pending) => {
                // 原样保留 AllowForSession，不降级为 Allow。
                pending.decision = Some(decision);
                drop(state);
                wakeup.notify_one();
                Ok(())
            }
        }
    }

    async fn close(&self) -> Result<(), ProviderError> {
        {
            let mut state = self.shared.lock().expect("fake state poisoned");
            state.stopped = true;
            if let Some(active) = state.active.as_ref() {
                active.cancel.notify_one();
            }
        }
        self.control.request_close();
        let _ = self.cmd_tx.send(FakeCommand::Close);
        let handle = self.handle.lock().expect("fake handle poisoned").take();
        if let Some(handle) = handle {
            let _ = handle.await;
        }
        Ok(())
    }
}

impl Drop for FakeSession {
    fn drop(&mut self) {
        // 会话被丢弃但未显式 close：请求后台任务收尾（它会先发终止事件再结束流）。
        self.control.request_close();
        let _ = self.cmd_tx.send(FakeCommand::Close);
    }
}

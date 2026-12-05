//! Adapter 侧事件与回合输入。
//!
//! 每个 [`AdapterEvent`] 携带类型化的 `turn_id`：会话级事件（例如首次分配原生会话 id）
//! 为 `None`，其余事件必须归属到产生它的回合。core 据此把事件写入正确的回合，
//! 并在收到某回合的 TurnEnd 后拒绝再归属该回合的事件。
//!
//! Adapter 只产出 `regia-protocol` 的统一事件；原生事件以 `EventPayload::NativeEvent`
//! 保留，并随统一事件一并携带原始帧（[`AdapterEvent::native`]）以便 core 建立 `native_ref`。

use regia_protocol::event::{Event, EventPayload};
use regia_protocol::ids::{NativeSessionId, TurnId};

/// 一次用户输入，开始一个回合。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TurnInput {
    pub text: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Provider-specific mode to apply when this turn starts.
    pub permission_mode: Option<String>,
}

impl TurnInput {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            model: None,
            effort: None,
            permission_mode: None,
        }
    }
}

impl From<String> for TurnInput {
    fn from(text: String) -> Self {
        Self::new(text)
    }
}

impl From<&str> for TurnInput {
    fn from(text: &str) -> Self {
        Self::new(text)
    }
}

/// 来源原生事件的原始 JSON。`provider` 与 `NativeEvent` 负载中的字段一致。
#[derive(Debug, Clone, PartialEq)]
pub struct NativeEvent {
    pub provider: String,
    pub raw: serde_json::Value,
}

impl NativeEvent {
    pub fn new(provider: impl Into<String>, raw: serde_json::Value) -> Self {
        Self {
            provider: provider.into(),
            raw,
        }
    }
}

/// Adapter 产出的统一事件：归属的回合、统一负载、可选的来源原生帧。
#[derive(Debug, Clone, PartialEq)]
pub struct AdapterEvent {
    /// 所属回合；`None` 表示会话级事件（例如 [`EventPayload::NativeSessionAssigned`]）。
    pub turn_id: Option<TurnId>,
    pub event: Event,
    /// 触发该统一事件的原生帧；无法映射的原生事件在这里就是原始帧本身。
    pub native: Option<NativeEvent>,
}

impl AdapterEvent {
    /// 唯一的通用构造函数：所有事件都必须经过这里，避免遗漏来源或归属。
    pub fn new(turn_id: Option<TurnId>, payload: EventPayload, native: Option<NativeEvent>) -> Self {
        Self {
            turn_id,
            event: Event::from(payload),
            native,
        }
    }

    /// 回合内事件。
    pub fn for_turn(turn_id: TurnId, payload: EventPayload, native: Option<NativeEvent>) -> Self {
        Self::new(Some(turn_id), payload, native)
    }

    /// 会话级事件（不属于任何回合）。
    pub fn session_level(payload: EventPayload, native: Option<NativeEvent>) -> Self {
        Self::new(None, payload, native)
    }

    /// 无法映射的原生帧：统一负载是 `NativeEvent`，来源就是原始帧本身。
    pub fn unmapped(turn_id: Option<TurnId>, provider: impl Into<String>, raw: serde_json::Value) -> Self {
        let provider = provider.into();
        Self::new(
            turn_id,
            EventPayload::NativeEvent {
                provider: provider.clone(),
                raw: raw.clone(),
            },
            Some(NativeEvent::new(provider, raw)),
        )
    }

    /// Adapter 首次获知原生会话 id 时发出的会话级事件。
    ///
    /// 与其它事件一样必须带来源：通常是 Agent 的 init/thread 帧。
    pub fn native_session_assigned(id: NativeSessionId, provider: impl Into<String>, raw: serde_json::Value) -> Self {
        Self::session_level(
            EventPayload::NativeSessionAssigned { native_session_id: id },
            Some(NativeEvent::new(provider, raw)),
        )
    }

    pub fn payload(&self) -> &EventPayload {
        &self.event.payload
    }

    pub fn native_ref(&self) -> Option<u64> {
        self.event.native_ref
    }
}

//! 会话事件流与关闭请求。
//!
//! Adapter 的后台任务写入 channel，core/UI 从 [`EventStream`] 读取。
//!
//! 「请求关闭」与「流已结束」是两个不同的事件：
//!
//! - [`StreamControl`] 只表达**请求关闭**：会话被丢弃或 `close()` 时置位，后台任务据此
//!   有序收尾（发出终止事件后退出）。
//! - **EOF** 只由写端被释放触发。后台任务在写完终止输出后 drop 自己的 [`EventChannel`]，
//!   队列才真正结束；因此消费者永远先读到终止事件，再读到 `None`，而 `None` 之后不可能
//!   再出现任何事件（`tokio::mpsc` 保证）。
//!
//! 如果 EOF 由「关闭请求」推导（旧实现用 `watch` 标志），`recv()` 就可能在队列仍缓冲着
//! 终止事件时提前返回 `None`，把产物吞掉。这里不再这么做。

use crate::AdapterEvent;
use regia_protocol::ids::TurnId;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use tokio::sync::watch;

/// 关闭请求。可克隆，由会话、后台任务与流共享。
///
/// 用 `watch` 而不是 `Notify`：请求是单调的，`wait_for` 不会出现
/// 「检查之后、注册之前」漏掉信号的竞态。
#[derive(Debug, Clone)]
pub struct StreamControl {
    tx: watch::Sender<bool>,
}

impl Default for StreamControl {
    fn default() -> Self {
        Self {
            tx: watch::channel(false).0,
        }
    }
}

impl StreamControl {
    pub fn new() -> Self {
        Self::default()
    }

    /// 请求后台任务收尾退出。只是请求：已入队事件仍可读，EOF 仍由写端释放决定。
    pub fn request_close(&self) {
        self.tx.send_replace(true);
    }

    pub fn is_close_requested(&self) -> bool {
        *self.tx.borrow()
    }

    /// 等待关闭请求；已经被请求时立即返回。
    pub async fn close_requested(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        let _ = rx.wait_for(|requested| *requested).await;
    }
}

/// 事件流的写入端。Adapter 实现持有它；后台任务结束时 drop 它来结束流。
#[derive(Debug, Clone)]
pub struct EventChannel {
    tx: mpsc::UnboundedSender<(AdapterEvent, usize)>,
    limits: Arc<Mutex<QueueLimits>>,
    limit_changes: watch::Sender<(usize, usize)>,
    overflow: watch::Sender<Option<Option<TurnId>>>,
    control: StreamControl,
}

#[derive(Debug)]
struct QueueLimits {
    items: usize,
    bytes: usize,
    max_items: usize,
    max_bytes: usize,
    overflowed: bool,
}

pub const DEFAULT_EVENT_QUEUE_ITEMS: usize = 4096;
pub const DEFAULT_EVENT_QUEUE_BYTES: usize = 32 * 1024 * 1024;

impl EventChannel {
    pub(crate) fn report_overflow(&self, turn_id: Option<TurnId>) {
        let mut limits = self.limits.lock().expect("event queue poisoned");
        if !limits.overflowed {
            limits.overflowed = true;
            self.overflow.send_replace(Some(turn_id));
            self.control.request_close();
        }
    }

    pub(crate) fn limits(&self) -> (usize, usize) {
        let limits = self.limits.lock().expect("event queue poisoned");
        (limits.max_items, limits.max_bytes)
    }

    pub(crate) fn limit_changes(&self) -> watch::Receiver<(usize, usize)> {
        self.limit_changes.subscribe()
    }

    /// 创建一对写入端与读取端。
    pub fn pair() -> (Self, EventStream) {
        Self::pair_with_limits(DEFAULT_EVENT_QUEUE_ITEMS, DEFAULT_EVENT_QUEUE_BYTES)
    }

    /// Create a queue with explicit item and serialized byte limits.
    pub fn pair_with_limits(max_items: usize, max_bytes: usize) -> (Self, EventStream) {
        let (tx, rx) = mpsc::unbounded_channel();
        let control = StreamControl::new();
        let limits = Arc::new(Mutex::new(QueueLimits {
            items: 0,
            bytes: 0,
            max_items,
            max_bytes,
            overflowed: false,
        }));
        let (overflow, overflow_rx) = watch::channel(None);
        let (limit_changes, _) = watch::channel((max_items, max_bytes));
        (
            Self {
                tx,
                limits: limits.clone(),
                limit_changes: limit_changes.clone(),
                overflow: overflow.clone(),
                control: control.clone(),
            },
            EventStream {
                rx,
                provider: None,
                control,
                limits,
                limit_changes,
                overflow: overflow_rx,
                overflow_tx: overflow,
            },
        )
    }

    /// 写入一条事件。接收端已丢弃或队列溢出时返回 `false`；溢出通过独立通知报告。
    pub fn send(&self, event: AdapterEvent) -> bool {
        let size = serde_json::to_vec(&event.event)
            .map_or(usize::MAX, |v| v.len())
            .saturating_add(event.native.as_ref().map_or(0, |native| {
                native
                    .provider
                    .len()
                    .saturating_add(serde_json::to_vec(&native.raw).map_or(usize::MAX, |v| v.len()))
            }));
        let mut limits = self.limits.lock().expect("event queue poisoned");
        if limits.overflowed || self.tx.is_closed() {
            return false;
        }
        if limits.items >= limits.max_items || limits.bytes.checked_add(size).is_none_or(|n| n > limits.max_bytes) {
            limits.overflowed = true;
            self.overflow.send_replace(Some(event.turn_id));
            self.control.request_close();
            return false;
        }
        limits.items += 1;
        limits.bytes += size;
        if self.tx.send((event, size)).is_err() {
            limits.items -= 1;
            limits.bytes -= size;
            return false;
        }
        true
    }

    /// 接收端是否已丢弃。
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }

    /// 等待接收端被丢弃。
    ///
    /// tokio 1.54 仍提供 `Sender::closed()`（旧注释称其已被移除，是错误前提），
    /// 因此这里直接等待，不再轮询。
    pub async fn wait_closed(&self) {
        self.tx.closed().await;
    }
}

/// 统一事件流。`recv` 返回 `None` 表示流已结束：所有写端都已释放。
///
/// `None` 是终态：之后再调用 `recv` 仍然立即返回 `None`，不可能再出现事件。
#[derive(Debug)]
pub struct EventStream {
    rx: mpsc::UnboundedReceiver<(AdapterEvent, usize)>,
    provider: Option<String>,
    control: StreamControl,
    limits: Arc<Mutex<QueueLimits>>,
    limit_changes: watch::Sender<(usize, usize)>,
    overflow: watch::Receiver<Option<Option<TurnId>>>,
    overflow_tx: watch::Sender<Option<Option<TurnId>>>,
}

impl EventStream {
    /// 标记流所属的 Provider id（诊断用）。
    pub fn with_provider(mut self, provider: impl Into<String>) -> Self {
        self.provider = Some(provider.into());
        self
    }

    pub fn provider(&self) -> Option<&str> {
        self.provider.as_deref()
    }

    /// 共享的关闭请求控制，交给会话用于在关闭时唤醒后台任务。
    pub fn control(&self) -> StreamControl {
        self.control.clone()
    }

    /// A sticky independent overflow notification, including the event's optional turn id.
    pub fn overflow_receiver(&self) -> watch::Receiver<Option<Option<TurnId>>> {
        self.overflow.clone()
    }

    /// Apply limits to already queued and future events.
    pub fn set_limits(&self, max_items: usize, max_bytes: usize) {
        let mut limits = self.limits.lock().expect("event queue poisoned");
        limits.max_items = max_items;
        limits.max_bytes = max_bytes;
        self.limit_changes.send_replace((max_items, max_bytes));
        if !limits.overflowed && (limits.items > max_items || limits.bytes > max_bytes) {
            limits.overflowed = true;
            self.overflow_tx.send_replace(Some(None));
            self.control.request_close();
        }
    }

    /// 返回当前已入队事件数，用于有限队列屏障。
    pub fn pending_len(&self) -> usize {
        self.rx.len()
    }

    /// 取下一条事件。
    ///
    /// 只在写端全部释放后返回 `None`；后台任务先写完终止输出再释放写端，
    /// 因此终止事件一定先于 EOF 到达消费者。
    pub async fn recv(&mut self) -> Option<AdapterEvent> {
        let (event, size) = self.rx.recv().await?;
        let mut limits = self.limits.lock().expect("event queue poisoned");
        limits.items -= 1;
        limits.bytes -= size;
        Some(event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_protocol::event::EventPayload;

    fn event(turn: TurnId) -> AdapterEvent {
        AdapterEvent::for_turn(
            turn,
            EventPayload::Error {
                code: "test".into(),
                detail: None,
            },
            None,
        )
    }

    #[tokio::test]
    async fn overflow_is_sticky_and_does_not_block_sender() {
        let (channel, mut stream) = EventChannel::pair_with_limits(1, 4096);
        let turn = TurnId::new();
        assert!(channel.send(event(turn)));
        assert!(!channel.send(event(turn)));
        let overflow = stream.overflow_receiver();
        assert_eq!(*overflow.borrow(), Some(Some(turn)));
        assert!(stream.control().is_close_requested());
        assert!(stream.recv().await.is_some());
        assert!(!channel.send(event(turn)));
    }

    #[tokio::test]
    async fn consumed_events_release_budget_and_overflow_wakes_watcher() {
        let (channel, mut stream) = EventChannel::pair_with_limits(1, 4096);
        let mut overflow = stream.overflow_receiver();
        let turn = TurnId::new();
        assert!(channel.send(event(turn)));
        assert!(stream.recv().await.is_some());
        assert!(channel.send(event(turn)));
        assert!(!channel.send(event(turn)));
        tokio::time::timeout(std::time::Duration::from_secs(1), overflow.changed())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(*overflow.borrow(), Some(Some(turn)));
    }

    #[tokio::test]
    async fn limit_changes_wake_subscriber_and_retain_latest_values() {
        let (channel, stream) = EventChannel::pair_with_limits(10, 1000);
        let mut changes = channel.limit_changes();
        stream.set_limits(5, 500);
        changes.changed().await.unwrap();
        assert_eq!(*changes.borrow_and_update(), (5, 500));
        stream.set_limits(2, 200);
        assert_eq!(*channel.limit_changes().borrow(), (2, 200));
    }

    #[test]
    fn byte_limit_and_reconfiguration_trigger_overflow() {
        let turn = TurnId::new();
        let (channel, stream) = EventChannel::pair_with_limits(10, 1);
        assert!(!channel.send(event(turn)));
        assert_eq!(*stream.overflow_receiver().borrow(), Some(Some(turn)));
        let (channel, stream) = EventChannel::pair_with_limits(10, 4096);
        assert!(channel.send(event(turn)));
        stream.set_limits(0, 4096);
        assert_eq!(*stream.overflow_receiver().borrow(), Some(None));
    }

    #[test]
    fn concurrent_limit_update_and_sends_remain_bounded() {
        let (channel, stream) = EventChannel::pair_with_limits(1000, 1024 * 1024);
        let turn = TurnId::new();
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let channel = channel.clone();
                scope.spawn(move || {
                    for _ in 0..100 {
                        if !channel.send(event(turn)) {
                            break;
                        }
                    }
                });
            }
            stream.set_limits(8, 1024 * 1024);
        });
        let limits = stream.limits.lock().unwrap();
        assert!(limits.items <= 8 || limits.overflowed);
        if limits.overflowed {
            assert!(stream.overflow_receiver().borrow().is_some());
        }
    }
}

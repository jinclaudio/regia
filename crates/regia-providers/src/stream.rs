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
    tx: mpsc::UnboundedSender<AdapterEvent>,
}

impl EventChannel {
    /// 创建一对写入端与读取端。
    pub fn pair() -> (Self, EventStream) {
        let (tx, rx) = mpsc::unbounded_channel();
        let control = StreamControl::new();
        (
            Self { tx },
            EventStream {
                rx,
                provider: None,
                control,
            },
        )
    }

    /// 写入一条事件。接收端已丢弃时返回 `false`。
    pub fn send(&self, event: AdapterEvent) -> bool {
        self.tx.send(event).is_ok()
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
    rx: mpsc::UnboundedReceiver<AdapterEvent>,
    provider: Option<String>,
    control: StreamControl,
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

    /// 取下一条事件。
    ///
    /// 只在写端全部释放后返回 `None`；后台任务先写完终止输出再释放写端，
    /// 因此终止事件一定先于 EOF 到达消费者。
    pub async fn recv(&mut self) -> Option<AdapterEvent> {
        self.rx.recv().await
    }
}

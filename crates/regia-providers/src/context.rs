//! 会话上下文：创建/恢复会话时由 core 传入。

use regia_protocol::ids::NativeSessionId;
use std::path::PathBuf;

/// 打开会话所需的上下文。
///
/// Adapter MUST 在 [`SessionContext::cwd`] 中启动 Agent，只向该会话注入 `env` 中的变量，
/// 不得修改全局 `HOME` 或登录状态。`env` 未设置时 Agent 继承宿主环境。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionContext {
    /// Agent 的工作目录。core 负责校验目录存在。
    pub cwd: PathBuf,
    /// 本会话额外的环境变量（覆盖继承值）。
    pub env: Vec<(String, String)>,
    /// 恢复既有原生会话时使用的 id。
    pub resume: Option<NativeSessionId>,
    /// 会话标题，供 Adapter 生成日志等使用；不用于协议文案。
    pub title: Option<String>,
    /// Optional model and reasoning effort for this process.
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Provider-native permission mode, if explicitly selected.
    pub permission_mode: Option<String>,
}

impl SessionContext {
    pub fn new(cwd: impl Into<PathBuf>) -> Self {
        Self {
            cwd: cwd.into(),
            env: Vec::new(),
            resume: None,
            title: None,
            model: None,
            effort: None,
            permission_mode: None,
        }
    }

    pub fn with_env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn resume_from(mut self, session: NativeSessionId) -> Self {
        self.resume = Some(session);
        self
    }

    pub fn with_title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }
}

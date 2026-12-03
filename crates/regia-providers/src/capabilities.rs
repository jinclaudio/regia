//! 能力声明。上层据此决定可用操作；未声明能力的调用必须返回 `unsupported`。

use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Adapter 可选能力。线格式为 `snake_case`，与 `provider.list` 的 `capabilities` 字符串一致。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Capability {
    /// 可恢复原生会话上下文。
    Resume,
    /// 可取消进行中的回合。
    Cancel,
    /// 可在回合进行中追加输入。
    Steering,
    /// 透传原生权限请求。
    PermissionRequests,
    /// 可注入 MCP 配置。
    McpInjection,
    /// 供应商公开推理内容。
    Reasoning,
    /// 供应商报告用量。
    Usage,
}

impl Capability {
    /// 全部能力（按声明顺序）。
    pub const ALL: [Capability; 7] = [
        Capability::Resume,
        Capability::Cancel,
        Capability::Steering,
        Capability::PermissionRequests,
        Capability::McpInjection,
        Capability::Reasoning,
        Capability::Usage,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Capability::Resume => "resume",
            Capability::Cancel => "cancel",
            Capability::Steering => "steering",
            Capability::PermissionRequests => "permission_requests",
            Capability::McpInjection => "mcp_injection",
            Capability::Reasoning => "reasoning",
            Capability::Usage => "usage",
        }
    }
}

impl std::fmt::Display for Capability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// 能力集合。集合语义；线格式统一经由 [`Capabilities::to_strings`] 输出，
/// 顺序按字母排列且与枚举变体声明顺序无关，因此新增变体不会改变既有字符串的顺序。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Capabilities {
    items: BTreeSet<Capability>,
}

impl Capabilities {
    /// 不声明任何可选能力。
    pub fn none() -> Self {
        Self::default()
    }

    /// 声明全部能力。
    pub fn full() -> Self {
        Self::new(Capability::ALL)
    }

    pub fn new(items: impl IntoIterator<Item = Capability>) -> Self {
        Self {
            items: items.into_iter().collect(),
        }
    }

    pub fn contains(&self, capability: Capability) -> bool {
        self.items.contains(&capability)
    }

    pub fn insert(&mut self, capability: Capability) -> bool {
        self.items.insert(capability)
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = Capability> + '_ {
        self.items.iter().copied()
    }

    /// 线格式字符串（`provider.list`），按字母顺序排列。
    pub fn to_strings(&self) -> Vec<String> {
        let mut strings: Vec<String> = self.iter().map(|c| c.as_str().to_owned()).collect();
        strings.sort();
        strings
    }
}

impl FromIterator<Capability> for Capabilities {
    fn from_iter<T: IntoIterator<Item = Capability>>(iter: T) -> Self {
        Self::new(iter)
    }
}

impl std::fmt::Display for Capabilities {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_strings().join(","))
    }
}

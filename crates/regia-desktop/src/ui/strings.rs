//! 硬编码文案扫描：保证 UI 源码里没有直接写入的用户可见文案。
//!
//! 规则：
//! - 允许 key（`composer-send`）、CSS/布局字面量、日志；
//! - 禁止含 CJK 的字符串（该走 Fluent）；
//! - 禁止含空格的英文句子（长度 ≥ 2 个词的字母字符串），除非在 `tracing`/日志调用里。

/// 一处可疑硬编码。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub line: usize,
    pub text: String,
}

/// 扫描 Rust 源码字符串字面量，返回可疑的硬编码文案。
pub fn scan(source: &str) -> Vec<Finding> {
    let mut findings = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        // 测试模块里的字面量是断言数据，不是 UI 文案。
        if trimmed.starts_with("#[cfg(test)]") {
            break;
        }
        // 注释与日志不是用户可见文案。
        if trimmed.starts_with("//")
            || trimmed.starts_with("///")
            || trimmed.starts_with("//!")
            || trimmed.contains("tracing::")
            || trimmed.contains("eprintln!")
            || trimmed.contains("println!")
        {
            continue;
        }
        for literal in string_literals(line) {
            let visible_call = ["label", "tooltip", "accessibility_label", "placeholder", "child"]
                .iter()
                .any(|name| line.contains(&format!(".{name}(\"{literal}\"")));
            if is_suspect(&literal) || (visible_call && literal.chars().any(|ch| ch.is_ascii_alphabetic())) {
                findings.push(Finding {
                    line: index + 1,
                    text: literal,
                });
            }
        }
    }
    findings
}

/// 从一行里取出字符串字面量的内容（不处理原始字符串）。
fn string_literals(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = line.char_indices().peekable();
    while let Some((start, ch)) = chars.next() {
        if ch != '"' {
            continue;
        }
        let mut value = String::new();
        while let Some((_, ch)) = chars.next() {
            match ch {
                '\\' => {
                    // 转义序列原样吞掉，避免把 `\"` 当成结束。
                    if let Some((_, escaped)) = chars.next() {
                        value.push(escaped);
                    }
                }
                '"' => break,
                other => value.push(other),
            }
        }
        let _ = start;
        out.push(value);
    }
    out
}

/// 是否像用户可见文案。
fn is_suspect(value: &str) -> bool {
    if value.is_empty() {
        return false;
    }
    // CJK：必须来自 Fluent。
    if value.chars().any(is_cjk) {
        return true;
    }
    // 含空格且至少两个字母词：像一句英文。
    let words: Vec<&str> = value.split_whitespace().collect();
    if words.len() < 2 {
        return false;
    }
    words
        .iter()
        .any(|word| word.chars().any(|ch| ch.is_ascii_alphabetic()) && word.chars().count() > 1)
}

fn is_cjk(ch: char) -> bool {
    matches!(ch as u32,
        0x3040..=0x30FF      // 假名
        | 0x3400..=0x4DBF    // 扩展 A
        | 0x4E00..=0x9FFF    // 基本区
        | 0xF900..=0xFAFF    // 兼容
        | 0xFF00..=0xFFEF    // 全角
        | 0x20000..=0x2FA1F  // 扩展 B+
    )
}

/// 扫描整个 crate 的 UI 源码。测试与 `build.rs` 不参与。
pub fn scan_dir(root: &std::path::Path) -> Vec<(std::path::PathBuf, Finding)> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            // 扫描器自身含引号处理代码，不参与自我扫描。
            if path.file_name().and_then(|name| name.to_str()) == Some("strings.rs") {
                continue;
            }
            let Ok(source) = std::fs::read_to_string(&path) else {
                continue;
            };
            for finding in scan(&source) {
                out.push((path.clone(), finding));
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{scan, scan_dir};

    #[test]
    fn flags_cjk_literals() {
        let findings = scan("let x = \"发送\";");
        assert_eq!(findings.len(), 1);
    }

    #[test]
    fn flags_english_sentences() {
        let findings = scan("let x = \"Send message\";");
        assert_eq!(findings.len(), 1);
    }

    #[test]
    fn flags_single_word_visible_labels() {
        assert_eq!(scan("Button::new(\"send\").label(\"Send\")").len(), 1);
        assert!(scan("Button::new(\"send\").label(state.text(\"composer-send\"))").is_empty());
    }

    #[test]
    fn allows_keys_layout_and_logs() {
        assert!(scan("let key = \"composer-send\";").is_empty());
        assert!(scan("div().gap_2().id(\"chat\")").is_empty());
        assert!(scan("tracing::debug!(\"event to render\");").is_empty());
        assert!(scan("// 注释里的中文").is_empty());
    }

    #[test]
    fn scanner_reports_line_numbers() {
        let findings = scan("fn a() {}\nfn b() { let x = \"New thread\"; }");
        assert_eq!(findings[0].line, 2);
    }

    /// 真实源码扫描：UI 层与进程入口不得出现硬编码文案。
    ///
    /// 扫描 `src/ui`（视图层）与 `src/main.rs`（标题、启动错误提示等
    /// 平台持有的字符串）。`--locale` 之类的命令行值不是用户可见文案。
    #[test]
    fn ui_sources_contain_no_hardcoded_copy() {
        let crate_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut findings = scan_dir(&crate_root.join("ui"));
        let main = crate_root.join("main.rs");
        if let Ok(source) = std::fs::read_to_string(&main) {
            for finding in scan(&source) {
                findings.push((main.clone(), finding));
            }
        }
        let report: Vec<String> = findings
            .iter()
            .map(|(path, finding)| format!("{}:{}: {:?}", path.display(), finding.line, finding.text))
            .collect();
        assert!(report.is_empty(), "hardcoded UI copy found:\n{}", report.join("\n"));
    }
}

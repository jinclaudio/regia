//! 校验 `docs/providers.md` 的能力矩阵与各适配器的实际能力声明一致。
//!
//! 文档里的矩阵是给人看的；代码里的 `Capabilities` 是行为依据。两者漂移时必须失败，否则
//! 文档会变成误导。测试做三件事：
//!
//! 1. 矩阵的列集合必须**恰好**等于 [`Capability::ALL`]（新增能力而忘记加列即失败）；
//! 2. 每一行的 ✓ / ✗ 必须与实际 Adapter 实例的 `capabilities()` 逐项相等；
//! 3. 负向对照：把任一行的能力翻转一位后，比对必须报错（证明测试不是恒真）。
//!
//! 另外校验文档顶部的版本表列出所有 Provider id，且 Codex 版本与代码里的
//! `Version::STEERING_MIN` 一致。

use regia_providers::claude::ClaudeAdapter;
use regia_providers::codex::{CodexAdapter, CodexConfig, Version};
use regia_providers::fake::FakeAdapter;
use regia_providers::{Capabilities, Capability, ProviderAdapter};
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

const CLAUDE_VERSION: &str = "2.1.335";

fn doc_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/providers.md")
}

fn read_doc() -> String {
    std::fs::read_to_string(doc_path()).expect("docs/providers.md must exist")
}

/// 返回 `heading` 之后到下一个二级标题之前的内容（不含标题行）。
fn section<'a>(text: &'a str, heading: &str) -> &'a str {
    let start = text
        .find(heading)
        .unwrap_or_else(|| panic!("docs/providers.md must contain `{heading}`"));
    let rest_start = start + heading.len();
    let end = text[rest_start..]
        .find("\n## ")
        .map(|offset| rest_start + offset)
        .unwrap_or(text.len());
    &text[rest_start..end]
}

/// 一行能力矩阵。
#[derive(Debug)]
struct MatrixRow {
    provider: String,
    constructor: String,
    declared: BTreeSet<String>,
}

/// 一行表格。非表格行返回 `None`；表头与分隔行由调用方按需跳过。
fn table_cells(line: &str) -> Option<Vec<String>> {
    let trimmed = line.trim();
    let body = trimmed.strip_prefix('|')?;
    let body = body.strip_suffix('|').unwrap_or(body);
    Some(body.split('|').map(|cell| cell.trim().to_owned()).collect())
}

fn is_separator(cells: &[String]) -> bool {
    cells
        .iter()
        .all(|cell| !cell.is_empty() && cell.chars().all(|c| c == '-'))
}

/// 解析能力矩阵：返回（表头中的能力列，行）。
fn parse_matrix(text: &str) -> (Vec<String>, Vec<MatrixRow>) {
    let section = section(text, "## 能力矩阵");
    let mut columns: Option<Vec<String>> = None;
    let mut rows = Vec::new();

    for (index, line) in section.lines().enumerate() {
        let Some(cells) = table_cells(line) else {
            continue;
        };
        if is_separator(&cells) {
            continue;
        }
        if cells[0] == "Provider" {
            assert!(columns.is_none(), "capability matrix has more than one header");
            assert_eq!(cells[1], "构造", "capability matrix column 2 must be `构造`");
            let last = cells.len().checked_sub(1).expect("header has columns");
            let caps = cells[2..last].to_vec();
            assert!(!caps.is_empty(), "capability matrix has no capability columns");
            columns = Some(caps);
            continue;
        }
        let columns = columns.as_deref().expect("capability matrix row before header");
        assert_eq!(
            cells.len(),
            columns.len() + 3,
            "capability matrix row {} has {} cells, expected {}: {}",
            index + 1,
            cells.len(),
            columns.len() + 3,
            line
        );
        let mut declared = BTreeSet::new();
        for (column, cell) in columns.iter().zip(&cells[2..]) {
            match cell.as_str() {
                "✓" => {
                    declared.insert(column.clone());
                }
                "✗" => {}
                other => panic!("capability matrix cell `{column}` must be ✓ or ✗, got `{other}`"),
            }
        }
        rows.push(MatrixRow {
            provider: cells[0].trim_matches('`').to_owned(),
            constructor: cells[1].trim_matches('`').to_owned(),
            declared,
        });
    }

    let columns = columns.expect("capability matrix must have a header row");
    assert!(!rows.is_empty(), "capability matrix must document at least one row");
    (columns, rows)
}

/// 按矩阵的（Provider, 构造）取实际能力声明。
fn actual_capabilities(provider: &str, constructor: &str) -> Option<Capabilities> {
    match (provider, constructor) {
        ("fake", "default") => Some(FakeAdapter::new().capabilities()),
        ("claude-code", "default") => Some(ClaudeAdapter::new().capabilities()),
        ("claude-code", "permission_channel=false") => {
            Some(ClaudeAdapter::new().with_permission_channel(false).capabilities())
        }
        ("codex", "version=0.169.0") => {
            let config = CodexConfig {
                version: Some(Version::new(0, 169, 0)),
                ..CodexConfig::default()
            };
            Some(CodexAdapter::with_config(config).capabilities())
        }
        ("codex", "version=unknown") => Some(CodexAdapter::new().capabilities()),
        _ => None,
    }
}

fn capability_set(capabilities: &Capabilities) -> BTreeSet<String> {
    capabilities.to_strings().into_iter().collect()
}

/// 比对一行。返回 `Err` 时包含逐项差异，便于定位是文档还是代码该改。
fn compare_row(row: &MatrixRow, actual: &Capabilities) -> Result<(), String> {
    let actual = capability_set(actual);
    if row.declared == actual {
        return Ok(());
    }
    let missing_in_doc: Vec<&String> = actual.difference(&row.declared).collect();
    let extra_in_doc: Vec<&String> = row.declared.difference(&actual).collect();
    Err(format!(
        "capability matrix row ({}, {}) disagrees with the adapter: documented but not declared {:?}; declared but not documented {:?}",
        row.provider, row.constructor, extra_in_doc, missing_in_doc
    ))
}

/// 文档必须覆盖的构造组合；新增构造时要同步矩阵。
const DOCUMENTED_CONSTRUCTORS: &[(&str, &str)] = &[
    ("fake", "default"),
    ("claude-code", "default"),
    ("claude-code", "permission_channel=false"),
    ("codex", "version=0.169.0"),
    ("codex", "version=unknown"),
];

#[test]
fn capability_matrix_columns_are_all_capabilities() {
    let text = read_doc();
    let (columns, _) = parse_matrix(&text);

    let expected: BTreeSet<&str> = Capability::ALL.iter().map(|capability| capability.as_str()).collect();
    let documented: BTreeSet<&str> = columns.iter().map(String::as_str).collect();
    assert_eq!(
        documented, expected,
        "capability matrix columns must match Capability::ALL exactly; update docs/providers.md when adding a capability"
    );
    assert_eq!(
        columns.len(),
        Capability::ALL.len(),
        "capability matrix has duplicate or missing capability columns: {columns:?}"
    );
}

#[test]
fn capability_matrix_matches_adapter_declarations() {
    let text = read_doc();
    let (_, rows) = parse_matrix(&text);

    let mut seen = BTreeSet::new();
    for row in &rows {
        let key = (row.provider.as_str(), row.constructor.as_str());
        assert!(seen.insert(key), "duplicate capability matrix row: {key:?}");
        let actual = actual_capabilities(&row.provider, &row.constructor).unwrap_or_else(|| {
            panic!(
                "capability matrix row ({}, {}) does not map to any known adapter; update the test if the matrix is intentional",
                row.provider, row.constructor
            )
        });
        if let Err(detail) = compare_row(row, &actual) {
            panic!("{detail}\nupdate docs/providers.md or the adapter's capabilities()");
        }
    }

    for expected in DOCUMENTED_CONSTRUCTORS {
        assert!(
            seen.contains(expected),
            "capability matrix is missing the documented constructor {expected:?}"
        );
    }
}

/// 负向对照：能力矩阵不能“怎么写都通过”。逐行翻转任意一位，比对必须报错。
#[test]
fn capability_matrix_mismatch_is_detected() {
    let text = read_doc();
    let (_, rows) = parse_matrix(&text);

    for row in &rows {
        let actual = actual_capabilities(&row.provider, &row.constructor)
            .unwrap_or_else(|| panic!("unknown adapter ({}, {})", row.provider, row.constructor));
        assert!(compare_row(row, &actual).is_ok(), "baseline row must match");

        // 每一列都单独翻转一次：把真实值取反后再比对，必须失败。
        for capability in Capability::ALL {
            let name = capability.as_str();
            let mut mutated = row.declared.clone();
            if actual.contains(capability) {
                mutated.remove(name);
            } else {
                mutated.insert(name.to_owned());
            }
            let mutated = MatrixRow {
                provider: row.provider.clone(),
                constructor: row.constructor.clone(),
                declared: mutated,
            };
            assert!(
                compare_row(&mutated, &actual).is_err(),
                "flipping `{name}` in row ({}, {}) must be detected",
                row.provider,
                row.constructor
            );
        }
    }
}

/// 文档顶部的版本表：Provider id 集合与适配器一致，版本与代码常量一致。
#[test]
fn version_table_matches_adapters() {
    let text = read_doc();
    let start = text
        .find("| Provider id |")
        .expect("docs/providers.md must contain the provider version table");
    let end = text[start..]
        .find("\n\n")
        .map(|offset| start + offset)
        .unwrap_or(text.len());

    let mut versions: BTreeMap<String, String> = BTreeMap::new();
    for line in text[start..end].lines() {
        let Some(cells) = table_cells(line) else {
            continue;
        };
        if is_separator(&cells) || cells[0] == "Provider id" {
            continue;
        }
        assert_eq!(cells.len(), 4, "provider version table rows need 4 cells: {line}");
        let id = cells[0].trim_matches('`').to_owned();
        let version = cells[3].clone();
        assert!(
            versions.insert(id.clone(), version).is_none(),
            "duplicate row for `{id}`"
        );
    }

    let ids: BTreeSet<String> = [
        FakeAdapter::new().id().to_owned(),
        ClaudeAdapter::new().id().to_owned(),
        CodexAdapter::new().id().to_owned(),
    ]
    .into_iter()
    .collect();
    let documented: BTreeSet<String> = versions.keys().cloned().collect();
    assert_eq!(documented, ids, "version table must list every adapter id exactly once");

    assert!(
        versions["claude-code"].contains(CLAUDE_VERSION),
        "claude-code must be documented at {CLAUDE_VERSION}, got {:?}",
        versions["claude-code"]
    );
    assert_eq!(
        versions["codex"],
        Version::STEERING_MIN.to_string(),
        "documented codex version must equal the pinned steering baseline"
    );
}

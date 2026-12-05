//! schema 快照与离线类型测试。
//!
//! 快照是 `codex app-server generate-json-schema --out <dir>`（codex-cli 0.169.0）的
//! 原样输出，放在 `crates/regia-providers/schemas/codex-0.169.0/`。
//!
//! 三类检查：
//!
//! 1. **快照形状**：我们建模的每个方法/定义都必须存在于快照里；
//! 2. **逐消息离线校验（总是运行）**：我们解析或发出的**每一条**消息（入站通知、入站审批
//!    请求、出站请求、出站审批响应）都必须至少有一个样本；样本要么来自真实录制
//!    （`tests/fixtures/codex/*.jsonl`），要么由生产代码路径编码/解析一次产生。样本必须
//!    满足快照的必填键，且能被我们的封闭类型解析。按消息逐项计数，样本总数不能代替覆盖；
//! 3. **在线（`REGIA_LIVE=1` 且本机有 codex）**：重新生成 schema 并与快照逐文件比对，
//!    差异时失败并打印 diff 摘要。见 `tests/codex_schema_snapshot.rs`。

#[cfg(test)]
mod tests {
    use crate::codex::mapping::{MappedFrame, map_frame};
    use crate::codex::native::classify;
    use crate::codex::types::{
        AskForApproval, ClientInfo, CommandApprovalDecision, CommandExecutionApprovalParams,
        CommandExecutionApprovalResponse, ErrorNotification, FileChangeApprovalDecision, FileChangeApprovalParams,
        FileChangeApprovalResponse, InitializeCapabilities, InitializeParams, ItemCompletedNotification,
        ItemStartedNotification, OutputDeltaOnly, PermissionsApprovalParams, PermissionsApprovalResponse, SandboxMode,
        ServerRequestResolvedNotification, ThreadResumeParams, ThreadStartParams, ThreadStartedNotification,
        TokenUsageNotification, TurnInterruptParams, TurnNotification, TurnStartParams, TurnSteerParams, UserInput,
    };
    use regia_protocol::event::{EventPayload, PermissionDecision};
    use serde_json::Value;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    /// 仓库内的 schema 快照目录。
    pub(crate) fn snapshot_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("schemas/codex-0.169.0")
    }

    fn snapshot(name: &str) -> Value {
        let path = snapshot_dir().join(name);
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|err| panic!("cannot read schema snapshot {}: {err}", path.display()));
        serde_json::from_str(&text)
            .unwrap_or_else(|err| panic!("schema snapshot {} is not valid JSON: {err}", path.display()))
    }

    /// 在 schema 里按 `definitions.<name>` 取定义。
    fn definition<'a>(schema: &'a Value, name: &str) -> Option<&'a Value> {
        schema.get("definitions").and_then(|d| d.get(name))
    }

    /// 在 `oneOf` 变体里按 `properties.method.enum[0]` 找到方法。
    fn method_variant<'a>(schema: &'a Value, method: &str) -> Option<&'a Value> {
        schema.get("oneOf").and_then(Value::as_array).and_then(|list| {
            list.iter().find(|variant| {
                variant
                    .get("properties")
                    .and_then(|p| p.get("method"))
                    .and_then(|m| m.get("enum"))
                    .and_then(|e| e.get(0))
                    .and_then(Value::as_str)
                    == Some(method)
            })
        })
    }

    #[test]
    fn client_request_schema_contains_all_used_methods() {
        let schema = snapshot("ClientRequest.json");
        for method in [
            "initialize",
            "thread/start",
            "thread/resume",
            "turn/start",
            "turn/steer",
            "turn/interrupt",
        ] {
            assert!(
                method_variant(&schema, method).is_some(),
                "ClientRequest schema is missing method `{method}`"
            );
        }
    }

    #[test]
    fn server_request_schema_contains_all_approvals() {
        let schema = snapshot("ServerRequest.json");
        for method in [
            "item/commandExecution/requestApproval",
            "item/fileChange/requestApproval",
            "item/permissions/requestApproval",
        ] {
            assert!(
                method_variant(&schema, method).is_some(),
                "ServerRequest schema is missing method `{method}`"
            );
        }
    }

    #[test]
    fn server_notification_schema_contains_all_mapped_events() {
        let schema = snapshot("ServerNotification.json");
        for method in [
            "turn/started",
            "turn/completed",
            "item/started",
            "item/completed",
            "item/agentMessage/delta",
            "item/reasoning/textDelta",
            "item/reasoning/summaryTextDelta",
            "thread/tokenUsage/updated",
            "error",
        ] {
            assert!(
                method_variant(&schema, method).is_some(),
                "ServerNotification schema is missing method `{method}`"
            );
        }
    }

    /// 命名类型必须存在于快照里（防止重命名后被悄悄忽略）。
    #[test]
    fn named_definitions_exist() {
        let client = snapshot("ClientRequest.json");
        for name in [
            "InitializeParams",
            "ClientInfo",
            "InitializeCapabilities",
            "ThreadStartParams",
            "ThreadResumeParams",
            "TurnStartParams",
            "TurnSteerParams",
            "TurnInterruptParams",
            "UserInput",
            "AskForApproval",
            "SandboxMode",
        ] {
            assert!(definition(&client, name).is_some(), "ClientRequest is missing `{name}`");
        }

        let server = snapshot("ServerRequest.json");
        for name in [
            "CommandExecutionRequestApprovalParams",
            "FileChangeRequestApprovalParams",
            "PermissionsRequestApprovalParams",
        ] {
            assert!(definition(&server, name).is_some(), "ServerRequest is missing `{name}`");
        }

        let notifications = snapshot("ServerNotification.json");
        for name in [
            "ThreadItem",
            "Turn",
            "TurnError",
            "ThreadTokenUsage",
            "TurnStatus",
            "PatchApplyStatus",
            "PatchChangeKind",
            "CommandExecutionStatus",
            "McpToolCallStatus",
        ] {
            assert!(
                definition(&notifications, name).is_some(),
                "ServerNotification is missing `{name}`"
            );
        }

        // 每个建模的 `ThreadItem` 分支都在快照里（`type` 是分支标签）。
        let items = definition(&notifications, "ThreadItem")
            .and_then(|d| d.get("oneOf"))
            .and_then(Value::as_array)
            .expect("ThreadItem has oneOf variants");
        let kinds: Vec<&str> = items
            .iter()
            .filter_map(|variant| {
                variant
                    .get("properties")
                    .and_then(|p| p.get("type"))
                    .and_then(|t| t.get("enum"))
                    .and_then(|e| e.get(0))
                    .and_then(Value::as_str)
            })
            .collect();
        for kind in [
            "userMessage",
            "agentMessage",
            "commandExecution",
            "fileChange",
            "mcpToolCall",
            "webSearch",
        ] {
            assert!(kinds.contains(&kind), "ThreadItem is missing the `{kind}` variant");
        }

        assert!(
            definition(
                &snapshot("CommandExecutionRequestApprovalResponse.json"),
                "CommandExecutionApprovalDecision"
            )
            .is_some()
        );
        assert!(
            definition(
                &snapshot("FileChangeRequestApprovalResponse.json"),
                "FileChangeApprovalDecision"
            )
            .is_some()
        );
        assert!(
            definition(
                &snapshot("PermissionsRequestApprovalResponse.json"),
                "PermissionGrantScope"
            )
            .is_some()
        );
    }

    /// 必填参数都能被我们的序列化结果满足（只检查 key 存在，不校验取值）。
    ///
    /// 先在 `definitions.<name>` 里找（`ClientRequest.json` / `ServerNotification.json` 这类
    /// 聚合快照），找不到时退到**根级** `required`：独立的 `*Response.json` 本身就是那个
    /// 类型的 schema（`CommandExecutionRequestApprovalResponse.json` 的 `required` 在根上）。
    /// 旧实现只看 `definitions`，于是这些响应文件的必填键实际上从未被检查。
    fn required_keys(schema: &Value, name: &str) -> Vec<String> {
        let from_required = |value: &Value| -> Option<Vec<String>> {
            value
                .get("required")
                .and_then(Value::as_array)
                .map(|list| list.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        };
        if let Some(keys) = definition(schema, name).and_then(from_required) {
            return keys;
        }
        from_required(schema).unwrap_or_default()
    }

    fn assert_has_keys(value: &Value, keys: &[String], what: &str) {
        let object = value.as_object().unwrap_or_else(|| panic!("{what} is not an object"));
        for key in keys {
            assert!(
                object.contains_key(key),
                "{what} is missing required key `{key}`: {value}"
            );
        }
    }

    /// 枚举取值必须与 schema 的字符串分支一致。
    fn enum_strings(schema: &Value, name: &str) -> Vec<String> {
        definition(schema, name)
            .and_then(|d| d.get("oneOf"))
            .and_then(Value::as_array)
            .map(|list| {
                list.iter()
                    .filter_map(|v| v.get("enum").and_then(|e| e.get(0)).and_then(Value::as_str))
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn serialized_requests_satisfy_schema_required_keys() {
        let client = snapshot("ClientRequest.json");

        let init = serde_json::to_value(InitializeParams {
            client_info: ClientInfo {
                name: "regia".to_owned(),
                version: "0.0.1".to_owned(),
                title: None,
            },
            capabilities: Some(InitializeCapabilities {
                experimental_api: false,
                opt_out_notification_methods: None,
            }),
        })
        .unwrap();
        assert_has_keys(&init, &required_keys(&client, "InitializeParams"), "InitializeParams");
        assert_has_keys(
            init.get("clientInfo").unwrap(),
            &required_keys(&client, "ClientInfo"),
            "ClientInfo",
        );

        let start = serde_json::to_value(ThreadStartParams {
            cwd: "/tmp".to_owned(),
            ephemeral: None,
            approval_policy: Some(AskForApproval::OnRequest),
            approvals_reviewer: None,
            sandbox: Some(SandboxMode::WorkspaceWrite),
            model: None,
            base_instructions: None,
            developer_instructions: None,
        })
        .unwrap();
        assert_has_keys(
            &start,
            &required_keys(&client, "ThreadStartParams"),
            "ThreadStartParams",
        );
        // 枚举线格式与 schema 一致。
        assert_eq!(start["approvalPolicy"], "on-request");
        assert_eq!(start["sandbox"], "workspace-write");

        // 默认配置不发送审批策略与沙箱：沿用用户配置（见 design.md D6）。
        let defaults = serde_json::to_value(ThreadStartParams {
            cwd: "/tmp".to_owned(),
            ephemeral: None,
            approval_policy: None,
            approvals_reviewer: None,
            sandbox: None,
            model: None,
            base_instructions: None,
            developer_instructions: None,
        })
        .unwrap();
        assert!(defaults.get("approvalPolicy").is_none(), "{defaults}");
        assert!(defaults.get("sandbox").is_none(), "{defaults}");
        assert_has_keys(
            &defaults,
            &required_keys(&client, "ThreadStartParams"),
            "ThreadStartParams (defaults)",
        );

        let resume = serde_json::to_value(ThreadResumeParams {
            thread_id: "t".to_owned(),
            exclude_turns: true,
            cwd: None,
            approval_policy: None,
            approvals_reviewer: None,
            sandbox: None,
            model: None,
        })
        .unwrap();
        assert_has_keys(
            &resume,
            &required_keys(&client, "ThreadResumeParams"),
            "ThreadResumeParams",
        );

        let turn = serde_json::to_value(TurnStartParams {
            approval_policy: None,
            approvals_reviewer: None,
            sandbox_policy: None,
            model: None,
            effort: None,
            thread_id: "t".to_owned(),
            input: vec![UserInput::Text { text: "hi".to_owned() }],
            cwd: None,
            client_user_message_id: None,
        })
        .unwrap();
        assert_has_keys(&turn, &required_keys(&client, "TurnStartParams"), "TurnStartParams");
        assert_eq!(turn["input"][0]["type"], "text");

        let steer = serde_json::to_value(TurnSteerParams {
            thread_id: "t".to_owned(),
            expected_turn_id: "turn".to_owned(),
            input: vec![UserInput::Text { text: "hi".to_owned() }],
        })
        .unwrap();
        assert_has_keys(&steer, &required_keys(&client, "TurnSteerParams"), "TurnSteerParams");

        let interrupt = serde_json::to_value(TurnInterruptParams {
            thread_id: "t".to_owned(),
            turn_id: "turn".to_owned(),
        })
        .unwrap();
        assert_has_keys(
            &interrupt,
            &required_keys(&client, "TurnInterruptParams"),
            "TurnInterruptParams",
        );

        // 审批响应：`decision` 取值必须在 schema 枚举里。
        let command_schema = snapshot("CommandExecutionRequestApprovalResponse.json");
        let allowed = enum_strings(&command_schema, "CommandExecutionApprovalDecision");
        for decision in [
            CommandApprovalDecision::Accept,
            CommandApprovalDecision::AcceptForSession,
            CommandApprovalDecision::Decline,
            CommandApprovalDecision::Cancel,
        ] {
            let encoded = serde_json::to_value(CommandExecutionApprovalResponse { decision }).unwrap();
            assert_has_keys(
                &encoded,
                &required_keys(&command_schema, "CommandExecutionRequestApprovalResponse"),
                "CommandExecutionRequestApprovalResponse",
            );
            let value = encoded["decision"].as_str().expect("decision is a string");
            assert!(
                allowed.iter().any(|v| v == value),
                "decision `{value}` is not part of the schema enum: {allowed:?}"
            );
        }

        let change_schema = snapshot("FileChangeRequestApprovalResponse.json");
        let allowed = enum_strings(&change_schema, "FileChangeApprovalDecision");
        for decision in [
            FileChangeApprovalDecision::Accept,
            FileChangeApprovalDecision::AcceptForSession,
            FileChangeApprovalDecision::Decline,
            FileChangeApprovalDecision::Cancel,
        ] {
            let encoded = serde_json::to_value(FileChangeApprovalResponse { decision }).unwrap();
            assert_has_keys(
                &encoded,
                &required_keys(&change_schema, "FileChangeRequestApprovalResponse"),
                "FileChangeRequestApprovalResponse",
            );
            let value = encoded["decision"].as_str().expect("decision is a string");
            assert!(
                allowed.iter().any(|v| v == value),
                "decision `{value}` is not part of the schema enum: {allowed:?}"
            );
        }

        let permissions_schema = snapshot("PermissionsRequestApprovalResponse.json");
        let encoded = serde_json::to_value(PermissionsApprovalResponse {
            permissions: serde_json::json!({}),
            scope: crate::codex::types::PermissionGrantScope::Turn,
        })
        .unwrap();
        assert_has_keys(
            &encoded,
            &required_keys(&permissions_schema, "PermissionsRequestApprovalResponse"),
            "PermissionsRequestApprovalResponse",
        );
    }

    // ---------------------------------------------------------------------
    // 逐消息离线校验：每条收/发消息都必须有样本，且样本满足 schema、能被我们的类型解析。
    //
    // 任务 5.3 不做代码生成（编排者决定 11）：类型保持手写，用已提交的 schema 快照
    // 约束字段，因此「schema 增删必填字段」在离线就能发现，live 比对只用于发现
    // 快照本身过期。
    // ---------------------------------------------------------------------

    fn fixture_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/codex")
    }

    /// 录制中服务端发来的全部帧（`dir == "in"`）。
    fn recorded_server_frames() -> Vec<Value> {
        let mut frames = Vec::new();
        for name in ["session.jsonl", "file_change.jsonl", "resume.jsonl", "error.jsonl"] {
            let path = fixture_dir().join(name);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("cannot read fixture {}: {err}", path.display()));
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                let value: Value = serde_json::from_str(line).expect("fixture line is JSON");
                if value.get("dir").and_then(Value::as_str) != Some("in") {
                    continue;
                }
                frames.push(value.get("frame").cloned().expect("fixture line has frame"));
            }
        }
        frames
    }

    /// 变体里 `params` 指向的定义名（`#/definitions/<name>`）。
    fn params_definition(variant: &Value) -> Option<String> {
        variant
            .get("properties")
            .and_then(|p| p.get("params"))
            .and_then(|p| p.get("$ref"))
            .and_then(Value::as_str)
            .and_then(|r| r.rsplit('/').next())
            .map(str::to_owned)
    }

    fn assert_required(params: &Value, keys: &[String], what: &str) {
        let object = params
            .as_object()
            .unwrap_or_else(|| panic!("{what}: params is not an object: {params}"));
        for key in keys {
            assert!(
                object.contains_key(key),
                "{what}: recorded params are missing schema-required key `{key}`: {params}"
            );
        }
    }

    /// 录制里出现的每个服务端方法都必须在 schema 里存在。
    ///
    /// 这条防止「服务端新增了方法而我们靠字符串猜测」：出现未知方法时先更新快照，
    /// 再决定映射或保留为原生事件。
    #[test]
    fn recorded_methods_exist_in_the_schema_snapshot() {
        let notifications = snapshot("ServerNotification.json");
        let requests = snapshot("ServerRequest.json");
        let mut known: Vec<&str> = Vec::new();
        for schema in [&notifications, &requests] {
            for variant in schema.get("oneOf").and_then(Value::as_array).into_iter().flatten() {
                if let Some(method) = variant
                    .get("properties")
                    .and_then(|p| p.get("method"))
                    .and_then(|m| m.get("enum"))
                    .and_then(|e| e.get(0))
                    .and_then(Value::as_str)
                {
                    known.push(method);
                }
            }
        }
        for frame in recorded_server_frames() {
            let Some(method) = frame.get("method").and_then(Value::as_str) else {
                continue;
            };
            assert!(
                known.contains(&method),
                "recorded method `{method}` is not in the schema snapshot"
            );
        }
    }

    /// 一个待校验样本：消息名、参数、来源说明。
    struct Sample {
        message: &'static str,
        params: Value,
        source: String,
    }

    /// 收/发两个方向的消息清单。
    ///
    /// 每一条都必须有样本；新增建模的消息时先在这里登记，否则测试会以「缺少样本」失败。
    const INBOUND: &[&str] = &[
        "turn/started",
        "turn/completed",
        "item/started",
        "item/completed",
        "item/agentMessage/delta",
        "item/reasoning/textDelta",
        "item/reasoning/summaryTextDelta",
        "item/commandExecution/outputDelta",
        "item/fileChange/outputDelta",
        "thread/tokenUsage/updated",
        "thread/started",
        "serverRequest/resolved",
        "error",
        "item/commandExecution/requestApproval",
        "item/fileChange/requestApproval",
        "item/permissions/requestApproval",
    ];

    /// 响应类消息（我们发出请求后服务端回的 `result`）。
    ///
    /// 与通知不同，它们不是 `method` 分发的帧，因此必须单独登记：否则「服务端删了一个
    /// 必填字段」只会表现为某个解析函数的 `Err`，离线门禁看不到。
    const RESPONSES: &[&str] = &[
        "InitializeResponse",
        "ThreadStartResponse",
        "ThreadResumeResponse",
        "TurnStartResponse",
        "TurnSteerResponse",
        "TurnInterruptResponse",
    ];

    const OUTBOUND: &[&str] = &[
        "initialize",
        "thread/start",
        "thread/resume",
        "turn/start",
        "turn/steer",
        "turn/interrupt",
        "CommandExecutionRequestApprovalResponse",
        "FileChangeRequestApprovalResponse",
        "PermissionsRequestApprovalResponse",
    ];

    /// 从录制里收集入站样本（同一条消息只留第一份）。
    fn recorded_samples() -> BTreeMap<&'static str, Sample> {
        let mut samples = BTreeMap::new();
        for frame in recorded_server_frames() {
            let Some(method) = frame.get("method").and_then(Value::as_str) else {
                continue;
            };
            let Some(&name) = INBOUND.iter().find(|name| **name == method) else {
                // 不建模的方法（hook、MCP 状态等）保留为原生事件，不在这里约束。
                continue;
            };
            let params = frame.get("params").cloned().unwrap_or(Value::Null);
            samples.entry(name).or_insert_with(|| Sample {
                message: name,
                params,
                source: "recorded fixture".to_owned(),
            });
        }
        samples
    }

    /// 只能按 schema 合成、录制里拿不到的入站样本。
    ///
    /// 这些消息的**形状**由快照决定，但录制不可得：
    ///
    /// - `item/reasoning/*Delta`：本机账号不返回推理增量（`model_reasoning_summary` 打开后
    ///   仍只发正文增量），但服务端确实有这两种通知，`mapping` 也必须处理；
    /// - `item/permissions/requestApproval`：只有触发网络/额外文件权限时才发，离线录制里
    ///   不会出现。
    ///
    /// 合成样本仍然受两条约束：必须满足快照的必填键，且必须被生产解析路径映射（见
    /// [`synthesized_inbound_samples_map_without_degrading`]）。因此它们不会掩盖
    /// 「模型改了」的问题：字段名写错会在必填键校验处失败，形状写错会在映射处降级。
    fn synthesized_samples() -> BTreeMap<&'static str, Sample> {
        let mut samples = BTreeMap::new();
        let mut add = |message: &'static str, params: Value| {
            samples.insert(
                message,
                Sample {
                    message,
                    params,
                    source: "synthesized from the schema snapshot".to_owned(),
                },
            );
        };
        add(
            "item/reasoning/textDelta",
            serde_json::json!({
                "threadId": "t", "turnId": "turn-1", "itemId": "rsn-1",
                "contentIndex": 0, "delta": "thinking"
            }),
        );
        add(
            "item/reasoning/summaryTextDelta",
            serde_json::json!({
                "threadId": "t", "turnId": "turn-1", "itemId": "rsn-1",
                "summaryIndex": 0, "delta": "summary"
            }),
        );
        add(
            "item/permissions/requestApproval",
            serde_json::json!({
                "threadId": "t", "turnId": "turn-1", "itemId": "perm-1",
                "startedAtMs": 1, "cwd": "/tmp",
                "permissions": {"network": {"enabled": true}}
            }),
        );
        // 逐块输出增量：录制里可遇不可求（取决于命令是否分块），形状由快照决定。
        add(
            "item/commandExecution/outputDelta",
            serde_json::json!({
                "threadId": "t", "turnId": "turn-1", "itemId": "exec-1", "delta": "chunk\n"
            }),
        );
        add(
            "item/fileChange/outputDelta",
            serde_json::json!({
                "threadId": "t", "turnId": "turn-1", "itemId": "patch-1", "delta": "diff\n"
            }),
        );
        // 服务端撤回未决请求：只在中断一个正等审批的回合时出现，无法稳定录制。
        add(
            "serverRequest/resolved",
            serde_json::json!({"threadId": "t", "requestId": 100}),
        );
        samples
    }

    /// 生产代码路径编码出站请求/审批响应：样本直接来自 Adapter 自己的构造，不是手写 JSON。
    fn outbound_samples() -> BTreeMap<&'static str, Sample> {
        let mut samples = BTreeMap::new();
        let mut add = |message: &'static str, params: Value| {
            samples.insert(
                message,
                Sample {
                    message,
                    params,
                    source: "encoded by the adapter".to_owned(),
                },
            );
        };
        add(
            "initialize",
            serde_json::to_value(InitializeParams {
                client_info: ClientInfo {
                    name: "regia".to_owned(),
                    version: "0.0.1".to_owned(),
                    title: None,
                },
                capabilities: Some(InitializeCapabilities {
                    experimental_api: false,
                    opt_out_notification_methods: Some(vec!["warning".to_owned()]),
                }),
            })
            .unwrap(),
        );
        add(
            "thread/start",
            serde_json::to_value(ThreadStartParams {
                cwd: "/tmp".to_owned(),
                ephemeral: None,
                approval_policy: None,
                approvals_reviewer: None,
                sandbox: None,
                model: None,
                base_instructions: None,
                developer_instructions: None,
            })
            .unwrap(),
        );
        add(
            "thread/resume",
            serde_json::to_value(ThreadResumeParams {
                thread_id: "t".to_owned(),
                exclude_turns: true,
                cwd: Some("/tmp".to_owned()),
                approval_policy: None,
                approvals_reviewer: None,
                sandbox: None,
                model: None,
            })
            .unwrap(),
        );
        add(
            "turn/start",
            serde_json::to_value(TurnStartParams {
                approval_policy: None,
                approvals_reviewer: None,
                sandbox_policy: None,
                model: None,
                effort: None,
                thread_id: "t".to_owned(),
                input: vec![UserInput::Text { text: "hi".to_owned() }],
                cwd: None,
                client_user_message_id: Some("turn".to_owned()),
            })
            .unwrap(),
        );
        add(
            "turn/steer",
            serde_json::to_value(TurnSteerParams {
                thread_id: "t".to_owned(),
                expected_turn_id: "turn".to_owned(),
                input: vec![UserInput::Text {
                    text: "more".to_owned(),
                }],
            })
            .unwrap(),
        );
        add(
            "turn/interrupt",
            serde_json::to_value(TurnInterruptParams {
                thread_id: "t".to_owned(),
                turn_id: "turn".to_owned(),
            })
            .unwrap(),
        );
        // 审批响应必须走**真实发送路径**：先用生产映射拿到 `Approval`（它带有服务端实际
        // 提供的决策白名单），再调它自己的编码函数。直接序列化枚举只能证明「类型能编码」，
        // 不能证明驱动实际发出的字节是这样的（例如 `Deny` 会按白名单降级）。
        for (method, decisions) in [
            (
                "item/commandExecution/requestApproval",
                [
                    (PermissionDecision::Allow, "accept"),
                    (PermissionDecision::AllowForSession, "acceptForSession"),
                    // 拒绝优先「拒绝并中断」：白名单同时提供 cancel 与 decline 时发 cancel。
                    (PermissionDecision::Deny, "cancel"),
                ],
            ),
            (
                "item/fileChange/requestApproval",
                [
                    (PermissionDecision::Allow, "accept"),
                    (PermissionDecision::AllowForSession, "acceptForSession"),
                    (PermissionDecision::Deny, "cancel"),
                ],
            ),
        ] {
            let params = match method {
                "item/commandExecution/requestApproval" => serde_json::json!({
                    "threadId": "t", "turnId": "turn-1", "itemId": "exec-1", "startedAtMs": 1,
                    "command": "ls",
                    "availableDecisions": ["accept", "acceptForSession", "decline", "cancel"],
                }),
                _ => serde_json::json!({
                    "threadId": "t", "turnId": "turn-1", "itemId": "patch-1", "startedAtMs": 1,
                }),
            };
            let raw = serde_json::json!({
                "jsonrpc": "2.0", "id": 0, "method": method, "params": params
            });
            let MappedFrame::Approval(approval) = map_frame(classify(raw)) else {
                panic!("`{method}` must map to an approval")
            };
            for (decision, expected) in decisions {
                let encoded = approval
                    .response(decision)
                    .unwrap_or_else(|err| panic!("`{method}` rejected {decision:?}: {err}"));
                assert_eq!(
                    encoded["decision"],
                    serde_json::json!(expected),
                    "`{method}` encoded {decision:?} unexpectedly"
                );
                let message = match method {
                    "item/commandExecution/requestApproval" => "CommandExecutionRequestApprovalResponse",
                    _ => "FileChangeRequestApprovalResponse",
                };
                add(message, encoded);
            }
        }
        // 权限提升没有「拒绝」响应体：`Deny` 回空 profile + 仅限本回合。
        {
            let params = serde_json::json!({
                "threadId": "t", "turnId": "turn-1", "itemId": "perm-1", "startedAtMs": 1,
                "cwd": "/tmp", "permissions": {"network": {"enabled": true}}
            });
            let raw = serde_json::json!({
                "jsonrpc": "2.0", "id": 0, "method": "item/permissions/requestApproval",
                "params": params
            });
            let MappedFrame::Approval(approval) = map_frame(classify(raw)) else {
                panic!("permissions approval must map to an approval")
            };
            add(
                "PermissionsRequestApprovalResponse",
                approval
                    .response(PermissionDecision::AllowForSession)
                    .expect("permissions approval accepts AllowForSession"),
            );
        }
        samples.extend(response_samples());
        samples
    }

    /// 响应样本：来自**真实录制**的 `result`（`initialize` / `thread/*` / `turn/*`）。
    ///
    /// 响应不是 `method` 分发的帧，不能靠 `recorded_samples()` 自动收集，因此单独遍历
    /// 录制里的响应帧。缺失就说明「录制里没有这种响应」，测试会以「缺少样本」失败。
    fn response_samples() -> BTreeMap<&'static str, Sample> {
        // 录制里的响应没有 `method`，只能按请求 `id` 配对（`out` 是我们发的请求，
        // `in` 是服务端响应；审批响应虽然也是 `out`+`result`，但只按 `in` 收样本就能排除）。
        let mut samples = BTreeMap::new();
        for name in ["session.jsonl", "file_change.jsonl", "resume.jsonl", "error.jsonl"] {
            let path = fixture_dir().join(name);
            let text = std::fs::read_to_string(&path)
                .unwrap_or_else(|err| panic!("cannot read fixture {}: {err}", path.display()));
            let mut requests: Vec<(Value, String)> = Vec::new();
            for line in text.lines().filter(|line| !line.trim().is_empty()) {
                let value: Value = serde_json::from_str(line).expect("fixture line is JSON");
                let direction = value.get("dir").and_then(Value::as_str);
                let frame = value.get("frame").expect("fixture line has frame");
                match direction {
                    // 请求：记下 id -> method。两侧都记，因为响应只从 `in` 来。
                    Some(_) if frame.get("method").is_some() && frame.get("params").is_some() => {
                        if let (Some(id), Some(method)) =
                            (frame.get("id").cloned(), frame.get("method").and_then(Value::as_str))
                        {
                            requests.push((id, method.to_owned()));
                        }
                    }
                    Some("in") => {
                        let (Some(id), Some(result)) = (frame.get("id"), frame.get("result")) else {
                            continue;
                        };
                        // 请求 id 会在一个录制里重复（`initialize` 共享进程、`thread/resume` 沿用
                        // id 2），因此按「最早未消费的同 id 请求」FIFO 配对。
                        let Some(index) = requests.iter().position(|(req_id, _)| req_id == id) else {
                            continue;
                        };
                        let (_, method) = requests.remove(index);
                        let message = match method.as_str() {
                            "initialize" => "InitializeResponse",
                            "thread/start" => "ThreadStartResponse",
                            "thread/resume" => "ThreadResumeResponse",
                            "turn/start" => "TurnStartResponse",
                            "turn/steer" => "TurnSteerResponse",
                            "turn/interrupt" => "TurnInterruptResponse",
                            // 服务端请求（审批）的响应在我们这边，不会出现；其余忽略。
                            _ => continue,
                        };
                        samples.entry(message).or_insert_with(|| Sample {
                            message,
                            params: result.clone(),
                            source: format!("recorded fixture {name}"),
                        });
                    }
                    _ => {}
                }
            }
        }
        // `turn/steer` / `turn/interrupt` 的响应在录制里没有（录制脚本不发 steer），
        // 按 schema 合成一份，保证两个解析器都有样本。
        samples.entry("TurnSteerResponse").or_insert_with(|| Sample {
            message: "TurnSteerResponse",
            params: serde_json::json!({"turnId": "turn-1"}),
            source: "synthesized from the schema snapshot".to_owned(),
        });
        samples.entry("TurnInterruptResponse").or_insert_with(|| Sample {
            message: "TurnInterruptResponse",
            params: serde_json::json!({}),
            source: "synthesized from the schema snapshot".to_owned(),
        });
        samples
    }

    /// 响应样本的 schema 文件（快照里的相对路径）。
    fn response_snapshot(message: &str) -> &'static str {
        match message {
            // 握手响应只在聚合快照里有定义（没有独立的 `InitializeResponse.json`）。
            "InitializeResponse" => "codex_app_server_protocol.schemas.json",
            "ThreadStartResponse" => "v2/ThreadStartResponse.json",
            "ThreadResumeResponse" => "v2/ThreadResumeResponse.json",
            "TurnStartResponse" => "v2/TurnStartResponse.json",
            "TurnSteerResponse" => "v2/TurnSteerResponse.json",
            "TurnInterruptResponse" => "v2/TurnInterruptResponse.json",
            other => panic!("`{other}` has no response schema mapping"),
        }
    }

    /// 快照里真正**没有任何字段**的响应（`{"type": "object"}`）。
    ///
    /// 这些消息的必填键集合本来就为空，不能当成「门禁失效」。列成白名单，并在测试里
    /// 校验「它确实无字段」：要是上游给它加了字段，白名单会失效而失败。
    const EMPTY_RESPONSES: &[&str] = &["TurnInterruptResponse"];

    /// 入站样本的 schema 定义名。
    fn inbound_definition(method: &str) -> Option<(&'static str, Option<String>)> {
        match method {
            "item/commandExecution/requestApproval" => Some((
                "ServerRequest.json",
                Some("CommandExecutionRequestApprovalParams".to_owned()),
            )),
            "item/fileChange/requestApproval" => {
                Some(("ServerRequest.json", Some("FileChangeRequestApprovalParams".to_owned())))
            }
            "item/permissions/requestApproval" => Some((
                "ServerRequest.json",
                Some("PermissionsRequestApprovalParams".to_owned()),
            )),
            _ => {
                let notifications = snapshot("ServerNotification.json");
                let variant = method_variant(&notifications, method)?;
                Some(("ServerNotification.json", params_definition(variant)))
            }
        }
    }

    /// 按设计**不**映射为统一事件、但必须原样保留为 `NativeEvent` 的帧。
    ///
    /// 这一组是「[`MappedFrame::Ignore`] 审计」的结论（见 design.md D6）：帧里有统一事件
    /// 没有承载的信息（逐块命令输出、进程退出前只到过本地的正文、线程元数据），丢弃它
    /// 就是数据丢失。
    const PRESERVED_AS_NATIVE: &[&str] = &[
        "item/commandExecution/outputDelta",
        "item/fileChange/outputDelta",
        "thread/started",
    ];

    /// 按设计**不**映射为统一事件、但必须原样保留为 `NativeEvent` 的条目类型。
    ///
    /// `item/started` / `item/completed` 是同一个方法名下的多种条目，不能整体归类：
    /// 工具类条目必须映射，正文类条目保留原帧（进程若在增量之前死掉，这条是唯一正文）。
    const PRESERVED_ITEM_TYPES: &[&str] = &["userMessage", "hookPrompt", "agentMessage", "reasoning", "plan"];

    /// 条目类通知的原生类型（`item/started` / `item/completed`），需要按条目类型细分。
    fn item_kind(method: &str, params: &Value) -> Option<String> {
        matches!(method, "item/started" | "item/completed")
            .then(|| params.get("item").and_then(|item| item.get("type")))
            .flatten()
            .and_then(Value::as_str)
            .map(str::to_owned)
    }

    /// 用生产解析路径验证一条入站样本：必须被映射（不是降级的 `NativeEvent`），
    /// 或按设计保留为原生帧 / 明确忽略。
    ///
    /// 审批请求是服务端发起的 **请求**（带 `id`），其余是通知；少了 `id` 会被分类成
    /// 通知并降级，所以这里按方向补齐信封。
    fn assert_maps(method: &str, params: &Value) {
        let raw = if method.ends_with("requestApproval") {
            serde_json::json!({"jsonrpc": "2.0", "id": 0, "method": method, "params": params})
        } else {
            serde_json::json!({"jsonrpc": "2.0", "method": method, "params": params})
        };
        let mapped = map_frame(classify(raw));
        match mapped {
            MappedFrame::Events(events) => {
                let degraded = events
                    .iter()
                    .any(|event| matches!(event.payload, EventPayload::NativeEvent { .. }));
                let preserve = PRESERVED_AS_NATIVE.contains(&method)
                    || item_kind(method, params).is_some_and(|kind| PRESERVED_ITEM_TYPES.contains(&kind.as_str()));
                if preserve {
                    // 按设计保留为原生帧：**必须**有一条，且信息不丢。
                    assert!(
                        degraded,
                        "`{method}` must be preserved as a NativeEvent, not mapped away: {params}"
                    );
                    return;
                }
                assert!(
                    !degraded,
                    "`{method}` sample degraded to a NativeEvent instead of mapping: {params}"
                );
            }
            // 已知但不产出统一事件的帧（正文已由增量送达、线程元数据由会话级事件送达、
            // 汇总进工具结果的逐块增量）。
            MappedFrame::Ignore => {
                assert!(
                    matches!(
                        method,
                        "item/started" | "item/completed" | "item/reasoning/summaryTextDelta"
                    ),
                    "`{method}` must not be silently ignored"
                );
            }
            MappedFrame::TurnStarted { .. } => assert_eq!(method, "turn/started"),
            MappedFrame::TurnCompleted { .. } => assert_eq!(method, "turn/completed"),
            MappedFrame::Approval(_) => assert!(method.ends_with("requestApproval")),
            MappedFrame::Withdrawn { .. } => assert_eq!(method, "serverRequest/resolved"),
            MappedFrame::UnsupportedRequest { .. } => {
                panic!("`{method}` sample was rejected as an unsupported request: {params}")
            }
        }
    }

    /// 逐条消息：必须有样本、满足 schema 必填键、能被生产解析路径处理。
    #[test]
    fn every_message_has_a_sample_that_parses() {
        let mut samples = recorded_samples();
        samples.extend(synthesized_samples());
        samples.extend(outbound_samples());

        let mut missing: Vec<&str> = INBOUND
            .iter()
            .chain(RESPONSES.iter())
            .chain(OUTBOUND.iter())
            .copied()
            .filter(|message| !samples.contains_key(message))
            .collect();
        missing.sort_unstable();
        assert!(
            missing.is_empty(),
            "these messages have no offline sample (add a recorded frame or encode one through the \
             adapter): {missing:?}"
        );

        for (message, sample) in &samples {
            let object = sample
                .params
                .as_object()
                .unwrap_or_else(|| panic!("{} sample is not an object: {}", sample.message, sample.params));
            assert!(
                !object.is_empty() || *message == "TurnInterruptResponse",
                "{} sample from {} is empty",
                sample.message,
                sample.source
            );

            // 响应类消息：schema 根级 `required`。
            if RESPONSES.contains(message) {
                let file = response_snapshot(message);
                let schema = snapshot(file);
                let root = if *message == "InitializeResponse" {
                    definition(&schema, message)
                        .cloned()
                        .unwrap_or_else(|| panic!("`{message}` is not defined in the snapshot `{file}`"))
                } else {
                    schema
                };
                let keys = required_keys(&root, message);
                if EMPTY_RESPONSES.contains(message) {
                    assert!(
                        root.get("properties").is_none(),
                        "`{message}` now has properties; remove it from EMPTY_RESPONSES"
                    );
                } else {
                    assert!(
                        !keys.is_empty(),
                        "`{message}` has no schema-required keys in `{file}`; the gate would be a no-op"
                    );
                }
                assert_required(&sample.params, &keys, message);
                drop_response_sample_types(message, &sample.params);
                continue;
            }

            // schema 必填键。
            match inbound_definition(message) {
                Some((file, Some(name))) => {
                    let schema = snapshot(file);
                    let keys = required_keys(&schema, &name);
                    assert!(
                        !keys.is_empty(),
                        "`{name}` has no schema-required keys in `{file}`; the gate would be a no-op"
                    );
                    assert_required(&sample.params, &keys, sample.message);
                }
                Some((_, None)) => {}
                None => {
                    // 出站消息：在 ClientRequest 或对应的 *Response 文件里。
                    let client = snapshot("ClientRequest.json");
                    if method_variant(&client, message).is_some() {
                        let variant = method_variant(&client, message).expect("variant exists");
                        let name = params_definition(variant)
                            .unwrap_or_else(|| panic!("`{message}` has no params definition in ClientRequest.json"));
                        let keys = required_keys(&client, &name);
                        // `ThreadStartParams` 的字段全部可选（cwd 由 `thread/start` 的
                        // `cwd` 带在别处），因此白名单化，并验证它确实仍指向那个定义。
                        assert!(
                            !keys.is_empty() || name == "ThreadStartParams",
                            "`{name}` has no schema-required keys; the gate would be a no-op"
                        );
                        assert_required(&sample.params, &keys, message);
                    } else {
                        let file = format!("{message}.json");
                        let schema = snapshot(&file);
                        let keys = required_keys(&schema, message);
                        assert!(
                            !keys.is_empty(),
                            "`{message}` has no schema-required keys in `{file}`; the gate would be a no-op"
                        );
                        assert_required(&sample.params, &keys, message);
                    }
                }
            }
        }
    }

    /// 响应样本必须能被我们**实际使用的解析类型**接受。
    ///
    /// 只是「schema 必填键存在」还不够：类型少写一个必填字段同样会让运行期解析失败。
    fn drop_response_sample_types(message: &str, params: &Value) {
        match message {
            "InitializeResponse" => {
                let user_agent = params.get("userAgent").and_then(Value::as_str);
                assert!(user_agent.is_some(), "initialize response has no userAgent: {params}");
            }
            "ThreadStartResponse" | "ThreadResumeResponse" => {
                serde_json::from_value::<crate::codex::types::ThreadStartResponse>(params.clone())
                    .unwrap_or_else(|err| panic!("`{message}` does not parse with our types: {err}"));
            }
            "TurnStartResponse" => {
                serde_json::from_value::<crate::codex::types::TurnStartResponse>(params.clone())
                    .unwrap_or_else(|err| panic!("`{message}` does not parse with our types: {err}"));
            }
            "TurnSteerResponse" => {
                serde_json::from_value::<crate::codex::types::TurnSteerResponse>(params.clone())
                    .unwrap_or_else(|err| panic!("`{message}` does not parse with our types: {err}"));
            }
            "TurnInterruptResponse" => {
                serde_json::from_value::<crate::codex::types::TurnInterruptResponse>(params.clone())
                    .unwrap_or_else(|err| panic!("`{message}` does not parse with our types: {err}"));
            }
            other => panic!("`{other}` has no response type check"),
        }
    }

    /// 必填键门禁的**负向对照**：删掉每个必填键都必须失败。
    ///
    /// 没有这条对照，`required_keys` 返回空列表（例如读错层级）时门禁会默默变成恒真。
    #[test]
    fn required_key_gate_rejects_deleted_fields() {
        let cases: &[(&str, &str)] = &[
            ("InitializeResponse", "userAgent"),
            ("ThreadStartResponse", "thread"),
            ("TurnSteerResponse", "turnId"),
        ];
        for (message, key) in cases {
            let file = response_snapshot(message);
            let schema = snapshot(file);
            let root = if *message == "InitializeResponse" {
                definition(&schema, message).cloned().expect("definition exists")
            } else {
                schema
            };
            let keys = required_keys(&root, message);
            assert!(keys.iter().any(|k| k == key), "`{message}` must require `{key}`");
            // 真实样本去掉该键后，检查必须失败。
            let mut sample = response_samples()
                .get(*message)
                .unwrap_or_else(|| panic!("no sample for `{message}`"))
                .params
                .clone();
            let object = sample.as_object_mut().expect("sample is an object");
            assert!(object.remove(*key).is_some(), "sample `{message}` has no `{key}`");
            let missing = keys
                .iter()
                .any(|k| !sample.as_object().expect("object").contains_key(k));
            assert!(
                missing,
                "deleting `{key}` from `{message}` must make the required-key gate fail"
            );
        }

        // 独立审批 schema 的根级 `required`（旧实现只读 `definitions`，这里是空的）。
        let schema = snapshot("CommandExecutionRequestApprovalResponse.json");
        assert!(
            definition(&schema, "CommandExecutionRequestApprovalResponse").is_none(),
            "precondition changed: the approval schema now defines itself under `definitions`"
        );
        let keys = required_keys(&schema, "CommandExecutionRequestApprovalResponse");
        assert_eq!(keys, vec!["decision".to_owned()], "root-level required must be read");
    }

    /// 入站样本必须被生产解析路径映射（而不是降级为原生事件）。
    #[test]
    fn recorded_inbound_samples_map_without_degrading() {
        let samples = recorded_samples();
        for (message, sample) in &samples {
            assert_maps(message, &sample.params);
        }
    }

    /// 合成样本同样必须被生产解析路径映射（它们覆盖录制拿不到的消息）。
    #[test]
    fn synthesized_inbound_samples_map_without_degrading() {
        let samples = synthesized_samples();
        assert_eq!(
            samples.len(),
            6,
            "synthesized samples changed; update this test (and the schema coverage intent)"
        );
        for (message, sample) in &samples {
            assert_maps(message, &sample.params);
        }
    }

    /// 每一类解析器都必须至少被真实录制覆盖一次。
    ///
    /// 与上面的「必须有样本」互补：这里检查的是**样本来自真实录制**（而不是我们编码的），
    /// 防止「模型改了、录制没跟上」被出站样本掩盖。
    #[test]
    fn recorded_coverage_includes_every_parsed_notification() {
        let samples = recorded_samples();
        for message in [
            "turn/started",
            "turn/completed",
            "item/started",
            "item/completed",
            "item/agentMessage/delta",
            "thread/tokenUsage/updated",
            "thread/started",
            "item/commandExecution/requestApproval",
            "item/fileChange/requestApproval",
        ] {
            assert!(
                samples.contains_key(message),
                "recorded fixtures do not cover `{message}`; re-record with `record.py`"
            );
        }
    }

    /// 会话级通知样本（`thread/started`）的线程元数据能被解析。
    #[test]
    fn thread_metadata_parses_from_recorded_frames() {
        let mut found = false;
        for frame in recorded_server_frames() {
            if frame.get("method").and_then(Value::as_str) != Some("thread/started") {
                continue;
            }
            let params = frame.get("params").cloned().unwrap_or(Value::Null);
            let started: ThreadStartedNotification = serde_json::from_value(params).expect("thread/started parses");
            assert!(!started.thread.id.is_empty(), "thread id must be present");
            found = true;
            break;
        }
        assert!(found, "fixtures must contain a thread/started notification");
    }

    /// 逐条消息的类型解析（编译期与运行期都把类型与样本绑在一起）。
    ///
    /// 样本必须能被**我们的封闭类型**解析；解析失败说明字段建模与 schema 脱节。
    #[test]
    fn recorded_samples_parse_with_the_closed_types() {
        let samples = recorded_samples();
        for (message, sample) in &samples {
            let params = sample.params.clone();
            let ok = match *message {
                "turn/started" | "turn/completed" => serde_json::from_value::<TurnNotification>(params).is_ok(),
                "item/started" => serde_json::from_value::<ItemStartedNotification>(params).is_ok(),
                "item/completed" => serde_json::from_value::<ItemCompletedNotification>(params).is_ok(),
                "thread/tokenUsage/updated" => serde_json::from_value::<TokenUsageNotification>(params).is_ok(),
                "error" => serde_json::from_value::<ErrorNotification>(params).is_ok(),
                "thread/started" => serde_json::from_value::<ThreadStartedNotification>(params).is_ok(),
                "serverRequest/resolved" => serde_json::from_value::<ServerRequestResolvedNotification>(params).is_ok(),
                "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                    serde_json::from_value::<OutputDeltaOnly>(params).is_ok()
                }
                "item/commandExecution/requestApproval" => {
                    serde_json::from_value::<CommandExecutionApprovalParams>(params).is_ok()
                }
                "item/fileChange/requestApproval" => serde_json::from_value::<FileChangeApprovalParams>(params).is_ok(),
                "item/permissions/requestApproval" => {
                    serde_json::from_value::<PermissionsApprovalParams>(params).is_ok()
                }
                // 增量通知：由 mapping 的解析路径覆盖（两种推理增量字段集合不同）。
                "item/agentMessage/delta" | "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => true,
                other => panic!("`{other}` has no type check"),
            };
            assert!(
                ok,
                "`{message}` sample does not parse with the closed types: {}",
                sample.params
            );
        }
    }
}

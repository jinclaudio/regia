//! UI 集成测试：在 headless 窗口里跑真实的 `AppView`。
//!
//! 覆盖单元测试测不到的部分：窗口布局、输入区交互、动作派发与运行时语言
//! 切换。测试用 `DriverMode::Injected`：后端事件由测试同步注入，避免后台
//! 线程跨线程唤醒 GPUI 执行器（测试调度器会判定为非确定性）。
//! driver 与后端的真实往返在 `state` 的单元测试里覆盖。

use gpui_kit::test::TestWindowExt;
use gpui_kit::{
    AnyWindowHandle, AppContext as _, Bounds, Entity, Focusable as _, TestAppContext, WindowBounds, WindowOptions, px,
    size,
};
use regia_protocol::event::EventPayload;
use regia_protocol::methods::{HelloResult, ProviderInfo, ThreadInfo, ThreadStatus};
use regia_protocol::{Event, EventEnvelope, HostId, ProtocolVersion, ThreadId, TurnId};

use regia_desktop::i18n::Language;
use regia_desktop::state::UiEvent;
use regia_desktop::ui::{AppView, DriverMode};

fn window_options() -> WindowOptions {
    WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::new(
            Default::default(),
            size(px(1000.), px(700.)),
        ))),
        ..Default::default()
    }
}

/// 让 GPUI 执行器把已投递的通道事件跑完。
///
/// `run_until_parked` 只排空当前队列；事件要经过 tokio 通道唤醒 UI 任务，
/// 可能落在后续几轮，因此这里多跑几轮直到状态稳定。
fn pump(cx: &mut TestAppContext) {
    cx.run_until_parked();
    cx.run_until_parked();
    cx.run_until_parked();
}

/// 打开一个注入模式的窗口：后端不启动，事件由测试投递。
fn open(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<AppView>) {
    cx.update(gpui_kit::init);
    cx.update(|cx| {
        gpui_kit::open_window(window_options(), cx, |window, cx| {
            let backend = std::sync::Arc::new(regia_desktop::backend::MockBackend::spawn(
                regia_desktop::backend::MockOptions::instant(regia_desktop::backend::MockScript::Standard),
            ));
            cx.new(|cx| AppView::with_backend(backend, DriverMode::Injected, window, cx))
        })
        .expect("open headless window")
    })
}

fn thread_info(thread_id: ThreadId, title: &str) -> ThreadInfo {
    ThreadInfo {
        workspace_id: None,
        model: None,
        effort: None,
        permission_mode: None,
        thread_id,
        provider: "claude_code".into(),
        cwd: "/tmp/project".into(),
        title: Some(title.into()),
        status: ThreadStatus::Idle,
        active_turn: None,
        created_ms: 0,
        last_activity_ms: 0,
        last_thread_seq: 0,
    }
}

fn envelope(host_seq: u64, thread_id: ThreadId, payload: EventPayload) -> EventEnvelope {
    envelope_in_turn(host_seq, thread_id, TurnId::new(), payload)
}

/// 同一回合内的事件：`TextDelta` 只有在同一 `turn_id` 下才追加到同一行。
fn envelope_in_turn(host_seq: u64, thread_id: ThreadId, turn_id: TurnId, payload: EventPayload) -> EventEnvelope {
    EventEnvelope {
        host_seq,
        thread_id,
        thread_seq: host_seq,
        turn_id: Some(turn_id),
        ts_ms: 0,
        event: Event::from(payload),
    }
}

#[gpui_kit::test]
fn window_renders_shell_with_empty_state(cx: &mut TestAppContext) {
    let (handle, _view) = open(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // 侧栏、聊天区、输入区与发送按钮都已布局。
        assert!(window.try_find("threads-list").is_some(), "sidebar list missing");
        assert!(window.try_find("threads-new").is_some(), "new-thread button missing");
        assert!(window.try_find("chat-area").is_some(), "chat area missing");
        assert!(window.try_find("composer-input").is_some(), "composer input missing");
        assert!(window.try_find("composer-send").is_some(), "send button missing");
    })
    .unwrap();
}

#[gpui_kit::test]
fn thread_list_and_selection_come_from_backend_events(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let first = ThreadId::new();
    let second = ThreadId::new();

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![
                thread_info(first, "Thread one"),
                thread_info(second, "Thread two"),
            ])));
        });
    });
    pump(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // 侧栏用可访问名称暴露每一行，选中会话由视图模型决定。
        let rows = view.read(cx).state().view.threads().len();
        assert_eq!(rows, 2, "both threads reach the view model");
        assert_eq!(
            view.read(cx).state().view.selected(),
            Some(first),
            "the first thread is selected by default"
        );
        assert!(window.try_find("threads-list").is_some());
    })
    .unwrap();
}

#[gpui_kit::test]
fn typing_enables_send_and_enter_starts_a_turn(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let thread_id = ThreadId::new();

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![thread_info(thread_id, "Thread one")])));
        });
    });

    // 空草稿：发送按钮暴露禁用标志。
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("composer-send").disabled(),
            Some(true),
            "empty draft must not be sendable"
        );
        // 与 Ctrl+L 相同的聚焦路径，然后按真实键盘事件输入。
        view.update(cx, |view, cx| view.focus_composer(window, cx));
        window.input("hello", cx);
    })
    .unwrap();

    // 输入触发 ComposerEvent::DraftChanged；订阅经 GPUI 效果队列投递。
    pump(cx);
    cx.update(|cx| {
        assert!(
            !view.read(cx).composer_can_send(cx),
            "offline draft must not be sendable"
        );
        view.update(cx, |view, _| {
            assert!(
                view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Connection(
                    regia_desktop::backend::ConnectionState::Connected,
                )))
            );
        });
    });
    pump(cx);
    cx.update(|cx| {
        assert!(
            view.read(cx).composer_can_send(cx),
            "typing enables send through the production subscription path"
        );
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // `disabled()` 只在控件暴露禁用标志时返回 Some；可用时为 None。
        assert_ne!(
            window.find("composer-send").disabled(),
            Some(true),
            "typing enables send"
        );
        window.click("composer-send", cx);
    })
    .unwrap();

    // 点击后视图派发 SendMessage，并把请求写进命令通道。
    cx.update(|cx| {
        let mut commands = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            commands.push(command);
        }
        assert!(
            commands.iter().any(|command| matches!(
                command,
                regia_desktop::state::UiCommand::SendMessage { thread_id: id, text, .. }
                    if *id == thread_id && text == "hello"
            )),
            "clicking send dispatches SendMessage with the draft: {commands:?}"
        );
        assert!(
            !view.read(cx).composer_can_send(cx),
            "pending send blocks duplicate submission"
        );
        let command = commands
            .into_iter()
            .find(|command| matches!(command, regia_desktop::state::UiCommand::SendMessage { .. }))
            .unwrap();
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::CommandFailed {
                command,
                error: regia_desktop::backend::CommandError::from(regia_protocol::ProtocolError::new(
                    regia_protocol::ErrorKind::Internal
                )),
            }));
        });
    });
    pump(cx);
    cx.update(|cx| assert!(view.read(cx).composer_can_send(cx), "failed send retains the draft"));

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send", cx);
    })
    .unwrap();
    let command_id = cx.update(|cx| {
        let command = view
            .update(cx, |view, _| view.try_recv_command())
            .expect("send command");
        let regia_desktop::state::UiCommand::SendMessage { command_id, .. } = &command else {
            panic!("expected send");
        };
        let command_id = *command_id;
        view.update(cx, |view, _| {
            assert!(
                view.push_event(UiEvent::CommandFailed {
                    command,
                    error: regia_desktop::backend::CommandError::from(
                        regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::Internal)
                            .param("reason", "command_outcome_unknown")
                    ),
                })
            )
        });
        command_id
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send", cx);
    })
    .unwrap();
    cx.update(|cx| {
        assert!(matches!(view.update(cx, |view, _| view.try_recv_command()),
            Some(regia_desktop::state::UiCommand::SendMessage { command_id: retry, .. }) if retry == command_id));
    });

    // 后端事件到达后，聊天区出现用户消息行。
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(
                view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                    Box::new(envelope(
                        1,
                        thread_id,
                        EventPayload::UserMessage { text: "hello".into() },
                    ))
                )))
            );
        });
    });
    pump(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let rows = view
            .read(cx)
            .state()
            .view
            .thread(thread_id)
            .map(|thread| thread.rows().len())
            .unwrap_or(0);
        assert_eq!(rows, 1, "user message becomes a chat row");
    })
    .unwrap();
}

#[gpui_kit::test]
fn unknown_send_can_be_retried_or_abandoned_per_thread(cx: &mut TestAppContext) {
    use regia_desktop::backend::{CommandError, ConnectionState, Notification};
    use regia_desktop::state::UiCommand;
    let (handle, view) = open(cx);
    let first = ThreadId::new();
    let second = ThreadId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Threads(vec![
                thread_info(first, "First"),
                thread_info(second, "Second"),
            ]));
            view.push_event(UiEvent::Notification(Notification::Connection(
                ConnectionState::Connected,
            )));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.focus_composer(window, cx));
        window.input("draft", cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send", cx);
    })
    .unwrap();
    let command = cx.update(|cx| {
        let mut found = None;
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if matches!(command, UiCommand::SendMessage { .. }) {
                found = Some(command);
            }
        }
        found.unwrap()
    });
    let unknown = || {
        CommandError::from(
            regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::Internal)
                .param("reason", "command_outcome_unknown"),
        )
    };
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::CommandFailed {
                command: command.clone(),
                error: unknown(),
            });
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("verify-send", cx);
        window.click("retry-command", cx);
    })
    .unwrap();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            let mut retry = None;
            while let Some(sent) = view.try_recv_command() {
                if matches!(sent, UiCommand::SendMessage { .. }) {
                    retry = Some(sent);
                }
            }
            assert_eq!(retry, Some(command.clone()));
            view.push_event(UiEvent::CommandFailed {
                command: command.clone(),
                error: unknown(),
            });
        })
    });
    pump(cx);
    cx.update(|cx| view.update(cx, |view, cx| view.select_thread(second, cx)));
    pump(cx);
    cx.update(|cx| assert!(view.read(cx).composer_can_send(cx), "another thread is independent"));
    cx.update(|cx| view.update(cx, |view, cx| view.select_thread(first, cx)));
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.focus_composer(window, cx));
        window.input(" edited", cx);
    })
    .unwrap();
    pump(cx);
    cx.update(|cx| assert!(!view.read(cx).composer_can_send(cx)));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("abandon-send", cx);
    })
    .unwrap();
    pump(cx);
    cx.update(|cx| {
        assert!(view.read(cx).composer_can_send(cx));
        assert!(
            view.read(cx).state().has_retryable_command(),
            "old ID remains available"
        );
    });
}

#[gpui_kit::test]
fn escape_stops_nothing_when_idle_but_actions_are_registered(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let thread_id = ThreadId::new();

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![thread_info(thread_id, "Thread one")])));
        });
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        // 空闲时按 Esc 不产生取消请求：全局动作监听只在线程忙时下发。
        window.press("escape", cx);
    })
    .unwrap();

    cx.update(|cx| {
        let mut commands = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            commands.push(command);
        }
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, regia_desktop::state::UiCommand::CancelTurn { .. })),
            "idle escape must not cancel a turn: {commands:?}"
        );
    });
}

#[gpui_kit::test]
fn stop_shortcuts_target_only_selected_busy_thread(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    cx.update(regia_desktop::ui::install);
    let first = ThreadId::new();
    let second = ThreadId::new();
    let mut first_info = thread_info(first, "First");
    first_info.status = ThreadStatus::Running;
    first_info.active_turn = Some(TurnId::new());
    let mut second_info = thread_info(second, "Second");
    second_info.status = ThreadStatus::Running;
    second_info.active_turn = Some(TurnId::new());
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![first_info, second_info])))
        })
    });
    pump(cx);
    for (selected, shortcut) in [(first, "escape"), (second, "ctrl-.")] {
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| view.select_thread(selected, cx));
            view.read(cx).focus_handle(cx).focus(window, cx);
            window.render_frame(cx);
            window.press(shortcut, cx);
        })
        .unwrap();
        cx.update(|cx| {
            let mut cancelled = Vec::new();
            while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
                if let regia_desktop::state::UiCommand::CancelTurn { thread_id, .. } = command {
                    cancelled.push(thread_id);
                }
            }
            assert_eq!(cancelled, vec![selected]);
        });
    }
}

#[gpui_kit::test]
fn language_switch_updates_copy_without_restart(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);

    let pairs = [
        (Language::En, "New thread"),
        (Language::ZhCn, "新建会话"),
        (Language::En, "New thread"),
    ];
    for (language, expected) in pairs {
        cx.update_window(handle, |_, window, cx| {
            view.update(cx, |view, cx| view.set_language(language, window, cx));
            window.render_frame(cx);
            assert_eq!(
                view.read(cx).state().text("threads-new"),
                expected,
                "copy follows the selected language"
            );
            // 侧栏仍在渲染（切换没有破坏视图）。
            assert!(window.try_find("threads-list").is_some());
        })
        .unwrap();
    }
}

#[gpui_kit::test]
fn handshake_and_provider_list_reach_the_status_bar(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec![],
            })));
            assert!(view.push_event(UiEvent::Providers(vec![ProviderInfo {
                permission_modes: Vec::new(),
                models: Vec::new(),
                id: "claude_code".into(),
                available: true,
                version: Some("2.1.335".into()),
                capabilities: vec![],
                unavailable_reason: None,
            }])));
        });
    });
    pump(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            view.read(cx).state().connection().is_online(),
            "handshake marks the connection online"
        );
        assert_eq!(view.read(cx).state().providers.len(), 1);
        // 状态栏由 StatusBar 渲染，聊天区仍在。
        assert!(window.try_find("chat-area").is_some());
    })
    .unwrap();
}

/// 2,000 行流式输出：注入脚本产生的每个 TextDelta 都要进入视图模型，
/// 渲染后行数固定为「一条助手文本行 + 结束行」，不随增量增长。
#[gpui_kit::test]
fn long_streaming_output_renders_in_a_bounded_row_count(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let handle: AnyWindowHandle = handle;
    let thread_id = ThreadId::new();

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![thread_info(thread_id, "Long thread")])));
        });
    });
    pump(cx);

    // 逐条注入 2,000 个增量，模拟后端在同一回合里的流式推送。
    let turn_id = TurnId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            for host_seq in 1..=2000u64 {
                assert!(
                    view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                        Box::new(envelope_in_turn(
                            host_seq,
                            thread_id,
                            turn_id,
                            EventPayload::TextDelta {
                                text: format!("line {host_seq:04}\n"),
                            },
                        ))
                    )))
                );
            }
        });
    });
    pump(cx);

    // 渲染一帧：2,000 行文本在虚拟列表里只占一个行元素。
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();

    cx.update(|cx| {
        let thread = view.read(cx).state().view.thread(thread_id).expect("thread exists");
        let rows = thread.rows();
        assert_eq!(rows.len(), 1, "streaming text stays in one row: {}", rows.len());
        let text = format!("{:?}", rows[0].kind);
        assert!(
            text.contains("line 2000"),
            "the whole stream reaches the row: {:.80}",
            text
        );
    });
    cx.update(|cx| {
        let row_id = view.read(cx).state().view.thread(thread_id).unwrap().rows()[0].id;
        view.update(cx, |view, cx| view.copy_assistant_message(row_id, cx));
        let expected = (1..=2000).map(|index| format!("line {index:04}\n")).collect::<String>();
        assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()), Some(expected));
    });
}

#[gpui_kit::test]
fn paragraph_burst_does_not_block_permission_or_turn_end(cx: &mut TestAppContext) {
    let (_handle, view) = open(cx);
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![thread_info(thread_id, "Burst")])));
            for sequence in 1..=256 {
                assert!(
                    view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                        Box::new(envelope_in_turn(
                            sequence,
                            thread_id,
                            turn_id,
                            EventPayload::TextDelta {
                                text: "段落\n\n".into()
                            }
                        )),
                    )))
                );
            }
            assert!(
                view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                    Box::new(envelope_in_turn(
                        257,
                        thread_id,
                        turn_id,
                        EventPayload::PermissionRequest {
                            request_id: regia_protocol::PermissionRequestId::new(),
                            tool: "Bash".into(),
                            input: serde_json::json!({}),
                        }
                    )),
                )))
            );
            assert!(
                view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                    Box::new(envelope_in_turn(
                        258,
                        thread_id,
                        turn_id,
                        EventPayload::TurnEnd {
                            outcome: regia_protocol::event::TurnOutcome::Completed,
                            reason: None,
                        }
                    )),
                )))
            );
            assert!(
                view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Connection(
                    regia_desktop::backend::ConnectionState::Offline { reason: None },
                )))
            );
        })
    });
    pump(cx);
    cx.update(|cx| {
        let thread = view.read(cx).state().view.thread(thread_id).unwrap();
        assert_eq!(
            thread.applied_thread_seq, 258,
            "events must drain without rendering or advancing timers"
        );
        assert!(
            thread
                .rows()
                .iter()
                .any(|row| matches!(row.kind, regia_desktop::model::RowKind::Permission { .. }))
        );
        assert!(matches!(
            view.read(cx).state().connection(),
            regia_desktop::backend::ConnectionState::Offline { .. }
        ));
    });
}

/// 事件到可见的延迟在渲染后被记录（p95 有样本）。
#[gpui_kit::test]
fn visible_rows_record_event_to_render_latency(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let thread_id = ThreadId::new();

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![thread_info(thread_id, "Latency")])));
            assert!(
                view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                    Box::new(envelope(
                        1,
                        thread_id,
                        EventPayload::UserMessage { text: "hello".into() },
                    ))
                )))
            );
        });
    });
    pump(cx);

    // 渲染让行进入 prepaint，`mark_rendered` 在下一帧记录样本。
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
    })
    .unwrap();
    pump(cx);

    cx.update(|cx| {
        let latency = view.read(cx).state().view.latency();
        assert!(
            !latency.is_empty(),
            "a visible row records one latency sample, got {}",
            latency.len()
        );
        let p95 = latency.p95().expect("p95 is available with samples");
        assert!(p95 >= 0.0, "p95 is a non-negative duration in ms");
    });
}

/// 单次 headless prepaint 消费连续增量的采样，不作为实际呈现延迟验收。
#[gpui_kit::test]
fn long_stream_records_headless_prepaint_samples(cx: &mut TestAppContext) {
    const CHUNKS: u64 = 2000;

    let (handle, view) = open(cx);
    let thread_id = ThreadId::new();

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![thread_info(thread_id, "Budget")])));
        });
    });
    pump(cx);

    let turn_id = TurnId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            for host_seq in 1..=CHUNKS {
                assert!(
                    view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                        Box::new(envelope_in_turn(
                            host_seq,
                            thread_id,
                            turn_id,
                            EventPayload::TextDelta {
                                text: format!("line {host_seq:04}\n"),
                            },
                        ))
                    )))
                );
            }
        });
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    pump(cx);

    cx.update(|cx| {
        let state = view.read(cx).state();
        let observed = state
            .pending_renders
            .iter()
            .filter(|sample| sample.has_prepainted_block())
            .count();
        assert!(
            observed >= 50,
            "prepaint observes visible block samples, got {observed}"
        );
    });
}

/// 权限卡片：点击 Allow 派发 `RespondPermission`，收到结果后卡片同步为已决议。
#[gpui_kit::test]
fn permission_card_dispatches_and_syncs_the_decision(cx: &mut TestAppContext) {
    use regia_protocol::PermissionRequestId;
    use regia_protocol::event::PermissionDecision;

    let (handle, view) = open(cx);
    let thread_id = ThreadId::new();
    let turn_id = TurnId::new();
    let request_id = PermissionRequestId::new();

    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Threads(vec![thread_info(thread_id, "Perm")])));
            assert!(
                view.push_event(UiEvent::Notification(regia_desktop::backend::Notification::Event(
                    Box::new(envelope_in_turn(
                        1,
                        thread_id,
                        turn_id,
                        EventPayload::PermissionRequest {
                            request_id,
                            tool: "Bash".into(),
                            input: serde_json::json!({"command": "ls"}),
                        },
                    ))
                )))
            );
        });
    });
    pump(cx);

    // 渲染后卡片存在，按钮可用。
    // 卡片按钮的 id 基于稳定的行 ID。
    let row_id = cx.update(|cx| view.read(cx).state().view.thread(thread_id).unwrap().rows()[0].id.0);
    let button_id = gpui_kit::ElementId::from(("permission-decision", row_id * 4));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find(button_id.clone()).is_some(), "allow button missing");
        window.click(button_id.clone(), cx);
    })
    .unwrap();

    // 点击派发 RespondPermission，并在卡片上标记 pending。
    cx.update(|cx| {
        let mut commands = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            commands.push(command);
        }
        assert!(
            commands.iter().any(|command| matches!(
                command,
                regia_desktop::state::UiCommand::RespondPermission { request_id: id, decision, .. }
                    if *id == request_id && *decision == PermissionDecision::Allow
            )),
            "allow dispatches RespondPermission: {commands:?}"
        );
    });

    // 后端确认后卡片同步为已决议。
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::PermissionAccepted {
                request_id,
                decision: PermissionDecision::Allow,
            }));
        });
    });
    pump(cx);

    cx.update(|cx| {
        let thread = view.read(cx).state().view.thread(thread_id).expect("thread exists");
        let decision = thread.rows.iter().find_map(|row| match &row.kind {
            regia_desktop::model::RowKind::Permission { decision, pending, .. }
                if matches!(row.kind, regia_desktop::model::RowKind::Permission { .. }) =>
            {
                Some((*decision, *pending))
            }
            _ => None,
        });
        assert_eq!(
            decision,
            Some((Some(PermissionDecision::Allow), None)),
            "the card reflects the accepted decision and clears pending"
        );
    });

    // 已决议后按钮禁用。
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find(button_id).disabled(),
            Some(true),
            "a settled card disables its buttons"
        );
    })
    .unwrap();
}

/// 可访问性：交互控件都要有可访问名称（图标按钮尤其容易漏）。
#[gpui_kit::test]
fn interactive_controls_expose_accessible_names(cx: &mut TestAppContext) {
    use gpui_kit::test::TestQueryExt as _;

    let (handle, _view) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        for (id, expected_role) in [
            ("threads-new", gpui_kit::Role::Button),
            ("composer-send", gpui_kit::Role::Button),
            ("open-settings", gpui_kit::Role::Button),
        ] {
            let element = window.find(id);
            assert_eq!(element.role(), Some(expected_role), "{id} is a button");
            assert!(
                element.label().is_some_and(|label| !label.trim().is_empty()),
                "{id} needs an accessible name, got {:?}",
                element.label()
            );
        }
        // 输入区暴露多行文本输入角色与占位提示。
        let inputs = window.find_all_by_role(gpui_kit::Role::MultilineTextInput);
        assert_eq!(inputs.len(), 1, "exactly one multiline composer");
        assert!(inputs[0].placeholder().is_some());
    })
    .unwrap();
}

/// 动作失败要让用户看见：错误横幅出现、文案已本地化、点关闭后消失。
#[gpui_kit::test]
fn failed_action_shows_a_localized_dismissible_banner(cx: &mut TestAppContext) {
    use regia_protocol::{ErrorKind, ProtocolError};

    let (handle, view) = open(cx);
    // 断言前固定语言：首启语言跟随系统 locale，测试不能依赖运行环境。
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.set_language(Language::En, window, cx));
    })
    .unwrap();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::ActionFailed {
                hint: "refresh_threads",
                error: ProtocolError::new(ErrorKind::ProviderUnavailable),
            }));
        });
    });
    pump(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("error-banner").is_some(), "error banner is rendered");
        assert!(
            window.try_find("error-dismiss").is_some(),
            "banner has a dismiss button"
        );
        window.click("error-dismiss", cx);
    })
    .unwrap();
    pump(cx);

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(
            window.try_find("error-banner").is_none(),
            "dismissing clears the banner"
        );
    })
    .unwrap();

    // 切换语言后错误文案跟着变（说明走的是 i18n 而不是原始错误码）。
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::ActionFailed {
                hint: "refresh_threads",
                error: ProtocolError::new(ErrorKind::ProviderUnavailable),
            }));
        });
    });
    pump(cx);
    let english = cx.update(|cx| view.read(cx).state().error_text().expect("error text"));
    assert!(
        !english.contains('{'),
        "raw Fluent placeholders must never reach the user: {english:?}"
    );
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.set_language(Language::ZhCn, window, cx));
    })
    .unwrap();
    pump(cx);
    let chinese = cx.update(|cx| view.read(cx).state().error_text().expect("error text"));
    assert_ne!(english, chinese, "error text is localized: {english:?} vs {chinese:?}");
    assert!(
        chinese.chars().any(|ch| ('\u{4e00}'..='\u{9fff}').contains(&ch)),
        "zh-CN error text must be Chinese: {chinese:?}"
    );
}

#[gpui_kit::test]
fn old_daemon_cancel_error_banner_explains_restart(cx: &mut TestAppContext) {
    use regia_protocol::{ErrorKind, ProtocolError};
    let (handle, view) = open(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.set_language(Language::En, window, cx));
    })
    .unwrap();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::ActionFailed {
                hint: "cancel",
                error: ProtocolError::new(ErrorKind::Unsupported)
                    .param("reason", "targeted_cancel_requires_daemon_upgrade"),
            });
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("error-banner").is_some());
    })
    .unwrap();
    let english = cx.update(|cx| view.read(cx).state().error_text().unwrap());
    assert!(english.contains("Restart") && english.contains("daemon"), "{english}");
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.set_language(Language::ZhCn, window, cx));
    })
    .unwrap();
    pump(cx);
    let chinese = cx.update(|cx| view.read(cx).state().error_text().unwrap());
    assert!(chinese.contains("重启") && chinese.contains("升级"), "{chinese}");
}

#[gpui_kit::test]
fn workspace_controls_appear_only_when_negotiated(cx: &mut TestAppContext) {
    let (handle, view) = open(cx);
    let workspace_id = regia_protocol::ids::WorkspaceId::new();
    let mut thread = thread_info(ThreadId::new(), "Workspace thread");
    thread.workspace_id = Some(workspace_id);
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["workspaces".into()],
            }));
            view.push_event(UiEvent::Workspaces(vec![regia_protocol::methods::WorkspaceInfo {
                workspace_id,
                name: "Project".into(),
                path: "/tmp/project".into(),
                created_ms: 0,
            }]));
            view.push_event(UiEvent::Threads(vec![thread]));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("workspace-add").is_some());
        assert!(window.try_find("threads-new").is_none());
        window.click("workspace-add", cx);
        window.render_frame(cx);
        assert!(window.try_find("workspace-create").is_some());
        assert!(window.try_find("workspace-cancel").is_some());
        window.click("workspace-cancel", cx);
    })
    .unwrap();
}

#[gpui_kit::test]
fn model_picker_search_and_keyboard_selection(cx: &mut TestAppContext) {
    use regia_protocol::methods::ProviderModel;
    let (handle, view) = open(cx);
    let model = |id: &str, hidden| ProviderModel {
        id: id.into(),
        display_name: Some(if id == "claude-opus-5-5" {
            "Opus 5.5".into()
        } else {
            format!("Model {id}")
        }),
        is_default: id == "sonnet",
        hidden,
        efforts: vec![],
        default_effort: None,
    };
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["agent_selection".into()],
            })));
            assert!(view.push_event(UiEvent::Providers(vec![ProviderInfo {
                id: "claude_code".into(),
                available: true,
                version: None,
                capabilities: vec![],
                models: vec![
                    model("sonnet", false),
                    model("claude-opus-5-5", false),
                    model("old", true)
                ],
                permission_modes: vec![],
                unavailable_reason: None,
            }])));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("agent-model", cx);
        window.render_frame(cx);
        assert!(window.try_find("claude_code:sonnet").is_some());
        assert!(window.try_find("claude_code:old").is_none());
        window.input("Opus 5.5", cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("claude_code:sonnet").is_none());
        assert!(window.try_find("claude_code:claude-opus-5-5").is_some());
        window.press("enter", cx);
    })
    .unwrap();
    pump(cx);
    cx.update(|cx| assert_eq!(view.read(cx).state().draft_model.as_deref(), Some("claude-opus-5-5")));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("agent-model", cx);
        window.render_frame(cx);
        window.click("picker-legacy", cx);
        window.render_frame(cx);
        assert!(window.try_find("claude_code:old").is_some());
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("model-picker-panel").is_none());
    })
    .unwrap();
}

#[gpui_kit::test]
fn new_session_is_draft_until_first_send_and_can_choose_codex(cx: &mut TestAppContext) {
    use regia_desktop::state::UiCommand;
    use regia_protocol::methods::ProviderModel;
    let (handle, view) = open(cx);
    let existing = ThreadId::new();
    let provider = |id: &str, model: &str| ProviderInfo {
        id: id.into(),
        available: true,
        version: None,
        capabilities: vec![],
        permission_modes: vec![],
        unavailable_reason: None,
        models: vec![ProviderModel {
            id: model.into(),
            display_name: Some(model.into()),
            is_default: true,
            hidden: false,
            efforts: vec![],
            default_effort: None,
        }],
    };
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["agent_selection".into()],
            }));
            view.push_event(UiEvent::Providers(vec![
                provider("claude_code", "claude-opus-5-5"),
                provider("codex", "gpt-test"),
            ]));
            view.push_event(UiEvent::Threads(vec![thread_info(existing, "Existing")]));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("threads-new", cx);
        window.render_frame(cx);
        assert!(view.read(cx).state().draft_active);
        assert_eq!(view.read(cx).state().view.selected(), None);
        window.click("agent-model", cx);
        window.render_frame(cx);
        assert_ne!(window.find("picker-provider:codex").disabled(), Some(true));
        window.click("picker-provider:codex", cx);
        window.render_frame(cx);
        window.click("codex:gpt-test", cx);
        window.render_frame(cx);
        window.input("hello draft", cx);
    })
    .unwrap();
    pump(cx);
    cx.update(|cx| {
        let mut commands = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            commands.push(command);
        }
        assert!(
            !commands
                .iter()
                .any(|command| matches!(command, UiCommand::CreateThread { .. }))
        );
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send", cx);
    })
    .unwrap();
    let create = cx.update(|cx| {
        let mut found = None;
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if matches!(command, UiCommand::CreateThread { .. }) {
                assert!(found.replace(command).is_none());
            }
        }
        found.expect("first send creates a thread")
    });
    let command_id = match &create {
        UiCommand::CreateThread {
            command_id,
            provider,
            model,
            ..
        } => {
            assert_eq!(provider, "codex");
            assert_eq!(model.as_deref(), Some("gpt-test"));
            *command_id
        }
        _ => unreachable!(),
    };
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::CommandFailed {
                command: create.clone(),
                error: regia_desktop::backend::CommandError::OutcomeUnknown(regia_protocol::ProtocolError::new(
                    regia_protocol::ErrorKind::Internal,
                )),
            });
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("retry-command", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let mut retries = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if matches!(command, UiCommand::CreateThread { .. }) {
                retries.push(command);
            }
        }
        assert_eq!(retries, vec![create.clone()]);
    });
    let created_id = ThreadId::new();
    let mut created = thread_info(created_id, "New");
    created.provider = "codex".into();
    created.model = Some("gpt-test".into());
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::CommandCompleted { command_id });
            view.push_event(UiEvent::ThreadCreated(created));
        })
    });
    pump(cx);
    cx.update(|cx| {
        let mut sends = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if let UiCommand::SendMessage {
                thread_id, text, model, ..
            } = command
            {
                sends.push((thread_id, text, model));
            }
        }
        assert_eq!(
            sends,
            vec![(created_id, "hello draft".to_string(), Some("gpt-test".to_string()))]
        );
    });
}

#[gpui_kit::test]
fn rejected_draft_creation_preserves_text_for_retry(cx: &mut TestAppContext) {
    use regia_desktop::state::UiCommand;
    let (handle, view) = open(cx);
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec![],
            }));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("threads-new", cx);
        window.input("keep this text", cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send", cx);
    })
    .unwrap();
    let first = cx.update(|cx| {
        loop {
            let command = view
                .update(cx, |view, _| view.try_recv_command())
                .expect("create command");
            if matches!(command, UiCommand::CreateThread { .. }) {
                break command;
            }
        }
    });
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::CommandFailed {
                command: first,
                error: regia_desktop::backend::CommandError::Rejected {
                    error: Box::new(regia_protocol::ProtocolError::new(regia_protocol::ErrorKind::Internal)),
                    raw_kind: None,
                },
            });
        })
    });
    pump(cx);
    cx.update(|cx| assert!(view.read(cx).composer_can_send(cx)));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("composer-send", cx);
    })
    .unwrap();
    let retry = cx.update(|cx| {
        loop {
            let command = view
                .update(cx, |view, _| view.try_recv_command())
                .expect("second create");
            if matches!(command, UiCommand::CreateThread { .. }) {
                break command;
            }
        }
    });
    let command_id = retry.command_id().unwrap();
    let id = ThreadId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::CommandCompleted { command_id });
            view.push_event(UiEvent::ThreadCreated(thread_info(id, "New")));
        })
    });
    pump(cx);
    cx.update(|cx| {
        let mut texts = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if let UiCommand::SendMessage { text, .. } = command {
                texts.push(text);
            }
        }
        assert_eq!(texts, ["keep this text"]);
    });
}

#[gpui_kit::test]
fn workspace_plus_opens_temporary_draft_and_refresh_does_not_select_thread(cx: &mut TestAppContext) {
    use std::hash::{Hash, Hasher};
    let (handle, view) = open(cx);
    let workspace_id = regia_protocol::ids::WorkspaceId::new();
    let other_id = regia_protocol::ids::WorkspaceId::new();
    let mut existing = thread_info(ThreadId::new(), "Existing");
    existing.workspace_id = Some(other_id);
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["workspaces".into()],
            }));
            view.push_event(UiEvent::Workspaces(vec![regia_protocol::methods::WorkspaceInfo {
                workspace_id,
                name: "Target".into(),
                path: "/tmp/target-workspace".into(),
                created_ms: 0,
            }]));
            view.push_event(UiEvent::Threads(vec![existing.clone()]));
        })
    });
    pump(cx);
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    regia_protocol::ThreadId(workspace_id.0).hash(&mut hasher);
    let seed = hasher.finish();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("workspace-new-thread", seed), cx);
    })
    .unwrap();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            assert!(view.state().draft_active);
            assert_eq!(view.state().draft_cwd, "/tmp/target-workspace");
            view.push_event(UiEvent::Threads(vec![existing.clone()]));
        })
    });
    pump(cx);
    cx.update(|cx| {
        assert!(view.read(cx).state().draft_active);
        assert_eq!(view.read(cx).state().view.selected(), None);
    });
    cx.update(|cx| view.update(cx, |view, cx| view.select_thread(existing.thread_id, cx)));
    cx.update(|cx| assert!(!view.read(cx).state().draft_active));
    cx.update(regia_desktop::ui::install);
    cx.update_window(handle, |_, window, cx| {
        view.read(cx).focus_handle(cx).focus(window, cx);
        window.render_frame(cx);
        window.press("ctrl-n", cx);
    })
    .unwrap();
    cx.update(|cx| assert!(view.read(cx).state().draft_active));
}

#[gpui_kit::test]
fn existing_claude_alias_displays_concrete_name(cx: &mut TestAppContext) {
    use regia_protocol::methods::ProviderModel;
    let (handle, view) = open(cx);
    let mut thread = thread_info(ThreadId::new(), "Old session");
    thread.model = Some("opus".into());
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["agent_selection".into()],
            }));
            view.push_event(UiEvent::Providers(vec![ProviderInfo {
                id: "claude_code".into(),
                available: true,
                version: None,
                capabilities: vec![],
                models: vec![ProviderModel {
                    id: "claude-opus-5-5".into(),
                    display_name: Some("Opus 5.5".into()),
                    is_default: false,
                    hidden: false,
                    efforts: vec![],
                    default_effort: None,
                }],
                permission_modes: vec![],
                unavailable_reason: None,
            }]));
            view.push_event(UiEvent::Threads(vec![thread]));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("agent-model").label(), Some("Opus 5.5"));
        window.click("agent-model", cx);
        window.render_frame(cx);
        assert_eq!(window.find("claude_code:claude-opus-5-5").label(), Some("Opus 5.5"));
    })
    .unwrap();
}

#[gpui_kit::test]
fn thread_title_can_be_edited_inline(cx: &mut TestAppContext) {
    use regia_desktop::state::UiCommand;
    let (handle, view) = open(cx);
    let id = ThreadId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["thread_metadata".into()],
            }));
            view.push_event(UiEvent::Threads(vec![thread_info(id, "Old title")]));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.double_click("sidebar-item", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-rename-input").is_some());
        window.input("New title", cx);
        window.press("enter", cx);
    })
    .unwrap();
    pump(cx);
    cx.update(|cx| {
        let mut commands = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if let UiCommand::RenameThread { thread_id, title, .. } = command {
                commands.push((thread_id, title));
            }
        }
        assert_eq!(commands, vec![(id, "New title".into())]);
    });
}

#[gpui_kit::test]
fn thread_menu_archive_requires_confirmation(cx: &mut TestAppContext) {
    use regia_desktop::state::UiCommand;
    let (handle, view) = open(cx);
    let id = ThreadId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["thread_metadata".into()],
            }));
            view.push_event(UiEvent::Threads(vec![thread_info(id, "Old title")]));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.set_language(Language::En, window, cx));
        window.render_frame(cx);
        window.click_with_options(
            "sidebar-item",
            gpui_kit::test::ClickOptions::new()
                .with_button(gpui_kit::MouseButton::Right)
                .with_offset(gpui_kit::point(px(12.), px(12.))),
            cx,
        );
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("down", cx);
        window.press("down", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(
            window.try_find("archive-confirm").is_some(),
            "rename input present: {}",
            window.try_find("thread-rename-input").is_some()
        );
        window.click("archive-cancel", cx);
    })
    .unwrap();
    cx.update(|cx| {
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            assert!(!matches!(command, UiCommand::ArchiveThread { .. }));
        }
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(gpui_kit::SharedString::from(format!("thread-more:{id}")), cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.press("down", cx);
        window.press("down", cx);
        window.press("enter", cx);
        window.render_frame(cx);
        window.click("archive-confirm", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let mut archived = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if let UiCommand::ArchiveThread { thread_id, .. } = command {
                archived.push(thread_id);
            }
        }
        assert_eq!(archived, vec![id]);
    });
}

#[gpui_kit::test]
fn automatic_title_setting_dispatches_switch_change(cx: &mut TestAppContext) {
    use regia_desktop::state::UiCommand;
    let (handle, view) = open(cx);
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::AutoTitleSettings(true));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("open-settings", cx);
        window.render_frame(cx);
        window.click("settings-auto-title", cx);
    })
    .unwrap();
    cx.update(|cx| {
        let mut changed = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if let UiCommand::SetAutoTitle { enabled } = command {
                changed.push(enabled);
            }
        }
        assert_eq!(changed, vec![false]);
    });
}

#[gpui_kit::test]
fn rename_escape_cancels_and_blur_saves(cx: &mut TestAppContext) {
    use regia_desktop::state::UiCommand;
    let (handle, view) = open(cx);
    cx.update(regia_desktop::ui::install);
    cx.update_window(handle, |_, window, _| window.activate_window())
        .unwrap();
    pump(cx);
    let id = ThreadId::new();
    cx.update(|cx| {
        view.update(cx, |view, _| {
            view.push_event(UiEvent::Handshake(HelloResult {
                protocol: ProtocolVersion::CURRENT,
                daemon_version: "test".into(),
                host_id: HostId::new(),
                capabilities: vec!["thread_metadata".into()],
            }));
            view.push_event(UiEvent::Threads(vec![thread_info(id, "Original")]));
        })
    });
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.create_thread(window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.double_click("sidebar-item", cx);
        window.render_frame(cx);
        window.input("Cancelled", cx);
        window.press("escape", cx);
        window.render_frame(cx);
        assert!(window.try_find("thread-rename-input").is_none());
    })
    .unwrap();
    cx.update(|cx| {
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            assert!(!matches!(command, UiCommand::RenameThread { .. }));
        }
    });
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.focus_composer(window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.double_click("sidebar-item", cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("thread-rename-input").is_some());
        assert_eq!(
            window.find("thread-rename-input").focused(),
            Some(true),
            "rename input focus"
        );
        window.input("Blur title", cx);
    })
    .unwrap();
    pump(cx);
    cx.update_window(handle, |_, window, cx| {
        view.update(cx, |view, cx| view.focus_composer(window, cx));
    })
    .unwrap();
    pump(cx);
    cx.update(|cx| {
        let mut titles = Vec::new();
        while let Some(command) = view.update(cx, |view, _| view.try_recv_command()) {
            if let UiCommand::RenameThread { title, .. } = command {
                titles.push(title);
            }
        }
        assert_eq!(titles, vec!["Blur title"]);
    });
}

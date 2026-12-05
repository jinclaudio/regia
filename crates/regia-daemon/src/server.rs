use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use regia_core::Core;
use regia_protocol::methods::{
    self, EventsPageParams, EventsSubscribeParams, EventsSubscribeResult, HelloParams, HelloResult,
    PermissionRespondParams, ThreadCreateParams, ThreadListResult, ThreadRef, ThreadSendParams, TurnCancelParams,
};
use regia_protocol::rpc::{Notification, Request, Response};
use regia_protocol::{ErrorKind, ProtocolError, ProtocolVersion};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{broadcast, watch};
use tokio_util::task::TaskTracker;

fn error(id: regia_protocol::rpc::RequestId, kind: ErrorKind) -> Response {
    Response::err(id, ProtocolError::new(kind))
}

fn event_notification(event: regia_protocol::EventEnvelope, subscription_id: u64) -> Result<Notification> {
    let mut params = serde_json::to_value(event)?;
    params["subscription_id"] = json!(subscription_id);
    Ok(Notification::new(methods::NOTIFY_EVENT, params)?)
}

async fn write_line(writer: &mut tokio::net::unix::OwnedWriteHalf, value: &impl serde::Serialize) -> Result<()> {
    let mut line = serde_json::to_vec(value)?;
    line.push(b'\n');
    tokio::time::timeout(Duration::from_secs(5), writer.write_all(&line)).await??;
    Ok(())
}

pub async fn connection_tracked(
    stream: UnixStream,
    core: Arc<Core>,
    shutdown: watch::Sender<bool>,
    started_ms: i64,
    commands: TaskTracker,
) -> Result<()> {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let mut handshake = false;
    let mut subscription: Option<broadcast::Receiver<regia_protocol::EventEnvelope>> = None;
    let mut cursor = 0;
    let mut subscription_id = 0_u64;
    let mut replay: Option<(u64, u64, u64)> = None;
    let mut requests = tokio::task::JoinSet::new();
    let mut read_open = true;
    loop {
        if !read_open && requests.is_empty() && replay.is_none() {
            break;
        }
        tokio::select! {
            line = lines.next_line(), if read_open => {
                let Some(line) = line? else { read_open = false; subscription = None; continue; };
                let request: Request = match serde_json::from_str(&line) {
                    Ok(request) => request,
                    Err(_) => break,
                };
                if request.jsonrpc != "2.0" {
                    write_line(&mut writer, &error(request.id, ErrorKind::InvalidRequest)).await?;
                    continue;
                }
                if !handshake && request.method != methods::HELLO {
                    write_line(&mut writer, &error(request.id, ErrorKind::HandshakeRequired)).await?;
                    continue;
                }
                if request.method == methods::HELLO {
                    let params: HelloParams = match serde_json::from_value(request.params) {
                        Ok(params) => params,
                        Err(_) => { write_line(&mut writer, &error(request.id, ErrorKind::InvalidParams)).await?; continue; }
                    };
                    if !params.protocol.is_compatible_with(ProtocolVersion::CURRENT) {
                        let err = ProtocolError::new(ErrorKind::ProtocolIncompatible)
                            .param("client", serde_json::to_value(params.protocol)?)
                            .param("daemon", serde_json::to_value(ProtocolVersion::CURRENT)?);
                        write_line(&mut writer, &Response::err(request.id, err)).await?;
                        break;
                    }
                    handshake = true;
                    let result = HelloResult { protocol: ProtocolVersion::CURRENT, daemon_version: env!("CARGO_PKG_VERSION").into(), host_id: core.host_id(), capabilities: vec!["targeted_cancel".into(), "workspaces".into(), "agent_selection".into(), "permission_modes".into(), "thread_metadata".into()] };
                    write_line(&mut writer, &Response::ok(request.id, result)?).await?;
                    continue;
                }
                if request.method == methods::EVENTS_SUBSCRIBE {
                    let params: EventsSubscribeParams = match serde_json::from_value(request.params) {
                        Ok(params) => params,
                        Err(_) => { write_line(&mut writer, &error(request.id, ErrorKind::InvalidParams)).await?; continue; }
                    };
                    // A connection cannot realistically allocate u64::MAX subscriptions.
                    subscription_id = subscription_id.checked_add(1).ok_or_else(|| anyhow::anyhow!("subscription id exhausted"))?;
                    let receiver = core.subscribe();
                    let requested = params.after_host_seq;
                    let (high, replay_count) = core.readers().execute(move |conn| {
                        let high = regia_storage::ReadStore::new(conn).last_host_seq()?;
                        let position = requested.filter(|seq| *seq <= i64::MAX as u64).unwrap_or(high).min(high);
                        let count: u64 = conn.query_row("SELECT count(*) FROM events WHERE host_seq > ?1 AND host_seq <= ?2", (position as i64, high as i64), |row| row.get(0))?;
                        Ok((high, count))
                    }).await?;
                    let position = params.after_host_seq.filter(|seq| *seq <= i64::MAX as u64).unwrap_or(high).min(high);
                    let live_cursor = params.after_host_seq.filter(|seq| *seq <= i64::MAX as u64).unwrap_or(high).max(high);
                    subscription = Some(receiver);
                    replay = Some((position, high, live_cursor));
                    write_line(&mut writer, &Response::ok(request.id, EventsSubscribeResult { after_host_seq: live_cursor, replayed: replay_count, subscription_id })?).await?;
                    continue;
                }
                if request.method == methods::EVENTS_UNSUBSCRIBE {
                    let params: methods::EventsUnsubscribeParams = match serde_json::from_value(request.params) {
                        Ok(params) => params,
                        Err(_) => { write_line(&mut writer, &error(request.id, ErrorKind::InvalidParams)).await?; continue; }
                    };
                    if params.subscription_id == subscription_id {
                        subscription = None;
                        replay = None;
                    }
                    write_line(&mut writer, &Response::ok(request.id, json!({}))?).await?;
                    continue;
                }
                if request.method == methods::DAEMON_SHUTDOWN {
                    write_line(&mut writer, &Response::ok(request.id, json!({}))?).await?;
                    let _ = shutdown.send(true);
                    break;
                }
                let core = core.clone();
                // The daemon owns the dispatch task even after the connection closes.
                let command = commands.spawn(async move { dispatch(&core, request, started_ms).await });
                requests.spawn(command);
            }
            Some(response) = requests.join_next(), if !requests.is_empty() => {
                write_line(&mut writer, &response??).await?;
            }
            _ = std::future::ready(()), if replay.is_some() => {
                let (mut position, high, live_cursor) = replay.take().unwrap();
                let page = core.readers().execute(move |conn| Ok(regia_storage::ReadStore::new(conn).events_after(position, 256)?)).await?;
                let mut finished = true;
                for event in page {
                    if event.host_seq > high { break; }
                    position = event.host_seq;
                    write_line(&mut writer, &event_notification(event, subscription_id)?).await?;
                    finished = false;
                }
                if finished || position >= high {
                    cursor = live_cursor;
                    write_line(&mut writer, &Notification::new(methods::NOTIFY_REPLAY_COMPLETE, json!({"subscription_id": subscription_id, "after_host_seq": high}))?).await?;
                } else {
                    replay = Some((position, high, live_cursor));
                }
            }
            event = async { match subscription.as_mut() { Some(receiver) => receiver.recv().await, None => std::future::pending().await } }, if replay.is_none() => {
                match event {
                    Ok(event) if event.host_seq > cursor => {
                        cursor = event.host_seq;
                        write_line(&mut writer, &event_notification(event, subscription_id)?).await?;
                    }
                    Ok(_) => {},
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        let _ = write_line(&mut writer, &Notification::new(methods::NOTIFY_LAGGED, methods::LaggedParams { missed, subscription_id })?).await;
                        break;
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
    Ok(())
}

async fn dispatch(core: &Core, request: Request, started_ms: i64) -> Response {
    let id = request.id;
    if matches!(request.method.as_str(), methods::THREAD_SEND | methods::THREAD_CREATE)
        && request.params.as_object().is_some_and(|params| {
            params
                .values()
                .any(|value| value.as_str().is_some_and(|text| text.len() > 1024 * 1024))
        })
    {
        return Response::err(
            id,
            ProtocolError::new(ErrorKind::InvalidParams).param("reason", "message_too_large"),
        );
    }
    let result: Result<Value, ProtocolError> = match request.method.as_str() {
        methods::WORKSPACE_LIST => core
            .readers()
            .execute(|conn| Ok(regia_storage::ReadStore::new(conn).workspaces()?))
            .await
            .map(|workspaces| json!(methods::WorkspaceListResult { workspaces }))
            .map_err(map_error),
        methods::WORKSPACE_CREATE => match serde_json::from_value::<methods::WorkspaceCreateParams>(request.params) {
            Ok(params) => {
                let path = std::path::Path::new(&params.path);
                if !path.is_absolute() || !path.is_dir() {
                    Err(ProtocolError::new(ErrorKind::WorkspaceNotFound).param("path", params.path))
                } else {
                    let path = match path.canonicalize() {
                        Ok(path) => path,
                        Err(_) => {
                            return Response::err(
                                id,
                                ProtocolError::new(ErrorKind::WorkspaceNotFound).param("path", params.path),
                            );
                        }
                    };
                    let Some(canonical_path) = path.to_str().map(str::to_owned) else {
                        return Response::err(
                            id,
                            ProtocolError::new(ErrorKind::InvalidParams).param("reason", "path_not_utf8"),
                        );
                    };
                    let name = params.name.unwrap_or_else(|| {
                        path.file_name()
                            .unwrap_or(path.as_os_str())
                            .to_string_lossy()
                            .into_owned()
                    });
                    if name.trim().is_empty() {
                        Err(ProtocolError::new(ErrorKind::InvalidParams).param("reason", "empty_name"))
                    } else {
                        let workspace = methods::WorkspaceInfo {
                            workspace_id: regia_protocol::ids::WorkspaceId::new(),
                            name,
                            path: canonical_path,
                            created_ms: std::time::SystemTime::now()
                                .duration_since(std::time::UNIX_EPOCH)
                                .unwrap_or_default()
                                .as_millis()
                                .min(i64::MAX as u128) as i64,
                        };
                        core.store()
                            .execute(move |store| store.create_workspace(&workspace))
                            .await
                            .map(|workspace| json!(workspace))
                            .map_err(map_error)
                    }
                }
            }
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::WORKSPACE_RENAME => match serde_json::from_value::<methods::WorkspaceRenameParams>(request.params) {
            Ok(params) if !params.name.trim().is_empty() => core
                .store()
                .execute(move |store| store.rename_workspace(params.workspace_id, &params.name))
                .await
                .map(|updated| json!({"updated": updated}))
                .map_err(map_error),
            _ => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::WORKSPACE_REMOVE => match serde_json::from_value::<methods::WorkspaceRef>(request.params) {
            Ok(params) => core
                .store()
                .execute(move |store| store.remove_workspace(params.workspace_id))
                .await
                .map(|removed| json!({"removed": removed}))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::DAEMON_STATUS => core
            .readers()
            .execute(|conn| {
                let store = regia_storage::ReadStore::new(conn);
                Ok((store.last_host_seq()?, store.threads()?))
            })
            .await
            .map(|(last_host_seq, threads)| {
                json!(regia_protocol::methods::DaemonStatus {
                    host_id: core.host_id(),
                    daemon_version: env!("CARGO_PKG_VERSION").into(),
                    pid: std::process::id(),
                    started_ms,
                    last_host_seq,
                    running_threads: threads.iter().filter(|thread| thread.active_turn.is_some()).count() as u32,
                    active_subscriptions: core.store().subscriber_count(),
                })
            })
            .map_err(map_error),
        methods::THREAD_CREATE => match serde_json::from_value::<ThreadCreateParams>(request.params) {
            Ok(params) => {
                let provider = params.provider.clone();
                core.create_command(params)
                    .await
                    .map(|result| json!(result))
                    .map_err(|error| {
                        let err = map_error(error);
                        if err.kind == ErrorKind::ProviderUnavailable {
                            err.param("provider", provider)
                        } else {
                            err
                        }
                    })
            }
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::SETTINGS_GET => core
            .store()
            .execute(|store| store.auto_title_enabled())
            .await
            .map(|enabled| json!({"enabled":enabled}))
            .map_err(map_error),
        methods::SETTINGS_AUTO_TITLE => match serde_json::from_value::<methods::AutoTitleSettings>(request.params) {
            Ok(params) => core
                .store()
                .execute(move |store| store.set_auto_title_enabled(params.enabled))
                .await
                .map(|()| json!({"enabled":params.enabled}))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::THREAD_RENAME => match serde_json::from_value::<methods::ThreadRenameParams>(request.params) {
            Ok(params) => core
                .update_thread(params.command_id, params.thread_id, Some(params.title), false)
                .await
                .map(|()| json!({}))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::THREAD_ARCHIVE => match serde_json::from_value::<methods::ThreadArchiveParams>(request.params) {
            Ok(params) => core
                .update_thread(params.command_id, params.thread_id, None, true)
                .await
                .map(|()| json!({}))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::THREAD_SEND => match serde_json::from_value::<ThreadSendParams>(request.params) {
            Ok(params) => core
                .send_command(params)
                .await
                .map(|result| json!(result))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::TURN_CANCEL => match serde_json::from_value::<TurnCancelParams>(request.params) {
            Ok(params) => core
                .cancel_command(params)
                .await
                .map(|result| json!(result))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::PERMISSION_RESPOND => match serde_json::from_value::<PermissionRespondParams>(request.params) {
            Ok(params) => core
                .permission_command(params)
                .await
                .map(|result| json!(result))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::PROVIDER_LIST => Ok(json!({"providers": core.provider_list().await})),
        methods::THREAD_LIST => {
            let params: methods::ThreadListParams = if request.params.is_null() {
                Default::default()
            } else {
                match serde_json::from_value(request.params) {
                    Ok(params) => params,
                    Err(_) => return Response::err(id, ProtocolError::new(ErrorKind::InvalidParams)),
                }
            };
            core.readers()
                .execute(move |conn| {
                    Ok(regia_storage::ReadStore::new(conn).threads_including_archived(params.include_archived)?)
                })
                .await
                .map(|threads| json!(ThreadListResult { threads }))
                .map_err(map_error)
        }
        methods::THREAD_GET => match serde_json::from_value::<ThreadRef>(request.params) {
            Ok(params) => match core
                .readers()
                .execute(move |conn| Ok(regia_storage::ReadStore::new(conn).thread(params.thread_id)?))
                .await
            {
                Ok(Some(thread)) => Ok(json!(thread)),
                Ok(None) => Err(ProtocolError::not_found("thread", params.thread_id)),
                Err(err) => Err(map_error(err)),
            },
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        methods::EVENTS_PAGE => match serde_json::from_value::<EventsPageParams>(request.params) {
            Ok(params) => core
                .readers()
                .execute(move |conn| {
                    Ok(regia_storage::ReadStore::new(conn).thread_events(
                        params.thread_id,
                        params.from_seq,
                        params.limit,
                    )?)
                })
                .await
                .map(|page| json!(page))
                .map_err(map_error),
            Err(_) => Err(ProtocolError::new(ErrorKind::InvalidParams)),
        },
        _ => Err(ProtocolError::new(ErrorKind::MethodNotFound).param("method", request.method)),
    };
    match result {
        Ok(value) => Response::ok(id, value).expect("JSON value serializes"),
        Err(err) => Response::err(id, err),
    }
}

fn map_error(err: anyhow::Error) -> ProtocolError {
    if let Some(err) = err.downcast_ref::<regia_core::CommandOutcomeUnknown>() {
        return ProtocolError::new(ErrorKind::Internal)
            .param("reason", "command_outcome_unknown")
            .param("command_id", err.command_id.clone());
    }
    if let Some(err) = err.downcast_ref::<ProtocolError>() {
        return err.clone();
    }
    if let Some(err) = err.downcast_ref::<regia_providers::ProviderError>() {
        return err.clone().into();
    }
    if let Some(err) = err.downcast_ref::<regia_storage::StorageError>() {
        return match err {
            regia_storage::StorageError::ThreadNotFound(id) => ProtocolError::not_found("thread", id),
            regia_storage::StorageError::TurnNotFound(id) => ProtocolError::not_found("turn", id),
            regia_storage::StorageError::PermissionRequestNotFound(id) => {
                ProtocolError::not_found("permission_request", id)
            }
            regia_storage::StorageError::TurnInProgress(id) => {
                ProtocolError::new(ErrorKind::TurnInProgress).param("thread_id", id.to_string())
            }
            regia_storage::StorageError::CommandIdConflict {
                command_id,
                requested,
                stored,
            } => ProtocolError::new(ErrorKind::CommandIdConflict)
                .param("command_id", command_id.clone())
                .param("method", requested.clone())
                .param("stored_method", stored.clone()),
            _ => ProtocolError::new(ErrorKind::Internal),
        };
    }
    ProtocolError::new(ErrorKind::Internal)
}

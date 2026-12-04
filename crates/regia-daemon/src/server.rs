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
    let mut requests = tokio::task::JoinSet::new();
    let mut read_open = true;
    loop {
        if !read_open && requests.is_empty() {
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
                    let result = HelloResult { protocol: ProtocolVersion::CURRENT, daemon_version: env!("CARGO_PKG_VERSION").into(), host_id: core.host_id(), capabilities: vec![] };
                    write_line(&mut writer, &Response::ok(request.id, result)?).await?;
                    continue;
                }
                if request.method == methods::EVENTS_SUBSCRIBE {
                    let params: EventsSubscribeParams = match serde_json::from_value(request.params) {
                        Ok(params) => params,
                        Err(_) => { write_line(&mut writer, &error(request.id, ErrorKind::InvalidParams)).await?; continue; }
                    };
                    let receiver = core.subscribe();
                    let high = core.readers().execute(|conn| Ok(regia_storage::ReadStore::new(conn).last_host_seq()?)).await?;
                    let mut position = params.after_host_seq.unwrap_or(high).min(high);
                    let mut count = 0;
                    if params.after_host_seq.is_some_and(|seq| seq <= i64::MAX as u64) {
                        loop {
                            let page = core.readers().execute(move |conn| Ok(regia_storage::ReadStore::new(conn).events_after(position, 256)?)).await?;
                            let mut finished = true;
                            for event in page {
                                if event.host_seq > high { break; }
                                position = event.host_seq;
                                count += 1;
                                write_line(&mut writer, &Notification::new(methods::NOTIFY_EVENT, event)?).await?;
                                finished = false;
                            }
                            if finished || position >= high { break; }
                        }
                    }
                    cursor = params.after_host_seq.filter(|seq| *seq <= i64::MAX as u64).unwrap_or(high).max(high);
                    subscription = Some(receiver);
                    write_line(&mut writer, &Response::ok(request.id, EventsSubscribeResult { after_host_seq: cursor, replayed: count })?).await?;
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
            event = async { match subscription.as_mut() { Some(receiver) => receiver.recv().await, None => std::future::pending().await } } => {
                match event {
                    Ok(event) if event.host_seq > cursor => {
                        cursor = event.host_seq;
                        write_line(&mut writer, &Notification::new(methods::NOTIFY_EVENT, event)?).await?;
                    }
                    Ok(_) => {},
                    Err(broadcast::error::RecvError::Lagged(missed)) => {
                        let _ = write_line(&mut writer, &Notification::new(methods::NOTIFY_LAGGED, json!({"missed": missed}))?).await;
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
    let result: Result<Value, ProtocolError> = match request.method.as_str() {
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
        methods::THREAD_LIST => core
            .readers()
            .execute(|conn| Ok(regia_storage::ReadStore::new(conn).threads()?))
            .await
            .map(|threads| json!(ThreadListResult { threads }))
            .map_err(map_error),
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

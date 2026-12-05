use anyhow::{Context, Result, bail};
use regia_client::{Client, Transport};
use regia_protocol::{
    event::EventPayload,
    ids::{CommandId, PermissionRequestId, ThreadId, TurnId, Uuid},
    methods,
};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    path::PathBuf,
};

fn output(value: &Value, json_mode: bool) -> Result<()> {
    if json_mode {
        println!("{}", serde_json::to_string(value)?);
    } else {
        println!("{}", serde_json::to_string_pretty(value)?);
    }
    Ok(())
}
#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        if let Some(regia_client::Error::Protocol(protocol)) = error.downcast_ref::<regia_client::Error>() {
            eprintln!(
                "{}",
                serde_json::to_value(protocol.kind)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unknown".into())
            );
        } else {
            eprintln!("{error:#}");
        }
        std::process::exit(1);
    }
}
async fn run() -> Result<()> {
    let mut input = std::env::args().skip(1);
    let mut args = Vec::new();
    let mut json_mode = false;
    let mut socket = None;
    let mut connect = None;
    let mut argv = Vec::new();
    while let Some(arg) = input.next() {
        match arg.as_str() {
            "--" => {
                args.push(arg);
                args.extend(input);
                break;
            }
            "--json" => json_mode = true,
            "--socket" => socket = Some(input.next().context("missing --socket value")?),
            "--connect-cmd" => connect = Some(input.next().context("missing --connect-cmd value")?),
            "--connect-argv" => argv.push(input.next().context("missing --connect-argv value")?),
            "--provider" | "--cwd" | "--workspace" | "--name" | "--model" | "--effort" | "--permission-mode"
            | "--title" | "--after" | "--thread" => {
                let value = input.next().with_context(|| format!("missing {arg} value"))?;
                args.push(arg);
                args.push(value);
            }
            _ => args.push(arg),
        }
    }
    if usize::from(socket.is_some()) + usize::from(connect.is_some()) + usize::from(!argv.is_empty()) > 1 {
        bail!("--socket, --connect-cmd and --connect-argv cannot be combined");
    }
    let transport = if let Some(socket) = socket {
        Transport::Unix(PathBuf::from(socket))
    } else if let Some(connect) = connect {
        Transport::Stdio {
            program: "sh".into(),
            args: vec!["-c".into(), connect],
        }
    } else if !argv.is_empty() {
        Transport::Stdio {
            program: argv.remove(0),
            args: argv,
        }
    } else {
        Transport::default_socket()?
    };
    let client = Client::new(transport);
    let command_scope = (args.first().cloned(), args.get(1).cloned());
    let mut no_follow = false;
    let (
        mut after,
        mut thread_filter,
        mut provider,
        mut cwd,
        mut title,
        mut workspace,
        mut name,
        mut model,
        mut effort,
        mut permission_mode,
    ) = (None, None, None, None, None, None, None, None, None, None);
    let mut positional = Vec::new();
    let mut args_iter = args.into_iter();
    positional.extend(args_iter.by_ref().take(2));
    while let Some(arg) = args_iter.next() {
        if arg == "--" {
            positional.extend(args_iter);
            break;
        }
        match (command_scope.0.as_deref(), command_scope.1.as_deref(), arg.as_str()) {
            (Some("thread"), Some("new"), "--model") | (Some("thread"), Some("send"), "--model") => {
                model = Some(args_iter.next().context("missing --model value")?)
            }
            (Some("thread"), Some("new"), "--effort") | (Some("thread"), Some("send"), "--effort") => {
                effort = Some(args_iter.next().context("missing --effort value")?)
            }
            (Some("thread"), Some("new"), "--permission-mode")
            | (Some("thread"), Some("send"), "--permission-mode") => {
                permission_mode = Some(args_iter.next().context("missing --permission-mode value")?)
            }
            (Some("thread"), Some("send"), "--no-follow") => no_follow = true,
            (Some("thread"), Some("new"), "--provider") => {
                provider = Some(args_iter.next().context("missing --provider value")?)
            }
            (Some("thread"), Some("new"), "--cwd") => cwd = Some(args_iter.next().context("missing --cwd value")?),
            (Some("thread"), Some("new"), "--workspace") => {
                workspace = Some(args_iter.next().context("missing --workspace value")?)
            }
            (Some("workspace"), Some("new"), "--name") => {
                name = Some(args_iter.next().context("missing --name value")?)
            }
            (Some("thread"), Some("new"), "--title") => {
                title = Some(args_iter.next().context("missing --title value")?)
            }
            (Some("events"), Some("tail"), "--after") => {
                after = Some(args_iter.next().context("missing --after value")?.parse::<u64>()?)
            }
            (Some("events"), Some("tail"), "--thread") => {
                thread_filter = Some(ThreadId(Uuid::parse_str(
                    &args_iter.next().context("missing --thread value")?,
                )?))
            }
            _ => positional.push(arg),
        }
    }
    let args = positional;
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let command = CommandId::new();
    match a.as_slice() {
        ["daemon", "status"] => call(&client, methods::DAEMON_STATUS, json!({}), json_mode).await?,
        ["daemon", "stop"] => call(&client, methods::DAEMON_SHUTDOWN, json!({}), json_mode).await?,
        ["workspace", "list"] => call(&client, methods::WORKSPACE_LIST, json!({}), json_mode).await?,
        ["workspace", "new", path] => {
            let path = std::fs::canonicalize(path).context("workspace directory does not exist")?;
            if !path.is_dir() {
                bail!("workspace path is not a directory");
            }
            call(
                &client,
                methods::WORKSPACE_CREATE,
                json!({"path":path.to_string_lossy(),"name":name}),
                json_mode,
            )
            .await?;
        }
        ["thread", "new"] => {
            if workspace.is_some() && cwd.is_some() {
                bail!("--workspace and --cwd cannot be combined");
            }
            let cwd = if let Some(selected) = workspace {
                let result: methods::WorkspaceListResult = client.request(methods::WORKSPACE_LIST, &json!({})).await?;
                let matches: Vec<_> = result
                    .workspaces
                    .into_iter()
                    .filter(|item| item.workspace_id.to_string() == selected || item.name == selected)
                    .collect();
                if matches.len() != 1 {
                    bail!("workspace must match exactly one ID or name");
                }
                matches.into_iter().next().unwrap().path
            } else {
                cwd.context("missing --workspace or --cwd")?
            };
            if (model.is_some() || effort.is_some())
                && !client
                    .hello()
                    .await?
                    .capabilities
                    .iter()
                    .any(|capability| capability == "agent_selection")
            {
                bail!("daemon does not support model or effort selection");
            }
            if permission_mode.is_some()
                && !client
                    .hello()
                    .await?
                    .capabilities
                    .iter()
                    .any(|capability| capability == "permission_modes")
            {
                bail!("daemon does not support permission mode selection");
            }
            call(&client, methods::THREAD_CREATE, json!({"command_id":command,"provider":provider.context("missing --provider")?,"cwd":cwd,"title":title,"model":model,"effort":effort,"permission_mode":permission_mode}), json_mode).await?;
        }
        ["thread", "rename", id, title] => {
            call(
                &client,
                methods::THREAD_RENAME,
                json!({"command_id":command,"thread_id":ThreadId(Uuid::parse_str(id)?),"title":title}),
                json_mode,
            )
            .await?
        }
        ["thread", "archive", id] => {
            call(
                &client,
                methods::THREAD_ARCHIVE,
                json!({"command_id":command,"thread_id":ThreadId(Uuid::parse_str(id)?)}),
                json_mode,
            )
            .await?
        }
        ["thread", "list"] => call(&client, methods::THREAD_LIST, json!({}), json_mode).await?,
        ["thread", "show", id] => {
            call(
                &client,
                methods::THREAD_GET,
                json!({"thread_id":ThreadId(Uuid::parse_str(id)?)}),
                json_mode,
            )
            .await?
        }
        ["thread", "cancel", id] => {
            call(
                &client,
                methods::TURN_CANCEL,
                json!({"command_id":command,"thread_id":ThreadId(Uuid::parse_str(id)?)}),
                json_mode,
            )
            .await?
        }
        ["permission", "respond", thread, request, decision] => {
            let decision = match *decision {
                "allow" => "allow",
                "allow-session" => "allow_for_session",
                "deny" => "deny",
                _ => bail!("invalid permission decision"),
            };
            call(&client, methods::PERMISSION_RESPOND, json!({"command_id":command,"thread_id":ThreadId(Uuid::parse_str(thread)?),"request_id":PermissionRequestId(Uuid::parse_str(request)?),"decision":decision}), json_mode).await?;
        }
        ["thread", "send", id, text] => {
            if (model.is_some() || effort.is_some())
                && !client
                    .hello()
                    .await?
                    .capabilities
                    .iter()
                    .any(|capability| capability == "agent_selection")
            {
                bail!("daemon does not support model or effort selection");
            }
            if permission_mode.is_some()
                && !client
                    .hello()
                    .await?
                    .capabilities
                    .iter()
                    .any(|capability| capability == "permission_modes")
            {
                bail!("daemon does not support permission mode selection");
            }
            let id = ThreadId(Uuid::parse_str(id)?);
            let mut subscription = if no_follow {
                None
            } else {
                Some(client.subscribe(None).await?)
            };
            let result: Value = client
                .request(
                    methods::THREAD_SEND,
                    &json!({"command_id":command,"thread_id":id,"text":text,"model":model,"effort":effort,"permission_mode":permission_mode}),
                )
                .await?;
            if no_follow || json_mode {
                output(&result, json_mode)?;
            }
            if let Some(ref mut stream) = subscription {
                let turn = TurnId(Uuid::parse_str(result["turn_id"].as_str().context("missing turn id")?)?);
                loop {
                    let event = stream.next().await?;
                    if event.thread_id != id || event.turn_id != Some(turn) {
                        continue;
                    }
                    if json_mode {
                        output(&serde_json::to_value(&event)?, true)?;
                    } else if let EventPayload::TextDelta { text } = &event.event.payload {
                        print!("{text}");
                        io::stdout().flush()?;
                    }
                    if matches!(event.event.payload, EventPayload::TurnEnd { .. }) {
                        if !json_mode {
                            println!();
                        }
                        break;
                    }
                }
            }
        }
        ["events", "tail"] => {
            let mut stream = client.subscribe(after).await?;
            loop {
                let event = stream.next().await?;
                if thread_filter.is_none_or(|id| id == event.thread_id) {
                    output(&serde_json::to_value(event)?, json_mode)?;
                }
            }
        }
        _ => bail!(
            "usage: regia [--json] [--socket PATH | --connect-cmd CMD] daemon status|stop | workspace new|list | thread new|list|show|send|cancel | permission respond | events tail"
        ),
    }
    Ok(())
}
async fn call(client: &Client, method: &str, params: Value, json_mode: bool) -> Result<()> {
    let result: Value = client.request(method, &params).await?;
    output(&result, json_mode)
}

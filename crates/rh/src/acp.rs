use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{self, schema as acp};
use agent_client_protocol::{Agent, Client, Error as AcpError, ErrorCode, Stdio};
use anyhow::Result;
use rholet_client::{Endpoint, Live, RpcClient};
use rholet_protocol::{
    Approval, Block, CallId, ChatMessage, Decision, DeltaKind, Elicitation, ElicitationAction,
    ElicitationMode, ErrorObject, Event, EventEnvelope, Notice, NoticeLevel, Role, SessionState,
    SessionStatus, Snapshot, ToolRun, ToolStatus, TurnOutcome,
    method::{self, CommandInfo, notification, session},
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Mutex as AsyncMutex, watch};

type BridgeResult<T> = std::result::Result<T, AcpError>;

#[derive(Clone)]
pub struct Bridge {
    endpoint: Endpoint,
    sessions: Arc<AsyncMutex<HashMap<String, Arc<SessionHandle>>>>,
    client_capabilities: Arc<Mutex<acp::ClientCapabilities>>,
    cancels: Arc<Mutex<HashMap<String, u64>>>,
}

struct SessionHandle {
    id: String,
    rpc: RpcClient,
    seq: watch::Sender<u64>,
    model: Mutex<Option<String>>,
    /// Unknown when the tools run on a remote.
    home: Option<PathBuf>,
}

#[derive(Clone, Copy)]
struct ToolFolders<'a> {
    cwd: &'a str,
    home: Option<&'a Path>,
}

impl SessionHandle {
    fn current_model(&self) -> Option<String> {
        self.model.lock().expect("model mutex poisoned").clone()
    }

    fn tool_folders<'a>(&'a self, snapshot: &'a Snapshot) -> ToolFolders<'a> {
        ToolFolders {
            cwd: &snapshot.state.meta.cwd,
            home: self.home.as_deref(),
        }
    }

    fn set_model(&self, model: Option<String>) {
        *self.model.lock().expect("model mutex poisoned") = model;
    }
}

pub async fn run(endpoint: Endpoint) -> Result<()> {
    let bridge = Bridge {
        endpoint,
        sessions: Arc::new(AsyncMutex::new(HashMap::new())),
        client_capabilities: Arc::new(Mutex::new(acp::ClientCapabilities::default())),
        cancels: Arc::new(Mutex::new(HashMap::new())),
    };

    Agent
        .v1()
        .name("rholet")
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::InitializeRequest, responder, _connection| {
                    respond(responder, bridge.initialize(request).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::NewSessionRequest, responder, connection| {
                    respond(responder, bridge.new_session(request, connection).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::LoadSessionRequest, responder, connection| {
                    respond(responder, bridge.load_session(request, connection).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::ResumeSessionRequest, responder, connection| {
                    respond(responder, bridge.resume_session(request, connection).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::ListSessionsRequest, responder, _connection| {
                    respond(responder, bridge.list_sessions(request).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::CloseSessionRequest, responder, _connection| {
                    respond(responder, bridge.close_session(request).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::DeleteSessionRequest, responder, _connection| {
                    respond(responder, bridge.delete_session(request).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::SetSessionTitleRequest, responder, connection| {
                    respond(responder, bridge.set_session_title(request, connection).await)
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::SetSessionConfigOptionRequest, responder, connection| {
                    respond(
                        responder,
                        bridge.set_session_config_option(request, connection).await,
                    )
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            {
                let bridge = bridge.clone();
                async move |request: acp::PromptRequest, responder, connection| {
                    let bridge = bridge.clone();
                    let prompt_connection = connection.clone();
                    let cancels = bridge.cancel_count(&request.session_id.0);
                    connection.spawn(async move {
                        respond(
                            responder,
                            bridge.prompt(request, prompt_connection, cancels).await,
                        )
                    })?;
                    Ok(())
                }
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_notification(
            {
                let bridge = bridge.clone();
                async move |notification: acp::CancelNotification, _connection| {
                    bridge.cancel(notification).await
                }
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .connect_to(Stdio::new())
        .await?;
    Ok(())
}

fn respond<T: agent_client_protocol::JsonRpcResponse>(
    responder: v1::Responder<T>,
    result: BridgeResult<T>,
) -> agent_client_protocol::Result<()> {
    match result {
        Ok(response) => responder.respond(response),
        Err(error) => responder.respond_with_error(error),
    }
}

fn internal(error: impl ToString) -> AcpError {
    AcpError::new(ErrorCode::INTERNAL_ERROR, error.to_string())
}

fn invalid(message: impl Into<String>) -> AcpError {
    AcpError::new(ErrorCode::INVALID_PARAMS, message.into())
}

fn rpc_error(error: ErrorObject, session_id: Option<&str>) -> AcpError {
    if error.code == ErrorObject::NOT_FOUND
        && let Some(session_id) = session_id
    {
        return acp::Error::session_not_found(session_id.to_owned()).into();
    }
    let mut converted = AcpError::new(ErrorCode::new(error.code as i32), error.message);
    converted.data = error.data;
    converted
}

async fn rpc_call<T: DeserializeOwned>(
    rpc: &RpcClient,
    method_name: &str,
    params: impl serde::Serialize,
    session_id: &str,
) -> BridgeResult<T> {
    rpc.call(method_name, params)
        .await
        .map_err(|error| rpc_error(error, Some(session_id)))
}

impl Bridge {
    async fn initialize(&self, request: acp::InitializeRequest) -> BridgeResult<acp::InitializeResponse> {
        *self
            .client_capabilities
            .lock()
            .expect("client capabilities mutex poisoned") = request.client_capabilities;
        let capabilities = acp::AgentCapabilities::new()
            .load_session(true)
            .prompt_capabilities(acp::PromptCapabilities::new().image(true).embedded_context(true))
            .session_capabilities(
                acp::SessionCapabilities::new()
                    .list(acp::SessionListCapabilities::new())
                    .delete(acp::SessionDeleteCapabilities::new())
                    .title(acp::SessionTitleCapabilities::new())
                    .resume(acp::SessionResumeCapabilities::new())
                    .close(acp::SessionCloseCapabilities::new()),
            );
        Ok(acp::InitializeResponse::new(ProtocolVersion::V1)
            .agent_capabilities(capabilities)
            .agent_info(acp::Implementation::new("rholet", env!("CARGO_PKG_VERSION")).title("Rholet")))
    }

    async fn new_session(
        &self,
        request: acp::NewSessionRequest,
        connection: v1::ConnectionTo<Client>,
    ) -> BridgeResult<acp::NewSessionResponse> {
        let initial_model = validate_setup(
            &request.mcp_servers,
            &request.additional_directories,
            request.system_prompt.is_some(),
            &request.config_options,
        )?;
        let cwd_path = self.normalize_new_cwd(&request.cwd)?;
        let cwd = cwd_path
            .to_str()
            .ok_or_else(|| invalid("cwd is not valid UTF-8"))?
            .to_owned();
        let broker = self.endpoint.connect().await.map_err(internal)?;
        let session_id = broker
            .create(method::CreateParams {
                cwd: Some(cwd),
                model: initial_model,
                effort: None,
                model_from_config: None,
                effort_from_config: None,
                title: None,
                parent: None,
            })
            .await
            .map_err(|error| rpc_error(error, None))?;
        let (handle, snapshot) = self
            .attach(session_id.as_str(), connection.clone(), false)
            .await?;
        send_commands(&handle, connection.clone());
        send_model_options(&handle, connection);
        let config_options = build_model_config_options(snapshot.state.meta.model.as_deref(), Vec::new());
        let mut response = acp::NewSessionResponse::new(handle.id.clone());
        if !config_options.is_empty() {
            response = response.config_options(config_options);
        }
        Ok(response)
    }

    async fn load_session(
        &self,
        request: acp::LoadSessionRequest,
        connection: v1::ConnectionTo<Client>,
    ) -> BridgeResult<acp::LoadSessionResponse> {
        let initial_model = validate_setup(
            &request.mcp_servers,
            &request.additional_directories,
            request.system_prompt.is_some(),
            &request.config_options,
        )?;
        let id = request.session_id.0.as_ref();
        self.validate_existing_session(id, &request.cwd).await?;
        let (handle, snapshot) = self.attach(id, connection.clone(), true).await?;
        let current_model = if let Some(model) = initial_model {
            rpc_call::<Value>(&handle.rpc, session::UPDATE, json!({"model": model}), id).await?;
            handle.set_model(Some(model.clone()));
            Some(model)
        } else {
            snapshot.state.meta.model
        };
        send_commands(&handle, connection.clone());
        send_model_options(&handle, connection);
        let config_options = build_model_config_options(current_model.as_deref(), Vec::new());
        let mut response = acp::LoadSessionResponse::new();
        if !config_options.is_empty() {
            response = response.config_options(config_options);
        }
        Ok(response)
    }

    async fn resume_session(
        &self,
        request: acp::ResumeSessionRequest,
        connection: v1::ConnectionTo<Client>,
    ) -> BridgeResult<acp::ResumeSessionResponse> {
        let initial_model = validate_setup(
            &request.mcp_servers,
            &request.additional_directories,
            request.system_prompt.is_some(),
            &request.config_options,
        )?;
        let id = request.session_id.0.as_ref();
        self.validate_existing_session(id, &request.cwd).await?;
        let (handle, snapshot) = self.attach(id, connection.clone(), false).await?;
        let current_model = if let Some(model) = initial_model {
            rpc_call::<Value>(&handle.rpc, session::UPDATE, json!({"model": model}), id).await?;
            handle.set_model(Some(model.clone()));
            Some(model)
        } else {
            snapshot.state.meta.model
        };
        send_commands(&handle, connection.clone());
        send_model_options(&handle, connection);
        let config_options = build_model_config_options(current_model.as_deref(), Vec::new());
        let mut response = acp::ResumeSessionResponse::new();
        if !config_options.is_empty() {
            response = response.config_options(config_options);
        }
        Ok(response)
    }

    async fn list_sessions(
        &self,
        request: acp::ListSessionsRequest,
    ) -> BridgeResult<acp::ListSessionsResponse> {
        if request.cursor.is_some() {
            return Err(invalid("unexpected session list cursor"));
        }
        let cwd = request
            .cwd
            .as_deref()
            .map(|cwd| self.normalize_cwd(cwd))
            .transpose()?;
        let broker = self.endpoint.connect().await.map_err(internal)?;
        let summaries = broker.list().await.map_err(|error| rpc_error(error, None))?;
        let sessions = summaries
            .into_iter()
            .filter(|summary| {
                cwd.as_ref()
                    .is_none_or(|cwd| std::path::Path::new(&summary.meta.cwd) == cwd)
            })
            .map(|summary| {
                acp::SessionInfo::new(summary.meta.id.to_string(), summary.meta.cwd).title(summary.meta.title)
            })
            .collect();
        let mut response = acp::ListSessionsResponse::new(sessions);
        response.next_cursor = None;
        Ok(response)
    }

    async fn close_session(
        &self,
        request: acp::CloseSessionRequest,
    ) -> BridgeResult<acp::CloseSessionResponse> {
        let id = request.session_id.0.as_ref();
        let broker = self.endpoint.connect().await.map_err(internal)?;
        let summaries = broker.list().await.map_err(|error| rpc_error(error, None))?;
        let Some(summary) = summaries.iter().find(|summary| summary.meta.id.as_str() == id) else {
            return Err(acp::Error::session_not_found(id.to_owned()).into());
        };
        if summary.status != SessionStatus::Stopped {
            let connection = broker
                .attach(id)
                .await
                .map_err(|error| rpc_error(error, Some(id)))?;
            let _: Value =
                rpc_call(&connection.rpc, session::CANCEL, json!({"clear_queue": true}), id).await?;
            let wait = rpc_call::<method::WaitResult>(
                &connection.rpc,
                session::WAIT,
                method::WaitParams { prompt_id: None },
                id,
            );
            let _ = tokio::time::timeout(Duration::from_secs(5), wait).await;
        }
        let broker = self.endpoint.connect().await.map_err(internal)?;
        broker
            .stop(id)
            .await
            .map_err(|error| rpc_error(error, Some(id)))?;
        self.sessions.lock().await.remove(id);
        Ok(acp::CloseSessionResponse::new())
    }

    async fn delete_session(
        &self,
        request: acp::DeleteSessionRequest,
    ) -> BridgeResult<acp::DeleteSessionResponse> {
        let id = request.session_id.0.as_ref();
        let broker = self.endpoint.connect().await.map_err(internal)?;
        broker
            .delete(id)
            .await
            .map_err(|error| rpc_error(error, Some(id)))?;
        self.sessions.lock().await.remove(id);
        Ok(acp::DeleteSessionResponse::new())
    }

    async fn set_session_title(
        &self,
        request: acp::SetSessionTitleRequest,
        connection: v1::ConnectionTo<Client>,
    ) -> BridgeResult<acp::SetSessionTitleResponse> {
        let id = request.session_id.0.as_ref();
        let title = request.title.clone();
        if title.trim().is_empty() {
            return Err(invalid("the session title is empty"));
        }
        let (handle, _snapshot) = self.attach(id, connection, false).await?;
        rpc_call::<Value>(&handle.rpc, session::UPDATE, json!({"title": title}), id).await?;
        Ok(acp::SetSessionTitleResponse::new(title))
    }

    async fn set_session_config_option(
        &self,
        request: acp::SetSessionConfigOptionRequest,
        connection: v1::ConnectionTo<Client>,
    ) -> BridgeResult<acp::SetSessionConfigOptionResponse> {
        if request.config_id.0.as_ref() != "model" {
            return Err(invalid(format!(
                "unsupported session config option: {}",
                request.config_id
            )));
        }
        let model = request
            .value
            .as_value_id()
            .ok_or_else(|| invalid("the model config option must be a string"))?
            .0
            .to_string();
        let id = request.session_id.0.as_ref();
        let (handle, _snapshot) = self.attach(id, connection.clone(), false).await?;
        if model.is_empty() {
            if handle.current_model().is_some() {
                return Err(invalid("a model is written as provider/model"));
            }
            send_model_options(&handle, connection);
            let unset = vec![unset_model_config_option()];
            return Ok(acp::SetSessionConfigOptionResponse::new(unset));
        }
        rpc_call::<Value>(&handle.rpc, session::UPDATE, json!({"model": model}), id).await?;
        handle.set_model(Some(model.clone()));
        send_model_options(&handle, connection);
        let config_options = build_model_config_options(Some(&model), Vec::new());
        Ok(acp::SetSessionConfigOptionResponse::new(config_options))
    }

    async fn prompt(
        &self,
        request: acp::PromptRequest,
        connection: v1::ConnectionTo<Client>,
        cancels: u64,
    ) -> BridgeResult<acp::PromptResponse> {
        let id = request.session_id.0.as_ref();
        let (handle, _snapshot) = self.attach(id, connection.clone(), false).await?;
        let (text, images) = prompt_input(request.prompt)?;
        if self.cancel_count(id) != cancels {
            return Ok(acp::PromptResponse::new(acp::StopReason::Cancelled));
        }
        let result: method::PromptResult = match rpc_call(
            &handle.rpc,
            session::PROMPT,
            method::PromptParams { text, images },
            id,
        )
        .await
        {
            Ok(result) => result,
            Err(error)
                if error.code == ErrorCode::new(ErrorObject::CONFLICT as i32)
                    && error.message == "the prompt was cancelled" =>
            {
                return Ok(acp::PromptResponse::new(acp::StopReason::Cancelled));
            }
            Err(error) => return Err(error),
        };
        let (prompt_id, command_text) = match result {
            method::PromptResult::Queued { prompt_id } => (Some(prompt_id), None),
            method::PromptResult::Command { output, .. } => (None, Some(output)),
        };
        if let Some(output) = command_text {
            send_message_chunk(&connection, id, Role::Assistant, &output)?;
            return Ok(acp::PromptResponse::new(acp::StopReason::EndTurn));
        }
        let wait: method::WaitResult =
            rpc_call(&handle.rpc, session::WAIT, method::WaitParams { prompt_id }, id).await?;
        let snapshot: Snapshot = rpc_call(&handle.rpc, session::GET, json!({}), id).await?;
        wait_for_seq(&handle, snapshot.seq).await;
        match wait.outcome {
            Some(TurnOutcome::Completed) => Ok(acp::PromptResponse::new(acp::StopReason::EndTurn)),
            Some(TurnOutcome::Cancelled) => Ok(acp::PromptResponse::new(acp::StopReason::Cancelled)),
            Some(TurnOutcome::Incomplete { reason }) => match reason.as_str() {
                "max_tokens" => Ok(acp::PromptResponse::new(acp::StopReason::MaxTokens)),
                "max_steps" => Ok(acp::PromptResponse::new(acp::StopReason::MaxTurnRequests)),
                _ => Err(internal(format!("the turn is incomplete: {reason}"))),
            },
            Some(TurnOutcome::Interrupted) => Err(internal("the turn was interrupted")),
            Some(TurnOutcome::Failed { error }) => Err(internal(error)),
            None => Err(internal("the turn ended without an outcome")),
        }
    }

    fn cancel_count(&self, id: &str) -> u64 {
        let cancels = self.cancels.lock().expect("cancels mutex poisoned");
        cancels.get(id).copied().unwrap_or_default()
    }

    async fn cancel(&self, notification: acp::CancelNotification) -> agent_client_protocol::Result<()> {
        let id = notification.session_id.0.to_string();
        *self
            .cancels
            .lock()
            .expect("cancels mutex poisoned")
            .entry(id.clone())
            .or_default() += 1;
        let handle = { self.sessions.lock().await.get(&id).cloned() };
        if let Some(handle) = handle {
            let _: Value = rpc_call(&handle.rpc, session::CANCEL, json!({"clear_queue": true}), &id).await?;
        }
        Ok(())
    }

    fn normalize_cwd(&self, cwd: &std::path::Path) -> BridgeResult<std::path::PathBuf> {
        if !cwd.is_absolute() {
            return Err(invalid("cwd must be an absolute path"));
        }
        if !matches!(self.endpoint, Endpoint::Local(_)) {
            return Ok(cwd.to_path_buf());
        }
        Ok(std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf()))
    }

    fn normalize_new_cwd(&self, cwd: &std::path::Path) -> BridgeResult<std::path::PathBuf> {
        let normalized = self.normalize_cwd(cwd)?;
        if matches!(self.endpoint, Endpoint::Local(_)) && !normalized.is_dir() {
            return Err(invalid(format!(
                "cwd does not name a directory: {}",
                cwd.display()
            )));
        }
        Ok(normalized)
    }

    async fn validate_existing_session(&self, id: &str, cwd: &std::path::Path) -> BridgeResult<()> {
        let broker = self.endpoint.connect().await.map_err(internal)?;
        let summaries = broker.list().await.map_err(|error| rpc_error(error, None))?;
        let Some(summary) = summaries.iter().find(|summary| summary.meta.id.as_str() == id) else {
            return Err(acp::Error::session_not_found(id.to_owned()).into());
        };
        let cwd = self.normalize_cwd(cwd)?;
        if std::path::Path::new(&summary.meta.cwd) != cwd {
            return Err(invalid(format!(
                "session cwd is {}, not {}",
                summary.meta.cwd,
                cwd.display()
            )));
        }
        Ok(())
    }

    async fn attach(
        &self,
        id: &str,
        connection: v1::ConnectionTo<Client>,
        replay: bool,
    ) -> BridgeResult<(Arc<SessionHandle>, Snapshot)> {
        if let Some(handle) = self.sessions.lock().await.get(id).cloned() {
            let snapshot: Snapshot = rpc_call(&handle.rpc, session::GET, json!({}), id).await?;
            if replay {
                replay_history(&handle, &snapshot, &connection).await?;
            }
            return Ok((handle, snapshot));
        }

        let broker = self.endpoint.connect().await.map_err(internal)?;
        let connection_to_session = broker
            .attach(id)
            .await
            .map_err(|error| rpc_error(error, Some(id)))?;
        let live = Live::subscribe(&connection_to_session.rpc)
            .await
            .map_err(|error| rpc_error(error, Some(id)))?;
        let snapshot = live.0.clone();
        let rholet_client::SessionConnection {
            id: _,
            rpc,
            notifications,
        } = connection_to_session;
        let (seq, _) = watch::channel(snapshot.seq);
        let handle = Arc::new(SessionHandle {
            id: id.to_owned(),
            rpc,
            seq,
            model: Mutex::new(snapshot.state.meta.model.clone()),
            home: match self.endpoint {
                Endpoint::Local(_) => std::env::home_dir(),
                _ => None,
            },
        });
        self.sessions.lock().await.insert(id.to_owned(), handle.clone());
        if replay {
            replay_history(&handle, &snapshot, &connection).await?;
        }
        tokio::spawn(forward_events(
            id.to_owned(),
            handle.clone(),
            notifications,
            live,
            connection.clone(),
            self.client_capabilities.clone(),
            self.sessions.clone(),
        ));
        for approval in &snapshot.state.approvals {
            spawn_permission(
                connection.clone(),
                id.to_owned(),
                approval.clone(),
                handle.rpc.clone(),
            );
        }
        for elicitation in &snapshot.state.elicitations {
            spawn_elicitation(
                connection.clone(),
                id.to_owned(),
                elicitation.clone(),
                handle.rpc.clone(),
                self.client_capabilities.clone(),
            );
        }
        Ok((handle, snapshot))
    }
}

async fn forward_events(
    id: String,
    handle: Arc<SessionHandle>,
    notifications: tokio::sync::mpsc::Receiver<rholet_client::Notification>,
    mut live: Live,
    connection: v1::ConnectionTo<Client>,
    client_capabilities: Arc<Mutex<acp::ClientCapabilities>>,
    sessions: Arc<AsyncMutex<HashMap<String, Arc<SessionHandle>>>>,
) {
    let mut notifications = notifications;
    while let Some(notification) = notifications.recv().await {
        if notification.method == notification::LAGGED {
            match Live::subscribe(&handle.rpc).await {
                Ok(fresh) => {
                    let old = std::mem::replace(&mut live, fresh);
                    handle.set_model(live.0.state.meta.model.clone());
                    let caught_up = missed_events(&old.0.state, &live.0.state)
                        .iter()
                        .try_for_each(|event| {
                            forward_event(&connection, &id, event, &live.0, &handle, &client_capabilities)
                        });
                    if let Err(error) = caught_up {
                        eprintln!("rh acp: cannot forward an update: {error}");
                        break;
                    }
                    handle.seq.send_replace(live.0.seq);
                }
                Err(_) => break,
            }
            continue;
        }
        if notification.method != notification::EVENT {
            continue;
        }
        let Ok(envelope) = serde_json::from_value::<EventEnvelope>(notification.params) else {
            continue;
        };
        if envelope.seq <= live.0.seq {
            continue;
        }
        live.apply(&envelope);
        handle.set_model(live.0.state.meta.model.clone());
        if let Err(error) = forward_event(
            &connection,
            &id,
            &envelope.event,
            &live.0,
            &handle,
            &client_capabilities,
        ) {
            eprintln!("rh acp: cannot forward an update: {error}");
            break;
        }
        handle.seq.send_replace(envelope.seq);
    }
    let mut sessions = sessions.lock().await;
    if sessions
        .get(&id)
        .is_some_and(|current| Arc::ptr_eq(current, &handle))
    {
        sessions.remove(&id);
    }
}

/// Events that lead a client from one state to a later one when the real ones were dropped.
fn missed_events(old: &SessionState, new: &SessionState) -> Vec<Event> {
    let mut events = Vec::new();
    if new.meta.title != old.meta.title || new.meta.model != old.meta.model {
        events.push(Event::SessionUpdated {
            title: new.meta.title.clone(),
            model: new.meta.model.clone(),
            effort: None,
            model_from_config: None,
            effort_from_config: None,
            clear_model: new.meta.model.is_none(),
            clear_effort: false,
        });
    }
    for run in &new.tools {
        if old.tool(&run.call_id).is_some_and(|known| known != run) {
            events.push(Event::ToolStatusChanged {
                call_id: run.call_id.clone(),
                status: run.status,
            });
        }
    }
    events.extend(missed_content(old, new));
    for notice in &new.notices {
        if !old.notices.iter().any(|known| known.id == notice.id) {
            events.push(Event::Notice {
                notice: notice.clone(),
            });
        }
    }
    for approval in &new.approvals {
        if !old.approvals.contains(approval) {
            events.push(Event::ApprovalRequested {
                approval: approval.clone(),
            });
        }
    }
    for elicitation in &new.elicitations {
        if !old.elicitations.contains(elicitation) {
            events.push(Event::ElicitationRequested {
                elicitation: elicitation.clone(),
            });
        }
    }
    events.push(Event::CommandsChanged);
    events
}

/// The text and the tool calls that the messages of the assistant gained.
fn missed_content(old: &SessionState, new: &SessionState) -> Vec<Event> {
    let mut events = Vec::new();
    let known = |message: &ChatMessage| old.messages.iter().find(|known| known.id == message.id);
    let first = new
        .messages
        .iter()
        .rposition(|message| known(message).is_some())
        .unwrap_or(0);
    for message in new.messages[first..]
        .iter()
        .filter(|message| message.role == Role::Assistant)
    {
        let sent = known(message).map_or(&[][..], |known| &known.blocks);
        for (index, block) in message.blocks.iter().enumerate() {
            let (kind, text, sent) = match (block, sent.get(index)) {
                (Block::Text { text }, Some(Block::Text { text: sent })) => {
                    (DeltaKind::Text, text, sent.as_str())
                }
                (Block::Text { text }, _) => (DeltaKind::Text, text, ""),
                (Block::Thinking { text, .. }, Some(Block::Thinking { text: sent, .. })) => {
                    (DeltaKind::Thinking, text, sent.as_str())
                }
                (Block::Thinking { text, .. }, _) => (DeltaKind::Thinking, text, ""),
                (Block::ToolCall { id, .. }, _) => {
                    if let Some(run) = new.tool(id).filter(|_| old.tool(id).is_none()) {
                        events.push(Event::ToolStarted { run: run.clone() });
                    }
                    continue;
                }
                (Block::Image { .. }, _) => continue,
            };
            if let Some(rest) = text.strip_prefix(sent).filter(|rest| !rest.is_empty()) {
                events.push(Event::MessageDelta {
                    message_id: message.id.clone(),
                    kind,
                    text: rest.to_owned(),
                });
            }
        }
    }
    events
}

async fn wait_for_seq(handle: &Arc<SessionHandle>, target: u64) {
    let mut rx = handle.seq.subscribe();
    while *rx.borrow() < target {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

fn send_commands(handle: &Arc<SessionHandle>, connection: v1::ConnectionTo<Client>) {
    let id = handle.id.clone();
    let rpc = handle.rpc.clone();
    tokio::spawn(async move {
        let commands: Vec<CommandInfo> = match rpc.call(session::COMMAND_LIST, json!({})).await {
            Ok(commands) => commands,
            Err(_) => return,
        };
        let commands = commands
            .into_iter()
            .map(|command| {
                let mut available = acp::AvailableCommand::new(command.name, command.description);
                available.input = None;
                available
            })
            .collect();
        let _ = notify(
            &connection,
            &id,
            acp::SessionUpdate::AvailableCommandsUpdate(acp::AvailableCommandsUpdate::new(commands)),
        );
    });
}

fn spawn_permission(
    connection: v1::ConnectionTo<Client>,
    session_id: String,
    approval: Approval,
    rpc: RpcClient,
) {
    tokio::spawn(async move {
        let mut title = approval.title.clone();
        for detail in [&approval.detail, &approval.reason] {
            if !detail.is_empty() {
                title.push('\n');
                title.push_str(detail);
            }
        }
        let tool_call_id = approval
            .call_id
            .as_ref()
            .map_or_else(|| approval.id.to_string(), ToString::to_string);
        let fields = acp::ToolCallUpdateFields::new()
            .title(title)
            .kind(acp::ToolKind::Other);
        let options = vec![
            acp::PermissionOption::new("deny", "Deny", acp::PermissionOptionKind::RejectOnce),
            acp::PermissionOption::new("allow", "Allow once", acp::PermissionOptionKind::AllowOnce),
            acp::PermissionOption::new(
                "allow_always",
                "Always allow",
                acp::PermissionOptionKind::AllowAlways,
            ),
        ];
        let request = acp::RequestPermissionRequest::new(
            session_id,
            acp::ToolCallUpdate::new(tool_call_id, fields),
            options,
        );
        let result = connection.send_request(request).block_task().await;
        let decision = match result {
            Ok(response) => match response.outcome {
                acp::RequestPermissionOutcome::Selected(selected) => match selected.option_id.0.as_ref() {
                    "allow" => Decision::Allow,
                    "allow_always" => Decision::AllowAlways,
                    _ => Decision::Deny,
                },
                acp::RequestPermissionOutcome::Cancelled => Decision::Deny,
                _ => Decision::Deny,
            },
            Err(_) => Decision::Deny,
        };
        let _: Result<Value, ErrorObject> = rpc
            .call(
                session::APPROVAL_RESPOND,
                json!({"approval_id": approval.id, "decision": decision}),
            )
            .await;
    });
}

/// The request in the client's terms, or `None` when the client cannot show this kind.
fn acp_elicitation_mode(
    elicitation: &Elicitation,
    session_id: &str,
    client_capabilities: &Arc<Mutex<acp::ClientCapabilities>>,
) -> Option<acp::ElicitationMode> {
    let supported = client_capabilities
        .lock()
        .expect("client capabilities mutex poisoned")
        .elicitation
        .clone()?;
    let mut scope = acp::ElicitationSessionScope::new(session_id.to_owned());
    if let Some(call_id) = &elicitation.call_id {
        scope = scope.tool_call_id(acp::ToolCallId::new(call_id.to_string()));
    }
    match &elicitation.mode {
        ElicitationMode::Form { requested_schema } => {
            supported.form?;
            let schema: acp::ElicitationSchema = serde_json::from_value(requested_schema.clone()).ok()?;
            Some(acp::ElicitationFormMode::new(scope, schema).into())
        }
        ElicitationMode::Url { url } => {
            supported.url?;
            Some(acp::ElicitationUrlMode::new(scope, elicitation.id.to_string(), url).into())
        }
    }
}

fn acp_content_value(value: acp::ElicitationContentValue) -> Value {
    serde_json::to_value(value).unwrap_or(Value::Null)
}

fn remember_form_content(
    schema: &mut acp::ElicitationSchema,
    content: &std::collections::BTreeMap<String, Value>,
) {
    for (key, value) in content {
        match schema.properties.get_mut(key) {
            Some(acp::ElicitationPropertySchema::String(property)) => {
                if let Some(text) = value.as_str() {
                    property.default = Some(text.to_owned());
                }
            }
            Some(acp::ElicitationPropertySchema::Number(property)) => {
                if let Some(number) = value.as_f64() {
                    property.default = Some(number);
                }
            }
            Some(acp::ElicitationPropertySchema::Integer(property)) => {
                if let Some(number) = value.as_i64() {
                    property.default = Some(number);
                }
            }
            Some(acp::ElicitationPropertySchema::Boolean(property)) => {
                if let Some(boolean) = value.as_bool() {
                    property.default = Some(boolean);
                }
            }
            Some(acp::ElicitationPropertySchema::Array(property)) => {
                if let Some(values) = value.as_array() {
                    property.default = Some(
                        values
                            .iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect(),
                    );
                }
            }
            _ => {}
        }
    }
}

fn acp_action(action: acp::ElicitationAction) -> ElicitationAction {
    match action {
        acp::ElicitationAction::Accept(accept) => ElicitationAction::Accept {
            content: accept.content.map(|content| {
                content
                    .into_iter()
                    .map(|(key, value)| (key, acp_content_value(value)))
                    .collect()
            }),
        },
        acp::ElicitationAction::Decline => ElicitationAction::Decline,
        acp::ElicitationAction::Cancel | acp::ElicitationAction::Other(_) => ElicitationAction::Cancel,
        _ => ElicitationAction::Cancel,
    }
}

fn spawn_elicitation(
    connection: v1::ConnectionTo<Client>,
    session_id: String,
    elicitation: Elicitation,
    rpc: RpcClient,
    client_capabilities: Arc<Mutex<acp::ClientCapabilities>>,
) {
    tokio::spawn(async move {
        let Some(mut mode) = acp_elicitation_mode(&elicitation, &session_id, &client_capabilities) else {
            let reason = match &elicitation.mode {
                ElicitationMode::Form { .. } => "this client cannot display the input form",
                ElicitationMode::Url { .. } => "this client cannot ask to open a web page",
            };
            let _ = send_message_chunk(
                &connection,
                &session_id,
                Role::Assistant,
                &format!("{reason}, so the request was cancelled"),
            );
            if let Ok(params) = serde_json::to_value(method::ElicitationParams {
                elicitation_id: elicitation.id,
                action: ElicitationAction::Cancel,
            }) {
                let _: Result<Value, ErrorObject> = rpc.call(session::ELICITATION_RESPOND, params).await;
            }
            return;
        };

        let mut message = elicitation.message.clone();
        for _ in 0..3 {
            let request = acp::CreateElicitationRequest::new(mode.clone(), message.clone());
            let action = match connection.send_request(request).block_task().await {
                Ok(response) => acp_action(response.action),
                Err(_) => ElicitationAction::Cancel,
            };
            let Ok(params) = serde_json::to_value(method::ElicitationParams {
                elicitation_id: elicitation.id.clone(),
                action: action.clone(),
            }) else {
                return;
            };
            match rpc.call::<Value>(session::ELICITATION_RESPOND, params).await {
                Ok(_) => return,
                Err(error)
                    if error.code == ErrorObject::INVALID_PARAMS
                        && matches!(action, ElicitationAction::Accept { .. }) =>
                {
                    if let (
                        ElicitationAction::Accept {
                            content: Some(content),
                        },
                        acp::ElicitationMode::Form(form),
                    ) = (&action, &mut mode)
                    {
                        remember_form_content(&mut form.requested_schema, content);
                    }
                    message = format!("{}\n\n{}", elicitation.message, error.message);
                }
                Err(_) => return,
            }
        }
        if let Ok(params) = serde_json::to_value(method::ElicitationParams {
            elicitation_id: elicitation.id,
            action: ElicitationAction::Cancel,
        }) {
            let _: Result<Value, ErrorObject> = rpc.call(session::ELICITATION_RESPOND, params).await;
        }
    });
}

fn forward_event(
    connection: &v1::ConnectionTo<Client>,
    id: &str,
    event: &Event,
    snapshot: &Snapshot,
    handle: &Arc<SessionHandle>,
    client_capabilities: &Arc<Mutex<acp::ClientCapabilities>>,
) -> BridgeResult<()> {
    let folders = handle.tool_folders(snapshot);
    match event {
        Event::MessageDelta { kind, text, .. } => {
            let update = match kind {
                DeltaKind::Thinking => acp::SessionUpdate::AgentThoughtChunk(content_chunk_text(text)),
                _ => acp::SessionUpdate::AgentMessageChunk(content_chunk_text(text)),
            };
            notify(connection, id, update)
        }
        Event::ToolStarted { run } => notify_tool_call(connection, id, folders, run),
        Event::ToolStatusChanged { call_id, status } => {
            notify_tool_update(connection, id, folders, &snapshot.state, call_id, Some(*status))
        }
        Event::ToolOutput { call_id, .. } | Event::ToolFinished { call_id, .. } => {
            notify_tool_update(connection, id, folders, &snapshot.state, call_id, None)
        }
        Event::ApprovalRequested { approval } => {
            spawn_permission(
                connection.clone(),
                id.to_owned(),
                approval.clone(),
                handle.rpc.clone(),
            );
            Ok(())
        }
        Event::ElicitationRequested { elicitation } => {
            spawn_elicitation(
                connection.clone(),
                id.to_owned(),
                elicitation.clone(),
                handle.rpc.clone(),
                client_capabilities.clone(),
            );
            Ok(())
        }
        Event::CommandsChanged => {
            send_commands(handle, connection.clone());
            Ok(())
        }
        Event::SessionUpdated {
            title,
            model,
            clear_model,
            ..
        } => {
            if let Some(title) = title {
                notify(
                    connection,
                    id,
                    acp::SessionUpdate::SessionInfoUpdate(acp::SessionInfoUpdate::new().title(title.clone())),
                )?;
            }
            notify_model(connection, id, handle, model.as_deref(), *clear_model)
        }
        Event::Notice { notice } => notify_notice(connection, id, notice, client_capabilities),
        Event::PersistenceFailed { error } => send_message_chunk(
            connection,
            id,
            Role::Assistant,
            &format!("persistence failed: {error}"),
        ),
        _ => Ok(()),
    }
}

fn notify_model(
    connection: &v1::ConnectionTo<Client>,
    id: &str,
    handle: &Arc<SessionHandle>,
    model: Option<&str>,
    cleared: bool,
) -> BridgeResult<()> {
    if let Some(model) = model {
        handle.set_model(Some(model.to_owned()));
        let immediate = build_model_config_options(Some(model), Vec::new());
        if !immediate.is_empty() {
            notify(
                connection,
                id,
                acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(immediate)),
            )?;
        }
        send_model_options(handle, connection.clone());
    }
    if cleared {
        handle.set_model(None);
        notify(
            connection,
            id,
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(vec![
                unset_model_config_option(),
            ])),
        )?;
        send_model_options(handle, connection.clone());
    }
    Ok(())
}

fn notify_notice(
    connection: &v1::ConnectionTo<Client>,
    id: &str,
    notice: &Notice,
    client_capabilities: &Arc<Mutex<acp::ClientCapabilities>>,
) -> BridgeResult<()> {
    let notices = client_supports_notices(client_capabilities);
    if notices {
        let severity = match notice.level {
            NoticeLevel::Info => acp::NoticeSeverity::Info,
            NoticeLevel::Warning => acp::NoticeSeverity::Warning,
            NoticeLevel::Error => acp::NoticeSeverity::Error,
        };
        notify(
            connection,
            id,
            acp::SessionUpdate::Notice(acp::Notice::new(severity, notice.text.clone())),
        )
    } else if notice.level == NoticeLevel::Error {
        send_message_chunk(connection, id, Role::Assistant, &notice.text)
    } else {
        Ok(())
    }
}

fn client_supports_notices(client_capabilities: &Arc<Mutex<acp::ClientCapabilities>>) -> bool {
    client_capabilities
        .lock()
        .expect("client capabilities mutex poisoned")
        .session
        .as_ref()
        .is_some_and(|session| session.notices.is_some())
}

async fn replay_history(
    handle: &SessionHandle,
    snapshot: &Snapshot,
    connection: &v1::ConnectionTo<Client>,
) -> BridgeResult<()> {
    let id = snapshot.state.meta.id.as_str();
    let folders = handle.tool_folders(snapshot);
    let mut pages = Vec::new();
    let mut before = snapshot.history_before.clone();
    while let Some(cursor) = before {
        let page: rholet_protocol::HistoryPage = rpc_call(
            &handle.rpc,
            session::HISTORY,
            json!({"before": cursor, "limit": 100}),
            id,
        )
        .await?;
        before = page.next_before.clone();
        pages.push(page);
    }

    let mut sent_tools = HashSet::new();
    for page in pages.iter().rev() {
        replay_messages(
            connection,
            id,
            folders,
            &page.messages,
            &page.tools,
            &mut sent_tools,
        )?;
    }
    replay_messages(
        connection,
        id,
        folders,
        &snapshot.state.messages,
        &snapshot.state.tools,
        &mut sent_tools,
    )?;
    if let Some(title) = &snapshot.state.meta.title {
        notify(
            connection,
            id,
            acp::SessionUpdate::SessionInfoUpdate(acp::SessionInfoUpdate::new().title(title.clone())),
        )?;
    }
    Ok(())
}

fn replay_messages(
    connection: &v1::ConnectionTo<Client>,
    session_id: &str,
    folders: ToolFolders<'_>,
    messages: &[ChatMessage],
    tools: &[ToolRun],
    sent_tools: &mut HashSet<String>,
) -> BridgeResult<()> {
    for message in messages {
        for block in &message.blocks {
            if let Block::ToolCall { id, .. } = block {
                if sent_tools.insert(id.to_string())
                    && let Some(run) = tools.iter().find(|run| &run.call_id == id)
                {
                    notify_tool_call(connection, session_id, folders, run)?;
                }
                continue;
            }
            if let Some(content) = rholet_content(block) {
                let update = match message.role {
                    Role::User => acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new(content)),
                    _ if matches!(block, Block::Thinking { .. }) => {
                        acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(content))
                    }
                    _ => acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(content)),
                };
                notify(connection, session_id, update)?;
            }
        }
    }
    for run in tools {
        if !run.status.is_finished() && sent_tools.insert(run.call_id.to_string()) {
            notify_tool_call(connection, session_id, folders, run)?;
        }
    }
    Ok(())
}

fn rholet_content(block: &Block) -> Option<acp::ContentBlock> {
    match block {
        Block::Text { text } => Some(acp::ContentBlock::Text(acp::TextContent::new(text.clone()))),
        Block::Thinking { text, .. } => Some(acp::ContentBlock::Text(acp::TextContent::new(text.clone()))),
        Block::Image { media_type, data } => Some(acp::ContentBlock::Image(acp::ImageContent::new(
            data.clone(),
            media_type.clone(),
        ))),
        Block::ToolCall { .. } => None,
    }
}

fn content_chunk_text(text: &str) -> acp::ContentChunk {
    acp::ContentChunk::new(acp::ContentBlock::Text(acp::TextContent::new(text.to_owned())))
}

fn send_message_chunk(
    connection: &v1::ConnectionTo<Client>,
    id: &str,
    role: Role,
    text: &str,
) -> BridgeResult<()> {
    let update = match role {
        Role::User => acp::SessionUpdate::UserMessageChunk(content_chunk_text(text)),
        _ => acp::SessionUpdate::AgentMessageChunk(content_chunk_text(text)),
    };
    notify(connection, id, update)
}

fn notify(connection: &v1::ConnectionTo<Client>, id: &str, update: acp::SessionUpdate) -> BridgeResult<()> {
    connection.send_notification(acp::SessionNotification::new(id.to_owned(), update))
}

fn tool_kind(name: &str, input: &Value) -> acp::ToolKind {
    match name {
        "read" => acp::ToolKind::Read,
        "write" | "edit" => acp::ToolKind::Edit,
        "ls" | "glob" | "grep" => acp::ToolKind::Search,
        "bash" => acp::ToolKind::Execute,
        "mcp__ide__getDiagnostics" => acp::ToolKind::Other,
        _ if input.get("url").is_some() => acp::ToolKind::Fetch,
        _ => acp::ToolKind::Other,
    }
}

fn tool_status(status: &ToolStatus) -> acp::ToolCallStatus {
    match status {
        ToolStatus::Completed => acp::ToolCallStatus::Completed,
        ToolStatus::Failed | ToolStatus::Denied | ToolStatus::Cancelled | ToolStatus::Interrupted => {
            acp::ToolCallStatus::Failed
        }
        ToolStatus::Pending | ToolStatus::AwaitingApproval => acp::ToolCallStatus::Pending,
        ToolStatus::Running => acp::ToolCallStatus::InProgress,
    }
}

fn locations(run: &ToolRun, folders: ToolFolders<'_>) -> Vec<acp::ToolCallLocation> {
    let input = &run.input;
    let path = input
        .get("path")
        .or_else(|| input.get("file_path"))
        .and_then(Value::as_str)
        .or_else(|| {
            input
                .get("pattern")
                .and_then(|_| input.get("root"))
                .and_then(Value::as_str)
        });
    path.and_then(|path| match path.strip_prefix("~/") {
        Some(rest) => folders.home.map(|home| home.join(rest)),
        None => Some(Path::new(folders.cwd).join(path).components().collect()),
    })
    .map(|path| vec![acp::ToolCallLocation::new(path)])
    .unwrap_or_default()
}

fn tool_content(run: &ToolRun) -> Vec<acp::ToolCallContent> {
    let mut content = Vec::new();
    for block in &run.content {
        match block {
            Block::Text { text } | Block::Thinking { text, .. } => {
                content.push(acp::ToolCallContent::Content(acp::Content::new(
                    acp::ContentBlock::Text(acp::TextContent::new(text.clone())),
                )))
            }
            Block::Image { media_type, data } => {
                content.push(acp::ToolCallContent::Content(acp::Content::new(
                    acp::ContentBlock::Image(acp::ImageContent::new(data.clone(), media_type.clone())),
                )))
            }
            Block::ToolCall { .. } => {}
        }
    }
    if content.is_empty() && !run.output.is_empty() {
        content.push(acp::ToolCallContent::Content(acp::Content::new(
            acp::ContentBlock::Text(acp::TextContent::new(run.output.clone())),
        )));
    }
    content
}

fn notify_tool_call(
    connection: &v1::ConnectionTo<Client>,
    id: &str,
    folders: ToolFolders<'_>,
    run: &ToolRun,
) -> BridgeResult<()> {
    let call = acp::ToolCall::new(run.call_id.to_string(), run.title.clone())
        .name(run.name.clone())
        .kind(tool_kind(&run.name, &run.input))
        .status(tool_status(&run.status))
        .content(tool_content(run))
        .locations(locations(run, folders))
        .raw_input(run.input.clone());
    notify(connection, id, acp::SessionUpdate::ToolCall(call))
}

fn notify_tool_update(
    connection: &v1::ConnectionTo<Client>,
    id: &str,
    folders: ToolFolders<'_>,
    state: &SessionState,
    call_id: &CallId,
    status: Option<ToolStatus>,
) -> BridgeResult<()> {
    let Some(run) = state.tools.iter().find(|run| &run.call_id == call_id) else {
        return Ok(());
    };
    let mut fields = acp::ToolCallUpdateFields::new()
        .title(run.title.clone())
        .name(run.name.clone())
        .kind(tool_kind(&run.name, &run.input))
        .content(tool_content(run))
        .locations(locations(run, folders))
        .raw_input(run.input.clone());
    let status = status.unwrap_or(run.status);
    fields = fields.status(tool_status(&status));
    notify(
        connection,
        id,
        acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(run.call_id.to_string(), fields)),
    )
}

fn unset_model_config_option() -> acp::SessionConfigOption {
    acp::SessionConfigOption::select(
        "model",
        "Model",
        "",
        vec![acp::SessionConfigSelectOption::new("", "Unset")],
    )
    .category(acp::SessionConfigOptionCategory::Model)
}

fn build_model_config_options(current: Option<&str>, fetched: Vec<String>) -> Vec<acp::SessionConfigOption> {
    let mut models = Vec::new();
    let mut seen = HashSet::new();
    for model in fetched {
        if seen.insert(model.clone()) {
            models.push(model);
        }
    }
    if let Some(current) = current
        && seen.insert(current.to_owned())
    {
        models.insert(0, current.to_owned());
    }
    if models.is_empty() {
        return Vec::new();
    }
    let mut options = Vec::new();
    let current_value = match current {
        Some(model) => model.to_owned(),
        None => {
            options.push(acp::SessionConfigSelectOption::new("", "Unset"));
            String::new()
        }
    };
    for model in models {
        options.push(acp::SessionConfigSelectOption::new(model.clone(), model));
    }
    vec![
        acp::SessionConfigOption::select("model", "Model", current_value, options)
            .category(acp::SessionConfigOptionCategory::Model),
    ]
}

fn send_model_options(handle: &Arc<SessionHandle>, connection: v1::ConnectionTo<Client>) {
    let handle = Arc::clone(handle);
    tokio::spawn(async move {
        let fetched: Vec<String> = handle
            .rpc
            .call(session::MODEL_LIST, json!({}))
            .await
            .unwrap_or_default();
        let current = handle.current_model();
        let options = build_model_config_options(current.as_deref(), fetched);
        if !options.is_empty() {
            let _ = notify(
                &connection,
                &handle.id,
                acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(options)),
            );
        }
    });
}

fn validate_setup(
    mcp_servers: &[acp::McpServer],
    additional_directories: &[std::path::PathBuf],
    has_system_prompt: bool,
    config_options: &[acp::InitialSessionConfigOption],
) -> BridgeResult<Option<String>> {
    if !mcp_servers.is_empty() {
        return Err(invalid("per-session MCP servers are not supported yet"));
    }
    if !additional_directories.is_empty() {
        return Err(invalid("additional directories are not supported"));
    }
    if has_system_prompt {
        return Err(invalid("per-session system prompts are not supported"));
    }
    let mut initial_model = None;
    for option in config_options {
        if option.config_id.0.as_ref() != "model" {
            return Err(invalid(format!(
                "unsupported session config option: {}",
                option.config_id
            )));
        }
        let model = option
            .value
            .as_value_id()
            .ok_or_else(|| invalid("the model config option must be a string"))?
            .0
            .to_string();
        if model.is_empty() {
            initial_model = None;
            continue;
        }
        if !model
            .split_once('/')
            .is_some_and(|(provider, name)| !provider.is_empty() && !name.is_empty())
        {
            return Err(invalid("a model is written as provider/model"));
        }
        initial_model = Some(model);
    }
    Ok(initial_model)
}

fn prompt_input(prompt: Vec<acp::ContentBlock>) -> BridgeResult<(String, Vec<method::ImageInput>)> {
    let mut text = Vec::new();
    let mut images = Vec::new();
    for block in prompt {
        match block {
            acp::ContentBlock::Text(content) => text.push(content.text),
            acp::ContentBlock::Image(image) => images.push(method::ImageInput {
                media_type: image.mime_type,
                data: image.data,
            }),
            acp::ContentBlock::ResourceLink(link) => {
                let mut line = format!("Resource: {} ({})", link.name, link.uri);
                if let Some(description) = link.description {
                    line.push_str(&format!("\n{description}"));
                }
                text.push(line);
            }
            acp::ContentBlock::Resource(resource) => match resource.resource {
                acp::EmbeddedResourceResource::TextResourceContents(contents) => {
                    text.push(format!("Resource: {}\n{}", contents.uri, contents.text));
                }
                acp::EmbeddedResourceResource::BlobResourceContents(contents) => {
                    if contents
                        .mime_type
                        .as_deref()
                        .is_some_and(|mime| mime.starts_with("image/"))
                    {
                        images.push(method::ImageInput {
                            media_type: contents.mime_type.unwrap_or_else(|| "image/png".into()),
                            data: contents.blob,
                        });
                    } else {
                        let mime = contents.mime_type.as_deref().unwrap_or("unknown");
                        return Err(invalid(format!(
                            "embedded binary resources are not supported: {mime}"
                        )));
                    }
                }
                _ => return Err(invalid("unsupported embedded resource")),
            },
            acp::ContentBlock::Audio(_) => return Err(invalid("audio prompts are not supported")),
            _ => return Err(invalid("unsupported prompt content")),
        }
    }
    Ok((text.join("\n\n"), images))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_internal_common_subset_deserializes_as_acp_form_schema() {
        let schema = json!({
            "type": "object",
            "title": "Input needed",
            "properties": {
                "choice": {"type": "string", "title": "Pick one", "enum": ["a", "b"]},
                "choice_custom": {"type": "string", "title": "Other"},
                "many": {"type": "array", "items": {"type": "string", "enum": ["x"]}, "minItems": 1},
                "titled": {"type": "array", "items": {"anyOf": [{"const": "u", "title": "U"}]}},
                "count": {"type": "integer", "minimum": 1, "maximum": 3},
                "ok": {"type": "boolean"}
            },
            "required": ["choice"]
        });
        rholet_protocol::validate_schema(&schema).unwrap();
        serde_json::from_value::<acp::ElicitationSchema>(schema).unwrap();
    }
}

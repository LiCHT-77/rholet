use crate::args;
use crate::hub;
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{
    CallId, Elicitation, ElicitationAction, ElicitationId, ElicitationMode, ErrorObject, Event, RpcResult,
    method::ElicitationParams, normalize_url, now_ms, validate_content, validate_message, validate_schema,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

enum Slot {
    Waiting(oneshot::Sender<ElicitationAction>),
    Answered(ElicitationAction),
}

pub struct Elicitations {
    hub: Arc<hub::Hub>,
    shutdown: CancellationToken,
    slots: Mutex<HashMap<ElicitationId, Slot>>,
}

impl Elicitations {
    pub fn new(hub: Arc<hub::Hub>, shutdown: CancellationToken) -> Self {
        Self {
            hub,
            shutdown,
            slots: Default::default(),
        }
    }

    pub async fn ask(&self, args: Value) -> OpResult {
        let message = args::text(&args, "message")?;
        let mode = match (args.get("requested_schema"), args["url"].as_str()) {
            (Some(schema), None) => {
                validate_schema(schema).map_err(PluginError::new)?;
                validate_message(&message).map_err(PluginError::new)?;
                ElicitationMode::Form {
                    requested_schema: schema.clone(),
                }
            }
            (None, Some(url)) => ElicitationMode::Url {
                url: normalize_url(url).map_err(PluginError::new)?,
            },
            _ => return Err(PluginError::new("either requested_schema or url is required")),
        };
        let elicitation = Elicitation {
            id: ElicitationId::generate(),
            call_id: args["call_id"].as_str().map(|id| CallId(id.into())),
            message,
            mode,
            created_at: now_ms(),
        };
        let answer = self
            .request(elicitation, &self.shutdown)
            .await
            .map_err(PluginError::new)?;
        Ok(json!(answer.ok_or_else(PluginError::aborted)?))
    }

    pub async fn request(
        &self,
        elicitation: Elicitation,
        cancel: &CancellationToken,
    ) -> Result<Option<ElicitationAction>, String> {
        let id = elicitation.id.clone();
        let answer = {
            let mut slots = self.slots.lock().unwrap();
            match slots.remove(&id) {
                Some(Slot::Answered(answer)) => Err(answer),
                _ => {
                    let (reply, answer) = oneshot::channel();
                    slots.insert(id.clone(), Slot::Waiting(reply));
                    Ok(answer)
                }
            }
        };
        let waiting = match answer {
            Err(answer) => return Ok(Some(answer)),
            Ok(waiting) => waiting,
        };
        if let Err(error) = self.hub.commit_if(|state| {
            (!state.elicitations.contains(&elicitation))
                .then_some(Event::ElicitationRequested { elicitation })
        }) {
            self.slots.lock().unwrap().remove(&id);
            return Err(error);
        }
        let guard = Withdraw {
            elicitations: self,
            id: &id,
        };
        let answer = tokio::select! {
            answer = waiting => answer.ok(),
            () = cancel.cancelled() => None,
        };
        drop(guard);
        Ok(answer)
    }

    pub fn respond(&self, params: ElicitationParams) -> RpcResult<()> {
        let Some(pending) = self.hub.read(|state| {
            state
                .elicitations
                .iter()
                .find(|elicitation| elicitation.id == params.elicitation_id)
                .cloned()
        }) else {
            return Err(ErrorObject::not_found(
                "the elicitation does not exist or was already answered",
            ));
        };
        if let ElicitationAction::Accept { content } = &params.action {
            let content =
                serde_json::to_value(content.clone().unwrap_or_default()).map_err(ErrorObject::internal)?;
            match &pending.mode {
                ElicitationMode::Form { requested_schema } => {
                    validate_content(requested_schema, &content).map_err(ErrorObject::invalid_params)?
                }
                ElicitationMode::Url { .. } if content != json!({}) => {
                    return Err(ErrorObject::invalid_params(
                        "content: a page opened in the browser has no form content",
                    ));
                }
                ElicitationMode::Url { .. } => {}
            }
        }
        let resolved = Event::ElicitationResolved {
            elicitation_id: params.elicitation_id.clone(),
            action: params.action.clone(),
        };
        let mut slots = self.slots.lock().unwrap();
        let committed = self
            .hub
            .commit_if(|state| {
                state
                    .elicitations
                    .iter()
                    .any(|elicitation| elicitation.id == params.elicitation_id)
                    .then_some(resolved)
            })
            .map_err(ErrorObject::internal)?;
        if !committed {
            return Err(ErrorObject::not_found(
                "the elicitation does not exist or was already answered",
            ));
        }
        match slots.remove(&params.elicitation_id) {
            Some(Slot::Waiting(reply)) => {
                let _ = reply.send(params.action);
            }
            _ => {
                slots.insert(params.elicitation_id.clone(), Slot::Answered(params.action));
            }
        }
        Ok(())
    }
}

struct Withdraw<'a> {
    elicitations: &'a Elicitations,
    id: &'a ElicitationId,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.elicitations.slots.lock().unwrap().remove(self.id);
        let _ = self.elicitations.hub.commit_if(|state| {
            state
                .elicitations
                .iter()
                .any(|elicitation| &elicitation.id == self.id)
                .then(|| Event::ElicitationResolved {
                    elicitation_id: self.id.clone(),
                    action: ElicitationAction::Cancel,
                })
        });
    }
}

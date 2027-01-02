use crate::session::{ElicitationSlot, Session};
use rholet_protocol::{
    Elicitation, ElicitationAction, ElicitationId, ElicitationMode, ErrorObject, Event, RpcResult,
    method::ElicitationParams, validate_content,
};
use serde_json::json;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

impl Session {
    pub async fn request_elicitation(
        &self,
        elicitation: Elicitation,
        cancel: &CancellationToken,
    ) -> Result<Option<ElicitationAction>, String> {
        let id = elicitation.id.clone();
        let answer = {
            let mut slots = self.elicitations.lock().unwrap();
            match slots.remove(&id) {
                Some(ElicitationSlot::Answered(answer)) => Err(answer),
                _ => {
                    let (reply, answer) = oneshot::channel();
                    slots.insert(id.clone(), ElicitationSlot::Waiting(reply));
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
            self.elicitations.lock().unwrap().remove(&id);
            return Err(error);
        }
        let guard = WithdrawElicitation {
            session: self,
            id: &id,
        };
        let answer = tokio::select! {
            answer = waiting => answer.ok(),
            () = cancel.cancelled() => None,
        };
        drop(guard);
        Ok(answer)
    }

    pub fn respond_elicitation(&self, params: ElicitationParams) -> RpcResult<()> {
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
        let mut slots = self.elicitations.lock().unwrap();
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
            Some(ElicitationSlot::Waiting(reply)) => {
                let _ = reply.send(params.action);
            }
            _ => {
                slots.insert(
                    params.elicitation_id.clone(),
                    ElicitationSlot::Answered(params.action),
                );
            }
        }
        Ok(())
    }
}

struct WithdrawElicitation<'a> {
    session: &'a Session,
    id: &'a ElicitationId,
}

impl Drop for WithdrawElicitation<'_> {
    fn drop(&mut self) {
        self.session.elicitations.lock().unwrap().remove(self.id);
        let _ = self.session.hub.commit_if(|state| {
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

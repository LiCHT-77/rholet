use crate::{
    args::text,
    session::{ApprovalSlot, Session},
};
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{
    Approval, ApprovalId, Decision, ErrorObject, Event, RpcResult, method::ApprovalParams, now_ms,
};
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

impl Session {
    pub async fn ask_approval(&self, args: Value) -> OpResult {
        let approval = Approval {
            id: ApprovalId::generate(),
            call_id: None,
            title: text(&args, "title")?,
            detail: args["detail"].as_str().unwrap_or_default().into(),
            reason: args["reason"].as_str().unwrap_or_default().into(),
            created_at: now_ms(),
        };
        let answer = self
            .request_approval(approval, &self.shutdown)
            .await
            .map_err(PluginError::new)?;
        Ok(json!(answer.ok_or_else(PluginError::aborted)?.decision))
    }

    pub async fn request_approval(
        &self,
        approval: Approval,
        cancel: &CancellationToken,
    ) -> Result<Option<ApprovalParams>, String> {
        let id = approval.id.clone();
        let answer = {
            let mut slots = self.approvals.lock().unwrap();
            match slots.remove(&id) {
                Some(ApprovalSlot::Answered(answer)) => Err(answer),
                _ => {
                    let (reply, answer) = oneshot::channel();
                    slots.insert(id.clone(), ApprovalSlot::Waiting(reply));
                    Ok(answer)
                }
            }
        };
        let waiting = match answer {
            Err(answer) => return Ok(Some(answer)),
            Ok(waiting) => waiting,
        };
        if let Err(error) = self.hub.commit_if(|state| {
            (!state.approvals.contains(&approval)).then_some(Event::ApprovalRequested { approval })
        }) {
            self.approvals.lock().unwrap().remove(&id);
            return Err(error);
        }
        let guard = Withdraw {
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

    pub fn respond(&self, params: ApprovalParams) -> RpcResult<()> {
        let resolved = Event::ApprovalResolved {
            approval_id: params.approval_id.clone(),
            decision: params.decision,
        };
        let mut slots = self.approvals.lock().unwrap();
        let pending = |id: &ApprovalId| self.hub.read(|s| s.approvals.iter().any(|a| &a.id == id));
        if !pending(&params.approval_id) {
            return Err(ErrorObject::not_found(
                "the approval does not exist or was already answered",
            ));
        }
        self.hub.commit(resolved).map_err(ErrorObject::internal)?;
        match slots.remove(&params.approval_id) {
            Some(ApprovalSlot::Waiting(reply)) => {
                let _ = reply.send(params);
            }
            _ => {
                slots.insert(params.approval_id.clone(), ApprovalSlot::Answered(params));
            }
        }
        Ok(())
    }
}

struct Withdraw<'a> {
    session: &'a Session,
    id: &'a ApprovalId,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.session.approvals.lock().unwrap().remove(self.id);
        let _ = self.session.hub.commit_if(|state| {
            state
                .approvals
                .iter()
                .any(|a| &a.id == self.id)
                .then(|| Event::ApprovalResolved {
                    approval_id: self.id.clone(),
                    decision: Decision::Deny,
                })
        });
    }
}

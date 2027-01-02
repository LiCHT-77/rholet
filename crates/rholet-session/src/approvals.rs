use crate::args;
use crate::hub;
use rholet_plugin::{OpResult, PluginError};
use rholet_protocol::{
    Approval, ApprovalId, Decision, ErrorObject, Event, RpcResult, method::ApprovalParams, now_ms,
};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

enum Slot {
    Waiting(oneshot::Sender<ApprovalParams>),
    Answered(ApprovalParams),
}

pub struct Approvals {
    hub: Arc<hub::Hub>,
    shutdown: CancellationToken,
    slots: Mutex<HashMap<ApprovalId, Slot>>,
}

impl Approvals {
    pub fn new(hub: Arc<hub::Hub>, shutdown: CancellationToken) -> Self {
        Self {
            hub,
            shutdown,
            slots: Default::default(),
        }
    }

    pub async fn ask(&self, args: Value) -> OpResult {
        let approval = Approval {
            id: ApprovalId::generate(),
            call_id: None,
            title: args::text(&args, "title")?,
            detail: args["detail"].as_str().unwrap_or_default().into(),
            reason: args["reason"].as_str().unwrap_or_default().into(),
            created_at: now_ms(),
        };
        let answer = self
            .request(approval, &self.shutdown)
            .await
            .map_err(PluginError::new)?;
        Ok(json!(answer.ok_or_else(PluginError::aborted)?.decision))
    }

    pub async fn request(
        &self,
        approval: Approval,
        cancel: &CancellationToken,
    ) -> Result<Option<ApprovalParams>, String> {
        let id = approval.id.clone();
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
            (!state.approvals.contains(&approval)).then_some(Event::ApprovalRequested { approval })
        }) {
            self.slots.lock().unwrap().remove(&id);
            return Err(error);
        }
        let guard = Withdraw {
            approvals: self,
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
        let mut slots = self.slots.lock().unwrap();
        let pending = |id: &ApprovalId| self.hub.read(|s| s.approvals.iter().any(|a| &a.id == id));
        if !pending(&params.approval_id) {
            return Err(ErrorObject::not_found(
                "the approval does not exist or was already answered",
            ));
        }
        self.hub.commit(resolved).map_err(ErrorObject::internal)?;
        match slots.remove(&params.approval_id) {
            Some(Slot::Waiting(reply)) => {
                let _ = reply.send(params);
            }
            _ => {
                slots.insert(params.approval_id.clone(), Slot::Answered(params));
            }
        }
        Ok(())
    }
}

struct Withdraw<'a> {
    approvals: &'a Approvals,
    id: &'a ApprovalId,
}

impl Drop for Withdraw<'_> {
    fn drop(&mut self) {
        self.approvals.slots.lock().unwrap().remove(self.id);
        let _ = self.approvals.hub.commit_if(|state| {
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

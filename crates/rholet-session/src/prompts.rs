use crate::session::{CommandResult, Session};
use rholet_protocol::{
    ErrorObject, Event, PromptId, QueuedPrompt, RpcResult,
    method::{PromptParams, PromptResult},
    state::Block,
};
use serde_json::json;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

struct SubmissionGuard {
    session: Arc<Session>,
    active: bool,
}

impl SubmissionGuard {
    fn activate(&mut self) {
        if self.active {
            return;
        }
        self.session.submissions.lock().unwrap().1 += 1;
        self.active = true;
    }
}

impl Drop for SubmissionGuard {
    fn drop(&mut self) {
        let mut submissions = self.session.submissions.lock().unwrap();
        submissions.0 = submissions.0.saturating_sub(1);
        if self.active {
            submissions.1 = submissions.1.saturating_sub(1);
        }
    }
}

impl Session {
    fn begin_submission(self: &Arc<Self>) -> (CancellationToken, SubmissionGuard) {
        let mut submissions = self.submissions.lock().unwrap();
        if submissions.0 == 0 || submissions.2.is_cancelled() {
            submissions.2 = self.shutdown.child_token();
        }
        submissions.0 += 1;
        (
            submissions.2.clone(),
            SubmissionGuard {
                session: self.clone(),
                active: false,
            },
        )
    }

    pub async fn prompt(self: &Arc<Self>, params: PromptParams) -> RpcResult<PromptResult> {
        let (submit, mut submission) = self.begin_submission();
        let cancelled = || ErrorObject::new(ErrorObject::CONFLICT, "the prompt was cancelled");
        let reload = tokio::select! {
            () = submit.cancelled() => return Err(cancelled()),
            reload = self.reload_lock.read() => reload,
        };
        submission.activate();
        drop(reload);
        let mut text = params.text;
        if text.starts_with('/') {
            self.activate_startup().await;
        }
        if let Some(line) = text.strip_prefix('/') {
            let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let _ = self
                .run_hooks("command.before", json!({"name": name, "args": args}), &submit)
                .await;
            if submit.is_cancelled() {
                return Err(cancelled());
            }
            if self.commands().iter().any(|c| c.name == name) {
                let result = self.run_command(name, args, &submit).await;
                if submit.is_cancelled() {
                    return Err(cancelled());
                }
                match result? {
                    CommandResult::Output(output) => {
                        return Ok(PromptResult::Command {
                            name: name.into(),
                            output,
                        });
                    }
                    CommandResult::Prompt(expanded) => text = expanded,
                }
            }
        }
        if text.trim().is_empty() && params.images.is_empty() {
            return Err(ErrorObject::invalid_params("the prompt is empty"));
        }
        self.activate_startup().await;
        if submit.is_cancelled() {
            return Err(ErrorObject::new(
                ErrorObject::CONFLICT,
                "the prompt was cancelled",
            ));
        }
        let payload = json!({"text": text});
        let submitted = self.run_hooks("prompt.submit", payload, &submit).await;
        if submit.is_cancelled() {
            return Err(ErrorObject::new(
                ErrorObject::CONFLICT,
                "the prompt was cancelled",
            ));
        }
        let text = submitted.map_err(|reason| ErrorObject::new(ErrorObject::CONFLICT, reason))?["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        let mut blocks: Vec<_> = params
            .images
            .into_iter()
            .map(|image| Block::Image {
                media_type: image.media_type,
                data: image.data,
            })
            .collect();
        if !text.is_empty() {
            blocks.push(Block::Text { text });
        }
        let prompt = QueuedPrompt {
            id: PromptId::generate(),
            blocks,
        };
        let prompt_id = prompt.id.clone();
        self.hub
            .commit(Event::PromptQueued { prompt })
            .map_err(ErrorObject::internal)?;
        self.work.notify_one();
        Ok(PromptResult::Queued { prompt_id })
    }

    pub fn cancel(&self, clear_queue: bool) -> Result<bool, String> {
        let mut queue_error = None;
        if clear_queue {
            for prompt in self.hub.read(|s| s.queue.clone()) {
                if let Err(error) = self.hub.commit(Event::PromptDequeued {
                    prompt_id: prompt.id,
                    turn_id: None,
                }) {
                    queue_error.get_or_insert(error);
                }
            }
        }
        let submitting = {
            let submissions = self.submissions.lock().unwrap();
            submissions.2.cancel();
            submissions.0 > 0
        };
        let turn = self.turn.lock().unwrap().clone();
        if let Some(turn) = &turn {
            turn.cancel.cancel();
        }
        if let Some(error) = queue_error {
            return Err(error);
        }
        Ok(turn.is_some() || submitting)
    }
}

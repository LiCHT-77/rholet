use crate::hub;
use crate::plugins;
use crate::turn;
use rholet_protocol::{
    ErrorObject, Event, PromptId, QueuedPrompt, RpcResult,
    method::{PromptParams, PromptResult},
    state::Block,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

struct Submissions {
    open: usize,
    /// Those past the reload of the configuration, which the next reload has to wait for.
    active: usize,
    cancel: CancellationToken,
}

struct SubmissionGuard<'a> {
    submissions: &'a Mutex<Submissions>,
    active: bool,
}

impl SubmissionGuard<'_> {
    fn activate(&mut self) {
        if self.active {
            return;
        }
        self.submissions.lock().unwrap().active += 1;
        self.active = true;
    }
}

impl Drop for SubmissionGuard<'_> {
    fn drop(&mut self) {
        let mut submissions = self.submissions.lock().unwrap();
        submissions.open = submissions.open.saturating_sub(1);
        if self.active {
            submissions.active = submissions.active.saturating_sub(1);
        }
    }
}

pub struct Prompts {
    hub: Arc<hub::Hub>,
    plugins: Arc<plugins::Plugins>,
    turns: Arc<turn::Turns>,
    shutdown: CancellationToken,
    submissions: Mutex<Submissions>,
}

impl Prompts {
    pub fn new(
        hub: Arc<hub::Hub>,
        plugins: Arc<plugins::Plugins>,
        turns: Arc<turn::Turns>,
        shutdown: CancellationToken,
    ) -> Self {
        Self {
            hub,
            plugins,
            turns,
            shutdown,
            submissions: Mutex::new(Submissions {
                open: 0,
                active: 0,
                cancel: CancellationToken::new(),
            }),
        }
    }

    pub fn is_submitting(&self) -> bool {
        self.submissions.lock().unwrap().active > 0
    }

    fn begin_submission(&self) -> (CancellationToken, SubmissionGuard<'_>) {
        let mut submissions = self.submissions.lock().unwrap();
        if submissions.open == 0 || submissions.cancel.is_cancelled() {
            submissions.cancel = self.shutdown.child_token();
        }
        submissions.open += 1;
        (
            submissions.cancel.clone(),
            SubmissionGuard {
                submissions: &self.submissions,
                active: false,
            },
        )
    }

    pub async fn submit(&self, params: PromptParams) -> RpcResult<PromptResult> {
        let (submit, mut submission) = self.begin_submission();
        let cancelled = || ErrorObject::new(ErrorObject::CONFLICT, "the prompt was cancelled");
        let reload = tokio::select! {
            () = submit.cancelled() => return Err(cancelled()),
            reload = self.plugins.hold_reload() => reload,
        };
        submission.activate();
        drop(reload);
        let mut text = params.text;
        if text.starts_with('/') {
            self.plugins.activate_startup().await;
        }
        if let Some(line) = text.strip_prefix('/') {
            let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
            let _ = self
                .plugins
                .run_hooks("command.before", json!({"name": name, "args": args}), &submit)
                .await;
            if submit.is_cancelled() {
                return Err(cancelled());
            }
            if self.plugins.commands().iter().any(|c| c.name == name) {
                let result = self.plugins.run_command(name, args, &submit).await;
                if submit.is_cancelled() {
                    return Err(cancelled());
                }
                match result? {
                    plugins::CommandResult::Output(output) => {
                        return Ok(PromptResult::Command {
                            name: name.into(),
                            output,
                        });
                    }
                    plugins::CommandResult::Prompt(expanded) => text = expanded,
                }
            }
        }
        if text.trim().is_empty() && params.images.is_empty() {
            return Err(ErrorObject::invalid_params("the prompt is empty"));
        }
        self.plugins.activate_startup().await;
        if submit.is_cancelled() {
            return Err(ErrorObject::new(
                ErrorObject::CONFLICT,
                "the prompt was cancelled",
            ));
        }
        let payload = json!({"text": text});
        let submitted = self.plugins.run_hooks("prompt.submit", payload, &submit).await;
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
        self.turns.wake();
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
            submissions.cancel.cancel();
            submissions.open > 0
        };
        let turn = self.turns.current();
        if let Some(turn) = &turn {
            turn.cancel.cancel();
        }
        if let Some(error) = queue_error {
            return Err(error);
        }
        Ok(turn.is_some() || submitting)
    }
}

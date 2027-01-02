use crate::session::Session;
use rholet_protocol::{ErrorObject, Event, RpcResult, method::UpdateParams};
use rholet_store::{Config, Index, Paths, config::find_project};
use std::path::Path;

pub fn load_config(paths: &Paths, cwd: &Path) -> anyhow::Result<(Config, Option<String>)> {
    let project = find_project(cwd);
    let trusted = match project {
        Some(dir) => Index::open(paths)?.is_trusted(dir)?,
        None => false,
    };
    let config = Config::load(paths, project.filter(|_| trusted))?;
    Ok((
        config,
        project.filter(|_| !trusted).map(|dir| dir.display().to_string()),
    ))
}

impl Session {
    pub fn update(&self, UpdateParams { title, model, effort }: UpdateParams) -> RpcResult<()> {
        if model.as_deref().is_some_and(|m| {
            !m.split_once('/')
                .is_some_and(|(p, m)| !p.is_empty() && !m.is_empty())
        }) {
            return Err(ErrorObject::invalid_params(
                "a model is written as provider/model",
            ));
        }
        if effort
            .as_deref()
            .is_some_and(|e| e.is_empty() || e.chars().any(char::is_whitespace))
        {
            return Err(ErrorObject::invalid_params("an effort is one word"));
        }
        self.hub
            .commit_if(|state| {
                let title = title.filter(|t| state.meta.title.as_ref() != Some(t));
                let model = model.filter(|m| {
                    state.meta.model.as_ref() != Some(m) || state.meta.model_from_config != Some(false)
                });
                let effort = effort.filter(|e| {
                    state.meta.effort.as_ref() != Some(e) || state.meta.effort_from_config != Some(false)
                });
                (title.is_some() || model.is_some() || effort.is_some()).then_some(Event::SessionUpdated {
                    model_from_config: model.as_ref().map(|_| false),
                    effort_from_config: effort.as_ref().map(|_| false),
                    clear_model: false,
                    clear_effort: false,
                    title,
                    model,
                    effort,
                })
            })
            .map_err(ErrorObject::internal)?;
        Ok(())
    }

    pub fn apply_config_defaults(&self) -> Result<(), String> {
        fn default_update(
            current: &Option<String>,
            from_config: Option<bool>,
            configured: &Option<String>,
        ) -> Option<Option<String>> {
            match configured {
                Some(configured) => {
                    if current.as_ref() == Some(configured) {
                        return None;
                    }
                    let take = match from_config {
                        Some(from_config) => from_config,
                        // Journals written before provenance was recorded cannot distinguish an
                        // explicit value equal to the old default from a default. Preserve them.
                        None => current.is_none(),
                    };
                    take.then(|| Some(configured.clone()))
                }
                // Absence clears only values known to have come from configuration. Unknown
                // legacy values are still preserved because they may have been explicit.
                None => (current.is_some() && from_config == Some(true)).then_some(None),
            }
        }

        let config = self.config();
        self.hub.commit_if(|s| {
            let model = default_update(&s.meta.model, s.meta.model_from_config, &config.model);
            let effort = default_update(&s.meta.effort, s.meta.effort_from_config, &config.effort);
            let model_updated = model.is_some();
            let clear_model = matches!(model, Some(None));
            let model = model.flatten();
            let effort_updated = effort.is_some();
            let clear_effort = matches!(effort, Some(None));
            let effort = effort.flatten();
            (model_updated || effort_updated).then_some(Event::SessionUpdated {
                model_from_config: model_updated.then_some(true),
                effort_from_config: effort_updated.then_some(true),
                clear_model,
                clear_effort,
                title: None,
                model,
                effort,
            })
        })?;
        Ok(())
    }
}

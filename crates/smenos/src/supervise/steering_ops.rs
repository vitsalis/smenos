use super::{
    CredentialIdentity, INBOX_MODIFIED_BRIEF_CLEARED_HEADER, INBOX_MODIFIED_TASK_CHANGED_HEADER,
    INBOX_MODIFY_KIND, Life, Phase, SECONDS_PER_MINUTE, Supervisor, WrapUp,
    control::{
        BriefUpdate, ControlReply, LiveAgentUpdate, ResolvedAuthUpdate, ResolvedBriefUpdate,
        validate_add_minutes,
    },
    format_task_changed_notice,
    leg_ops::{merge_notices, normalize_notice},
    lifecycle::{inbox_deliver, stop_running_agent},
};
use crate::auth::{
    resolve_account_auth_file, validate_account_name, validate_and_canonicalize_account_auth,
};
use crate::cli::MODIFY_USAGE;
use crate::config::{
    CONFIG_FILE_NAME, default_context_window_tokens_for_model, default_max_output_tokens,
    prices_check, relative_path_between, validate_agent_name,
};
use crate::events::{EXIT_USAGE_LIMIT, RunEvent};
use crate::fs_safe::has_control_char;
use crate::session_dir::{
    LIVE_BRIEF_BYTES_MAX, prepare_session_for_modify, resolve_auth_file_identity,
    session_task_differs, validate_brief_file, validate_inbox_bytes, validate_task_bytes,
};
use crate::spend::{AgentEpoch, TokenCounts, budget_cap_reached};
use std::time::{Duration, Instant};

const LIVE_FIELD_BYTES_MAX: usize = 256;

impl Supervisor {
    pub(super) fn apply_extend(
        &mut self,
        add_minutes: Option<f64>,
        budget_dollars: Option<f64>,
        judge_budget_dollars: Option<f64>,
        leg_dollars: Option<f64>,
        stall_dollars: Option<f64>,
    ) -> Result<ControlReply, String> {
        if add_minutes.is_none()
            && budget_dollars.is_none()
            && judge_budget_dollars.is_none()
            && leg_dollars.is_none()
            && stall_dollars.is_none()
        {
            return Ok(ControlReply::Error {
                error: "give at least one of add_minutes, budget_dollars, judge_budget_dollars, leg_dollars or stall_dollars"
                    .to_owned(),
            });
        }
        if self.phase == Phase::DrainingJudges
            && (add_minutes.is_some()
                || budget_dollars.is_some()
                || leg_dollars.is_some()
                || stall_dollars.is_some())
        {
            return Ok(ControlReply::Error {
                error: format!(
                    "run {} is already ending (only --judge-budget-dollars can be changed while judging drains); wait for it to finish, edit {} and run `smenos continue` instead",
                    self.setup.run.display(),
                    self.setup.run.join(CONFIG_FILE_NAME).display()
                ),
            });
        }
        let (new_deadline, new_ends_at) = match add_minutes {
            Some(minutes) => {
                let delta = match validate_add_minutes(minutes) {
                    Ok(delta) => delta,
                    Err(error) => return Ok(ControlReply::Error { error }),
                };
                let (Some(next_deadline), Some(next_ends_at)) = (
                    self.deadline.checked_add(delta),
                    self.ends_at.checked_add(delta),
                ) else {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "add_minutes is {minutes}, which overflows the run deadline; give fewer minutes"
                        ),
                    });
                };
                (next_deadline, next_ends_at)
            }
            None => (self.deadline, self.ends_at),
        };
        let new_budget = match budget_dollars {
            Some(budget) => {
                if !budget.is_finite() || budget <= self.budget_dollars {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "budget_dollars {budget} must be greater than the current effective budget ${:.2}; give a higher finite amount",
                            self.budget_dollars
                        ),
                    });
                }
                budget
            }
            None => self.budget_dollars,
        };
        let new_judge_budget = match judge_budget_dollars {
            Some(jbudget) => {
                let Some(current_jbudget) = self.judge_budget_dollars else {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "judge_model is not configured in {}; configure judge_model and judge_budget_dollars before extending --judge-budget-dollars",
                            self.setup.run.join(CONFIG_FILE_NAME).display()
                        ),
                    });
                };
                if !jbudget.is_finite() || jbudget <= current_jbudget {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "judge_budget_dollars {jbudget} must be greater than the current judge budget ${current_jbudget:.2}; give a higher finite amount"
                        ),
                    });
                }
                Some(jbudget)
            }
            None => self.judge_budget_dollars,
        };
        if let Some(leg) = leg_dollars
            && (!leg.is_finite() || leg <= 0.0)
        {
            return Ok(ControlReply::Error {
                error: format!("leg_dollars {leg} must be a finite amount above zero"),
            });
        }
        let new_stall_dollars = match stall_dollars {
            Some(stall) => {
                if !stall.is_finite() || stall <= 0.0 {
                    return Ok(ControlReply::Error {
                        error: format!("stall_dollars {stall} must be a finite number above zero"),
                    });
                }
                if let Some(current_stall) = self.setup.config.stall_dollars
                    && stall <= current_stall
                {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "stall_dollars {stall} must be greater than the current stall ceiling ${current_stall:.2}; give a higher finite amount"
                        ),
                    });
                }
                let current_spend = self.spend()?;
                let since_move = (current_spend - self.spend_at_last_move).max(0.0);
                if budget_cap_reached(since_move, stall) {
                    return Ok(ControlReply::Error {
                        error: format!(
                            "stall_dollars {stall} must exceed current spend since last baton move (${since_move:.2}); give a higher finite amount"
                        ),
                    });
                }
                Some(stall)
            }
            None => self.setup.config.stall_dollars,
        };
        if budget_dollars.is_some()
            || judge_budget_dollars.is_some()
            || leg_dollars.is_some()
            || stall_dollars.is_some()
        {
            let mut next_config = self.setup.config.clone();
            next_config.set_extended_limits(
                budget_dollars,
                judge_budget_dollars,
                leg_dollars,
                stall_dollars.and(new_stall_dollars),
            );
            if let Err(error) = next_config.validate_against_package(&self.setup.package) {
                return Ok(ControlReply::Error { error });
            }
            if let Err(error) = next_config.write_to_run(&self.setup.run) {
                return Ok(ControlReply::Error { error });
            }
            self.setup.config = next_config;
        }
        self.deadline = new_deadline;
        self.ends_at = new_ends_at;
        self.budget_dollars = new_budget;
        self.judge_budget_dollars = new_judge_budget;
        self.swarm_steering_generation = self.swarm_steering_generation.saturating_add(1);
        if leg_dollars.is_some() {
            for index in 0..self.agents.len() {
                if self.agents[index].is_active() {
                    self.refresh_cap_warning_state(index)?;
                }
            }
        }
        if let (Some(proxy), Some(jbudget)) = (&self.setup.proxy, new_judge_budget) {
            proxy.set_judge_budget_dollars(jbudget);
        }
        self.refresh_referee_proxy_budget()?;
        self.journal.event(&RunEvent::RunExtended {
            ends_at: (!self.is_drain).then_some(new_ends_at.as_secs()),
            budget_dollars: Some(new_budget),
            judge_budget_dollars: new_judge_budget,
            stall_dollars: new_stall_dollars,
        })?;
        let now = Instant::now();
        let remaining = match self.phase {
            Phase::Running => self.deadline.saturating_duration_since(now),
            Phase::DrainingJudges => Duration::ZERO,
            Phase::Ending => unreachable!("extend rejected while ending"),
        };
        let part_minutes = self.ends_at.as_secs().saturating_sub(self.part_start_at) as f64
            / SECONDS_PER_MINUTE as f64;
        let remaining_minutes = remaining.as_secs_f64() / SECONDS_PER_MINUTE as f64;
        Ok(ControlReply::Ok {
            remaining_minutes,
            part_minutes,
            budget_dollars: self.budget_dollars,
            judge_budget_dollars: self.judge_budget_dollars,
            stall_dollars: self.setup.config.stall_dollars,
        })
    }

    pub(super) fn validate_live_agent_update(
        &self,
        update: &LiveAgentUpdate,
    ) -> Result<(Option<ResolvedBriefUpdate>, Option<ResolvedAuthUpdate>), String> {
        if self.phase != Phase::Running || Instant::now() >= self.deadline {
            return Err(format!(
                "run {} is already ending or draining; wait for it to finish, edit {} and run `smenos continue` instead",
                self.setup.run.display(),
                self.setup.run.join(CONFIG_FILE_NAME).display()
            ));
        }
        if update.agent == 0 || update.agent > self.setup.config.agents {
            return Err(format!(
                "agent {} is out of range 1..={}; check `smenos status`",
                update.agent, self.setup.config.agents
            ));
        }
        if let Some(name) = update.name.as_deref() {
            if name.len() > LIVE_FIELD_BYTES_MAX {
                return Err(format!(
                    "--name exceeds {LIVE_FIELD_BYTES_MAX} bytes; give a shorter agent name"
                ));
            }
            validate_agent_name(name)?;
        }
        let brief_update = match &update.brief {
            Some(BriefUpdate::Set(path)) => Some(ResolvedBriefUpdate::Set {
                path: path.clone(),
                text: validate_brief_file(
                    path,
                    self.setup.accounts_dir.as_deref(),
                    None,
                    LIVE_BRIEF_BYTES_MAX,
                )?,
            }),
            Some(BriefUpdate::Clear) => Some(ResolvedBriefUpdate::Clear),
            None => None,
        };
        if let Some(model) = update.model.as_deref() {
            if model.trim().is_empty() {
                return Err("--model is blank; give a non-empty model name".to_owned());
            }
            if model.len() > LIVE_FIELD_BYTES_MAX {
                return Err(format!(
                    "--model exceeds {LIVE_FIELD_BYTES_MAX} bytes; give a shorter model name"
                ));
            }
            if has_control_char(model) {
                return Err(
                    "--model contains control characters; give a plain model name".to_owned(),
                );
            }
        }
        if let Some(effort) = update.reasoning_effort.as_deref() {
            if effort.trim().is_empty() {
                return Err(
                    "--reasoning-effort is blank; give a non-empty reasoning effort".to_owned(),
                );
            }
            if effort.len() > LIVE_FIELD_BYTES_MAX {
                return Err(format!(
                    "--reasoning-effort exceeds {LIVE_FIELD_BYTES_MAX} bytes; give a shorter value"
                ));
            }
            if has_control_char(effort) {
                return Err(
                    "--reasoning-effort contains control characters; give a plain reasoning effort"
                        .to_owned(),
                );
            }
        }
        let current = self.setup.config.slot(update.agent);
        let target_provider = update.provider.unwrap_or(current.provider);
        let target_model = update.model.as_deref().unwrap_or(&current.model);
        if let Some(prices) = update.prices.as_ref() {
            prices_check(prices, None)?;
            prices_check(&prices.resolved_for_provider(target_provider), None)?;
        } else {
            prices_check(
                &current.prices_raw.resolved_for_provider(target_provider),
                None,
            )?;
        }
        let switched_provider = target_provider != current.provider;
        if switched_provider && update.model.is_none() {
            return Err(format!(
                "switching provider from \"{}\" to \"{}\" requires --model <model>",
                current.provider.as_str(),
                target_provider.as_str()
            ));
        }
        let target_context_window = self
            .setup
            .config
            .context_window_tokens_override
            .unwrap_or_else(|| {
                default_context_window_tokens_for_model(target_provider, target_model)
            });
        if let Some(min_ctx) = self
            .setup
            .package
            .manifest
            .requires
            .as_ref()
            .and_then(|req| req.context_tokens)
            && target_context_window < min_ctx
        {
            return Err(format!(
                "agent {} context_window_tokens ({target_context_window}) is below package requires.context_tokens ({min_ctx})",
                update.agent
            ));
        }
        let resolved_auth =
            if switched_provider || update.provider.is_some() || update.account.is_some() {
                let (default_account, default_api_base, default_max_output, _) = self
                    .setup
                    .config
                    .default_provider_fields(target_provider, target_model);
                let account = match update.account.as_deref() {
                    Some(account) => {
                        validate_account_name(account)?;
                        account.to_owned()
                    }
                    None if switched_provider => default_account.to_owned(),
                    None => current.account.clone(),
                };
                let auth_file = resolve_account_auth_file(&account)?;
                let canonical =
                    validate_and_canonicalize_account_auth(&auth_file, &account, target_provider)?;
                let api_base = if switched_provider {
                    default_api_base.to_owned()
                } else {
                    current.api_base.clone()
                };
                let max_output_tokens = if switched_provider {
                    default_max_output
                } else if current.max_output_tokens_configured {
                    current.max_output_tokens
                } else {
                    default_max_output_tokens(target_provider, target_model)
                };
                Some(ResolvedAuthUpdate {
                    provider: target_provider,
                    account,
                    api_base,
                    max_output_tokens,
                    context_window_tokens: target_context_window,
                    auth_file: canonical,
                    switched_provider,
                })
            } else {
                None
            };
        if let Some(message) = update.message.as_deref()
            && message.trim().is_empty()
        {
            return Err("--message is blank; give a non-empty message".to_owned());
        }
        Ok((brief_update, resolved_auth))
    }

    pub(super) fn apply_slot_updates(
        &mut self,
        update: LiveAgentUpdate,
        brief_update: Option<ResolvedBriefUpdate>,
        resolved_auth: Option<ResolvedAuthUpdate>,
    ) {
        let agent = update.agent;
        let index = agent as usize - 1;
        let top_provider = self.setup.config.top_provider();
        let top_configured_provider = self.setup.config.provider;
        let target_model_name = update
            .model
            .as_deref()
            .unwrap_or_else(|| self.setup.config.model_for_agent(agent))
            .to_owned();
        let expected_auth_account = resolved_auth.as_ref().map(|auth| {
            self.setup
                .config
                .default_provider_fields(auth.provider, &target_model_name)
                .0
                .to_owned()
        });
        let top_model = self.setup.config.model.clone();
        let top_effort = self.setup.config.reasoning_effort.clone();
        let top_prices = self.setup.config.prices.clone();
        let explicit_provider_flag = update.provider;
        let explicit_account_flag = update.account.is_some();

        let top_max_output_configured = self.setup.config.max_output_tokens.is_some();

        if let Some(auth) = &resolved_auth {
            if let Some(proxy) = &self.setup.proxy
                && proxy.has_agent_sockets()
                && let Err(error) = proxy.update_agent_upstream(
                    agent,
                    auth.provider,
                    &auth.api_base,
                    auth.auth_file.clone(),
                )
            {
                unreachable!("validated live upstream update failed: {error}");
            }
            let slot = self.setup.config.slot_mut(agent);
            slot.provider = auth.provider;
            if auth.switched_provider {
                slot.configured_provider = if auth.provider == top_provider {
                    top_configured_provider
                } else {
                    Some(auth.provider)
                };
            } else if let Some(explicit) = explicit_provider_flag {
                slot.configured_provider = Some(explicit);
            }
            slot.account.clone_from(&auth.account);
            slot.api_base.clone_from(&auth.api_base);
            slot.max_output_tokens = auth.max_output_tokens;
            if auth.switched_provider {
                slot.max_output_tokens_configured =
                    auth.provider == top_provider && top_max_output_configured;
            }
            slot.context_window_tokens = auth.context_window_tokens;
            slot.auth_file.clone_from(&auth.auth_file);
            self.agents[index].credential = Some(CredentialIdentity {
                provider: auth.provider,
                auth_file: resolve_auth_file_identity(&auth.auth_file),
            });
        }

        let run_dir = self.setup.run.clone();
        let slot_had_same_brief = match &brief_update {
            Some(ResolvedBriefUpdate::Set { path, .. }) => {
                self.setup.config.slot(agent).brief.as_ref() == Some(path)
            }
            _ => false,
        };
        let ctx_override = self.setup.config.context_window_tokens_override;
        let slot = self.setup.config.slot_mut(agent);
        if let Some(name) = &update.name {
            slot.name = Some(name.clone());
        }
        match &brief_update {
            Some(ResolvedBriefUpdate::Set { path, text }) => {
                slot.brief = Some(path.clone());
                self.setup.brief_overrides.insert(agent, Some(text.clone()));
            }
            Some(ResolvedBriefUpdate::Clear) => {
                slot.brief = None;
                self.setup.brief_overrides.insert(agent, None);
            }
            None => {}
        }
        if let Some(model) = &update.model {
            slot.model.clone_from(model);
            if !slot.max_output_tokens_configured {
                slot.max_output_tokens = default_max_output_tokens(slot.provider, &slot.model);
            }
            if ctx_override.is_none() {
                slot.context_window_tokens =
                    default_context_window_tokens_for_model(slot.provider, &slot.model);
            }
        }
        if let Some(effort) = &update.reasoning_effort {
            slot.reasoning_effort.clone_from(effort);
        }
        if let Some(prices) = &update.prices {
            slot.prices_raw.clone_from(prices);
        }
        slot.prices = slot.prices_raw.resolved_for_provider(slot.provider);
        let target_slot_provider = slot.provider;

        self.setup.config.update_raw_slot(agent, |raw_spec| {
            if let Some(auth) = &resolved_auth {
                if auth.switched_provider {
                    raw_spec.provider = (auth.provider != top_provider).then_some(auth.provider);
                    raw_spec.api_base = None;
                    raw_spec.max_output_tokens = None;
                } else if let Some(explicit) = explicit_provider_flag {
                    raw_spec.provider = (raw_spec.provider.is_some()
                        || explicit != top_provider
                        || top_configured_provider.is_none())
                    .then_some(explicit);
                }
                if auth.switched_provider || explicit_account_flag {
                    raw_spec.account = (Some(auth.account.as_str())
                        != expected_auth_account.as_deref())
                    .then(|| auth.account.clone());
                }
            }
            if let Some(name) = update.name {
                raw_spec.name = Some(name);
            }
            match brief_update {
                Some(ResolvedBriefUpdate::Set { path, .. }) => {
                    if !slot_had_same_brief {
                        raw_spec.brief = relative_path_between(&run_dir, &path).or(Some(path));
                    }
                }
                Some(ResolvedBriefUpdate::Clear) => {
                    raw_spec.brief = None;
                }
                None => {}
            }
            if let Some(model) = update.model {
                raw_spec.model = if target_slot_provider == top_provider
                    && top_model.as_deref() == Some(model.as_str())
                {
                    None
                } else {
                    Some(model)
                };
            }
            if let Some(effort) = update.reasoning_effort {
                raw_spec.reasoning_effort = (effort != top_effort).then_some(effort);
            }
            if let Some(prices) = update.prices {
                raw_spec.prices = (top_prices.as_ref() != Some(&prices)).then_some(prices);
            }
        });
    }

    fn validate_candidate_config(
        &self,
        agent: u32,
        update: &LiveAgentUpdate,
        resolved_auth: Option<&ResolvedAuthUpdate>,
    ) -> Result<(), String> {
        let mut candidate = self.setup.config.clone();
        let ctx_override = candidate.context_window_tokens_override;
        let slot = candidate.slot_mut(agent);
        if let Some(auth) = resolved_auth {
            slot.provider = auth.provider;
            slot.account.clone_from(&auth.account);
            slot.api_base.clone_from(&auth.api_base);
            slot.max_output_tokens = auth.max_output_tokens;
            slot.context_window_tokens = auth.context_window_tokens;
            slot.auth_file.clone_from(&auth.auth_file);
        }
        if let Some(model) = &update.model {
            slot.model.clone_from(model);
        }
        if let Some(effort) = &update.reasoning_effort {
            slot.reasoning_effort.clone_from(effort);
        }
        if let Some(prices) = &update.prices {
            slot.prices_raw.clone_from(prices);
        }
        slot.prices = slot.prices_raw.resolved_for_provider(slot.provider);
        if update.model.is_some() && ctx_override.is_none() {
            slot.context_window_tokens =
                default_context_window_tokens_for_model(slot.provider, &slot.model);
        }
        let _ = candidate.validate_against_package(&self.setup.package)?;
        Ok(())
    }

    pub(super) fn apply_replace(
        &mut self,
        mut update: LiveAgentUpdate,
    ) -> Result<ControlReply, String> {
        let (brief_update, resolved_auth) = match self.validate_live_agent_update(&update) {
            Ok(validated) => validated,
            Err(error) => return Ok(ControlReply::Error { error }),
        };
        if let Err(error) =
            self.validate_candidate_config(update.agent, &update, resolved_auth.as_ref())
        {
            return Ok(ControlReply::Error { error });
        }
        let agent = update.agent;
        let message = update.message.take().map(normalize_notice);
        let index = agent as usize - 1;
        let Some(new_leg) = self.agents[index].leg.current.checked_add(1) else {
            return Ok(ControlReply::Error {
                error: "agent leg counter reached maximum value".to_owned(),
            });
        };
        let candidate_brief = match &brief_update {
            Some(ResolvedBriefUpdate::Set { text, .. }) => Some(text.as_str()),
            Some(ResolvedBriefUpdate::Clear) => None,
            None => self.setup.effective_brief(agent),
        };
        let preview_seeded = self.preview_seeded_line(agent, new_leg);
        let candidate_task =
            match self
                .setup
                .task(agent, new_leg, preview_seeded.as_deref(), candidate_brief)
            {
                Ok(task) => task,
                Err(error) => return Ok(ControlReply::Error { error }),
            };
        if let Err(error) = validate_task_bytes(&candidate_task) {
            return Ok(ControlReply::Error { error });
        }
        if let Some(ref msg) = message
            && let Err(error) = validate_inbox_bytes(msg)
        {
            return Ok(ControlReply::Error { error });
        }
        let snapshot = match self.stop_and_drain_for_leg_retirement(index) {
            Ok(snapshot) => snapshot,
            Err(error) => {
                if error == "agent leg counter reached maximum value" {
                    return Ok(ControlReply::Error { error });
                }
                return Err(error);
            }
        };
        self.apply_slot_updates(update, brief_update, resolved_auth);
        self.agents[index].steering_generation =
            self.agents[index].steering_generation.saturating_add(1);
        self.swarm_steering_generation = self.swarm_steering_generation.saturating_add(1);
        let quiesced_by = self.quiesced_triggered_by(self.agents[index].credential.as_ref());
        let new_provider = self.setup.config.slot(agent).provider;
        let new_model = self.setup.config.model_for_agent(agent).to_owned();
        let new_prices = self.setup.config.prices_for_agent(agent).clone();
        let new_name = self.setup.config.slot_name(agent).map(str::to_owned);
        let new_epoch = AgentEpoch {
            agent,
            model: new_model.clone(),
            prices: new_prices.clone(),
            tokens: TokenCounts::default(),
        };
        self.journal.event(&RunEvent::AgentReplaced {
            agent,
            leg: snapshot.new_leg,
            live: true,
            name: new_name.clone(),
            model: snapshot.active_model.clone(),
            prices: snapshot.active_prices.clone(),
            input_tokens: snapshot.tokens.input_tokens,
            cached_input_tokens: snapshot.tokens.cached_input_tokens,
            cache_write_input_tokens: snapshot.tokens.cache_write_input_tokens,
            output_tokens: snapshot.tokens.output_tokens,
            dollars: snapshot.session_dollars,
            new_epoch: Some(new_epoch.clone()),
            trace_offset: snapshot.trace_offset,
            tool_calls: Some(snapshot.tool_calls),
        })?;
        self.setup.config.write_to_run(&self.setup.run)?;
        self.complete_live_leg_retirement(index, &snapshot, &new_epoch)?;
        crate::fs_safe::remove_dir_all_safe(
            &self
                .setup
                .run
                .join(crate::config::LEG_ARCHIVES_DIRECTORY_NAME)
                .join(agent.to_string())
                .join(snapshot.old_leg.to_string()),
        )?;
        self.agents[index].leg.allow_archive_carryover = false;
        self.agents[index].zero_sub_completed_streak = 0;
        self.agents[index].last_exit_failed = false;
        self.agents[index].last_failure_detail = None;

        if let Some(message) = message {
            self.agents[index].leg.pending_initial_notice = Some(message);
        }

        let prepare_result = self.prepare_fresh_leg_session(index, snapshot.new_leg);
        if let Some(triggered_by) = quiesced_by {
            if let Err(error) = prepare_result {
                self.agents[index].last_exit_failed = true;
                self.agents[index].last_failure_detail = Some(error);
            }
            self.agents[index].life = Life::UsageLimited;
            self.journal.event(&RunEvent::AgentQuiesced {
                agent,
                reason: EXIT_USAGE_LIMIT.to_owned(),
                triggered_by,
                output_last_line: None,
            })?;
        } else {
            match prepare_result {
                Ok(()) => self.agent_start(index)?,
                Err(error) => self.handle_agent_session_fault(index, error)?,
            }
        }

        Ok(ControlReply::AgentReplaced {
            agent,
            name: new_name,
            provider: new_provider,
            model: new_model,
            prices: new_prices,
        })
    }

    pub(super) fn apply_modify(
        &mut self,
        mut update: LiveAgentUpdate,
        restart: bool,
    ) -> Result<ControlReply, String> {
        if update.name.is_none()
            && update.brief.is_none()
            && update.model.is_none()
            && update.reasoning_effort.is_none()
            && update.prices.is_none()
            && update.message.is_none()
            && !restart
        {
            return Ok(ControlReply::Error {
                error: format!(
                    "give at least one of --name, --brief, --no-brief, --model, --reasoning-effort, --prices, --message or --restart; use `{MODIFY_USAGE}`"
                ),
            });
        }
        let (brief_update, resolved_auth) = match self.validate_live_agent_update(&update) {
            Ok(validated) => validated,
            Err(error) => return Ok(ControlReply::Error { error }),
        };
        assert!(
            resolved_auth.is_none(),
            "modify never overrides provider or account"
        );
        if let Err(error) = self.validate_candidate_config(update.agent, &update, None) {
            return Ok(ControlReply::Error { error });
        }
        let agent = update.agent;
        let message = update.message.take().map(normalize_notice);
        let index = agent as usize - 1;
        let was_active = self.agents[index].is_active();
        let old_model = self.setup.config.model_for_agent(agent).to_owned();
        let old_effort = self.setup.config.slot(agent).reasoning_effort.clone();
        let old_prices = self.setup.config.slot(agent).prices_raw.clone();
        let model_changed = update
            .model
            .as_deref()
            .is_some_and(|value| value != old_model);
        let effort_changed = update
            .reasoning_effort
            .as_deref()
            .is_some_and(|value| value != old_effort);
        let prices_changed = update
            .prices
            .as_ref()
            .is_some_and(|value| value != &old_prices);
        let need_restart = restart || model_changed || effort_changed || prices_changed;
        if matches!(self.agents[index].life, Life::UsageLimited)
            || self
                .quiesced_triggered_by(self.agents[index].credential.as_ref())
                .is_some()
        {
            return Ok(ControlReply::Error {
                error: format!(
                    "agent {agent} is quiesced due to a credential usage limit; use `smenos replace {} {agent} --account <account>` (or `--provider <provider> --model <model>`) to move it to another credential",
                    self.setup.run.display()
                ),
            });
        }
        if !need_restart && !was_active {
            return Ok(ControlReply::Error {
                error: format!(
                    "agent {agent} is not active; pass --restart or use `smenos replace {} {agent}` to start it again",
                    self.setup.run.display()
                ),
            });
        }
        if !self.agents[index].has_session {
            return Ok(ControlReply::Error {
                error: format!(
                    "agent {agent} does not have an initialized session yet; wait for its restart or use `smenos replace {} {agent}`",
                    self.setup.run.display()
                ),
            });
        }
        if let Err(error) = prepare_session_for_modify(&self.setup.run, agent) {
            return Ok(ControlReply::Error { error });
        }
        let saved_config = self.setup.config.clone();
        let saved_brief_override = self.setup.brief_overrides.get(&agent).cloned();
        let saved_credential = self.agents[index].credential.clone();
        let current_leg = self.agents[index].leg.current;
        let rollback_state = |sup: &mut Self| {
            sup.setup.config = saved_config.clone();
            match &saved_brief_override {
                Some(value) => {
                    sup.setup.brief_overrides.insert(agent, value.clone());
                }
                None => {
                    sup.setup.brief_overrides.remove(&agent);
                }
            }
            sup.agents[index].credential = saved_credential.clone();
        };
        let rollback = |sup: &mut Self| {
            rollback_state(sup);
            sup.setup.restore_session_config(
                agent,
                current_leg,
                sup.agents[index].leg.seeded_line.as_deref(),
            );
        };
        let brief_cleared = matches!(brief_update, Some(ResolvedBriefUpdate::Clear));
        let unstarted_leg = self.agents[index].leg.starts == 0;
        let header = if brief_cleared {
            INBOX_MODIFIED_BRIEF_CLEARED_HEADER
        } else {
            INBOX_MODIFIED_TASK_CHANGED_HEADER
        };
        self.apply_slot_updates(update, brief_update, None);
        let next_task = match self.setup.task(
            agent,
            current_leg,
            self.agents[index].leg.seeded_line.as_deref(),
            self.setup.effective_brief(agent),
        ) {
            Ok(task) => task,
            Err(error) => {
                rollback_state(self);
                return Ok(ControlReply::Error { error });
            }
        };
        let pre_changed = match session_task_differs(&self.setup.run, agent, &next_task) {
            Ok(changed) => changed,
            Err(error) => {
                rollback_state(self);
                return Ok(ControlReply::Error { error });
            }
        };
        let mut notice = if pre_changed && !unstarted_leg {
            match format_task_changed_notice(header, &next_task, message.as_deref()) {
                Ok(formatted) => formatted,
                Err(error) => {
                    rollback_state(self);
                    return Ok(ControlReply::Error { error });
                }
            }
        } else {
            message.clone().unwrap_or_default()
        };
        if !notice.is_empty()
            && let Err(error) = validate_inbox_bytes(&notice)
        {
            rollback_state(self);
            return Ok(ControlReply::Error { error });
        }
        let (task_changed, refreshed_task) = match self.setup.session_refresh(
            agent,
            current_leg,
            self.agents[index].leg.seeded_line.as_deref(),
        ) {
            Ok(result) => result,
            Err(error) => {
                rollback(self);
                return Ok(ControlReply::Error { error });
            }
        };
        if task_changed && !pre_changed && !unstarted_leg {
            notice = match format_task_changed_notice(header, &refreshed_task, message.as_deref()) {
                Ok(formatted) => formatted,
                Err(error) => {
                    rollback(self);
                    return Ok(ControlReply::Error { error });
                }
            };
        }

        if !need_restart
            && !notice.is_empty()
            && let Err(error) = inbox_deliver(&mut self.agents[index], INBOX_MODIFY_KIND, &notice)
        {
            rollback(self);
            return Ok(ControlReply::Error { error });
        }

        self.swarm_steering_generation = self.swarm_steering_generation.saturating_add(1);
        if need_restart || task_changed || !notice.is_empty() {
            self.agents[index].steering_generation =
                self.agents[index].steering_generation.saturating_add(1);
            self.agents[index].leg.quiesced_idle = false;
            self.cancel_in_flight_referee(index);
            self.agents[index].leg.last_referee_tool_calls = self.agents[index].journal.tool_calls;
            self.agents[index].leg.last_referee_check_at = Instant::now();
            self.agents[index].zero_sub_completed_streak = 0;
            if !need_restart && let Life::WaitingContinue { after } = &mut self.agents[index].life {
                *after = Instant::now();
            }
            match &mut self.agents[index].leg.wrap_up {
                WrapUp::PersistPending { .. }
                | WrapUp::PersistPrompted { .. }
                | WrapUp::ExitPending { .. }
                | WrapUp::ExitPrompted { .. } => {
                    self.agents[index].leg.wrap_up = WrapUp::Active;
                }
                WrapUp::CapWarned { low_tool_exits } => {
                    *low_tool_exits = 0;
                }
                WrapUp::Active => {}
            }
        }

        if need_restart {
            if !matches!(self.agents[index].life, Life::WaitingCapReset { .. })
                && let Life::Running(running) =
                    std::mem::replace(&mut self.agents[index].life, Life::Ended)
            {
                stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
            }
            self.agent_journal_read(index)?;
        }

        let new_model = self.setup.config.model_for_agent(agent).to_owned();
        let new_prices = self.setup.config.prices_for_agent(agent).clone();
        let new_name = self.setup.config.slot_name(agent).map(str::to_owned);
        let new_epoch = if model_changed || prices_changed {
            let epoch = AgentEpoch {
                agent,
                model: new_model.clone(),
                prices: new_prices.clone(),
                tokens: self.agents[index].journal.tokens(),
            };
            self.agents[index].spend_state.apply_start_epoch(&epoch)?;
            Some(epoch)
        } else {
            None
        };
        self.refresh_cap_warning_state(index)?;
        self.journal.event(&RunEvent::AgentModified {
            agent,
            name: new_name.clone(),
            model: new_model.clone(),
            task_changed,
            restarted: need_restart,
            agent_epoch: new_epoch,
        })?;
        self.setup.config.write_to_run(&self.setup.run)?;

        if need_restart {
            self.agents[index].restart_times.clear();
            self.agents[index].continue_streak = 0;
            self.agents[index].unhealthy_streak = 0;
            if !notice.is_empty()
                && let Err(error) =
                    inbox_deliver(&mut self.agents[index], INBOX_MODIFY_KIND, &notice)
            {
                self.handle_agent_session_fault(index, error)?;
                return Ok(ControlReply::AgentModified {
                    agent,
                    name: new_name,
                    model: new_model,
                    prices: new_prices,
                    task_changed,
                    restarted: need_restart,
                });
            }
            let hard_reason = self.hard_leg_cap_reason(index)?;
            let pending_cap_reason = match &self.agents[index].life {
                Life::WaitingCapReset { reason, .. } => Some(reason.clone()),
                _ => None,
            };
            match hard_reason.or(pending_cap_reason) {
                Some(reset_reason) => {
                    self.begin_or_defer_cap_reset_with_valid(index, reset_reason, message, None)?;
                }
                None => {
                    self.agent_start(index)?;
                }
            }
        } else if let Life::WaitingCapReset {
            notice: pending_notice,
            ..
        } = &mut self.agents[index].life
            && message.is_some()
        {
            *pending_notice = merge_notices(pending_notice.take(), message);
        }

        Ok(ControlReply::AgentModified {
            agent,
            name: new_name,
            model: new_model,
            prices: new_prices,
            task_changed,
            restarted: need_restart,
        })
    }
}

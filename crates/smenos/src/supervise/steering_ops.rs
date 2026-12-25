use super::{
    AGENT_JOURNAL_FILE_NAME, BriefUpdate, ControlReply, ControlRequest, CredentialIdentity,
    DRAIN_USAGE, EVENT_AGENT_MODIFIED, EVENT_AGENT_QUIESCED, EVENT_AGENT_REPLACED,
    EVENT_RUN_EXTENDED, EXIT_USAGE_LIMIT, EXTEND_USAGE, INBOX_MODIFIED_TASK_CHANGED,
    INBOX_MODIFY_KIND, LegTaskHints, Life, LiveAgentUpdate, MODIFY_USAGE, Phase,
    ResolvedAuthUpdate, ResolvedBriefUpdate, SECONDS_PER_MINUTE, STOP_USAGE, Supervisor,
    control_send, control_send_with_inactive, inbox_deliver, prepare_session_for_modify,
    reset_agent_spool_directory, resolve_auth_file_identity, retire_session_directory,
    session_directory, since_epoch, stop_not_active_error, stop_running_agent, trace_file_len,
    validate_add_minutes, validate_and_canonicalize_account_auth, write_session_leg,
    write_session_leg_unseeded,
};
use crate::auth::{default_account_for_provider, resolve_account_auth_file, validate_account_name};
use crate::config::{
    CONFIG_FILE_NAME, DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS, Prices, Provider,
    default_context_window_tokens, parse_prices_flag, prices_check, relative_path_between,
    resolve_cli_path, validate_agent_name,
};
use crate::fs_safe::has_control_char;
use crate::spend::{AgentEpoch, AgentJournal, TokenCounts};
use serde_json::json;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const LIVE_FIELD_BYTES_MAX: usize = 256;

impl Supervisor {
    pub(super) fn apply_extend(
        &mut self,
        add_minutes: Option<f64>,
        budget_dollars: Option<f64>,
        judge_concurrency: Option<u32>,
    ) -> Result<ControlReply, String> {
        if self.phase == Phase::Ending {
            return Ok(ControlReply::Error {
                error: format!(
                    "run {} is already ending; wait for it to finish, edit {} and run `smenos continue` instead",
                    self.setup.run.display(),
                    self.setup.run.join(CONFIG_FILE_NAME).display()
                ),
            });
        }
        if add_minutes.is_none() && budget_dollars.is_none() && judge_concurrency.is_none() {
            return Ok(ControlReply::Error {
                error: "give at least one of add_minutes, budget_dollars or judge_concurrency"
                    .to_owned(),
            });
        }
        if self.phase == Phase::DrainingJudges
            && (add_minutes.is_some() || budget_dollars.is_some())
        {
            return Ok(ControlReply::Error {
                error: format!(
                    "run {} is already ending (only --judge-concurrency can be changed while judging drains); wait for it to finish, edit {} and run `smenos continue` instead",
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
        let new_judge_concurrency = match judge_concurrency {
            Some(value) => match self.setup.package.judge.check_concurrency(value) {
                Ok(()) => value,
                Err(error) => return Ok(ControlReply::Error { error }),
            },
            None => self.judge_concurrency,
        };
        assert!(
            new_judge_concurrency > 0,
            "validated judge_concurrency is at least one"
        );
        let mut ext_event = json!({
            "event": EVENT_RUN_EXTENDED,
            "budget_dollars": new_budget,
            "judge_concurrency": new_judge_concurrency,
        });
        if !self.is_drain {
            ext_event["ends_at"] = json!(new_ends_at.as_secs());
        }
        self.journal.event(ext_event)?;
        self.deadline = new_deadline;
        self.ends_at = new_ends_at;
        self.budget_dollars = new_budget;
        self.judge_concurrency = new_judge_concurrency;
        if budget_dollars.is_some() || judge_concurrency.is_some() {
            self.setup.config.budget_dollars = new_budget;
            self.setup.config.judge_concurrency = new_judge_concurrency;
            self.setup.config.write_to_run(&self.setup.run)?;
        }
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
            ends_at: self.ends_at.as_secs(),
            remaining_minutes,
            part_minutes,
            budget_dollars: self.budget_dollars,
            judge_concurrency: self.judge_concurrency,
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
                text: self.validate_live_brief(path)?,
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
        if let Some(prices) = update.prices.as_ref() {
            prices_check(prices, None)?;
            prices_check(&prices.resolved_for_provider(target_provider), None)?;
        }
        prices_check(
            &current.prices_raw.resolved_for_provider(target_provider),
            None,
        )?;
        let switched_provider = target_provider != current.provider;
        if switched_provider && update.model.is_none() {
            return Err(format!(
                "switching provider from \"{}\" to \"{}\" requires --model <model>",
                current.provider.as_str(),
                target_provider.as_str()
            ));
        }
        let resolved_auth = if switched_provider || update.account.is_some() {
            let top_provider = self.setup.config.provider.unwrap_or_default();
            let matches_top_provider = target_provider == top_provider;
            let top_account = self
                .setup
                .config
                .account
                .as_deref()
                .unwrap_or_else(|| default_account_for_provider(top_provider));
            let account = match update.account.as_deref() {
                Some(account) => {
                    validate_account_name(account)?;
                    account.to_owned()
                }
                None if matches_top_provider => top_account.to_owned(),
                None => default_account_for_provider(target_provider).to_owned(),
            };
            let auth_file = resolve_account_auth_file(&account)?;
            let canonical =
                validate_and_canonicalize_account_auth(&auth_file, &account, target_provider)?;
            let api_base = if switched_provider {
                if matches_top_provider {
                    self.setup.config.api_base.clone()
                } else {
                    target_provider.default_api_base().to_owned()
                }
            } else {
                current.api_base.clone()
            };
            let max_output_tokens = if switched_provider {
                if matches_top_provider {
                    self.setup.config.max_output_tokens
                } else if target_provider == Provider::Anthropic {
                    Some(DEFAULT_ANTHROPIC_MAX_OUTPUT_TOKENS)
                } else {
                    None
                }
            } else {
                current.max_output_tokens
            };
            let context_window_tokens = if switched_provider {
                self.setup
                    .config
                    .context_window_tokens_override
                    .unwrap_or_else(|| default_context_window_tokens(target_provider))
            } else {
                current.context_window_tokens
            };
            Some(ResolvedAuthUpdate {
                provider: target_provider,
                account,
                api_base,
                max_output_tokens,
                context_window_tokens,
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
    ) -> Result<(), String> {
        let agent = update.agent;
        let index = agent as usize - 1;
        let mut endpoint_changed = false;
        if let Some(auth) = resolved_auth {
            if let Some(proxy) = &self.setup.proxy
                && proxy.has_agent_sockets()
            {
                proxy.update_agent_upstream(
                    agent,
                    auth.provider,
                    &auth.api_base,
                    auth.auth_file.clone(),
                )?;
            }
            let top_provider = self.setup.config.provider.unwrap_or_default();
            let top_configured_provider = self.setup.config.provider;
            let slot = self.setup.config.slot_mut(agent);
            slot.provider = auth.provider;
            if auth.switched_provider {
                slot.configured_provider = if auth.provider == top_provider {
                    top_configured_provider
                } else {
                    Some(auth.provider)
                };
            }
            slot.account = auth.account;
            slot.api_base = auth.api_base;
            slot.max_output_tokens = auth.max_output_tokens;
            slot.context_window_tokens = auth.context_window_tokens;
            slot.auth_file = auth.auth_file.clone();
            self.agents[index].credential = Some(CredentialIdentity {
                provider: auth.provider,
                auth_file: resolve_auth_file_identity(&auth.auth_file),
            });
            endpoint_changed = true;
        }
        let run_dir = self.setup.run.clone();
        let slot = self.setup.config.slot_mut(agent);
        if let Some(name) = update.name {
            slot.name = Some(name);
        }
        match brief_update {
            Some(ResolvedBriefUpdate::Set { path, text }) => {
                if slot.brief.as_ref() != Some(&path) {
                    slot.brief_raw =
                        relative_path_between(&run_dir, &path).or_else(|| Some(path.clone()));
                    slot.brief = Some(path.clone());
                }
                self.setup.brief_texts.insert(path, text.clone());
                self.setup.brief_overrides.insert(agent, Some(text));
            }
            Some(ResolvedBriefUpdate::Clear) => {
                slot.brief = None;
                slot.brief_raw = None;
                self.setup.brief_overrides.insert(agent, None);
            }
            None => {}
        }
        if let Some(model) = update.model {
            if slot.model != model {
                endpoint_changed = true;
            }
            slot.model = model;
        }
        if let Some(effort) = update.reasoning_effort {
            if slot.reasoning_effort != effort {
                endpoint_changed = true;
            }
            slot.reasoning_effort = effort;
        }
        if let Some(prices) = update.prices {
            slot.prices_raw = prices;
        }
        slot.prices = slot.prices_raw.resolved_for_provider(slot.provider);
        if endpoint_changed {
            self.agents[index].referee_disabled = false;
        }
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
        let agent = update.agent;
        let message = update.message.take();
        let index = agent as usize - 1;
        let old_leg = self.agents[index].current_leg;
        let Some(new_leg) = old_leg.checked_add(1) else {
            return Ok(ControlReply::Error {
                error: "agent leg counter reached maximum value".to_owned(),
            });
        };
        self.cancel_in_flight_referee(index);
        self.agents[index].pending_referee_reset = None;
        if let Life::Running(running) = std::mem::replace(&mut self.agents[index].life, Life::Ended)
        {
            stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
        }
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        reset_agent_spool_directory(&self.setup.run, agent)?;
        let tokens = self.agents[index].journal.tokens();
        let old_prices = self.setup.effective_prices(agent).clone();
        let old_fallback_model = self.setup.effective_model(agent).to_owned();
        let session_dollars =
            self.agents[index]
                .spend_state
                .current_session_dollars(tokens, &old_prices, agent)?;
        let (active_model, active_prices) = match self.agents[index].spend_state.active_epoch() {
            Some(epoch) => (epoch.model.clone(), epoch.prices.clone()),
            None => (old_fallback_model, old_prices.clone()),
        };
        let session = session_directory(&self.setup.run, agent);
        write_session_leg(&self.setup.run, agent, old_leg)?;
        if let Err(error) = self.apply_slot_updates(update, brief_update, resolved_auth) {
            return Ok(ControlReply::Error { error });
        }
        self.agents[index].referee_disabled = false;
        let new_provider = self.setup.effective_runner(agent).provider;
        let new_model = self.setup.effective_model(agent).to_owned();
        let new_prices = self.setup.effective_prices(agent).clone();
        let new_name = self.setup.config.slot_name(agent).map(str::to_owned);
        let new_epoch = AgentEpoch {
            agent,
            model: new_model.clone(),
            prices: new_prices.clone(),
            tokens: TokenCounts::default(),
        };
        let trace_offset = trace_file_len(&self.setup.run, agent);
        if self.agents[index].journal.tool_calls > 0
            || self.agents[index].leg_submissions > 0
            || self.agents[index].journal.tokens() != TokenCounts::default()
        {
            self.agents[index].had_prior_activity = true;
        }
        let mut event = json!({
            "event": EVENT_AGENT_REPLACED,
            "agent": agent,
            "leg": new_leg,
            "live": true,
            "model": active_model,
            "prices": active_prices,
            "input_tokens": tokens.input_tokens,
            "cached_input_tokens": tokens.cached_input_tokens,
            "output_tokens": tokens.output_tokens,
            "dollars": session_dollars,
            "new_epoch": new_epoch,
            "trace_offset": trace_offset,
        });
        if let Some(name) = &new_name {
            event["role"] = json!(name);
        }
        self.journal.event(event)?;
        self.setup.config.write_to_run(&self.setup.run)?;

        self.agents[index].current_leg = new_leg;
        self.agents[index].leg_submissions = 0;
        self.agents[index].leg_resumed = false;
        self.agents[index].leg_trace_start_offset = trace_offset;
        self.agents[index].leg_start_at = since_epoch().as_secs();
        self.agents[index].last_referee_tool_calls = 0;
        self.agents[index].last_referee_at = Instant::now();
        self.agents[index].task_hints = LegTaskHints::default();
        self.agents[index].journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
        self.agents[index].last_journal_error = None;
        self.agents[index].journal_rejections_this_start = 0;
        self.agents[index]
            .spend_state
            .apply_replaced(session_dollars, Some(&new_epoch), agent)?;
        self.agents[index].has_session = false;
        self.agents[index].restart_times.clear();
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;
        self.agents[index].last_exit_failed = false;
        self.agents[index].last_failure_detail = None;

        retire_session_directory(&self.setup.run, agent)?;
        if let Some(proxy) = &self.setup.proxy {
            proxy.reset_agent_usage(agent)?;
        }
        write_session_leg_unseeded(&self.setup.run, agent)?;

        let mut initial_notice = String::new();
        if let Some(message) = message {
            initial_notice.push_str(&message);
            if !initial_notice.ends_with('\n') {
                initial_notice.push('\n');
            }
        }

        let quiesced_by = self.quiesced_triggered_by(self.agents[index].credential.as_ref());

        let prepare_result = (|| -> Result<(), String> {
            if self.setup.config.relay.is_some() {
                self.setup.session_create_dirs(agent)?;
                self.seed_leg_workspace(index)?;
                self.setup
                    .session_refresh_with_hints(agent, &self.agents[index].task_hints)?;
            } else {
                self.setup
                    .session_create_with_hints(agent, &self.agents[index].task_hints)?;
            }
            write_session_leg(&self.setup.run, agent, new_leg)?;
            self.agents[index].has_session = true;
            if !initial_notice.is_empty() {
                inbox_deliver(&mut self.agents[index], INBOX_MODIFY_KIND, &initial_notice)?;
            }
            Ok(())
        })();

        match (prepare_result, quiesced_by) {
            (Ok(()), Some(triggered_by)) => {
                self.agents[index].life = Life::UsageLimited;
                self.journal.event(json!({
                    "event": EVENT_AGENT_QUIESCED,
                    "agent": agent,
                    "reason": EXIT_USAGE_LIMIT,
                    "triggered_by": triggered_by,
                }))?;
            }
            (Ok(()), None) => {
                self.agent_start(index)?;
            }
            (Err(error), Some(triggered_by)) => {
                self.agents[index].last_exit_failed = true;
                self.agents[index].last_failure_detail = Some(error);
                self.agents[index].life = Life::UsageLimited;
                self.journal.event(json!({
                    "event": EVENT_AGENT_QUIESCED,
                    "agent": agent,
                    "reason": EXIT_USAGE_LIMIT,
                    "triggered_by": triggered_by,
                }))?;
            }
            (Err(error), None) => {
                self.handle_agent_session_fault(index, error)?;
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
        let agent = update.agent;
        let message = update.message.take();
        let index = agent as usize - 1;
        let was_active = self.agents[index].is_active();
        let old_model = self.setup.effective_model(agent).to_owned();
        let old_effort = self.setup.effective_reasoning_effort(agent).to_owned();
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
        if !need_restart && !was_active {
            return Ok(ControlReply::Error {
                error: format!(
                    "agent {agent} is not active; pass --restart or use `smenos replace {} {agent}` to start it again",
                    self.setup.run.display()
                ),
            });
        }
        if let Err(error) = prepare_session_for_modify(&self.setup.run, agent) {
            return Ok(ControlReply::Error { error });
        }
        let saved_slot = self.setup.config.slot(agent).clone();
        let saved_brief_override = self.setup.brief_overrides.get(&agent).cloned();
        let saved_referee_disabled = self.agents[index].referee_disabled;
        if let Err(error) = self.apply_slot_updates(update, brief_update, None) {
            return Ok(ControlReply::Error { error });
        }
        let task_changed = match self
            .setup
            .session_refresh_with_hints(agent, &self.agents[index].task_hints)
        {
            Ok(changed) => changed,
            Err(error) => {
                *self.setup.config.slot_mut(agent) = saved_slot;
                match saved_brief_override {
                    Some(value) => {
                        self.setup.brief_overrides.insert(agent, value);
                    }
                    None => {
                        self.setup.brief_overrides.remove(&agent);
                    }
                }
                self.agents[index].referee_disabled = saved_referee_disabled;
                self.setup.restore_session_config(agent);
                return Ok(ControlReply::Error { error });
            }
        };

        let mut notice = String::new();
        let post_reset_message = message.clone();
        if task_changed {
            notice.push_str(INBOX_MODIFIED_TASK_CHANGED);
        }
        if let Some(message) = message {
            notice.push_str(&message);
            if !notice.ends_with('\n') {
                notice.push('\n');
            }
        }

        if !need_restart
            && !notice.is_empty()
            && let Err(error) = inbox_deliver(&mut self.agents[index], INBOX_MODIFY_KIND, &notice)
        {
            *self.setup.config.slot_mut(agent) = saved_slot;
            match saved_brief_override {
                Some(value) => {
                    self.setup.brief_overrides.insert(agent, value);
                }
                None => {
                    self.setup.brief_overrides.remove(&agent);
                }
            }
            self.agents[index].referee_disabled = saved_referee_disabled;
            self.setup.restore_session_config(agent);
            let _ = self
                .setup
                .session_refresh_with_hints(agent, &self.agents[index].task_hints);
            return Ok(ControlReply::Error { error });
        }

        if need_restart || task_changed || !notice.is_empty() {
            self.cancel_in_flight_referee(index);
            self.agents[index].pending_referee_reset = None;
            self.agents[index].last_referee_at = Instant::now();
            self.agents[index].last_referee_tool_calls = self.agents[index].journal.tool_calls;
        }

        let saved_waiting_cap_reset = if need_restart {
            let waiting = match std::mem::replace(&mut self.agents[index].life, Life::Ended) {
                Life::Running(running) => {
                    stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
                    None
                }
                Life::WaitingCapReset { reason, notice } => Some((reason, notice)),
                _ => None,
            };
            self.agent_journal_read(index)?;
            waiting
        } else {
            if (task_changed || !notice.is_empty())
                && matches!(self.agents[index].life, Life::WaitingRefereeContinue { .. })
            {
                self.agents[index].life = Life::WaitingContinue {
                    after: Instant::now(),
                };
            }
            None
        };

        let new_model = self.setup.effective_model(agent).to_owned();
        let new_prices = self.setup.effective_prices(agent).clone();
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
        let mut event = json!({
            "event": EVENT_AGENT_MODIFIED,
            "agent": agent,
            "model": new_model,
            "task_changed": task_changed,
            "restarted": need_restart,
        });
        if let Some(name) = &new_name {
            event["role"] = json!(name);
        }
        if let Some(epoch) = &new_epoch {
            event["agent_epoch"] = json!(epoch);
        }
        self.journal.event(event)?;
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
            let (saved_reason, saved_notice) = match saved_waiting_cap_reset {
                Some((reason, notice)) => (Some(reason), notice),
                None => (None, None),
            };
            match hard_reason.or(saved_reason) {
                Some(reset_reason) => {
                    let formatted = post_reset_message.map(|mut msg| {
                        if !msg.ends_with('\n') {
                            msg.push('\n');
                        }
                        msg
                    });
                    let combined_notice = match (saved_notice, formatted) {
                        (Some(mut existing), Some(next)) => {
                            existing.push_str(&next);
                            Some(existing)
                        }
                        (Some(existing), None) => Some(existing),
                        (None, Some(next)) => Some(next),
                        (None, None) => None,
                    };
                    self.begin_or_defer_cap_reset(index, reset_reason, combined_notice)?;
                }
                None => {
                    self.agent_start(index)?;
                }
            }
        } else if let Life::WaitingCapReset {
            notice: pending_notice,
            ..
        } = &mut self.agents[index].life
            && let Some(mut msg) = post_reset_message
        {
            if !msg.ends_with('\n') {
                msg.push('\n');
            }
            match pending_notice {
                Some(existing) => existing.push_str(&msg),
                None => *pending_notice = Some(msg),
            }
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

fn split_flag(arg: &str) -> Option<(&str, Option<&str>)> {
    if !arg.starts_with("--") || arg == "--" {
        return None;
    }
    match arg.split_once('=') {
        Some((flag, value)) => Some((flag, Some(value))),
        None => Some((arg, None)),
    }
}

fn take_flag_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    args: &'a [String],
    index: &mut usize,
) -> Result<&'a str, String> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(format!("{flag} requires a value"));
        }
        return Ok(value);
    }
    let Some(value) = args.get(*index) else {
        return Err(format!("{flag} requires a value"));
    };
    *index += 1;
    Ok(value.as_str())
}

fn parse_positive_f64(flag: &str, raw: &str) -> Result<f64, String> {
    let value: f64 = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give a finite number above zero"))?;
    if !value.is_finite() || value <= 0.0 {
        return Err(format!("{flag} is {raw}; give a finite number above zero"));
    }
    Ok(value)
}

fn parse_positive_u32(flag: &str, raw: &str) -> Result<u32, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{flag} is {raw:?}; give an integer of at least 1"));
    }
    let value: u32 = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give an integer of at least 1"))?;
    if value == 0 {
        return Err(format!("{flag} is {raw}; give an integer of at least 1"));
    }
    Ok(value)
}

fn parse_positive_usize(flag: &str, raw: &str) -> Result<NonZeroUsize, String> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("{flag} is {raw:?}; give an integer of at least 1"));
    }
    let value: usize = raw
        .parse()
        .map_err(|_| format!("{flag} is {raw:?}; give an integer of at least 1"))?;
    NonZeroUsize::new(value)
        .ok_or_else(|| format!("{flag} is {raw}; give an integer of at least 1"))
}

pub fn parse_drain_args(arguments: &[String]) -> Result<Option<NonZeroUsize>, String> {
    let mut max_submissions: Option<NonZeroUsize> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{DRAIN_USAGE}`"));
        };
        match flag {
            "--max-submissions" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if max_submissions.is_some() {
                    return Err("--max-submissions was given more than once".to_owned());
                }
                max_submissions = Some(parse_positive_usize("--max-submissions", raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{DRAIN_USAGE}`"));
            }
        }
    }
    Ok(max_submissions)
}

pub(super) fn parse_agent_number(agent: &str) -> Result<u32, String> {
    let number: u32 = agent.parse().map_err(|_| {
        format!("{agent:?} is not an agent's number; give one that `smenos status` lists")
    })?;
    if number == 0 {
        return Err(
            "\"0\" is not an agent's number; agent numbers start at 1 (see `smenos status`)"
                .to_owned(),
        );
    }
    Ok(number)
}

fn parse_brief_cli_path(raw: &str) -> Result<PathBuf, String> {
    if raw.trim().is_empty() {
        return Err("--brief is blank; give a readable UTF-8 brief file".to_owned());
    }
    resolve_cli_path(raw, "--brief")
}

fn parse_provider_flag(raw: &str) -> Result<Provider, String> {
    match raw {
        "openai" | "openai-responses" => Ok(Provider::OpenAiResponses),
        "anthropic" => Ok(Provider::Anthropic),
        "openrouter" => Ok(Provider::OpenRouter),
        _ => Err(format!(
            "unknown --provider {raw:?}; use openai-responses, anthropic or openrouter"
        )),
    }
}

pub(super) struct AgentUpdateFlags {
    pub(super) name: Option<String>,
    pub(super) brief: Option<BriefUpdate>,
    pub(super) provider: Option<Provider>,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<String>,
    pub(super) prices: Option<Prices>,
    pub(super) account: Option<String>,
    pub(super) message: Option<String>,
    pub(super) restart: bool,
}

impl AgentUpdateFlags {
    pub(super) fn is_empty(&self) -> bool {
        self.name.is_none()
            && self.brief.is_none()
            && self.provider.is_none()
            && self.model.is_none()
            && self.reasoning_effort.is_none()
            && self.prices.is_none()
            && self.account.is_none()
            && self.message.is_none()
            && !self.restart
    }
}

pub(super) fn parse_agent_update_flags(
    arguments: &[String],
    allow_restart: bool,
    allow_account_and_provider: bool,
    usage: &str,
) -> Result<AgentUpdateFlags, String> {
    let mut name: Option<String> = None;
    let mut brief: Option<BriefUpdate> = None;
    let mut provider: Option<Provider> = None;
    let mut model: Option<String> = None;
    let mut reasoning_effort: Option<String> = None;
    let mut prices: Option<Prices> = None;
    let mut account: Option<String> = None;
    let mut message: Option<String> = None;
    let mut restart = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{usage}`"));
        };
        match flag {
            "--name" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if name.is_some() {
                    return Err("--name was given more than once".to_owned());
                }
                name = Some(raw.to_owned());
            }
            "--brief" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                match &brief {
                    Some(BriefUpdate::Set(_)) => {
                        return Err("--brief was given more than once".to_owned());
                    }
                    Some(BriefUpdate::Clear) => {
                        return Err(
                            "cannot combine --brief and --no-brief; pass --brief <file> to set a brief or --no-brief to clear it"
                                .to_owned(),
                        );
                    }
                    None => {
                        brief = Some(BriefUpdate::Set(parse_brief_cli_path(raw)?));
                    }
                }
            }
            "--no-brief" => {
                if inline.is_some() {
                    return Err("--no-brief does not take a value".to_owned());
                }
                match &brief {
                    Some(BriefUpdate::Clear) => {
                        return Err("--no-brief was given more than once".to_owned());
                    }
                    Some(BriefUpdate::Set(_)) => {
                        return Err(
                            "cannot combine --brief and --no-brief; pass --brief <file> to set a brief or --no-brief to clear it"
                                .to_owned(),
                        );
                    }
                    None => {
                        brief = Some(BriefUpdate::Clear);
                    }
                }
            }
            "--provider" if allow_account_and_provider => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if provider.is_some() {
                    return Err("--provider was given more than once".to_owned());
                }
                provider = Some(parse_provider_flag(raw)?);
            }
            "--model" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if model.is_some() {
                    return Err("--model was given more than once".to_owned());
                }
                model = Some(raw.to_owned());
            }
            "--reasoning-effort" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if reasoning_effort.is_some() {
                    return Err("--reasoning-effort was given more than once".to_owned());
                }
                reasoning_effort = Some(raw.to_owned());
            }
            "--prices" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if prices.is_some() {
                    return Err("--prices was given more than once".to_owned());
                }
                prices = Some(parse_prices_flag(raw)?);
            }
            "--account" if allow_account_and_provider => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if account.is_some() {
                    return Err("--account was given more than once".to_owned());
                }
                validate_account_name(raw)?;
                account = Some(raw.to_owned());
            }
            "--message" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if message.is_some() {
                    return Err("--message was given more than once".to_owned());
                }
                message = Some(raw.to_owned());
            }
            "--restart" if allow_restart => {
                if inline.is_some() {
                    return Err("--restart does not take a value".to_owned());
                }
                if restart {
                    return Err("--restart was given more than once".to_owned());
                }
                restart = true;
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{usage}`"));
            }
        }
    }
    Ok(AgentUpdateFlags {
        name,
        brief,
        provider,
        model,
        reasoning_effort,
        prices,
        account,
        message,
        restart,
    })
}

pub(crate) fn canonicalize_run_cli(run_raw: &str) -> Result<PathBuf, String> {
    let resolved = resolve_cli_path(run_raw, "run directory")?;
    resolved.canonicalize().map_err(|error| {
        format!(
            "cannot use the run directory {}: {error}",
            resolved.display()
        )
    })
}

pub(super) fn canonicalize_run_arg(run: &Path) -> Result<PathBuf, String> {
    let raw = run
        .to_str()
        .ok_or_else(|| format!("run directory {} is not valid UTF-8", run.display()))?;
    canonicalize_run_cli(raw)
}

pub fn stop(run_raw: &str, arguments: &[String]) -> Result<(), String> {
    if let Some(extra) = arguments.first() {
        return Err(format!("unexpected argument {extra:?}; use `{STOP_USAGE}`"));
    }
    let run = canonicalize_run_cli(run_raw)?;
    match control_send_with_inactive(&run, &ControlRequest::Stop, stop_not_active_error)? {
        ControlReply::Stopped => {
            println!("smenos: stopping run {}", run.display());
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

pub fn extend(run: &Path, arguments: &[String]) -> Result<(), String> {
    let mut add_minutes: Option<f64> = None;
    let mut budget_dollars: Option<f64> = None;
    let mut judge_concurrency: Option<u32> = None;
    let mut index = 0;
    while index < arguments.len() {
        let arg = &arguments[index];
        index += 1;
        let Some((flag, inline)) = split_flag(arg) else {
            return Err(format!("unexpected argument {arg:?}; use `{EXTEND_USAGE}`"));
        };
        match flag {
            "--add-minutes" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if add_minutes.is_some() {
                    return Err("--add-minutes was given more than once".to_owned());
                }
                let value = parse_positive_f64("--add-minutes", raw)?;
                let delta = validate_add_minutes(value)?;
                if Instant::now().checked_add(delta).is_none()
                    || since_epoch().checked_add(delta).is_none()
                {
                    return Err(format!(
                        "--add-minutes is {value}, which is too large to time; give fewer minutes"
                    ));
                }
                add_minutes = Some(value);
            }
            "--budget-dollars" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if budget_dollars.is_some() {
                    return Err("--budget-dollars was given more than once".to_owned());
                }
                budget_dollars = Some(parse_positive_f64("--budget-dollars", raw)?);
            }
            "--judge-concurrency" => {
                let raw = take_flag_value(flag, inline, arguments, &mut index)?;
                if judge_concurrency.is_some() {
                    return Err("--judge-concurrency was given more than once".to_owned());
                }
                judge_concurrency = Some(parse_positive_u32("--judge-concurrency", raw)?);
            }
            _ => {
                return Err(format!("unknown flag {flag:?}; use `{EXTEND_USAGE}`"));
            }
        }
    }
    if add_minutes.is_none() && budget_dollars.is_none() && judge_concurrency.is_none() {
        return Err(format!(
            "give at least one of --add-minutes <minutes>, --budget-dollars <dollars> or --judge-concurrency <n>; use `{EXTEND_USAGE}`"
        ));
    }
    let run = canonicalize_run_arg(run)?;
    let request = ControlRequest::Extend {
        add_minutes,
        budget_dollars,
        judge_concurrency,
    };
    match control_send(&run, &request)? {
        ControlReply::Ok {
            ends_at: _,
            remaining_minutes,
            part_minutes,
            budget_dollars,
            judge_concurrency,
        } => {
            println!(
                "smenos: extended current part to {part_minutes:.1} min ({remaining_minutes:.1} min remaining), budget ${budget_dollars:.2}, judge_concurrency {judge_concurrency}"
            );
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

pub fn modify(run: &Path, agent: &str, arguments: &[String]) -> Result<(), String> {
    let number = parse_agent_number(agent)?;
    let flags = parse_agent_update_flags(arguments, true, false, MODIFY_USAGE)?;
    if flags.is_empty() {
        return Err(format!(
            "give at least one of --name, --brief, --no-brief, --model, --reasoning-effort, --prices, --message or --restart; use `{MODIFY_USAGE}`"
        ));
    }
    let model_without_prices = flags.model.is_some() && flags.prices.is_none();
    let run = canonicalize_run_arg(run)?;
    let (brief, no_brief) = BriefUpdate::into_wire(flags.brief);
    let request = ControlRequest::Modify {
        agent: number,
        name: flags.name,
        brief,
        no_brief,
        model: flags.model,
        reasoning_effort: flags.reasoning_effort,
        prices: flags.prices,
        message: flags.message,
        restart: flags.restart,
    };
    match control_send(&run, &request)? {
        ControlReply::AgentModified {
            agent,
            name,
            model,
            prices,
            task_changed,
            restarted,
        } => {
            let name_label = name.as_deref().unwrap_or("-");
            let action = if restarted {
                "restarted in place"
            } else {
                "updated in place"
            };
            let price_note = if model_without_prices {
                format!(
                    "; kept prices ({},{},{}) - pass --prices to reprice",
                    prices.input, prices.cached_input, prices.output
                )
            } else {
                String::new()
            };
            println!(
                "smenos: agent {agent} {action} (name {name_label}, model {model}, task_changed {task_changed}{price_note})"
            );
            Ok(())
        }
        ControlReply::Error { error } => Err(error),
        _ => Err("unexpected control reply from supervisor".to_owned()),
    }
}

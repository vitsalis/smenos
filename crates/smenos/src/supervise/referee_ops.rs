use super::{
    CredentialIdentity, INBOX_MODIFY_KIND, INBOX_REFEREE_WARN_KIND, INBOX_WRAP_UP_BUDGET,
    INBOX_WRAP_UP_BUDGET_KIND, INBOX_WRAP_UP_CONTEXT, INBOX_WRAP_UP_CONTEXT_KIND, LegResetReason,
    Life, Phase, Reason, Standing, Supervisor,
    lifecycle::{inbox_deliver, inbox_put_to, stop_running_agent},
    reached_budget_cap, resolve_auth_file_identity, shares_credential,
};
use crate::auth::default_account_for_provider;
use crate::config::{
    BatonMode, DEFAULT_CHECK_EVERY_TURNS, DEFAULT_MODEL_CALL_SECONDS_MAX, Prices,
    RELAY_PLATEAU_THRESHOLD, RELAY_REFEREE_REASONING_EFFORT, RefereeSpec, SandboxMode,
    WRAP_UP_FRACTION,
};
use crate::events::{RunEvent, since_epoch};
use crate::fs_safe::prepare_agent_overlay_workdir;
use crate::judge::POLL_PAUSE;
use crate::referee::{
    self, CustomRefereeOutcome, CustomRefereeRun, CustomRefereeStartSpec, LegDigestInput,
    ModelEndpoint, RefereeAction, RefereeAgentSnapshot, RefereeDecision, RefereeError,
    RefereeInput, RefereeVerdict,
};
use crate::session_dir::{SessionLegMarker, TRACES_DIRECTORY_NAME, write_session_leg};
use crate::spend::{AgentEpoch, TokenCounts, add_finite_dollars};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const REFEREE_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

pub(super) struct InFlightCustomReferee {
    pub(super) run: CustomRefereeRun,
    pub(super) trigger_legs: BTreeMap<u32, u64>,
}

pub(super) struct InFlightReferee {
    pub(super) leg: u64,
    pub(super) tool_calls_at_trigger: u64,
    pub(super) leg_submissions_at_trigger: u64,
    pub(super) prices: Prices,
    pub(super) credential: CredentialIdentity,
    pub(super) handle: JoinHandle<Result<RefereeVerdict, RefereeError>>,
}

pub(super) struct DrainingReferee {
    pub(super) agent: u32,
    pub(super) leg: u64,
    pub(super) prices: Prices,
    pub(super) handle: JoinHandle<Result<RefereeVerdict, RefereeError>>,
}

impl Supervisor {
    pub(super) fn cancel_in_flight_referee(&mut self, index: usize) {
        if let Some(inflight) = self.agents[index].leg.in_flight_referee.take() {
            self.draining_referees.push(DrainingReferee {
                agent: self.agents[index].number,
                leg: inflight.leg,
                prices: inflight.prices,
                handle: inflight.handle,
            });
        }
    }

    pub(super) fn poll_draining_referees(&mut self) -> Result<bool, String> {
        let draining = std::mem::take(&mut self.draining_referees);
        let mut finished_any = false;
        for item in draining {
            if !item.handle.is_finished() {
                self.draining_referees.push(item);
                continue;
            }
            finished_any = true;
            let outcome = item
                .handle
                .join()
                .map_err(|_| format!("referee worker thread panicked for agent {}", item.agent))?;
            self.record_cancelled_referee_outcome(item.agent, item.leg, &item.prices, outcome)?;
        }
        Ok(finished_any)
    }

    pub(super) fn drain_referees_bounded_on_shutdown(
        &mut self,
        skip_grace: bool,
    ) -> Result<bool, String> {
        let _ = self.poll_draining_referees()?;
        let mut interrupted_during_grace = false;
        if !self.draining_referees.is_empty() && !skip_grace {
            let grace_deadline = Instant::now() + REFEREE_SHUTDOWN_GRACE;
            while !self.draining_referees.is_empty() && Instant::now() < grace_deadline {
                self.control_poll()?;
                let _ = self.poll_draining_referees()?;
                if self.draining_referees.is_empty() {
                    break;
                }
                if self.interrupted.load(Ordering::Relaxed) {
                    interrupted_during_grace = true;
                    self.phase = Phase::Ending;
                    break;
                }
                std::thread::sleep(POLL_PAUSE);
            }
        }
        let leftover = std::mem::take(&mut self.draining_referees);
        for item in leftover {
            if item.handle.is_finished() {
                let outcome = item.handle.join().map_err(|_| {
                    format!("referee worker thread panicked for agent {}", item.agent)
                })?;
                self.record_cancelled_referee_outcome(item.agent, item.leg, &item.prices, outcome)?;
            } else {
                drop(item.handle);
                self.journal.event(&RunEvent::RefereeCheck {
                    agent: Some(item.agent),
                    leg: Some(item.leg),
                    tool_calls: None,
                    trigger: "plateau".to_owned(),
                    status: "cancelled".to_owned(),
                    cancelled: true,
                    stale_discarded: false,
                    actions_count: None,
                    verdict: Some("cancelled".to_owned()),
                    decision: None,
                    plateau_score: None,
                    diagnosis: None,
                    error: None,
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 0,
                    referee_spend_dollars: 0.0,
                })?;
            }
        }
        Ok(interrupted_during_grace)
    }

    fn record_cancelled_referee_outcome(
        &mut self,
        agent: u32,
        leg: u64,
        prices: &Prices,
        outcome: Result<RefereeVerdict, RefereeError>,
    ) -> Result<(), String> {
        match outcome {
            Ok(verdict) => {
                let call_dollars =
                    self.record_referee_tokens_with_prices(agent, prices, verdict.usage)?;
                self.journal.event(&RunEvent::RefereeCheck {
                    agent: Some(agent),
                    leg: Some(leg),
                    tool_calls: None,
                    trigger: "plateau".to_owned(),
                    status: "ok".to_owned(),
                    cancelled: true,
                    stale_discarded: false,
                    actions_count: None,
                    verdict: None,
                    decision: Some(verdict.decision.as_str().to_owned()),
                    plateau_score: Some(verdict.plateau_score),
                    diagnosis: Some(verdict.diagnosis),
                    error: None,
                    input_tokens: verdict.usage.input_tokens,
                    cached_input_tokens: verdict.usage.cached_input_tokens,
                    cache_write_input_tokens: verdict.usage.cache_write_input_tokens,
                    output_tokens: verdict.usage.output_tokens,
                    referee_spend_dollars: call_dollars,
                })?;
            }
            Err(RefereeError::Transient { detail, usage }) => {
                let tokens = usage.unwrap_or_default();
                let call_dollars = self.record_referee_tokens_with_prices(agent, prices, tokens)?;
                self.journal.event(&RunEvent::RefereeCheck {
                    agent: Some(agent),
                    leg: Some(leg),
                    tool_calls: None,
                    trigger: "plateau".to_owned(),
                    status: "transient_error".to_owned(),
                    cancelled: true,
                    stale_discarded: false,
                    actions_count: None,
                    verdict: None,
                    decision: None,
                    plateau_score: None,
                    diagnosis: None,
                    error: Some(detail),
                    input_tokens: tokens.input_tokens,
                    cached_input_tokens: tokens.cached_input_tokens,
                    cache_write_input_tokens: tokens.cache_write_input_tokens,
                    output_tokens: tokens.output_tokens,
                    referee_spend_dollars: call_dollars,
                })?;
            }
            Err(RefereeError::Fatal { detail, usage }) => {
                let tokens = usage.unwrap_or_default();
                let call_dollars = self.record_referee_tokens_with_prices(agent, prices, tokens)?;
                self.journal.event(&RunEvent::RefereeCheck {
                    agent: Some(agent),
                    leg: Some(leg),
                    tool_calls: None,
                    trigger: "plateau".to_owned(),
                    status: "fatal_error".to_owned(),
                    cancelled: true,
                    stale_discarded: false,
                    actions_count: None,
                    verdict: None,
                    decision: None,
                    plateau_score: None,
                    diagnosis: None,
                    error: Some(detail),
                    input_tokens: tokens.input_tokens,
                    cached_input_tokens: tokens.cached_input_tokens,
                    cache_write_input_tokens: tokens.cache_write_input_tokens,
                    output_tokens: tokens.output_tokens,
                    referee_spend_dollars: call_dollars,
                })?;
            }
            Err(RefereeError::UsageLimit(detail)) => {
                self.journal.event(&RunEvent::RefereeCheck {
                    agent: Some(agent),
                    leg: Some(leg),
                    tool_calls: None,
                    trigger: "plateau".to_owned(),
                    status: "usage_limit".to_owned(),
                    cancelled: true,
                    stale_discarded: false,
                    actions_count: None,
                    verdict: None,
                    decision: None,
                    plateau_score: None,
                    diagnosis: None,
                    error: Some(detail),
                    input_tokens: 0,
                    cached_input_tokens: 0,
                    cache_write_input_tokens: 0,
                    output_tokens: 0,
                    referee_spend_dollars: 0.0,
                })?;
            }
        }
        Ok(())
    }

    pub(super) fn model_endpoint_for_referee(&self) -> (ModelEndpoint, Prices, CredentialIdentity) {
        if let Some(spec) = &self.setup.config.referee_model {
            let endpoint = ModelEndpoint {
                provider: spec.provider,
                model: spec.model.clone(),
                reasoning_effort: spec.reasoning_effort.clone(),
                api_base: spec.api_base.clone(),
                auth_file: spec.auth_file.clone(),
                max_output_tokens: spec.max_output_tokens,
                timeout: Duration::from_secs(
                    spec.timeout_seconds
                        .unwrap_or(DEFAULT_MODEL_CALL_SECONDS_MAX),
                ),
            };
            let credential = CredentialIdentity {
                provider: spec.provider,
                auth_file: resolve_auth_file_identity(&spec.auth_file),
            };
            return (endpoint, spec.prices.clone(), credential);
        }
        let slot_agent = self
            .agents
            .iter()
            .find(|agent| agent.is_active())
            .map_or(1, |agent| agent.number);
        let native = self.setup.runner(slot_agent);
        let credential = self
            .agents
            .get(slot_agent as usize - 1)
            .and_then(|agent| agent.credential.clone())
            .unwrap_or_else(|| CredentialIdentity {
                provider: native.provider,
                auth_file: resolve_auth_file_identity(native.auth_file),
            });
        let top_provider = self.setup.config.provider.unwrap_or_default();
        let top_account = self
            .setup
            .config
            .account
            .as_deref()
            .unwrap_or_else(|| default_account_for_provider(top_provider));
        if let (Some(top_model), Some(top_prices)) =
            (&self.setup.config.model, &self.setup.config.prices)
            && native.provider == top_provider
            && native.api_base == self.setup.config.api_base
            && native.account == top_account
        {
            let trimmed = self.setup.config.reasoning_effort.trim();
            let effort = if trimmed.eq_ignore_ascii_case("none")
                || trimmed.eq_ignore_ascii_case("off")
                || trimmed.eq_ignore_ascii_case("low")
                || trimmed.eq_ignore_ascii_case("medium")
            {
                self.setup.config.reasoning_effort.as_str()
            } else {
                RELAY_REFEREE_REASONING_EFFORT
            };
            let endpoint = ModelEndpoint {
                provider: top_provider,
                model: top_model.clone(),
                reasoning_effort: effort.to_owned(),
                api_base: self.setup.config.api_base.clone(),
                auth_file: native.auth_file.to_path_buf(),
                max_output_tokens: self.setup.config.max_output_tokens,
                timeout: Duration::from_secs(DEFAULT_MODEL_CALL_SECONDS_MAX),
            };
            let resolved_prices = top_prices.resolved_for_provider(top_provider);
            return (endpoint, resolved_prices, credential);
        }
        let trimmed = native.reasoning_effort.trim();
        let effort = if trimmed.eq_ignore_ascii_case("none")
            || trimmed.eq_ignore_ascii_case("off")
            || trimmed.eq_ignore_ascii_case("low")
            || trimmed.eq_ignore_ascii_case("medium")
        {
            native.reasoning_effort
        } else {
            RELAY_REFEREE_REASONING_EFFORT
        };
        let endpoint = ModelEndpoint {
            provider: native.provider,
            model: native.model.to_owned(),
            reasoning_effort: effort.to_owned(),
            api_base: native.api_base.to_owned(),
            auth_file: native.auth_file.to_path_buf(),
            max_output_tokens: native.max_output_tokens,
            timeout: Duration::from_secs(DEFAULT_MODEL_CALL_SECONDS_MAX),
        };
        let prices = self.setup.config.prices_for_agent(slot_agent).clone();
        (endpoint, prices, credential)
    }

    fn record_referee_tokens_with_prices(
        &mut self,
        agent: u32,
        prices: &Prices,
        tokens: TokenCounts,
    ) -> Result<f64, String> {
        tokens.validate(&format!("agent {agent} referee usage"))?;
        let call_dollars = tokens.dollars(prices)?;
        self.referee_spent = add_finite_dollars(self.referee_spent, call_dollars, "referee spend")?;
        Ok(call_dollars)
    }

    fn handle_referee_usage_limit(
        &mut self,
        trigger_index: usize,
        referee_credential: &CredentialIdentity,
        message: String,
    ) -> Result<Option<Reason>, String> {
        let matching_active: Vec<usize> = self
            .agents
            .iter()
            .enumerate()
            .filter_map(|(idx, agent)| {
                (agent.is_active()
                    && shares_credential(Some(referee_credential), agent.credential.as_ref()))
                .then_some(idx)
            })
            .collect();
        if let Some(&first_match) = matching_active.first() {
            return self.handle_usage_limit(first_match, Some(message));
        }
        if self.setup.config.referee_model.is_none()
            && self.agents.iter().any(|agent| agent.is_active())
        {
            let triggered_by = self.agents[trigger_index].number;
            self.record_quiesced_credential(Some(referee_credential), triggered_by);
            return Ok(None);
        }
        Ok(Some(Reason::UsageLimit {
            agent: self.agents[trigger_index].number,
            output_last_line: Some(message),
        }))
    }

    pub(super) fn hard_leg_cap_reason(
        &mut self,
        index: usize,
    ) -> Result<Option<LegResetReason>, String> {
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        if let Some(leg_budget_dollars) = self.slot_leg_dollars(number) {
            let tokens = self.agents[index].journal.tokens();
            let prices = self.setup.config.prices_for_agent(number);
            let leg_dollars = self.agents[index]
                .spend_state
                .current_session_dollars(tokens, prices, number)?;
            if reached_budget_cap(leg_dollars, leg_budget_dollars) {
                return Ok(Some(LegResetReason::LegBudget));
            }
        }
        let window = self.setup.config.context_window_for_agent(number);
        if self.agents[index].journal.peak_context_tokens() >= window {
            return Ok(Some(LegResetReason::ContextWindow));
        }
        Ok(None)
    }

    pub(super) fn maybe_deliver_wrap_up_warnings(&mut self, index: usize) -> Result<bool, String> {
        if !self.agents[index].has_session || !self.agents[index].is_active() {
            return Ok(false);
        }
        let mut delivered = false;
        let number = self.agents[index].number;
        let window = self.setup.config.context_window_for_agent(number);
        let ctx_threshold = (WRAP_UP_FRACTION * window as f64) as u64;
        let peak_ctx = self.agents[index].journal.peak_context_tokens();
        if !self.agents[index].leg.warned_context_wrap_up
            && ctx_threshold > 0
            && peak_ctx >= ctx_threshold
            && peak_ctx < window
        {
            self.agents[index].leg.warned_context_wrap_up = true;
            self.cancel_in_flight_referee(index);
            if let Err(error) = inbox_deliver(
                &mut self.agents[index],
                INBOX_WRAP_UP_CONTEXT_KIND,
                INBOX_WRAP_UP_CONTEXT,
            ) {
                self.handle_agent_session_fault(index, error)?;
                return Ok(false);
            }
            delivered = true;
        }
        if !self.agents[index].leg.warned_budget_wrap_up
            && let Some(leg_cap) = self.slot_leg_dollars(number)
        {
            let tokens = self.agents[index].journal.tokens();
            let prices = self.setup.config.prices_for_agent(number);
            let leg_spend = self.agents[index]
                .spend_state
                .current_session_dollars(tokens, prices, number)?;
            let budget_threshold = WRAP_UP_FRACTION * leg_cap;
            if reached_budget_cap(leg_spend, budget_threshold)
                && !reached_budget_cap(leg_spend, leg_cap)
            {
                self.agents[index].leg.warned_budget_wrap_up = true;
                self.cancel_in_flight_referee(index);
                if let Err(error) = inbox_deliver(
                    &mut self.agents[index],
                    INBOX_WRAP_UP_BUDGET_KIND,
                    INBOX_WRAP_UP_BUDGET,
                ) {
                    self.handle_agent_session_fault(index, error)?;
                    return Ok(false);
                }
                delivered = true;
            }
        }
        Ok(delivered)
    }

    pub(super) fn begin_or_defer_cap_reset(
        &mut self,
        index: usize,
        reason: LegResetReason,
        initial_modify_notice: Option<String>,
    ) -> Result<Option<Reason>, String> {
        let agent = self.agents[index].number;
        let current_leg = self.agents[index].leg.current;
        self.cancel_in_flight_referee(index);
        self.agents[index].leg.quiesced_idle = false;
        let mut was_waiting_cap = false;
        let existing_notice = match std::mem::replace(&mut self.agents[index].life, Life::Ended) {
            Life::Running(running) => {
                stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
                None
            }
            Life::WaitingCapReset { notice, .. } => {
                was_waiting_cap = true;
                notice
            }
            _ => None,
        };
        let merged_notice = match (existing_notice, initial_modify_notice) {
            (Some(mut prev), Some(next)) => {
                if !prev.ends_with('\n') {
                    prev.push('\n');
                }
                prev.push_str(&next);
                Some(prev)
            }
            (Some(prev), None) => Some(prev),
            (None, Some(next)) => Some(next),
            (None, None) => None,
        };
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        if self.budget_cap_reached()? {
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: merged_notice,
            };
            return Ok(Some(Reason::Budget));
        }
        if Instant::now() >= self.deadline {
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: merged_notice,
            };
            return Ok(Some(Reason::Time));
        }
        if self.has_unsettled_submission(agent, current_leg) {
            let reason_str = reason.as_str().to_owned();
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: merged_notice,
            };
            if !was_waiting_cap {
                self.journal.event(&RunEvent::AgentWaitingCap {
                    agent,
                    leg: current_leg,
                    reason: reason_str,
                })?;
            }
            return Ok(None);
        }
        self.reset_agent_leg_with_notice(index, reason, merged_notice.as_deref())?;
        Ok(None)
    }

    fn can_trigger_plateau_referee(&self, index: usize, check_every_turns: u64) -> bool {
        let agent = &self.agents[index];
        !agent.referee_disabled
            && !agent.leg.warned_context_wrap_up
            && !agent.leg.warned_budget_wrap_up
            && agent.leg.in_flight_referee.is_none()
            && agent
                .journal
                .tool_calls
                .saturating_sub(agent.leg.last_referee_tool_calls)
                >= check_every_turns
            && !self.has_unsettled_submission(agent.number, agent.leg.current)
    }

    fn spawn_plateau_referee_check(&mut self, index: usize) {
        assert!(
            self.agents[index].leg.in_flight_referee.is_none(),
            "at most one referee check in flight per agent"
        );
        let agent = self.agents[index].number;
        let current_leg = self.agents[index].leg.current;
        let leg_trace_start_offset = self.agents[index].leg.trace_start_offset;
        let leg_start_at = self.agents[index].leg.start_at;
        let agent_is_running = matches!(self.agents[index].life, Life::Running(_));
        let tool_calls_at_trigger = self.agents[index].journal.tool_calls;
        let leg_submissions_at_trigger = self.agents[index].leg.submissions;
        let trace_path = self
            .setup
            .run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{agent}.jsonl"));
        let is_blind = self.slot_baton_mode(agent) == BatonMode::Blind;
        let objective = self.setup.package.manifest.objective.clone();
        let all_results = self.results.clone();
        let problem = self.setup.package.brief.clone();
        let (endpoint, prices, credential) = self.model_endpoint_for_referee();

        let handle = std::thread::spawn(move || {
            let digest = referee::build_leg_digest(LegDigestInput {
                trace_path: &trace_path,
                leg_trace_start_offset,
                leg_start_at,
                agent_is_running,
                agent,
                current_leg,
                is_blind,
                objective: &objective,
                all_results: &all_results,
            });
            referee::evaluate_referee(&endpoint, &problem, &objective, &digest)
        });

        self.agents[index].leg.in_flight_referee = Some(InFlightReferee {
            leg: current_leg,
            tool_calls_at_trigger,
            leg_submissions_at_trigger,
            prices,
            credential,
            handle,
        });
    }

    pub(super) fn prepare_fresh_leg_session(
        &mut self,
        index: usize,
        leg: u64,
    ) -> Result<(), String> {
        let agent = self.agents[index].number;
        self.setup.session_create_dirs(agent)?;
        if self.setup.config.sandbox == SandboxMode::Bwrap && self.setup.use_workspace_overlay {
            let _ = prepare_agent_overlay_workdir(&self.setup.overlay_root, agent)?;
        }
        self.seed_leg_workspace(index)?;
        self.setup
            .session_refresh_with_hints(agent, &self.agents[index].leg.task_hints)?;
        if let Some(notice) = self.agents[index].leg.pending_initial_notice.as_deref() {
            inbox_put_to(&self.agents[index], INBOX_MODIFY_KIND, notice)?;
        }
        write_session_leg(&self.setup.run, agent, SessionLegMarker::Leg(leg))?;
        self.agents[index].leg.pending_initial_notice = None;
        self.agents[index].has_session = true;
        Ok(())
    }

    pub(super) fn reset_agent_leg_with_notice(
        &mut self,
        index: usize,
        reason: LegResetReason,
        initial_modify_notice: Option<&str>,
    ) -> Result<(), String> {
        let snapshot = self.stop_and_drain_for_leg_retirement(index)?;
        let agent = snapshot.agent;
        let new_epoch = AgentEpoch {
            agent,
            model: self.setup.config.model_for_agent(agent).to_owned(),
            prices: self.setup.config.prices_for_agent(agent).clone(),
            tokens: TokenCounts::default(),
        };
        let (plateau_score, diagnosis) = match &reason {
            LegResetReason::Referee {
                plateau_score,
                diagnosis,
            } => (
                *plateau_score,
                (!diagnosis.is_empty()).then(|| diagnosis.clone()),
            ),
            LegResetReason::LegBudget | LegResetReason::ContextWindow => (None, None),
        };
        self.journal.event(&RunEvent::LegReset {
            agent,
            from_leg: snapshot.old_leg,
            leg: snapshot.new_leg,
            reason: reason.as_str().to_owned(),
            plateau_score,
            diagnosis,
            model: snapshot.active_model.clone(),
            prices: snapshot.active_prices.clone(),
            input_tokens: snapshot.tokens.input_tokens,
            cached_input_tokens: snapshot.tokens.cached_input_tokens,
            cache_write_input_tokens: snapshot.tokens.cache_write_input_tokens,
            output_tokens: snapshot.tokens.output_tokens,
            dollars: snapshot.session_dollars,
            new_epoch: new_epoch.clone(),
            trace_offset: snapshot.trace_offset,
        })?;
        self.complete_live_leg_retirement(index, &snapshot, &new_epoch)?;
        self.agents[index].leg.pending_initial_notice = initial_modify_notice.map(str::to_owned);

        match self.prepare_fresh_leg_session(index, snapshot.new_leg) {
            Ok(()) => self.agent_start(index),
            Err(error) => self.handle_agent_session_fault(index, error),
        }
    }

    fn build_custom_referee_input(&mut self) -> Result<RefereeInput, String> {
        let spent_dollars = self.spend()?;
        let now_secs = since_epoch().as_secs();
        let now_inst = Instant::now();
        let elapsed_seconds = self
            .prior_active_seconds
            .saturating_add(now_secs.saturating_sub(self.part_start_at));
        let remaining_seconds = self.deadline.saturating_duration_since(now_inst).as_secs();
        let dollars_since_last_move = (spent_dollars - self.spend_at_last_move).max(0.0);
        let seconds_since_last_move = self
            .last_move_active_secs
            .map(|moved| elapsed_seconds.saturating_sub(moved));
        let total_submissions = self.results.iter().filter(|r| r.agent().is_some()).count() as u64
            + (self.pending.len() + self.judging.len()) as u64;
        let valid_submissions = self
            .results
            .iter()
            .filter(|r| r.agent().is_some() && r.is_valid())
            .count() as u64;
        let active_baton_ids = match &self.standing {
            Standing::SingleDirection(Some(id)) => vec![*id],
            Standing::SingleDirection(None) => Vec::new(),
            Standing::ParetoFrontier(ids) | Standing::Catalog(ids) => ids.clone(),
        };
        let mut snapshots = Vec::with_capacity(self.agents.len());
        for index in 0..self.agents.len() {
            let number = self.agents[index].number;
            let (role, baton, leg_budget_dollars) = self.setup.slot_role_baton_leg(number)?;
            let role = role.to_owned();
            let prices = self.setup.config.prices_for_agent(number);
            let tokens = self.agents[index].journal.tokens();
            let leg_dollars = self.agents[index]
                .spend_state
                .current_session_dollars(tokens, prices, number)?;
            let total_dollars = self.agents[index]
                .spend_state
                .total_dollars(tokens, prices, number)?;
            let running = matches!(self.agents[index].life, Life::Running(_));
            let current_leg = self.agents[index].leg.current;
            let trace_path = self
                .setup
                .run
                .join(TRACES_DIRECTORY_NAME)
                .join(format!("{number}.jsonl"));
            let digest = referee::build_leg_digest(LegDigestInput {
                trace_path: &trace_path,
                leg_trace_start_offset: self.agents[index].leg.trace_start_offset,
                leg_start_at: self.agents[index].leg.start_at,
                agent_is_running: running,
                agent: number,
                current_leg,
                is_blind: baton == BatonMode::Blind,
                objective: &self.setup.package.manifest.objective,
                all_results: &self.results,
            });
            snapshots.push(RefereeAgentSnapshot {
                agent: number,
                role,
                baton,
                leg: current_leg,
                active: self.agents[index].is_active(),
                running,
                pending_submission: self.has_unsettled_submission(number, current_leg),
                tool_calls: self.agents[index].journal.tool_calls,
                leg_submissions: self.agents[index].leg.submissions,
                leg_elapsed_seconds: now_secs.saturating_sub(self.agents[index].leg.start_at),
                leg_dollars,
                leg_budget_dollars,
                peak_context_tokens: self.agents[index].journal.peak_context_tokens(),
                context_window_tokens: self.setup.config.context_window_for_agent(number),
                total_dollars,
                digest: Some(digest),
            });
        }
        Ok(RefereeInput {
            elapsed_seconds,
            remaining_seconds,
            spent_dollars,
            budget_dollars: self.budget_dollars,
            stall_dollars: self.setup.config.stall_dollars,
            dollars_since_last_move,
            seconds_since_last_move,
            total_submissions,
            valid_submissions,
            active_baton_ids,
            agents: snapshots,
        })
    }

    fn poll_custom_referee(
        &mut self,
        command: &str,
        sandbox: SandboxMode,
        time_limit_seconds: u64,
    ) -> Result<Option<Reason>, String> {
        if let Some(mut active) = self.in_flight_custom_referee.take() {
            match active.run.poll(self.setup.referee_memory.as_ref())? {
                None => {
                    self.in_flight_custom_referee = Some(active);
                    return Ok(None);
                }
                Some(CustomRefereeOutcome::Completed(output)) => {
                    let total_actions = output.actions.len();
                    let mut stale_discarded = false;
                    let mut reset_seen: HashSet<u32> = HashSet::new();
                    let mut valid_actions: Vec<RefereeAction> =
                        Vec::with_capacity(output.actions.len());
                    for action in output.actions {
                        match &action {
                            RefereeAction::WarnAgent { agent, .. } => {
                                let valid = agent
                                    .checked_sub(1)
                                    .and_then(|i| self.agents.get(i as usize))
                                    .is_some_and(|ag| {
                                        ag.is_active()
                                            && active.trigger_legs.get(agent)
                                                == Some(&ag.leg.current)
                                            && !reset_seen.contains(agent)
                                    });
                                if valid {
                                    valid_actions.push(action);
                                } else {
                                    stale_discarded = true;
                                }
                            }
                            RefereeAction::ResetLeg { agent, .. } => {
                                let valid_target = agent
                                    .checked_sub(1)
                                    .and_then(|i| self.agents.get(i as usize))
                                    .is_some_and(|ag| {
                                        ag.is_active()
                                            && active.trigger_legs.get(agent)
                                                == Some(&ag.leg.current)
                                    });
                                if !valid_target {
                                    stale_discarded = true;
                                } else if reset_seen.insert(*agent) {
                                    valid_actions.push(action);
                                }
                            }
                            RefereeAction::StopRun { .. } => {
                                valid_actions.push(action);
                            }
                        }
                    }
                    let stop_run_reason = valid_actions.iter().find_map(|action| match action {
                        RefereeAction::StopRun { reason } => Some(reason.clone()),
                        _ => None,
                    });
                    self.journal.event(&RunEvent::RefereeCheck {
                        agent: None,
                        leg: None,
                        tool_calls: None,
                        trigger: "command".to_owned(),
                        status: "ok".to_owned(),
                        cancelled: false,
                        stale_discarded,
                        actions_count: Some(total_actions),
                        verdict: None,
                        decision: stop_run_reason.as_ref().map(|_| "stop_run".to_owned()),
                        plateau_score: None,
                        diagnosis: stop_run_reason.filter(|reason| !reason.is_empty()),
                        error: None,
                        input_tokens: 0,
                        cached_input_tokens: 0,
                        cache_write_input_tokens: 0,
                        output_tokens: 0,
                        referee_spend_dollars: 0.0,
                    })?;
                    for action in valid_actions {
                        match action {
                            RefereeAction::WarnAgent { agent, message } => {
                                let expected_leg = active.trigger_legs.get(&agent).copied();
                                if let Some(idx) = agent
                                    .checked_sub(1)
                                    .map(|i| i as usize)
                                    .filter(|&i| i < self.agents.len())
                                    && self.agents[idx].is_active()
                                    && !matches!(
                                        self.agents[idx].life,
                                        Life::WaitingCapReset { .. }
                                    )
                                    && Some(self.agents[idx].leg.current) == expected_leg
                                {
                                    let mut formatted = message;
                                    if !formatted.ends_with('\n') {
                                        formatted.push('\n');
                                    }
                                    if let Err(error) = inbox_deliver(
                                        &mut self.agents[idx],
                                        INBOX_REFEREE_WARN_KIND,
                                        &formatted,
                                    ) {
                                        self.handle_agent_session_fault(idx, error)?;
                                    }
                                }
                            }
                            RefereeAction::ResetLeg { agent, reason } => {
                                let expected_leg = active.trigger_legs.get(&agent).copied();
                                if let Some(idx) = agent
                                    .checked_sub(1)
                                    .map(|i| i as usize)
                                    .filter(|&i| i < self.agents.len())
                                    && self.agents[idx].is_active()
                                    && Some(self.agents[idx].leg.current) == expected_leg
                                    && let Some(stop_reason) = self.begin_or_defer_cap_reset(
                                        idx,
                                        LegResetReason::Referee {
                                            plateau_score: None,
                                            diagnosis: reason,
                                        },
                                        None,
                                    )?
                                {
                                    return Ok(Some(stop_reason));
                                }
                            }
                            RefereeAction::StopRun { reason: _ } => {
                                return Ok(Some(Reason::Stalled));
                            }
                        }
                    }
                }
                Some(CustomRefereeOutcome::TimedOut) => {
                    self.journal.event(&RunEvent::RefereeCheck {
                        agent: None,
                        leg: None,
                        tool_calls: None,
                        trigger: "command".to_owned(),
                        status: "timeout".to_owned(),
                        cancelled: false,
                        stale_discarded: false,
                        actions_count: None,
                        verdict: None,
                        decision: None,
                        plateau_score: None,
                        diagnosis: None,
                        error: None,
                        input_tokens: 0,
                        cached_input_tokens: 0,
                        cache_write_input_tokens: 0,
                        output_tokens: 0,
                        referee_spend_dollars: 0.0,
                    })?;
                }
                Some(CustomRefereeOutcome::Failed(error)) => {
                    self.journal.event(&RunEvent::RefereeCheck {
                        agent: None,
                        leg: None,
                        tool_calls: None,
                        trigger: "command".to_owned(),
                        status: "error".to_owned(),
                        cancelled: false,
                        stale_discarded: false,
                        actions_count: None,
                        verdict: None,
                        decision: None,
                        plateau_score: None,
                        diagnosis: None,
                        error: Some(error),
                        input_tokens: 0,
                        cached_input_tokens: 0,
                        cache_write_input_tokens: 0,
                        output_tokens: 0,
                        referee_spend_dollars: 0.0,
                    })?;
                }
            }
        }
        let current_swarm_tools = self.total_swarm_tool_calls();
        let current_settled = self.results.len();
        let enough_tools = current_swarm_tools.saturating_sub(self.last_custom_referee_swarm_tools)
            >= DEFAULT_CHECK_EVERY_TURNS;
        let new_settled = current_settled > self.last_custom_referee_settled_results;
        if enough_tools || new_settled {
            let input = self.build_custom_referee_input()?;
            let trigger_legs: BTreeMap<u32, u64> = self
                .agents
                .iter()
                .filter(|agent| agent.is_active())
                .map(|agent| (agent.number, agent.leg.current))
                .collect();
            let baton_directory = self.setup.baton_directory();
            let started = CustomRefereeRun::start(CustomRefereeStartSpec {
                command,
                sandbox,
                bwrap: self.setup.bwrap.as_ref(),
                package_directory: &self.setup.package.directory,
                run_directory: &self.setup.run,
                baton_directory: &baton_directory,
                input: &input,
                time_limit_seconds,
                resource: self.setup.referee_memory.as_ref(),
            })?;
            self.last_custom_referee_swarm_tools = current_swarm_tools;
            self.last_custom_referee_settled_results = current_settled;
            self.in_flight_custom_referee = Some(InFlightCustomReferee {
                run: started,
                trigger_legs,
            });
        }
        Ok(None)
    }

    pub(super) fn referee_poll(&mut self) -> Result<Option<Reason>, String> {
        if self.poll_draining_referees()? && self.budget_cap_reached()? {
            return Ok(Some(Reason::Budget));
        }
        let effective_referee = self.setup.effective_referee.clone();
        for index in 0..self.agents.len() {
            let finished_ref = self.agents[index]
                .leg
                .in_flight_referee
                .as_ref()
                .is_some_and(|inflight| inflight.handle.is_finished());
            if finished_ref {
                let Some(inflight) = self.agents[index].leg.in_flight_referee.take() else {
                    unreachable!("checked in_flight_referee");
                };
                let number = self.agents[index].number;
                let outcome = inflight
                    .handle
                    .join()
                    .map_err(|_| format!("referee worker thread panicked for agent {number}"))?;
                self.agent_journal_read(index)?;
                self.spool_accept()?;
                match outcome {
                    Ok(verdict) => {
                        let call_dollars = self.record_referee_tokens_with_prices(
                            number,
                            &inflight.prices,
                            verdict.usage,
                        )?;
                        let stale = self.agents[index].leg.current != inflight.leg
                            || !self.agents[index].is_active()
                            || self.agents[index].leg.warned_context_wrap_up
                            || self.agents[index].leg.warned_budget_wrap_up
                            || self.has_unsettled_submission(number, inflight.leg)
                            || self.agents[index].leg.submissions
                                > inflight.leg_submissions_at_trigger;
                        self.journal.event(&RunEvent::RefereeCheck {
                            agent: Some(number),
                            leg: Some(inflight.leg),
                            tool_calls: Some(inflight.tool_calls_at_trigger),
                            trigger: "plateau".to_owned(),
                            status: "ok".to_owned(),
                            cancelled: false,
                            stale_discarded: stale && verdict.decision == RefereeDecision::Reset,
                            actions_count: None,
                            verdict: None,
                            decision: Some(verdict.decision.as_str().to_owned()),
                            plateau_score: Some(verdict.plateau_score),
                            diagnosis: Some(verdict.diagnosis.clone()),
                            error: None,
                            input_tokens: verdict.usage.input_tokens,
                            cached_input_tokens: verdict.usage.cached_input_tokens,
                            cache_write_input_tokens: verdict.usage.cache_write_input_tokens,
                            output_tokens: verdict.usage.output_tokens,
                            referee_spend_dollars: call_dollars,
                        })?;
                        if self.budget_cap_reached()? {
                            return Ok(Some(Reason::Budget));
                        }
                        if Instant::now() >= self.deadline {
                            return Ok(Some(Reason::Time));
                        }
                        if self.agents[index].leg.current == inflight.leg {
                            self.agents[index].leg.last_referee_tool_calls =
                                inflight.tool_calls_at_trigger;
                        }
                        if !stale
                            && verdict.decision == RefereeDecision::Reset
                            && verdict.plateau_score >= RELAY_PLATEAU_THRESHOLD
                        {
                            if let Some(stop_reason) = self.begin_or_defer_cap_reset(
                                index,
                                LegResetReason::Referee {
                                    plateau_score: Some(verdict.plateau_score),
                                    diagnosis: verdict.diagnosis,
                                },
                                None,
                            )? {
                                return Ok(Some(stop_reason));
                            }
                            continue;
                        }
                    }
                    Err(RefereeError::UsageLimit(msg)) => {
                        if let Some(reason) =
                            self.handle_referee_usage_limit(index, &inflight.credential, msg)?
                        {
                            return Ok(Some(reason));
                        }
                        continue;
                    }
                    Err(RefereeError::Transient { detail, usage }) => {
                        let tokens = usage.unwrap_or_default();
                        let call_dollars = self.record_referee_tokens_with_prices(
                            number,
                            &inflight.prices,
                            tokens,
                        )?;
                        self.journal.event(&RunEvent::RefereeCheck {
                            agent: Some(number),
                            leg: Some(inflight.leg),
                            tool_calls: Some(inflight.tool_calls_at_trigger),
                            trigger: "plateau".to_owned(),
                            status: "transient_error".to_owned(),
                            cancelled: false,
                            stale_discarded: false,
                            actions_count: None,
                            verdict: None,
                            decision: None,
                            plateau_score: None,
                            diagnosis: None,
                            error: Some(detail),
                            input_tokens: tokens.input_tokens,
                            cached_input_tokens: tokens.cached_input_tokens,
                            cache_write_input_tokens: tokens.cache_write_input_tokens,
                            output_tokens: tokens.output_tokens,
                            referee_spend_dollars: call_dollars,
                        })?;
                        if self.budget_cap_reached()? {
                            return Ok(Some(Reason::Budget));
                        }
                        if Instant::now() >= self.deadline {
                            return Ok(Some(Reason::Time));
                        }
                        if self.agents[index].leg.current == inflight.leg
                            && self.agents[index].is_active()
                        {
                            self.agents[index].leg.last_referee_tool_calls =
                                inflight.tool_calls_at_trigger;
                        }
                    }
                    Err(RefereeError::Fatal { detail, usage }) => {
                        let tokens = usage.unwrap_or_default();
                        let call_dollars = self.record_referee_tokens_with_prices(
                            number,
                            &inflight.prices,
                            tokens,
                        )?;
                        self.journal.event(&RunEvent::RefereeCheck {
                            agent: Some(number),
                            leg: Some(inflight.leg),
                            tool_calls: Some(inflight.tool_calls_at_trigger),
                            trigger: "plateau".to_owned(),
                            status: "fatal_error".to_owned(),
                            cancelled: false,
                            stale_discarded: false,
                            actions_count: None,
                            verdict: None,
                            decision: None,
                            plateau_score: None,
                            diagnosis: None,
                            error: Some(detail),
                            input_tokens: tokens.input_tokens,
                            cached_input_tokens: tokens.cached_input_tokens,
                            cache_write_input_tokens: tokens.cache_write_input_tokens,
                            output_tokens: tokens.output_tokens,
                            referee_spend_dollars: call_dollars,
                        })?;
                        if self.budget_cap_reached()? {
                            return Ok(Some(Reason::Budget));
                        }
                        if Instant::now() >= self.deadline {
                            return Ok(Some(Reason::Time));
                        }
                        if self.agents[index].leg.current == inflight.leg
                            && self.agents[index].is_active()
                        {
                            self.agents[index].referee_disabled = true;
                            self.agents[index].leg.last_referee_tool_calls =
                                inflight.tool_calls_at_trigger;
                        }
                    }
                }
            }

            if !self.agents[index].is_active() {
                continue;
            }

            if matches!(self.agents[index].life, Life::WaitingCapReset { .. }) {
                let number = self.agents[index].number;
                let current_leg = self.agents[index].leg.current;
                if !self.has_unsettled_submission(number, current_leg) {
                    if self.budget_cap_reached()? {
                        return Ok(Some(Reason::Budget));
                    }
                    if Instant::now() >= self.deadline {
                        return Ok(Some(Reason::Time));
                    }
                    let Life::WaitingCapReset { reason, notice } =
                        std::mem::replace(&mut self.agents[index].life, Life::Ended)
                    else {
                        unreachable!("matched WaitingCapReset");
                    };
                    self.reset_agent_leg_with_notice(index, reason, notice.as_deref())?;
                }
                continue;
            }

            if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                if self.budget_cap_reached()? {
                    return Ok(Some(Reason::Budget));
                }
                if Instant::now() >= self.deadline {
                    return Ok(Some(Reason::Time));
                }
                if let Some(reason) = self.begin_or_defer_cap_reset(index, hard_reason, None)? {
                    return Ok(Some(reason));
                }
                continue;
            }

            let _ = self.maybe_deliver_wrap_up_warnings(index)?;

            if let RefereeSpec::Plateau { check_every_turns } = effective_referee
                && self.can_trigger_plateau_referee(index, check_every_turns)
            {
                self.spawn_plateau_referee_check(index);
            }
        }

        if let RefereeSpec::Command {
            command,
            sandbox,
            time_limit_seconds,
            ..
        } = &effective_referee
            && let Some(reason) =
                self.poll_custom_referee(command, *sandbox, *time_limit_seconds)?
        {
            return Ok(Some(reason));
        }

        Ok(None)
    }
}

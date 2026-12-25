use super::{
    INBOX_CONTINUE_IMMEDIATE, INBOX_CONTINUES, INBOX_CONTINUES_BACKOFF, INBOX_MODIFY_KIND,
    LegResetReason, Life, Phase, Reason, Supervisor,
    lifecycle::{inbox_put_to, stop_running_agent},
    reached_budget_cap,
};
use crate::config::{
    DEFAULT_MODEL_CALL_SECONDS_MAX, Prices, RELAY_MIN_TOOL_CALLS, RELAY_PLATEAU_THRESHOLD,
    RELAY_REFEREE_REASONING_EFFORT,
};
use crate::events::{EXIT_CONTINUE, RunEvent};
use crate::judge::POLL_PAUSE;
use crate::referee::{
    self, LegDigestInput, ModelEndpoint, RefereeDecision, RefereeError, RefereeVerdict,
};
use crate::session_dir::{SessionLegMarker, TRACES_DIRECTORY_NAME, write_session_leg};
use crate::spend::{AgentEpoch, TokenCounts, add_finite_dollars};
use std::sync::atomic::Ordering;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const REFEREE_SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy)]
pub(super) enum RefereeTrigger {
    Interval,
    ExitZero,
}

impl RefereeTrigger {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            RefereeTrigger::Interval => "interval",
            RefereeTrigger::ExitZero => "exit_0",
        }
    }
}

pub(super) struct InFlightReferee {
    pub(super) leg: u64,
    pub(super) trigger: RefereeTrigger,
    pub(super) tool_calls_at_trigger: u64,
    pub(super) prices: Prices,
    pub(super) handle: JoinHandle<Result<RefereeVerdict, RefereeError>>,
}

pub(super) struct DrainingReferee {
    pub(super) agent: u32,
    pub(super) leg: u64,
    pub(super) trigger: RefereeTrigger,
    pub(super) prices: Prices,
    pub(super) handle: JoinHandle<Result<RefereeVerdict, RefereeError>>,
}

pub(super) struct PendingRefereeReset {
    pub(super) plateau_score: u8,
    pub(super) diagnosis: String,
}

impl Supervisor {
    pub(super) fn cancel_in_flight_referee(&mut self, index: usize) {
        if let Some(inflight) = self.agents[index].leg.in_flight_referee.take() {
            self.draining_referees.push(DrainingReferee {
                agent: self.agents[index].number,
                leg: inflight.leg,
                trigger: inflight.trigger,
                prices: inflight.prices,
                handle: inflight.handle,
            });
        }
    }

    pub(super) fn poll_draining_referees(&mut self) -> Result<(), String> {
        let draining = std::mem::take(&mut self.draining_referees);
        for item in draining {
            if !item.handle.is_finished() {
                self.draining_referees.push(item);
                continue;
            }
            let outcome = item
                .handle
                .join()
                .map_err(|_| format!("referee worker thread panicked for agent {}", item.agent))?;
            self.record_cancelled_referee_outcome(
                item.agent,
                item.leg,
                item.trigger,
                &item.prices,
                outcome,
            )?;
        }
        Ok(())
    }

    pub(super) fn drain_referees_bounded_on_shutdown(
        &mut self,
        skip_grace: bool,
    ) -> Result<bool, String> {
        self.poll_draining_referees()?;
        let mut interrupted_during_grace = false;
        if !self.draining_referees.is_empty() && !skip_grace {
            let grace_deadline = Instant::now() + REFEREE_SHUTDOWN_GRACE;
            while !self.draining_referees.is_empty() && Instant::now() < grace_deadline {
                self.control_poll()?;
                self.poll_draining_referees()?;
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
                self.record_cancelled_referee_outcome(
                    item.agent,
                    item.leg,
                    item.trigger,
                    &item.prices,
                    outcome,
                )?;
            } else {
                drop(item.handle);
                self.journal.event(&RunEvent::RefereeCheck {
                    agent: item.agent,
                    leg: item.leg,
                    trigger: item.trigger.as_str().to_owned(),
                    status: "cancelled".to_owned(),
                    cancelled: true,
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
        trigger: RefereeTrigger,
        prices: &Prices,
        outcome: Result<RefereeVerdict, RefereeError>,
    ) -> Result<(), String> {
        match outcome {
            Ok(verdict) => {
                let call_dollars =
                    self.record_referee_tokens_with_prices(agent, prices, verdict.usage)?;
                self.journal.event(&RunEvent::RefereeCheck {
                    agent,
                    leg,
                    trigger: trigger.as_str().to_owned(),
                    status: "ok".to_owned(),
                    cancelled: true,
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
                    agent,
                    leg,
                    trigger: trigger.as_str().to_owned(),
                    status: "transient_error".to_owned(),
                    cancelled: true,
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
                    agent,
                    leg,
                    trigger: trigger.as_str().to_owned(),
                    status: "fatal_error".to_owned(),
                    cancelled: true,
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
                    agent,
                    leg,
                    trigger: trigger.as_str().to_owned(),
                    status: "usage_limit".to_owned(),
                    cancelled: true,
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

    pub(super) fn model_endpoint_for_referee(&self, agent: u32) -> ModelEndpoint {
        let native = self.setup.runner(agent);
        let effort = if self.setup.config.relay.is_some() {
            let trimmed = native.reasoning_effort.trim();
            if trimmed.eq_ignore_ascii_case("none")
                || trimmed.eq_ignore_ascii_case("off")
                || trimmed.eq_ignore_ascii_case("low")
                || trimmed.eq_ignore_ascii_case("medium")
            {
                native.reasoning_effort
            } else {
                RELAY_REFEREE_REASONING_EFFORT
            }
        } else {
            native.reasoning_effort
        };
        ModelEndpoint {
            provider: native.provider,
            model: native.model.to_owned(),
            reasoning_effort: effort.to_owned(),
            api_base: native.api_base.to_owned(),
            auth_file: native.auth_file.to_path_buf(),
            max_output_tokens: native.max_output_tokens,
            timeout: Duration::from_secs(DEFAULT_MODEL_CALL_SECONDS_MAX),
        }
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

    pub(super) fn hard_leg_cap_reason(
        &mut self,
        index: usize,
    ) -> Result<Option<LegResetReason>, String> {
        let Some(relay) = &self.setup.config.relay else {
            return Ok(None);
        };
        let leg_budget_dollars = relay.leg_budget_dollars;
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        let tokens = self.agents[index].journal.tokens();
        let prices = self.setup.config.prices_for_agent(number);
        let leg_dollars = self.agents[index]
            .spend_state
            .current_session_dollars(tokens, prices, number)?;
        if reached_budget_cap(leg_dollars, leg_budget_dollars) {
            return Ok(Some(LegResetReason::LegBudget));
        }
        let window = self.setup.config.context_window_for_agent(number);
        if self.agents[index].journal.peak_context_tokens() >= window {
            return Ok(Some(LegResetReason::ContextWindow));
        }
        Ok(None)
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
        self.agents[index].leg.pending_referee_reset = None;
        if let Life::Running(running) = std::mem::replace(&mut self.agents[index].life, Life::Ended)
        {
            stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
        }
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        if self.spend()? >= self.budget_dollars {
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: initial_modify_notice,
            };
            return Ok(Some(Reason::Budget));
        }
        if Instant::now() >= self.deadline {
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: initial_modify_notice,
            };
            return Ok(Some(Reason::Time));
        }
        if self.has_unsettled_submission(agent, current_leg) {
            let reason_str = reason.as_str().to_owned();
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: initial_modify_notice,
            };
            self.journal.event(&RunEvent::AgentWaitingCap {
                agent,
                leg: current_leg,
                reason: reason_str,
            })?;
            return Ok(None);
        }
        self.reset_agent_leg_with_notice(index, reason, initial_modify_notice.as_deref())?;
        Ok(None)
    }

    pub(super) fn can_trigger_referee(&self, index: usize) -> bool {
        if self.setup.config.relay.is_none() {
            return false;
        }
        let agent = &self.agents[index];
        !agent.referee_disabled
            && agent.leg.in_flight_referee.is_none()
            && agent.leg.pending_referee_reset.is_none()
            && agent.journal.tool_calls >= RELAY_MIN_TOOL_CALLS
            && !self.has_unsettled_submission(agent.number, agent.leg.current)
    }

    pub(super) fn spawn_referee_check(&mut self, index: usize, trigger: RefereeTrigger) {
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
        let prices = self.setup.config.prices_for_agent(agent).clone();
        let trace_path = self
            .setup
            .run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{agent}.jsonl"));
        let isolated = self.setup.config.isolated;
        let objective = self.setup.package.judge.objective.clone();
        let all_results = self.results.clone();
        let problem = self.setup.package.problem.clone();
        let endpoint = self.model_endpoint_for_referee(agent);

        let handle = std::thread::spawn(move || {
            let digest = referee::build_leg_digest(LegDigestInput {
                trace_path: &trace_path,
                leg_trace_start_offset,
                leg_start_at,
                agent_is_running,
                agent,
                current_leg,
                isolated,
                objective: &objective,
                all_results: &all_results,
            });
            referee::evaluate_referee(&endpoint, &problem, &objective, &digest)
        });

        self.agents[index].leg.in_flight_referee = Some(InFlightReferee {
            leg: current_leg,
            trigger,
            tool_calls_at_trigger,
            prices,
            handle,
        });
    }

    pub(super) fn resume_after_referee_continue(
        &mut self,
        index: usize,
    ) -> Result<Option<Reason>, String> {
        let Life::WaitingRefereeContinue { after } = self.agents[index].life else {
            return Ok(None);
        };
        if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
            return self.begin_or_defer_cap_reset(index, hard_reason, None);
        }
        let number = self.agents[index].number;
        let now = Instant::now();
        let left = self.deadline.saturating_duration_since(now);
        if left < self.setup.config.continue_min() {
            self.agents[index].life = Life::Finished;
            self.agents[index].continue_streak = 0;
            self.journal
                .event(&RunEvent::AgentFinished { agent: number })?;
            return Ok(None);
        }
        if let Some(after) = after
            && now < after
        {
            self.agents[index].life = Life::WaitingContinue { after };
            return Ok(None);
        }
        if now < self.deadline {
            let text = if self.agents[index].continue_streak > 0 {
                INBOX_CONTINUES_BACKOFF
            } else if after.is_some() {
                INBOX_CONTINUES
            } else {
                INBOX_CONTINUE_IMMEDIATE
            };
            if self.put_inbox_or_fault(index, EXIT_CONTINUE, text)? {
                self.agents[index].leg.resumed = true;
                self.agent_start(index)?;
            }
        }
        Ok(None)
    }

    pub(super) fn reset_agent_leg(
        &mut self,
        index: usize,
        reason: LegResetReason,
    ) -> Result<(), String> {
        self.reset_agent_leg_with_notice(index, reason, None)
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
            } => (Some(*plateau_score), Some(diagnosis.clone())),
            LegResetReason::LegBudget
            | LegResetReason::ContextWindow
            | LegResetReason::IdleTurn => (None, None),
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

        let post_commit = (|| -> Result<(), String> {
            self.setup.session_create_dirs(agent)?;
            self.seed_leg_workspace(index)?;
            self.setup
                .session_refresh_with_hints(agent, &self.agents[index].leg.task_hints)?;
            write_session_leg(
                &self.setup.run,
                agent,
                SessionLegMarker::Leg(snapshot.new_leg),
            )?;
            self.agents[index].has_session = true;
            if let Some(notice) = initial_modify_notice {
                inbox_put_to(&self.agents[index], INBOX_MODIFY_KIND, notice)?;
            }
            Ok(())
        })();
        match post_commit {
            Ok(()) => self.agent_start(index),
            Err(error) => self.handle_agent_session_fault(index, error),
        }
    }

    pub(super) fn relay_poll(&mut self) -> Result<Option<Reason>, String> {
        self.poll_draining_referees()?;
        if !self.draining_referees.is_empty() && self.spend()? >= self.budget_dollars {
            return Ok(Some(Reason::Budget));
        }
        let Some(relay) = self.setup.config.relay.clone() else {
            return Ok(None);
        };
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
                match outcome {
                    Ok(verdict) => {
                        let call_dollars = self.record_referee_tokens_with_prices(
                            number,
                            &inflight.prices,
                            verdict.usage,
                        )?;
                        self.journal.event(&RunEvent::RefereeCheck {
                            agent: number,
                            leg: inflight.leg,
                            trigger: inflight.trigger.as_str().to_owned(),
                            status: "ok".to_owned(),
                            cancelled: false,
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
                        if self.spend()? >= self.budget_dollars {
                            return Ok(Some(Reason::Budget));
                        }
                        if Instant::now() >= self.deadline {
                            return Ok(Some(Reason::Time));
                        }
                        if self.agents[index].leg.current != inflight.leg
                            || !self.agents[index].is_active()
                        {
                            continue;
                        }
                        self.spool_accept()?;
                        if verdict.decision == RefereeDecision::Reset
                            && verdict.plateau_score >= RELAY_PLATEAU_THRESHOLD
                        {
                            if !self.has_unsettled_submission(number, inflight.leg) {
                                self.reset_agent_leg(
                                    index,
                                    LegResetReason::Referee {
                                        plateau_score: verdict.plateau_score,
                                        diagnosis: verdict.diagnosis,
                                    },
                                )?;
                                continue;
                            }
                            self.agents[index].leg.pending_referee_reset =
                                Some(PendingRefereeReset {
                                    plateau_score: verdict.plateau_score,
                                    diagnosis: verdict.diagnosis,
                                });
                            self.agents[index].leg.last_referee_tool_calls =
                                inflight.tool_calls_at_trigger;
                            self.agents[index].leg.last_referee_at = Instant::now();
                            continue;
                        }
                        self.agents[index].leg.last_referee_tool_calls =
                            inflight.tool_calls_at_trigger;
                        self.agents[index].leg.last_referee_at = Instant::now();
                        if let Some(reason) = self.resume_after_referee_continue(index)? {
                            return Ok(Some(reason));
                        }
                    }
                    Err(RefereeError::UsageLimit(msg)) => {
                        if let Some(reason) = self.handle_usage_limit(index, Some(msg))? {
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
                            agent: number,
                            leg: inflight.leg,
                            trigger: inflight.trigger.as_str().to_owned(),
                            status: "transient_error".to_owned(),
                            cancelled: false,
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
                        if self.spend()? >= self.budget_dollars {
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
                            self.agents[index].leg.last_referee_at = Instant::now();
                            if let Some(reason) = self.resume_after_referee_continue(index)? {
                                return Ok(Some(reason));
                            }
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
                            agent: number,
                            leg: inflight.leg,
                            trigger: inflight.trigger.as_str().to_owned(),
                            status: "fatal_error".to_owned(),
                            cancelled: false,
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
                        if self.spend()? >= self.budget_dollars {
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
                            self.agents[index].leg.last_referee_at = Instant::now();
                            if let Some(reason) = self.resume_after_referee_continue(index)? {
                                return Ok(Some(reason));
                            }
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
                    if self.spend()? >= self.budget_dollars {
                        return Ok(Some(Reason::Budget));
                    }
                    if Instant::now() >= self.deadline {
                        return Ok(Some(Reason::Time));
                    }
                    self.agents[index].leg.pending_referee_reset = None;
                    let Life::WaitingCapReset { reason, notice } =
                        std::mem::replace(&mut self.agents[index].life, Life::Ended)
                    else {
                        unreachable!("matched WaitingCapReset");
                    };
                    self.reset_agent_leg_with_notice(index, reason, notice.as_deref())?;
                }
                continue;
            }

            if self.agents[index].leg.pending_referee_reset.is_some() {
                let number = self.agents[index].number;
                let current_leg = self.agents[index].leg.current;
                if !self.has_unsettled_submission(number, current_leg) {
                    if self.spend()? >= self.budget_dollars {
                        return Ok(Some(Reason::Budget));
                    }
                    if Instant::now() >= self.deadline {
                        return Ok(Some(Reason::Time));
                    }
                    let Some(pending) = self.agents[index].leg.pending_referee_reset.take() else {
                        unreachable!("checked pending_referee_reset");
                    };
                    self.reset_agent_leg(
                        index,
                        LegResetReason::Referee {
                            plateau_score: pending.plateau_score,
                            diagnosis: pending.diagnosis,
                        },
                    )?;
                }
                continue;
            }

            if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                if self.spend()? >= self.budget_dollars {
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

            if !self.can_trigger_referee(index) {
                continue;
            }

            let interval_elapsed = Instant::now()
                .saturating_duration_since(self.agents[index].leg.last_referee_at)
                >= Duration::from_secs(relay.referee_interval_seconds);
            if interval_elapsed
                && self.agents[index].journal.tool_calls
                    > self.agents[index].leg.last_referee_tool_calls
            {
                self.spawn_referee_check(index, RefereeTrigger::Interval);
            }
        }
        Ok(None)
    }
}

use super::{
    INBOX_LEG_SUMMARY_LIMIT_KIND, INBOX_MODIFY_KIND, INBOX_REFUSAL_RECOVERY,
    INBOX_REFUSAL_RECOVERY_KIND, INBOX_WRAP_UP_BUDGET, INBOX_WRAP_UP_BUDGET_KIND,
    INBOX_WRAP_UP_CONTEXT, INBOX_WRAP_UP_CONTEXT_KIND, LegResetReason, Life, Reason, Standing,
    Supervisor, WrapUp, continue_wait_seconds,
    lifecycle::{LOW_TOOL_EXIT_MAX_CALLS, backoff_wait_seconds, stop_running_agent},
};
use crate::config::{
    BatonMode, LEG_SUMMARY_FILE_NAME, PRIOR_LEGS_FILE_NAME, SandboxMode, WRAP_UP_FRACTION,
};
use crate::events::{EXIT_CONTINUE, EXIT_RESTART, RunEvent};
use crate::fs_safe::prepare_agent_overlay_workdir;
use crate::results::{self, Judged, Score};
use crate::session_dir::{
    LegSummaryCarryover, SessionLegMarker, archive_leg_workspace, create_session_subdirs,
    inbox_put_to_session, read_archived_leg_summary_for_carryover, read_leg_summary_for_carryover,
    write_session_leg, write_work_carryover_file,
};
use crate::spend::{AgentEpoch, TokenCounts, budget_cap_reached};
use std::cmp::Reverse;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::time::{Duration, Instant};

const ZERO_SUB_COMPLETED_QUIESCE_STREAK: u32 = 2;
const PERSIST_ZERO_TOOL_ESCAPE_MAX: u32 = 2;
const PRIOR_LEGS_ENTRIES_MAX: usize = 64;
const PRIOR_LEGS_FEEDBACK_CHARS_MAX: usize = 512;
pub(super) const MIN_REFUSAL_RESET_TURNS: u64 = 5;
const MIN_REFUSAL_RECOVERY_TURN_CALLS: u64 = 3;
const MAX_REFUSAL_RECOVERIES_PER_LEG: u32 = 6;

pub(super) fn normalize_notice(mut text: String) -> String {
    if !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

pub(super) fn merge_notices(existing: Option<String>, next: Option<String>) -> Option<String> {
    match (existing, next) {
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
    }
}

pub(super) fn waiting_cap_reason_from_str(reason: &str, diagnosis: Option<&str>) -> LegResetReason {
    let diag = diagnosis.unwrap_or("").to_owned();
    match reason {
        "leg_budget" => LegResetReason::LegBudget,
        "context_window" => LegResetReason::ContextWindow,
        "completed" => LegResetReason::Completed,
        "refusal" => LegResetReason::Refusal { diagnosis: diag },
        "referee" => LegResetReason::Referee { diagnosis: diag },
        other => LegResetReason::Referee {
            diagnosis: if diag.is_empty() {
                other.to_owned()
            } else {
                diag
            },
        },
    }
}

pub(super) fn should_forgive_deferred_referee_reset(
    reason: &LegResetReason,
    valid_at_defer: Option<u64>,
    settled_valid: u64,
) -> bool {
    matches!(reason, LegResetReason::Referee { .. })
        && valid_at_defer.is_some_and(|at_defer| settled_valid > at_defer)
}

impl Supervisor {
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
            if budget_cap_reached(leg_dollars, leg_budget_dollars) {
                return Ok(Some(LegResetReason::LegBudget));
            }
        }
        let window = self.setup.config.context_window_for_agent(number);
        if self.agents[index].journal.peak_context_tokens() >= window {
            return Ok(Some(LegResetReason::ContextWindow));
        }
        Ok(None)
    }

    fn deliver_cap_wrap_up_warning(
        &mut self,
        index: usize,
        kind: &str,
        text: &str,
    ) -> Result<bool, String> {
        if let Err(error) = inbox_put_to_session(&self.agents[index].session, kind, text) {
            self.handle_agent_session_fault(index, error)?;
            return Ok(false);
        }
        self.agents[index].leg.wrap_up = WrapUp::CapWarned { low_tool_exits: 0 };
        self.agents[index].continue_streak = 0;
        self.agents[index].leg.quiesced_idle = false;
        if let Life::Running(running) = &mut self.agents[index].life {
            running.wrap_up_delivered = true;
            running.started_in_wrap_up = false;
        }
        if let Life::WaitingContinue { after } = &mut self.agents[index].life {
            *after = Instant::now();
        }
        Ok(true)
    }

    pub(super) fn maybe_deliver_wrap_up_warnings(&mut self, index: usize) -> Result<bool, String> {
        if !self.agents[index].has_session
            || !self.agents[index].is_active()
            || matches!(self.agents[index].life, Life::WaitingCapReset { .. })
        {
            return Ok(false);
        }
        let mut delivered = false;
        let number = self.agents[index].number;
        let window = self.setup.config.context_window_for_agent(number);
        let ctx_threshold = (WRAP_UP_FRACTION * window as f64) as u64;
        let peak_ctx = self.agents[index].journal.peak_context_tokens();
        if !self.agents[index].leg.warned_context
            && ctx_threshold > 0
            && peak_ctx >= ctx_threshold
            && peak_ctx < window
        {
            self.agents[index].leg.warned_context = true;
            self.cancel_in_flight_referee(index);
            if !self.deliver_cap_wrap_up_warning(
                index,
                INBOX_WRAP_UP_CONTEXT_KIND,
                INBOX_WRAP_UP_CONTEXT,
            )? {
                return Ok(false);
            }
            delivered = true;
        }
        if !self.agents[index].leg.warned_budget
            && let Some(leg_cap) = self.slot_leg_dollars(number)
        {
            let tokens = self.agents[index].journal.tokens();
            let prices = self.setup.config.prices_for_agent(number);
            let leg_spend = self.agents[index]
                .spend_state
                .current_session_dollars(tokens, prices, number)?;
            let budget_threshold = WRAP_UP_FRACTION * leg_cap;
            if budget_threshold > 0.0
                && budget_cap_reached(leg_spend, budget_threshold)
                && !budget_cap_reached(leg_spend, leg_cap)
            {
                self.agents[index].leg.warned_budget = true;
                self.cancel_in_flight_referee(index);
                if self.deliver_cap_wrap_up_warning(
                    index,
                    INBOX_WRAP_UP_BUDGET_KIND,
                    INBOX_WRAP_UP_BUDGET,
                )? {
                    delivered = true;
                }
            }
        }
        Ok(delivered)
    }

    pub(super) fn refresh_cap_warning_state(&mut self, index: usize) -> Result<(), String> {
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        let window = self.setup.config.context_window_for_agent(number);
        let ctx_threshold = (WRAP_UP_FRACTION * window as f64) as u64;
        let peak_ctx = self.agents[index].journal.peak_context_tokens();
        let ctx_warning_now = ctx_threshold > 0 && peak_ctx >= ctx_threshold;
        let budget_warning_now = if let Some(leg_cap) = self.slot_leg_dollars(number) {
            let tokens = self.agents[index].journal.tokens();
            let prices = self.setup.config.prices_for_agent(number);
            let leg_spend = self.agents[index]
                .spend_state
                .current_session_dollars(tokens, prices, number)?;
            let budget_threshold = WRAP_UP_FRACTION * leg_cap;
            budget_threshold > 0.0 && budget_cap_reached(leg_spend, budget_threshold)
        } else {
            false
        };
        self.agents[index].leg.warned_context =
            self.agents[index].leg.warned_context && ctx_warning_now;
        self.agents[index].leg.warned_budget =
            self.agents[index].leg.warned_budget && budget_warning_now;
        if !ctx_warning_now
            && !budget_warning_now
            && matches!(self.agents[index].leg.wrap_up, WrapUp::CapWarned { .. })
        {
            self.agents[index].leg.wrap_up = WrapUp::Active;
            if let Life::Running(running) = &mut self.agents[index].life {
                running.started_in_wrap_up = false;
            }
        }
        Ok(())
    }

    pub(super) fn begin_or_defer_cap_reset(
        &mut self,
        index: usize,
        reason: LegResetReason,
        initial_modify_notice: Option<String>,
    ) -> Result<Option<Reason>, String> {
        self.begin_or_defer_cap_reset_with_valid(index, reason, initial_modify_notice, None)
    }

    pub(super) fn begin_or_defer_cap_reset_with_valid(
        &mut self,
        index: usize,
        reason: LegResetReason,
        initial_modify_notice: Option<String>,
        valid_at_defer: Option<u64>,
    ) -> Result<Option<Reason>, String> {
        let agent = self.agents[index].number;
        let current_leg = self.agents[index].leg.current;
        self.cancel_in_flight_referee(index);
        self.agents[index].leg.quiesced_idle = false;
        let (previous_waiting_reason, existing_notice, existing_valid) =
            match std::mem::replace(&mut self.agents[index].life, Life::Ended) {
                Life::Running(running) => {
                    stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
                    (None, None, None)
                }
                Life::WaitingCapReset {
                    reason,
                    notice,
                    valid_at_defer,
                } => (Some(reason), notice, valid_at_defer),
                _ => (None, None, None),
            };
        let effective_valid = if matches!(reason, LegResetReason::Referee { .. }) {
            valid_at_defer.or(existing_valid)
        } else {
            None
        };
        let merged_notice = merge_notices(existing_notice, initial_modify_notice);
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        if self.budget_cap_reached()? {
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: merged_notice,
                valid_at_defer: effective_valid,
            };
            return Ok(Some(Reason::Budget));
        }
        if Instant::now() >= self.deadline {
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: merged_notice,
                valid_at_defer: effective_valid,
            };
            return Ok(Some(Reason::Time));
        }
        if self.has_unsettled_submission(agent, current_leg) {
            let reason_str = reason.as_str().to_owned();
            let diagnosis = match &reason {
                LegResetReason::Referee { diagnosis } | LegResetReason::Refusal { diagnosis } => {
                    (!diagnosis.is_empty()).then(|| diagnosis.clone())
                }
                LegResetReason::LegBudget
                | LegResetReason::ContextWindow
                | LegResetReason::Completed => None,
            };
            let reason_changed = previous_waiting_reason.as_ref() != Some(&reason);
            self.agents[index].life = Life::WaitingCapReset {
                reason,
                notice: merged_notice,
                valid_at_defer: effective_valid,
            };
            if reason_changed {
                self.journal.event(&RunEvent::AgentWaitingCap {
                    agent,
                    leg: current_leg,
                    reason: reason_str,
                    diagnosis,
                    valid_at_defer: effective_valid,
                })?;
            }
            return Ok(None);
        }
        self.reset_agent_leg_with_notice(index, reason, merged_notice.as_deref())?;
        Ok(None)
    }

    pub(super) fn handle_mid_leg_refusal_exit(
        &mut self,
        index: usize,
        status: ExitStatus,
        start_tool_calls: u64,
        journal_end_error: Option<String>,
        output_last_line: Option<String>,
        event_output_last_line: Option<Option<String>>,
    ) -> Result<Option<Reason>, String> {
        assert!(
            self.agents[index].journal.tool_calls >= MIN_REFUSAL_RESET_TURNS,
            "mid-leg refusal exit requires at least MIN_REFUSAL_RESET_TURNS tool calls"
        );
        let number = self.agents[index].number;
        let turn_tool_calls = self.agents[index]
            .journal
            .tool_calls
            .saturating_sub(start_tool_calls);
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;
        if turn_tool_calls >= MIN_REFUSAL_RECOVERY_TURN_CALLS
            && self.agents[index].leg.refusal_recoveries < MAX_REFUSAL_RECOVERIES_PER_LEG
        {
            self.agents[index].leg.refusal_recoveries =
                self.agents[index].leg.refusal_recoveries.saturating_add(1);
            assert!(
                self.agents[index].leg.refusal_recoveries <= MAX_REFUSAL_RECOVERIES_PER_LEG,
                "refusal recoveries never exceed per-leg cap"
            );
            self.agents[index].leg.quiesced_idle = false;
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
            self.journal.event(&RunEvent::AgentExit {
                agent: number,
                reason: None,
                exit: status.code(),
                signal: status.signal(),
                then: EXIT_CONTINUE.to_owned(),
                window_restarts: None,
                wait_seconds: None,
                output_last_line: event_output_last_line,
            })?;
            let now = Instant::now();
            self.spool_accept()?;
            if self.budget_cap_reached()? || now >= self.deadline {
                self.agents[index].life = Life::WaitingContinue { after: now };
                return Ok(None);
            }
            if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                return self.begin_or_defer_cap_reset(index, hard_reason, None);
            }
            if self.put_inbox_or_fault(
                index,
                INBOX_REFUSAL_RECOVERY_KIND,
                INBOX_REFUSAL_RECOVERY,
            )? {
                self.agent_start(index)?;
            }
            return Ok(None);
        }
        let diagnosis = journal_end_error
            .or(output_last_line)
            .unwrap_or_else(|| "gave up after refused transcripts".to_owned());
        self.journal.event(&RunEvent::AgentExit {
            agent: number,
            reason: None,
            exit: status.code(),
            signal: status.signal(),
            then: EXIT_RESTART.to_owned(),
            window_restarts: None,
            wait_seconds: None,
            output_last_line: event_output_last_line,
        })?;
        self.begin_or_defer_cap_reset(index, LegResetReason::Refusal { diagnosis }, None)
    }

    pub(super) fn leg_settled_valid_submissions(&self, agent: u32, leg: u64) -> u64 {
        self.results
            .iter()
            .filter(|r| r.agent() == Some(agent) && r.leg() == Some(leg) && r.was_accepted_valid())
            .count() as u64
    }

    pub(super) fn swarm_accepted_valid_submissions(&self) -> u64 {
        self.results
            .iter()
            .filter(|r| r.agent().is_some() && r.was_accepted_valid())
            .count() as u64
    }

    pub(super) fn active_baton_ids(&self) -> Vec<u64> {
        match &self.standing {
            Standing::SingleDirection(Some(id)) => vec![*id],
            Standing::SingleDirection(None) => Vec::new(),
            Standing::ParetoFrontier(ids) | Standing::Catalog(ids) => ids.clone(),
        }
    }

    pub(super) fn leg_maturity_reached(&mut self, index: usize) -> Result<bool, String> {
        let number = self.agents[index].number;
        let Some(floor) = self.setup.config.min_leg_fraction_for_agent(number) else {
            return Ok(true);
        };
        let window = self.setup.config.context_window_for_agent(number).max(1);
        let peak_ctx = self.agents[index].journal.peak_context_tokens();
        if (peak_ctx as f64) / (window as f64) >= floor {
            return Ok(true);
        }
        if let Some(leg_cap) = self.slot_leg_dollars(number) {
            let tokens = self.agents[index].journal.tokens();
            let prices = self.setup.config.prices_for_agent(number);
            let leg_spend = self.agents[index]
                .spend_state
                .current_session_dollars(tokens, prices, number)?;
            let floor_cap = floor * leg_cap;
            if floor_cap <= 0.0 || budget_cap_reached(leg_spend, floor_cap) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn handle_idle_turn_exit_on_leg(
        &mut self,
        index: usize,
        started_in_wrap_up: bool,
        turn_tool_calls: u64,
    ) -> Result<(bool, Option<Reason>), String> {
        self.agents[index].leg.quiesced_idle = false;
        let prev_wrap = self.agents[index].leg.wrap_up;
        let mature = self.leg_maturity_reached(index)?;
        let in_exit_or_cap = matches!(
            prev_wrap,
            WrapUp::ExitPending { .. } | WrapUp::ExitPrompted { .. } | WrapUp::CapWarned { .. }
        );
        if !mature && !in_exit_or_cap {
            let prev_zero = match prev_wrap {
                WrapUp::PersistPending { zero_tool_exits }
                | WrapUp::PersistPrompted { zero_tool_exits } => zero_tool_exits,
                WrapUp::Active => 0,
                WrapUp::ExitPending { .. }
                | WrapUp::ExitPrompted { .. }
                | WrapUp::CapWarned { .. } => unreachable!("filtered by in_exit_or_cap"),
            };
            let next_zero =
                if matches!(prev_wrap, WrapUp::PersistPrompted { .. }) && turn_tool_calls == 0 {
                    prev_zero.saturating_add(1)
                } else if turn_tool_calls == 0 {
                    prev_zero
                } else {
                    0
                };
            if next_zero < PERSIST_ZERO_TOOL_ESCAPE_MAX {
                self.agents[index].leg.wrap_up = WrapUp::PersistPending {
                    zero_tool_exits: next_zero,
                };
                return Ok((false, None));
            }
        }
        let prev_streak = match prev_wrap {
            WrapUp::Active | WrapUp::PersistPending { .. } | WrapUp::PersistPrompted { .. } => 0,
            WrapUp::ExitPending { low_tool_exits }
            | WrapUp::ExitPrompted { low_tool_exits }
            | WrapUp::CapWarned { low_tool_exits } => low_tool_exits,
        };
        let next_streak = if turn_tool_calls <= LOW_TOOL_EXIT_MAX_CALLS {
            prev_streak.saturating_add(1)
        } else {
            0
        };
        let already_prompted = matches!(
            prev_wrap,
            WrapUp::ExitPrompted { .. } | WrapUp::CapWarned { .. }
        );
        let should_rotate =
            (started_in_wrap_up && turn_tool_calls == 0) || (already_prompted && next_streak >= 2);
        if should_rotate {
            if let Some(reason) =
                self.begin_or_defer_cap_reset(index, LegResetReason::Completed, None)?
            {
                return Ok((true, Some(reason)));
            }
            if self.is_quiesced_stalled() {
                return Ok((true, Some(Reason::Stalled(None))));
            }
            return Ok((true, None));
        }
        self.agents[index].leg.wrap_up = match prev_wrap {
            WrapUp::CapWarned { .. } => WrapUp::CapWarned {
                low_tool_exits: next_streak,
            },
            WrapUp::ExitPrompted { .. } if turn_tool_calls > LOW_TOOL_EXIT_MAX_CALLS => {
                WrapUp::Active
            }
            WrapUp::ExitPrompted { .. } => WrapUp::ExitPrompted {
                low_tool_exits: next_streak,
            },
            WrapUp::Active
            | WrapUp::PersistPending { .. }
            | WrapUp::PersistPrompted { .. }
            | WrapUp::ExitPending { .. } => WrapUp::ExitPending {
                low_tool_exits: next_streak,
            },
        };
        if self.agents[index].leg.wrap_up.is_in_wrap_up() {
            self.cancel_in_flight_referee(index);
        }
        Ok((false, None))
    }

    pub(super) fn write_leg_carryover_files(&mut self, index: usize) -> Result<(), String> {
        let agent = self.agents[index].number;
        let leg = self.agents[index].leg.current;
        if leg < 2
            || self
                .setup
                .config
                .min_leg_fraction_for_agent(agent)
                .is_none()
        {
            self.agents[index].leg.carried_leg_summary = None;
            return Ok(());
        }
        let summary = self.agents[index]
            .leg
            .carried_leg_summary
            .take()
            .unwrap_or_else(|| {
                if self.agents[index].leg.allow_archive_carryover {
                    read_archived_leg_summary_for_carryover(&self.setup.run, agent, leg - 1)
                } else {
                    LegSummaryCarryover::Absent
                }
            });
        match summary {
            LegSummaryCarryover::Text(bytes) => {
                write_work_carryover_file(&self.setup.run, agent, LEG_SUMMARY_FILE_NAME, &bytes)?;
            }
            LegSummaryCarryover::Oversize {
                actual_bytes,
                max_bytes,
            } => {
                let notice = format!(
                    "Your prior leg's {LEG_SUMMARY_FILE_NAME} ({actual_bytes} bytes) exceeded the {max_bytes}-byte carryover limit and was not copied into work/ (it remains archived on the host in leg-archives/). Start a concise fresh {LEG_SUMMARY_FILE_NAME} under {max_bytes} bytes on this leg.\n"
                );
                inbox_put_to_session(
                    &self.agents[index].session,
                    INBOX_LEG_SUMMARY_LIMIT_KIND,
                    &notice,
                )?;
            }
            LegSummaryCarryover::Absent => {}
        }
        let prior_md = format_slot_prior_legs_markdown(&self.results, agent, leg);
        write_work_carryover_file(
            &self.setup.run,
            agent,
            PRIOR_LEGS_FILE_NAME,
            prior_md.as_bytes(),
        )?;
        Ok(())
    }

    pub(super) fn prepare_fresh_leg_session(
        &mut self,
        index: usize,
        leg: u64,
    ) -> Result<(), String> {
        let agent = self.agents[index].number;
        create_session_subdirs(&self.setup.run, agent)?;
        if self.setup.config.sandbox == SandboxMode::Bwrap && self.setup.use_workspace_overlay {
            prepare_agent_overlay_workdir(&self.setup.overlay_root, agent)?;
        }
        self.seed_leg_workspace(index)?;
        self.write_leg_carryover_files(index)?;
        let _ = self.setup.session_refresh(
            agent,
            leg,
            self.agents[index].leg.seeded_line.as_deref(),
        )?;
        if let Some(notice) = self.agents[index].leg.pending_initial_notice.as_deref() {
            inbox_put_to_session(&self.agents[index].session, INBOX_MODIFY_KIND, notice)?;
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
        let retired_submissions = self.agents[index].leg.submissions;
        if matches!(reason, LegResetReason::Completed) && retired_submissions == 0 {
            self.agents[index].zero_sub_completed_streak = self.agents[index]
                .zero_sub_completed_streak
                .saturating_add(1);
        } else {
            self.agents[index].zero_sub_completed_streak = 0;
        }
        let carried_summary = self
            .setup
            .config
            .min_leg_fraction_for_agent(snapshot.agent)
            .map(|_| read_leg_summary_for_carryover(&self.setup.run, snapshot.agent));
        archive_leg_workspace(&self.setup.run, snapshot.agent, snapshot.old_leg);
        let agent = snapshot.agent;
        let new_epoch = AgentEpoch {
            agent,
            model: self.setup.config.model_for_agent(agent).to_owned(),
            prices: self.setup.config.prices_for_agent(agent).clone(),
            tokens: TokenCounts::default(),
        };
        let diagnosis = match &reason {
            LegResetReason::Referee { diagnosis } | LegResetReason::Refusal { diagnosis } => {
                (!diagnosis.is_empty()).then(|| diagnosis.clone())
            }
            LegResetReason::LegBudget
            | LegResetReason::ContextWindow
            | LegResetReason::Completed => None,
        };
        self.journal.event(&RunEvent::LegReset {
            agent,
            from_leg: snapshot.old_leg,
            leg: snapshot.new_leg,
            reason: reason.as_str().to_owned(),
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
            tool_calls: Some(snapshot.tool_calls),
        })?;
        self.complete_live_leg_retirement(index, &snapshot, &new_epoch)?;
        self.agents[index].leg.carried_leg_summary = carried_summary;
        self.agents[index].leg.pending_initial_notice = initial_modify_notice.map(str::to_owned);

        match self.prepare_fresh_leg_session(index, snapshot.new_leg) {
            Ok(()) => {
                let streak = self.agents[index].zero_sub_completed_streak;
                if streak > 0 && initial_modify_notice.is_none() {
                    self.agents[index].continue_streak = streak;
                    let quiesced = self.slot_baton_mode(agent) != BatonMode::Blind
                        && streak >= ZERO_SUB_COMPLETED_QUIESCE_STREAK;
                    self.agents[index].leg.quiesced_idle = quiesced;
                    if quiesced {
                        self.agents[index].life = Life::WaitingContinue {
                            after: self.deadline,
                        };
                        return Ok(());
                    }
                    let wait_base = continue_wait_seconds();
                    if wait_base > 0 {
                        let delay = backoff_wait_seconds(wait_base, streak);
                        let now = Instant::now();
                        let after = now
                            .checked_add(Duration::from_secs(delay))
                            .unwrap_or(self.deadline);
                        self.agents[index].life = Life::WaitingContinue { after };
                        return Ok(());
                    }
                }
                self.agent_start(index)
            }
            Err(error) => self.handle_agent_session_fault(index, error),
        }
    }
}

fn format_slot_prior_legs_markdown(results: &[Judged], agent: u32, current_leg: u64) -> String {
    let mut own: Vec<Judged> = results::blind_visible_results(results, agent)
        .into_iter()
        .filter(|r| r.leg().is_some_and(|l| l < current_leg))
        .collect();
    own.sort_by_key(|r| Reverse((r.leg().unwrap_or(0), r.leg_number().unwrap_or(0), r.number)));
    let mut out = String::from("# Prior Legs (Slot-Local)\n\n");
    if own.is_empty() {
        out.push_str("No submissions settled on earlier legs of this slot.\n");
        return out;
    }
    let total = own.len();
    if total > PRIOR_LEGS_ENTRIES_MAX {
        own.truncate(PRIOR_LEGS_ENTRIES_MAX);
        out.push_str(&format!(
            "Showing the {PRIOR_LEGS_ENTRIES_MAX} most recent settled submissions (of {total}) from earlier legs of this slot.\n\n"
        ));
    }
    for entry in own {
        let leg = entry.leg().unwrap_or(0);
        let leg_num = entry.leg_number().unwrap_or(0);
        let label = entry.verdict.label();
        let detail = match entry.score() {
            Some(Score::Measure { measure }) => format!(" measure={measure}"),
            Some(Score::Metrics { metrics }) => format!(" {}", results::format_metrics(metrics)),
            Some(Score::Finding {
                key,
                score: Some(val),
            }) => format!(" key={key} score={val}"),
            Some(Score::Finding { key, score: None }) => format!(" key={key}"),
            None => String::new(),
        };
        let collapsed: String = entry
            .feedback()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let feedback = if collapsed.chars().count() > PRIOR_LEGS_FEEDBACK_CHARS_MAX {
            let prefix: String = collapsed
                .chars()
                .take(PRIOR_LEGS_FEEDBACK_CHARS_MAX)
                .collect();
            format!("{prefix}...")
        } else {
            collapsed
        };
        if feedback.is_empty() {
            out.push_str(&format!("- leg {leg} #{leg_num}: {label}{detail}\n"));
        } else {
            out.push_str(&format!(
                "- leg {leg} #{leg_num}: {label}{detail} -- {feedback}\n"
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_referee_reset_forgiven_only_by_new_valid_submission() {
        let referee_reason = LegResetReason::Referee {
            diagnosis: "stalled".to_owned(),
        };
        assert!(should_forgive_deferred_referee_reset(
            &referee_reason,
            Some(1),
            2
        ));
        assert!(!should_forgive_deferred_referee_reset(
            &referee_reason,
            Some(1),
            1
        ));
        assert!(!should_forgive_deferred_referee_reset(
            &referee_reason,
            None,
            2
        ));
        assert!(!should_forgive_deferred_referee_reset(
            &LegResetReason::LegBudget,
            Some(1),
            2
        ));
        assert!(!should_forgive_deferred_referee_reset(
            &LegResetReason::ContextWindow,
            Some(1),
            2
        ));
    }
}

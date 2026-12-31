use super::{
    CredentialIdentity, INBOX_REFEREE_WARN_KIND, LegResetReason, Life, Reason, Supervisor, WrapUp,
    leg_ops::should_forgive_deferred_referee_reset, lifecycle::inbox_deliver,
    resolve_auth_file_identity, shares_credential,
};
use crate::config::{
    BatonMode, CONTINUE_MIN, Prices, REFEREE_STATE_DIRECTORY_NAME, RefereeScope, RefereeSpec,
    SandboxMode,
};
use crate::events::{RunEvent, since_epoch};
use crate::referee::{
    self, CustomRefereeOutcome, CustomRefereeRun, CustomRefereeStartSpec, RefereeAction,
    RefereeInput, SlotRefereeInput, SwarmRefereeInput, SwarmSlotSummary, WorkFileEntry,
};
use crate::results;
use crate::session_dir::{TRACES_DIRECTORY_NAME, list_work_inventory};
use crate::spend::{TokenCounts, add_finite_dollars};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};

const MAX_REFEREE_WARN_DIAGNOSIS_CHARS: usize = 1_200;
const VISIBLE_RESULTS_MAX: usize = 64;

pub(super) struct InFlightSlotReferee {
    pub(super) run: CustomRefereeRun,
    pub(super) trigger_leg: u64,
    pub(super) tool_calls_at_trigger: u64,
    pub(super) trigger_leg_submissions: u64,
    pub(super) trigger_valid_submissions: u64,
    pub(super) trigger_steering_generation: u64,
    pub(super) proxy_slot: Option<usize>,
    pub(super) proxy_invocation_id: Option<u64>,
    pub(super) prices: Option<Prices>,
    pub(super) credential: Option<CredentialIdentity>,
}

pub(super) struct InFlightSwarmReferee {
    pub(super) run: CustomRefereeRun,
    pub(super) trigger_legs: BTreeMap<u32, u64>,
    pub(super) trigger_leg_submissions: BTreeMap<u32, u64>,
    pub(super) trigger_valid_submissions: BTreeMap<u32, u64>,
    pub(super) trigger_steering_generations: BTreeMap<u32, u64>,
    pub(super) trigger_baton_move_generation: u64,
    pub(super) trigger_swarm_steering_generation: u64,
    pub(super) trigger_total_submissions: u64,
    pub(super) trigger_swarm_valid_submissions: u64,
    pub(super) swarm_tools_at_trigger: u64,
    pub(super) proxy_slot: Option<usize>,
    pub(super) proxy_invocation_id: Option<u64>,
    pub(super) prices: Option<Prices>,
    pub(super) credential: Option<CredentialIdentity>,
}

#[derive(Default)]
struct RefereeProxyUsage {
    tokens: TokenCounts,
    spend_dollars: f64,
    quota_error: Option<String>,
    metering_error: Option<String>,
}

struct RefereeCheckLog<'a> {
    agent: Option<u32>,
    leg: Option<u64>,
    tool_calls: Option<u64>,
    trigger: &'static str,
    status: &'static str,
    cancelled: bool,
    stale_discarded: bool,
    actions_count: Option<usize>,
    error: Option<String>,
    stop_reason: Option<String>,
    warned_agents: Option<Vec<u32>>,
    usage: &'a RefereeProxyUsage,
}

impl Supervisor {
    fn emit_referee_check(&mut self, log: RefereeCheckLog<'_>) -> Result<(), String> {
        self.journal.event(&RunEvent::RefereeCheck {
            agent: log.agent,
            leg: log.leg,
            tool_calls: log.tool_calls,
            trigger: log.trigger.to_owned(),
            status: log.status.to_owned(),
            cancelled: log.cancelled,
            stale_discarded: log.stale_discarded,
            actions_count: log.actions_count,
            error: log.error,
            stop_reason: log.stop_reason,
            warned_agents: log.warned_agents,
            input_tokens: log.usage.tokens.input_tokens,
            cached_input_tokens: log.usage.tokens.cached_input_tokens,
            cache_write_input_tokens: log.usage.tokens.cache_write_input_tokens,
            output_tokens: log.usage.tokens.output_tokens,
            referee_spend_dollars: log.usage.spend_dollars,
        })
    }

    fn slot_referee_state_dir(&self, agent: u32) -> PathBuf {
        self.setup
            .run
            .join(REFEREE_STATE_DIRECTORY_NAME)
            .join(format!("slot-{agent}"))
    }

    fn swarm_referee_state_dir(&self) -> PathBuf {
        self.setup
            .run
            .join(REFEREE_STATE_DIRECTORY_NAME)
            .join("swarm")
    }

    fn collect_referee_proxy_usage(
        &mut self,
        label: &str,
        proxy_slot: Option<usize>,
        proxy_invocation_id: Option<u64>,
        prices: Option<&Prices>,
    ) -> Result<RefereeProxyUsage, String> {
        let (Some(proxy), Some(slot), Some(inv_id), Some(prices)) = (
            self.setup.proxy.as_ref(),
            proxy_slot,
            proxy_invocation_id,
            prices,
        ) else {
            return Ok(RefereeProxyUsage::default());
        };
        proxy.settle_referee_invocation(slot, inv_id);
        let quota_error = proxy.take_referee_invocation_quota_error(slot, inv_id);
        let metering_error = proxy.take_referee_invocation_metering_error(slot, inv_id);
        let tokens = proxy.referee_invocation_tokens(slot, inv_id);
        tokens.validate(&format!("{label} referee usage"))?;
        let call_dollars = tokens.dollars(prices)?;
        self.referee_spent = add_finite_dollars(self.referee_spent, call_dollars, "referee spend")?;
        Ok(RefereeProxyUsage {
            tokens,
            spend_dollars: call_dollars,
            quota_error,
            metering_error,
        })
    }

    pub(super) fn refresh_referee_proxy_budget(&mut self) -> Result<(), String> {
        if self.setup.config.referee_model.is_none() || self.setup.proxy.is_none() {
            return Ok(());
        }
        let worker_spent = self.worker_spend()?;
        let ceiling =
            (self.budget_dollars - worker_spent - self.unledgered_prior_referee_spent).max(0.0);
        if let Some(proxy) = &self.setup.proxy {
            proxy.set_referee_budget_ceiling(ceiling)?;
        }
        Ok(())
    }

    pub(super) fn cancel_in_flight_referee(&mut self, index: usize) {
        let Some(mut inflight) = self.agents[index].leg.in_flight_referee.take() else {
            return;
        };
        let number = self.agents[index].number;
        inflight.run.kill();
        let usage = self
            .collect_referee_proxy_usage(
                &format!("agent {number}"),
                inflight.proxy_slot,
                inflight.proxy_invocation_id,
                inflight.prices.as_ref(),
            )
            .unwrap_or_default();
        let _ = self.emit_referee_check(RefereeCheckLog {
            agent: Some(number),
            leg: Some(inflight.trigger_leg),
            tool_calls: Some(inflight.tool_calls_at_trigger),
            trigger: "slot",
            status: "cancelled",
            cancelled: true,
            stale_discarded: false,
            actions_count: None,
            error: None,
            stop_reason: None,
            warned_agents: None,
            usage: &usage,
        });
    }

    pub(super) fn cancel_in_flight_swarm_referee(&mut self) {
        let Some(mut inflight) = self.in_flight_swarm_referee.take() else {
            return;
        };
        inflight.run.kill();
        let usage = self
            .collect_referee_proxy_usage(
                "swarm",
                inflight.proxy_slot,
                inflight.proxy_invocation_id,
                inflight.prices.as_ref(),
            )
            .unwrap_or_default();
        let _ = self.emit_referee_check(RefereeCheckLog {
            agent: None,
            leg: None,
            tool_calls: Some(inflight.swarm_tools_at_trigger),
            trigger: "swarm",
            status: "cancelled",
            cancelled: true,
            stale_discarded: false,
            actions_count: None,
            error: None,
            stop_reason: None,
            warned_agents: None,
            usage: &usage,
        });
    }

    pub(super) fn shutdown_referees(&mut self) -> Result<(), String> {
        self.cancel_in_flight_swarm_referee();
        for index in 0..self.agents.len() {
            self.cancel_in_flight_referee(index);
        }
        Ok(())
    }

    fn handle_referee_usage_limit(
        &mut self,
        referee_credential: &CredentialIdentity,
        message: String,
    ) -> Result<Option<Reason>, String> {
        self.referee_disabled = true;
        if self
            .quiesced_triggered_by(Some(referee_credential))
            .is_some()
        {
            return Ok(None);
        }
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
            let triggered_by = self.agents[first_match].number;
            self.record_quiesced_credential(Some(referee_credential), triggered_by);
            return self.handle_usage_limit(first_match, Some(message));
        }
        Ok(None)
    }

    fn build_slot_referee_input(
        &mut self,
        index: usize,
    ) -> Result<(RefereeInput, BatonMode), String> {
        let number = self.agents[index].number;
        let (role, baton, leg_budget_dollars) = self.setup.slot_role_baton_leg(number)?;
        let role = role.to_owned();
        let prices = self.setup.config.prices_for_agent(number);
        let tokens = self.agents[index].journal.tokens();
        let leg_dollars = self.agents[index]
            .spend_state
            .current_session_dollars(tokens, prices, number)?;
        let leg_budget_fraction = leg_budget_dollars
            .filter(|&b| b.is_finite() && b > 0.0)
            .map(|b| (leg_dollars / b).clamp(0.0, 1.0));
        let peak_context_tokens = self.agents[index].journal.peak_context_tokens();
        let context_window_tokens = self.setup.config.context_window_for_agent(number);
        let context_fraction = if context_window_tokens > 0 {
            (peak_context_tokens as f64 / context_window_tokens as f64).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (raw_inventory, work_total_files, work_inventory_truncated) =
            list_work_inventory(&self.setup.run, number);
        let work_inventory = raw_inventory
            .into_iter()
            .map(|(path, size_bytes)| WorkFileEntry { path, size_bytes })
            .collect();
        let trace_path = self
            .setup
            .run
            .join(TRACES_DIRECTORY_NAME)
            .join(format!("{number}.jsonl"));
        let recent_trace = referee::read_recent_trace_lines(
            &trace_path,
            self.agents[index].leg.trace_start_offset,
        );
        let mut raw_visible = if baton == BatonMode::Blind {
            results::blind_visible_results(&self.results, number)
        } else {
            self.results.clone()
        };
        let visible_results_total = raw_visible.len();
        raw_visible.sort_by_key(|r| (r.settled_seq.unwrap_or(r.number), r.number));
        if raw_visible.len() > VISIBLE_RESULTS_MAX {
            raw_visible.drain(..(raw_visible.len() - VISIBLE_RESULTS_MAX));
        }
        let visible_results = raw_visible
            .into_iter()
            .map(|r| {
                let Ok(value) = serde_json::to_value(&r) else {
                    unreachable!("validated Judged result serializes to JSON");
                };
                value
            })
            .collect();
        let current_leg = self.agents[index].leg.current;
        let leg_valid_submissions = self.leg_settled_valid_submissions(number, current_leg);
        let active_baton_ids = (baton != BatonMode::Blind).then(|| self.active_baton_ids());
        let now_secs = since_epoch().as_secs();
        let input = RefereeInput::Slot(SlotRefereeInput {
            agent: number,
            role,
            baton,
            leg: current_leg,
            tool_calls: self.agents[index].journal.tool_calls,
            leg_submissions: self.agents[index].leg.submissions,
            leg_valid_submissions,
            leg_elapsed_seconds: now_secs.saturating_sub(self.agents[index].leg.start_at),
            leg_budget_fraction,
            context_fraction,
            work_inventory,
            work_total_files,
            work_inventory_truncated,
            recent_trace,
            visible_results,
            visible_results_total,
            referee_warn_count: self.agents[index].leg.referee_warn_count,
            active_baton_ids,
        });
        Ok((input, baton))
    }

    fn build_swarm_referee_input(&mut self) -> Result<RefereeInput, String> {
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
        let active_baton_ids = self.active_baton_ids();
        let mut agents = Vec::with_capacity(self.agents.len());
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
            let current_leg = self.agents[index].leg.current;
            agents.push(SwarmSlotSummary {
                agent: number,
                role,
                baton,
                leg: current_leg,
                active: self.agents[index].is_active(),
                running: matches!(self.agents[index].life, Life::Running(_)),
                pending_submission: self.has_unsettled_submission(number, current_leg),
                tool_calls: self.agents[index].journal.tool_calls,
                leg_submissions: self.agents[index].leg.submissions,
                leg_elapsed_seconds: now_secs.saturating_sub(self.agents[index].leg.start_at),
                leg_dollars,
                leg_budget_dollars,
                peak_context_tokens: self.agents[index].journal.peak_context_tokens(),
                context_window_tokens: self.setup.config.context_window_for_agent(number),
                total_dollars,
            });
        }
        Ok(RefereeInput::Swarm(SwarmRefereeInput {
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
            agents,
        }))
    }

    fn can_trigger_slot_referee(
        &self,
        index: usize,
        every_seconds: Option<u64>,
        check_every_turns: Option<u64>,
    ) -> bool {
        let agent = &self.agents[index];
        if self.referee_disabled
            || !agent.is_active()
            || matches!(agent.life, Life::WaitingCapReset { .. })
            || agent.leg.starts == 0
            || agent.leg.quiesced_idle
            || agent.leg.wrap_up.is_in_wrap_up()
            || agent.leg.warned_context
            || agent.leg.warned_budget
            || agent.leg.in_flight_referee.is_some()
            || self.has_unsettled_submission(agent.number, agent.leg.current)
        {
            return false;
        }
        let time_due = every_seconds.is_some_and(|secs| {
            Instant::now().saturating_duration_since(agent.leg.last_referee_check_at)
                >= Duration::from_secs(secs)
        });
        let turns_due = check_every_turns.is_some_and(|turns| {
            agent
                .journal
                .tool_calls
                .saturating_sub(agent.leg.last_referee_tool_calls)
                >= turns
        });
        time_due || turns_due
    }

    fn can_trigger_swarm_referee(
        &self,
        every_seconds: Option<u64>,
        check_every_turns: Option<u64>,
    ) -> bool {
        if self.referee_disabled || self.in_flight_swarm_referee.is_some() {
            return false;
        }
        let time_due = every_seconds.is_some_and(|secs| {
            Instant::now().saturating_duration_since(self.last_swarm_referee_at)
                >= Duration::from_secs(secs)
        });
        let turns_due = check_every_turns.is_some_and(|turns| {
            self.total_swarm_tool_calls()
                .saturating_sub(self.last_swarm_referee_tool_calls)
                >= turns
        });
        time_due || turns_due
    }

    fn spawn_slot_referee(
        &mut self,
        index: usize,
        command: &str,
        sandbox: SandboxMode,
        time_limit_seconds: u64,
    ) -> Result<(), String> {
        let number = self.agents[index].number;
        let current_leg = self.agents[index].leg.current;
        let tool_calls_at_trigger = self.agents[index].journal.tool_calls;
        let trigger_leg_submissions = self.agents[index].leg.submissions;
        let trigger_valid_submissions = self.leg_settled_valid_submissions(number, current_leg);
        let trigger_steering_generation = self.agents[index].steering_generation;
        let (input, baton) = self.build_slot_referee_input(index)?;
        let baton_dir = (baton != BatonMode::Blind).then(|| self.setup.baton_directory());
        let state_dir = self.slot_referee_state_dir(number);

        let mut proxy_slot = None;
        let mut proxy_invocation_id = None;
        let mut prices = None;
        let mut credential = None;
        let mut proxy_socket = None;
        let mut referee_model_env = None;
        if sandbox.is_isolated()
            && let Some(spec) = self.setup.config.referee_model.clone()
        {
            self.refresh_referee_proxy_budget()?;
            if let Some(proxy) = &self.setup.proxy {
                let inv_id = proxy.begin_referee_slot_invocation(index);
                proxy_slot = Some(index);
                proxy_invocation_id = Some(inv_id);
                proxy_socket = proxy.referee_slot_socket(index).map(PathBuf::from);
                prices = Some(spec.prices.clone());
                credential = Some(CredentialIdentity {
                    provider: spec.provider,
                    auth_file: resolve_auth_file_identity(&spec.auth_file),
                });
                referee_model_env = Some((
                    spec.model,
                    spec.provider,
                    spec.max_output_tokens_configured
                        .then_some(spec.max_output_tokens)
                        .flatten(),
                ));
            }
        }
        let model_env_ref = referee_model_env
            .as_ref()
            .map(|(model, provider, max_out)| (model.as_str(), *provider, *max_out));
        let started = CustomRefereeRun::start(CustomRefereeStartSpec {
            command,
            sandbox,
            bwrap: self.setup.bwrap.as_ref(),
            seatbelt: self.setup.seatbelt.as_ref(),
            package_directory: &self.setup.package.directory,
            run_directory: &self.setup.run,
            baton_directory: baton_dir.as_deref(),
            state_directory: &state_dir,
            proxy_socket: proxy_socket.as_deref(),
            referee_model: model_env_ref,
            input: &input,
            time_limit_seconds,
            resource: self.setup.referee_memory.as_ref(),
        })?;
        self.agents[index].leg.last_referee_check_at = Instant::now();
        self.agents[index].leg.last_referee_tool_calls = tool_calls_at_trigger;
        self.agents[index].leg.in_flight_referee = Some(InFlightSlotReferee {
            run: started,
            trigger_leg: current_leg,
            tool_calls_at_trigger,
            trigger_leg_submissions,
            trigger_valid_submissions,
            trigger_steering_generation,
            proxy_slot,
            proxy_invocation_id,
            prices,
            credential,
        });
        Ok(())
    }

    fn spawn_swarm_referee(
        &mut self,
        command: &str,
        sandbox: SandboxMode,
        time_limit_seconds: u64,
    ) -> Result<(), String> {
        let swarm_tools_at_trigger = self.total_swarm_tool_calls();
        let input = self.build_swarm_referee_input()?;
        let mut trigger_legs = BTreeMap::new();
        let mut trigger_leg_submissions = BTreeMap::new();
        let mut trigger_valid_submissions = BTreeMap::new();
        let mut trigger_steering_generations = BTreeMap::new();
        for agent in &self.agents {
            if agent.is_active() {
                trigger_legs.insert(agent.number, agent.leg.current);
                trigger_leg_submissions.insert(agent.number, agent.leg.submissions);
                trigger_valid_submissions.insert(
                    agent.number,
                    self.leg_settled_valid_submissions(agent.number, agent.leg.current),
                );
                trigger_steering_generations.insert(agent.number, agent.steering_generation);
            }
        }
        let trigger_baton_move_generation = self.baton_move_generation;
        let trigger_swarm_steering_generation = self.swarm_steering_generation;
        let trigger_total_submissions = self.submissions;
        let trigger_swarm_valid_submissions = self.swarm_accepted_valid_submissions();
        let baton_dir = self.setup.baton_directory();
        let state_dir = self.swarm_referee_state_dir();

        let mut proxy_slot = None;
        let mut proxy_invocation_id = None;
        let mut prices = None;
        let mut credential = None;
        let mut proxy_socket = None;
        let mut referee_model_env = None;
        if sandbox.is_isolated()
            && let Some(spec) = self.setup.config.referee_model.clone()
        {
            self.refresh_referee_proxy_budget()?;
            if let Some(proxy) = &self.setup.proxy {
                let inv_id = proxy.begin_referee_slot_invocation(0);
                proxy_slot = Some(0);
                proxy_invocation_id = Some(inv_id);
                proxy_socket = proxy.referee_slot_socket(0).map(PathBuf::from);
                prices = Some(spec.prices.clone());
                credential = Some(CredentialIdentity {
                    provider: spec.provider,
                    auth_file: resolve_auth_file_identity(&spec.auth_file),
                });
                referee_model_env = Some((
                    spec.model,
                    spec.provider,
                    spec.max_output_tokens_configured
                        .then_some(spec.max_output_tokens)
                        .flatten(),
                ));
            }
        }
        let model_env_ref = referee_model_env
            .as_ref()
            .map(|(model, provider, max_out)| (model.as_str(), *provider, *max_out));
        let started = CustomRefereeRun::start(CustomRefereeStartSpec {
            command,
            sandbox,
            bwrap: self.setup.bwrap.as_ref(),
            seatbelt: self.setup.seatbelt.as_ref(),
            package_directory: &self.setup.package.directory,
            run_directory: &self.setup.run,
            baton_directory: Some(&baton_dir),
            state_directory: &state_dir,
            proxy_socket: proxy_socket.as_deref(),
            referee_model: model_env_ref,
            input: &input,
            time_limit_seconds,
            resource: self.setup.referee_memory.as_ref(),
        })?;
        self.last_swarm_referee_at = Instant::now();
        self.last_swarm_referee_tool_calls = swarm_tools_at_trigger;
        self.in_flight_swarm_referee = Some(InFlightSwarmReferee {
            run: started,
            trigger_legs,
            trigger_leg_submissions,
            trigger_valid_submissions,
            trigger_steering_generations,
            trigger_baton_move_generation,
            trigger_swarm_steering_generation,
            trigger_total_submissions,
            trigger_swarm_valid_submissions,
            swarm_tools_at_trigger,
            proxy_slot,
            proxy_invocation_id,
            prices,
            credential,
        });
        Ok(())
    }

    fn poll_slot_referee(&mut self, index: usize) -> Result<Option<Reason>, String> {
        let Some(mut inflight) = self.agents[index].leg.in_flight_referee.take() else {
            return Ok(None);
        };
        let Some(outcome) = inflight.run.poll()? else {
            self.agents[index].leg.in_flight_referee = Some(inflight);
            return Ok(None);
        };
        let number = self.agents[index].number;
        let usage = self.collect_referee_proxy_usage(
            &format!("agent {number}"),
            inflight.proxy_slot,
            inflight.proxy_invocation_id,
            inflight.prices.as_ref(),
        )?;
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        if self.agents[index].leg.current == inflight.trigger_leg {
            self.agents[index].leg.last_referee_check_at = Instant::now();
            self.agents[index].leg.last_referee_tool_calls = inflight.tool_calls_at_trigger;
        }
        if let Some(msg) = usage.quota_error.clone() {
            self.emit_referee_check(RefereeCheckLog {
                agent: Some(number),
                leg: Some(inflight.trigger_leg),
                tool_calls: Some(inflight.tool_calls_at_trigger),
                trigger: "slot",
                status: "error",
                cancelled: false,
                stale_discarded: false,
                actions_count: None,
                error: Some(msg.clone()),
                stop_reason: None,
                warned_agents: None,
                usage: &usage,
            })?;
            if let Some(cred) = inflight.credential.as_ref()
                && let Some(reason) = self.handle_referee_usage_limit(cred, msg)?
            {
                return Ok(Some(reason));
            }
            if self.budget_cap_reached()? {
                return Ok(Some(Reason::Budget));
            }
            if Instant::now() >= self.deadline {
                return Ok(Some(Reason::Time));
            }
            return Ok(None);
        }
        if let Some(meter_msg) = usage.metering_error.clone()
            && matches!(outcome, CustomRefereeOutcome::Completed(_))
        {
            self.emit_referee_check(RefereeCheckLog {
                agent: Some(number),
                leg: Some(inflight.trigger_leg),
                tool_calls: Some(inflight.tool_calls_at_trigger),
                trigger: "slot",
                status: "error",
                cancelled: false,
                stale_discarded: false,
                actions_count: None,
                error: Some(meter_msg),
                stop_reason: None,
                warned_agents: None,
                usage: &usage,
            })?;
            if self.budget_cap_reached()? {
                return Ok(Some(Reason::Budget));
            }
            if Instant::now() >= self.deadline {
                return Ok(Some(Reason::Time));
            }
            return Ok(None);
        }
        match outcome {
            CustomRefereeOutcome::Completed(output) => {
                let hard_cap = self.hard_leg_cap_reason(index)?;
                if hard_cap.is_none() {
                    let _ = self.maybe_deliver_wrap_up_warnings(index)?;
                }
                let total_actions = output.actions.len();
                let current_valid =
                    self.leg_settled_valid_submissions(number, inflight.trigger_leg);
                let stale = hard_cap.is_some()
                    || self.agents[index].leg.current != inflight.trigger_leg
                    || !self.agents[index].is_active()
                    || matches!(self.agents[index].life, Life::WaitingCapReset { .. })
                    || self.agents[index].leg.starts == 0
                    || self.agents[index].leg.quiesced_idle
                    || self.agents[index].leg.wrap_up.is_in_wrap_up()
                    || self.agents[index].leg.warned_context
                    || self.agents[index].leg.warned_budget
                    || self.agents[index].steering_generation
                        != inflight.trigger_steering_generation
                    || self.has_unsettled_submission(number, inflight.trigger_leg)
                    || self.agents[index].leg.submissions > inflight.trigger_leg_submissions
                    || current_valid > inflight.trigger_valid_submissions;
                let mut stale_discarded = false;
                let mut reset_action: Option<String> = None;
                let mut warnings: Vec<String> = Vec::new();
                for action in output.actions {
                    match action {
                        RefereeAction::WarnAgent { agent, message } => {
                            if agent != number || stale || reset_action.is_some() {
                                stale_discarded = true;
                            } else {
                                warnings.push(message);
                            }
                        }
                        RefereeAction::ResetLeg { agent, reason } => {
                            if agent != number || stale {
                                stale_discarded = true;
                            } else if reset_action.is_none() {
                                reset_action = Some(reason);
                            }
                        }
                        RefereeAction::StopRun { .. } => {
                            stale_discarded = true;
                        }
                    }
                }
                if reset_action.is_some() && !warnings.is_empty() {
                    warnings.clear();
                    stale_discarded = true;
                }
                let over_limit = self.budget_cap_reached()? || Instant::now() >= self.deadline;
                let mut warned_agents: Vec<u32> = Vec::new();
                let mut deferred_session_fault: Option<String> = None;
                if !over_limit && hard_cap.is_none() {
                    for message in warnings {
                        let sanitized = referee::sanitize_referee_warning(
                            &message,
                            MAX_REFEREE_WARN_DIAGNOSIS_CHARS,
                        );
                        if sanitized.is_empty() {
                            continue;
                        }
                        let formatted = format!("{sanitized}\n");
                        if let Err(error) = inbox_deliver(
                            &mut self.agents[index],
                            INBOX_REFEREE_WARN_KIND,
                            &formatted,
                        ) {
                            deferred_session_fault = Some(error);
                            break;
                        }
                        self.agents[index].leg.referee_warn_count =
                            self.agents[index].leg.referee_warn_count.saturating_add(1);
                        warned_agents.push(number);
                    }
                }
                self.emit_referee_check(RefereeCheckLog {
                    agent: Some(number),
                    leg: Some(inflight.trigger_leg),
                    tool_calls: Some(inflight.tool_calls_at_trigger),
                    trigger: "slot",
                    status: "ok",
                    cancelled: false,
                    stale_discarded,
                    actions_count: Some(total_actions),
                    error: None,
                    stop_reason: None,
                    warned_agents: (!warned_agents.is_empty()).then_some(warned_agents),
                    usage: &usage,
                })?;
                if self.budget_cap_reached()? {
                    return Ok(Some(Reason::Budget));
                }
                if Instant::now() >= self.deadline {
                    return Ok(Some(Reason::Time));
                }
                if let Some(hard_reason) = hard_cap {
                    if let Some(stop_reason) =
                        self.begin_or_defer_cap_reset(index, hard_reason, None)?
                    {
                        return Ok(Some(stop_reason));
                    }
                    return Ok(None);
                }
                if let Some(error) = deferred_session_fault {
                    self.handle_agent_session_fault(index, error)?;
                    return Ok(None);
                }
                if let Some(reason) = reset_action {
                    if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                        if let Some(stop_reason) =
                            self.begin_or_defer_cap_reset(index, hard_reason, None)?
                        {
                            return Ok(Some(stop_reason));
                        }
                        return Ok(None);
                    }
                    let _ = self.maybe_deliver_wrap_up_warnings(index)?;
                    if self.agents[index].is_active()
                        && self.agents[index].leg.current == inflight.trigger_leg
                        && !self.agents[index].leg.quiesced_idle
                        && !self.agents[index].leg.wrap_up.is_in_wrap_up()
                        && !self.agents[index].leg.warned_context
                        && !self.agents[index].leg.warned_budget
                        && let Some(stop_reason) = self.begin_or_defer_cap_reset_with_valid(
                            index,
                            LegResetReason::Referee { diagnosis: reason },
                            None,
                            Some(current_valid),
                        )?
                    {
                        return Ok(Some(stop_reason));
                    }
                }
            }
            CustomRefereeOutcome::TimedOut => {
                self.emit_referee_check(RefereeCheckLog {
                    agent: Some(number),
                    leg: Some(inflight.trigger_leg),
                    tool_calls: Some(inflight.tool_calls_at_trigger),
                    trigger: "slot",
                    status: "timeout",
                    cancelled: false,
                    stale_discarded: false,
                    actions_count: None,
                    error: None,
                    stop_reason: None,
                    warned_agents: None,
                    usage: &usage,
                })?;
                if self.budget_cap_reached()? {
                    return Ok(Some(Reason::Budget));
                }
                if Instant::now() >= self.deadline {
                    return Ok(Some(Reason::Time));
                }
            }
            CustomRefereeOutcome::Failed(error) => {
                self.emit_referee_check(RefereeCheckLog {
                    agent: Some(number),
                    leg: Some(inflight.trigger_leg),
                    tool_calls: Some(inflight.tool_calls_at_trigger),
                    trigger: "slot",
                    status: "error",
                    cancelled: false,
                    stale_discarded: false,
                    actions_count: None,
                    error: Some(error),
                    stop_reason: None,
                    warned_agents: None,
                    usage: &usage,
                })?;
                if self.budget_cap_reached()? {
                    return Ok(Some(Reason::Budget));
                }
                if Instant::now() >= self.deadline {
                    return Ok(Some(Reason::Time));
                }
            }
        }
        Ok(None)
    }

    fn poll_swarm_referee(&mut self) -> Result<Option<Reason>, String> {
        let Some(mut inflight) = self.in_flight_swarm_referee.take() else {
            return Ok(None);
        };
        let Some(outcome) = inflight.run.poll()? else {
            self.in_flight_swarm_referee = Some(inflight);
            return Ok(None);
        };
        let usage = self.collect_referee_proxy_usage(
            "swarm",
            inflight.proxy_slot,
            inflight.proxy_invocation_id,
            inflight.prices.as_ref(),
        )?;
        self.spool_accept()?;
        self.last_swarm_referee_at = Instant::now();
        if let Some(msg) = usage.quota_error.clone() {
            self.emit_referee_check(RefereeCheckLog {
                agent: None,
                leg: None,
                tool_calls: Some(inflight.swarm_tools_at_trigger),
                trigger: "swarm",
                status: "error",
                cancelled: false,
                stale_discarded: false,
                actions_count: None,
                error: Some(msg.clone()),
                stop_reason: None,
                warned_agents: None,
                usage: &usage,
            })?;
            if let Some(cred) = inflight.credential.as_ref()
                && let Some(reason) = self.handle_referee_usage_limit(cred, msg)?
            {
                return Ok(Some(reason));
            }
            if self.budget_cap_reached()? {
                return Ok(Some(Reason::Budget));
            }
            if Instant::now() >= self.deadline {
                return Ok(Some(Reason::Time));
            }
            return Ok(None);
        }
        if let Some(meter_msg) = usage.metering_error.clone()
            && matches!(outcome, CustomRefereeOutcome::Completed(_))
        {
            self.emit_referee_check(RefereeCheckLog {
                agent: None,
                leg: None,
                tool_calls: Some(inflight.swarm_tools_at_trigger),
                trigger: "swarm",
                status: "error",
                cancelled: false,
                stale_discarded: false,
                actions_count: None,
                error: Some(meter_msg),
                stop_reason: None,
                warned_agents: None,
                usage: &usage,
            })?;
            if self.budget_cap_reached()? {
                return Ok(Some(Reason::Budget));
            }
            if Instant::now() >= self.deadline {
                return Ok(Some(Reason::Time));
            }
            return Ok(None);
        }
        match outcome {
            CustomRefereeOutcome::Completed(output) => {
                let mut touched_indices: Vec<usize> = Vec::new();
                for action in &output.actions {
                    let agent = match action {
                        RefereeAction::WarnAgent { agent, .. }
                        | RefereeAction::ResetLeg { agent, .. } => *agent,
                        RefereeAction::StopRun { .. } => continue,
                    };
                    if let Some(idx) = agent
                        .checked_sub(1)
                        .map(|i| i as usize)
                        .filter(|&i| i < self.agents.len())
                        && !touched_indices.contains(&idx)
                    {
                        touched_indices.push(idx);
                    }
                }
                let mut hard_caps: BTreeMap<usize, LegResetReason> = BTreeMap::new();
                for &idx in &touched_indices {
                    if !self.agents[idx].is_active() {
                        continue;
                    }
                    self.agent_journal_read(idx)?;
                    if let Some(hard_reason) = self.hard_leg_cap_reason(idx)? {
                        hard_caps.insert(idx, hard_reason);
                    } else {
                        let _ = self.maybe_deliver_wrap_up_warnings(idx)?;
                    }
                }
                let total_actions = output.actions.len();
                let mut stale_discarded = false;
                let mut reset_seen: HashSet<u32> = HashSet::new();
                let mut reset_valid_at_defer: BTreeMap<u32, u64> = BTreeMap::new();
                let mut reset_actions: Vec<(u32, String)> = Vec::new();
                let mut warn_actions: Vec<(u32, String)> = Vec::new();
                let mut accepted_stop_reason: Option<Option<String>> = None;
                let stop_stale = self.baton_move_generation
                    != inflight.trigger_baton_move_generation
                    || self.swarm_steering_generation != inflight.trigger_swarm_steering_generation
                    || self.submissions != inflight.trigger_total_submissions
                    || !self.pending.is_empty()
                    || !self.judging.is_empty()
                    || self.swarm_accepted_valid_submissions()
                        > inflight.trigger_swarm_valid_submissions;
                for action in output.actions {
                    match action {
                        RefereeAction::WarnAgent { agent, message } => {
                            let valid = agent
                                .checked_sub(1)
                                .and_then(|i| {
                                    self.agents.get(i as usize).map(|ag| (i as usize, ag))
                                })
                                .is_some_and(|(idx, ag)| {
                                    ag.is_active()
                                        && !matches!(ag.life, Life::WaitingCapReset { .. })
                                        && ag.leg.starts > 0
                                        && !ag.leg.quiesced_idle
                                        && !ag.leg.wrap_up.is_in_wrap_up()
                                        && !ag.leg.warned_context
                                        && !ag.leg.warned_budget
                                        && !hard_caps.contains_key(&idx)
                                        && self.slot_baton_mode(agent) != BatonMode::Blind
                                        && inflight.trigger_legs.get(&agent)
                                            == Some(&ag.leg.current)
                                        && inflight.trigger_steering_generations.get(&agent)
                                            == Some(&ag.steering_generation)
                                });
                            if valid {
                                warn_actions.push((agent, message));
                            } else {
                                stale_discarded = true;
                            }
                        }
                        RefereeAction::ResetLeg { agent, reason } => {
                            let Some(idx) = agent
                                .checked_sub(1)
                                .map(|i| i as usize)
                                .filter(|&i| i < self.agents.len())
                            else {
                                stale_discarded = true;
                                continue;
                            };
                            let ag = &self.agents[idx];
                            let expected_leg = inflight.trigger_legs.get(&agent).copied();
                            let expected_subs =
                                inflight.trigger_leg_submissions.get(&agent).copied();
                            let expected_valid =
                                inflight.trigger_valid_submissions.get(&agent).copied();
                            let expected_steer =
                                inflight.trigger_steering_generations.get(&agent).copied();
                            let current_valid =
                                self.leg_settled_valid_submissions(agent, ag.leg.current);
                            let valid_target = ag.is_active()
                                && !matches!(ag.life, Life::WaitingCapReset { .. })
                                && ag.leg.starts > 0
                                && !ag.leg.quiesced_idle
                                && !ag.leg.wrap_up.is_in_wrap_up()
                                && !ag.leg.warned_context
                                && !ag.leg.warned_budget
                                && !hard_caps.contains_key(&idx)
                                && expected_leg == Some(ag.leg.current)
                                && expected_steer == Some(ag.steering_generation)
                                && !self.has_unsettled_submission(agent, ag.leg.current)
                                && expected_subs.is_none_or(|s| ag.leg.submissions <= s)
                                && expected_valid.is_none_or(|v| current_valid <= v);
                            if !valid_target {
                                stale_discarded = true;
                            } else if reset_seen.insert(agent) {
                                reset_valid_at_defer.insert(agent, current_valid);
                                reset_actions.push((agent, reason));
                            }
                        }
                        RefereeAction::StopRun { reason } => {
                            if stop_stale {
                                stale_discarded = true;
                            } else if accepted_stop_reason.is_none() {
                                let cleaned = referee::sanitize_referee_warning(
                                    &reason,
                                    MAX_REFEREE_WARN_DIAGNOSIS_CHARS,
                                );
                                accepted_stop_reason =
                                    Some((!cleaned.is_empty()).then_some(cleaned));
                            }
                        }
                    }
                }
                let before_warns = warn_actions.len();
                warn_actions.retain(|(agent, _)| !reset_seen.contains(agent));
                if warn_actions.len() < before_warns {
                    stale_discarded = true;
                }
                if accepted_stop_reason.is_some()
                    && (!warn_actions.is_empty() || !reset_actions.is_empty())
                {
                    warn_actions.clear();
                    reset_actions.clear();
                    stale_discarded = true;
                }
                let over_limit = self.budget_cap_reached()? || Instant::now() >= self.deadline;
                let mut warned_agents: Vec<u32> = Vec::new();
                let mut failed_warn_indices: HashSet<usize> = HashSet::new();
                let mut deferred_session_faults: Vec<(usize, String)> = Vec::new();
                if !over_limit {
                    for (agent, message) in warn_actions {
                        let expected_leg = inflight.trigger_legs.get(&agent).copied();
                        if let Some(idx) = agent
                            .checked_sub(1)
                            .map(|i| i as usize)
                            .filter(|&i| i < self.agents.len())
                            && !failed_warn_indices.contains(&idx)
                            && self.agents[idx].is_active()
                            && !matches!(self.agents[idx].life, Life::WaitingCapReset { .. })
                            && !self.agents[idx].leg.wrap_up.is_in_wrap_up()
                            && !self.agents[idx].leg.quiesced_idle
                            && self.slot_baton_mode(agent) != BatonMode::Blind
                            && Some(self.agents[idx].leg.current) == expected_leg
                        {
                            let sanitized = referee::sanitize_referee_warning(
                                &message,
                                MAX_REFEREE_WARN_DIAGNOSIS_CHARS,
                            );
                            if sanitized.is_empty() {
                                continue;
                            }
                            let formatted = format!("{sanitized}\n");
                            if let Err(error) = inbox_deliver(
                                &mut self.agents[idx],
                                INBOX_REFEREE_WARN_KIND,
                                &formatted,
                            ) {
                                failed_warn_indices.insert(idx);
                                deferred_session_faults.push((idx, error));
                            } else {
                                self.agents[idx].leg.referee_warn_count =
                                    self.agents[idx].leg.referee_warn_count.saturating_add(1);
                                warned_agents.push(agent);
                            }
                        }
                    }
                }
                let event_stop_reason = accepted_stop_reason.as_ref().and_then(Clone::clone);
                self.emit_referee_check(RefereeCheckLog {
                    agent: None,
                    leg: None,
                    tool_calls: Some(inflight.swarm_tools_at_trigger),
                    trigger: "swarm",
                    status: "ok",
                    cancelled: false,
                    stale_discarded,
                    actions_count: Some(total_actions),
                    error: None,
                    stop_reason: event_stop_reason.clone(),
                    warned_agents: (!warned_agents.is_empty()).then_some(warned_agents),
                    usage: &usage,
                })?;
                if self.budget_cap_reached()? {
                    return Ok(Some(Reason::Budget));
                }
                if Instant::now() >= self.deadline {
                    return Ok(Some(Reason::Time));
                }
                if let Some(stop_reason) = accepted_stop_reason {
                    return Ok(Some(Reason::Stalled(stop_reason)));
                }
                for (idx, hard_reason) in hard_caps {
                    if let Some(stop_reason) =
                        self.begin_or_defer_cap_reset(idx, hard_reason, None)?
                    {
                        return Ok(Some(stop_reason));
                    }
                }
                for (idx, error) in deferred_session_faults {
                    self.handle_agent_session_fault(idx, error)?;
                }
                for (agent, reason) in reset_actions {
                    let expected_leg = inflight.trigger_legs.get(&agent).copied();
                    if let Some(idx) = agent
                        .checked_sub(1)
                        .map(|i| i as usize)
                        .filter(|&i| i < self.agents.len())
                    {
                        if let Some(hard_reason) = self.hard_leg_cap_reason(idx)? {
                            if let Some(stop_reason) =
                                self.begin_or_defer_cap_reset(idx, hard_reason, None)?
                            {
                                return Ok(Some(stop_reason));
                            }
                            continue;
                        }
                        let _ = self.maybe_deliver_wrap_up_warnings(idx)?;
                        if self.agents[idx].is_active()
                            && !matches!(self.agents[idx].life, Life::WaitingCapReset { .. })
                            && Some(self.agents[idx].leg.current) == expected_leg
                            && !self.agents[idx].leg.quiesced_idle
                            && !self.agents[idx].leg.wrap_up.is_in_wrap_up()
                            && !self.agents[idx].leg.warned_context
                            && !self.agents[idx].leg.warned_budget
                            && let Some(stop_reason) = self.begin_or_defer_cap_reset_with_valid(
                                idx,
                                LegResetReason::Referee { diagnosis: reason },
                                None,
                                reset_valid_at_defer.get(&agent).copied(),
                            )?
                        {
                            return Ok(Some(stop_reason));
                        }
                    }
                }
            }
            CustomRefereeOutcome::TimedOut => {
                self.emit_referee_check(RefereeCheckLog {
                    agent: None,
                    leg: None,
                    tool_calls: Some(inflight.swarm_tools_at_trigger),
                    trigger: "swarm",
                    status: "timeout",
                    cancelled: false,
                    stale_discarded: false,
                    actions_count: None,
                    error: None,
                    stop_reason: None,
                    warned_agents: None,
                    usage: &usage,
                })?;
                if self.budget_cap_reached()? {
                    return Ok(Some(Reason::Budget));
                }
                if Instant::now() >= self.deadline {
                    return Ok(Some(Reason::Time));
                }
            }
            CustomRefereeOutcome::Failed(error) => {
                self.emit_referee_check(RefereeCheckLog {
                    agent: None,
                    leg: None,
                    tool_calls: Some(inflight.swarm_tools_at_trigger),
                    trigger: "swarm",
                    status: "error",
                    cancelled: false,
                    stale_discarded: false,
                    actions_count: None,
                    error: Some(error),
                    stop_reason: None,
                    warned_agents: None,
                    usage: &usage,
                })?;
                if self.budget_cap_reached()? {
                    return Ok(Some(Reason::Budget));
                }
                if Instant::now() >= self.deadline {
                    return Ok(Some(Reason::Time));
                }
            }
        }
        Ok(None)
    }

    pub(super) fn referee_poll(&mut self) -> Result<Option<Reason>, String> {
        let effective_referee = self.setup.effective_referee.clone();
        for index in 0..self.agents.len() {
            if let Some(reason) = self.poll_slot_referee(index)? {
                return Ok(Some(reason));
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
                    let Life::WaitingCapReset {
                        reason,
                        notice,
                        valid_at_defer,
                    } = std::mem::replace(&mut self.agents[index].life, Life::Ended)
                    else {
                        unreachable!("matched WaitingCapReset");
                    };
                    let settled_valid = self.leg_settled_valid_submissions(number, current_leg);
                    if should_forgive_deferred_referee_reset(&reason, valid_at_defer, settled_valid)
                    {
                        if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                            self.reset_agent_leg_with_notice(
                                index,
                                hard_reason,
                                notice.as_deref(),
                            )?;
                            continue;
                        }
                        self.agents[index].leg.wrap_up = WrapUp::Active;
                        self.agents[index].leg.quiesced_idle = false;
                        self.agents[index].leg.last_referee_check_at = Instant::now();
                        self.agents[index].leg.last_referee_tool_calls =
                            self.agents[index].journal.tool_calls;
                        self.agents[index].life = Life::WaitingContinue {
                            after: Instant::now(),
                        };
                        if self.deadline.saturating_duration_since(Instant::now()) >= CONTINUE_MIN {
                            self.launch_continuation(index, true)?;
                        }
                        continue;
                    }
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
            if let RefereeSpec::Command {
                command,
                scope: RefereeScope::Slot,
                every_seconds,
                check_every_turns,
                sandbox,
                time_limit_seconds,
                ..
            } = &effective_referee
                && self.can_trigger_slot_referee(index, *every_seconds, *check_every_turns)
            {
                self.spawn_slot_referee(index, command, *sandbox, *time_limit_seconds)?;
            }
        }
        if let RefereeSpec::Command {
            command,
            scope: RefereeScope::Swarm,
            every_seconds,
            check_every_turns,
            sandbox,
            time_limit_seconds,
            ..
        } = &effective_referee
        {
            if let Some(reason) = self.poll_swarm_referee()? {
                return Ok(Some(reason));
            }
            if self.can_trigger_swarm_referee(*every_seconds, *check_every_turns) {
                self.spawn_swarm_referee(command, *sandbox, *time_limit_seconds)?;
            }
        }
        Ok(None)
    }
}

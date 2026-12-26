mod baton;
mod control;
mod lifecycle;
mod pipeline;
mod referee_ops;
mod start;
mod steering_ops;

use crate::auth::accounts_root;
use crate::config::{
    BatonMode, Config, DEFAULT_CONTINUE_WAIT_SECONDS, NativeRunner, Objective, Package, Provider,
    RefereeSpec, TEST_AGENT_PROGRAM_VARIABLE, TEST_CONTINUE_WAIT_SECONDS_VARIABLE,
};
use crate::events::{
    EXIT_JUDGE_BUDGET, EXIT_JUDGE_USAGE_LIMIT, EXIT_STALLED, EXIT_USAGE_LIMIT, Journal, RunEvent,
};
use crate::fs_safe::{clear_agent_tmp_root, remove_dir_all_safe};
use crate::judge::{JudgeRuntime, POLL_PAUSE};
use crate::proxy::Proxy;
use crate::results::Judged;
use crate::sandbox::{Bwrap, ResourceLimit};
pub use crate::session_dir::{AGENT_JOURNAL_FILE_NAME, WORK_DIRECTORY_NAME};
use crate::session_dir::{
    BATON_STAGING_NAME, LegTaskHints, read_output_last_line, resolve_auth_file_identity,
};
use crate::spend::{AgentJournal, AgentSpendState, TokenCounts, add_finite_dollars};
use crate::spool;
use control::ControlSocket;
pub(crate) use control::canonicalize_run_cli;
pub use control::{extend, modify, parse_drain_args, replace, stop};
use pipeline::{DispatchBudget, InFlightJudging, QueuedSubmission};
use referee_ops::{DrainingReferee, InFlightCustomReferee, InFlightReferee};
pub use start::run;
use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::Write;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const INBOX_PART_KIND: &str = "continues";
const INBOX_MODIFY_KIND: &str = "modified";
const INBOX_WRAP_UP_CONTEXT_KIND: &str = "wrap-up-context";
const INBOX_WRAP_UP_BUDGET_KIND: &str = "wrap-up-budget";
const INBOX_REFEREE_WARN_KIND: &str = "referee-warn";
const INBOX_CONTINUE_IMMEDIATE: &str = "Continue.\n";
const INBOX_CONTINUES: &str = "The run continues.\n";
const INBOX_CONTINUES_BACKOFF: &str = "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n";
const INBOX_CONTINUES_TASK_CHANGED: &str = "The run continues. Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n";
const INBOX_MODIFIED_TASK_CHANGED: &str = "Your task instructions in $SMENOS_SESSION/task.md changed; read $SMENOS_SESSION/task.md before your next step.\n";
const INBOX_WRAP_UP_CONTEXT: &str = "Wrap-up warning: this leg has reached 85% of its context window. Finish your current check and call `submit` only if you have a candidate that passes the package's validity checks (do not submit candidates known to fail validation) before the leg resets to a clean workspace.\n";
const INBOX_WRAP_UP_BUDGET: &str = "Wrap-up warning: this leg has reached 85% of its leg budget. Finish your current check and call `submit` only if you have a candidate that passes the package's validity checks (do not submit candidates known to fail validation) before the leg resets to a clean workspace.\n";
const STARTING_RECORD_NUMBER: u64 = 0;
const SECONDS_PER_MINUTE: u64 = 60;
const JUDGE_BATON_DIRECTORY_NAME: &str = "judge-baton";
const DEFAULT_AGENT_PROMPT: &str = include_str!("../../agent/prompt.md");

fn continue_wait_seconds() -> u64 {
    std::env::var(TEST_CONTINUE_WAIT_SECONDS_VARIABLE)
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_CONTINUE_WAIT_SECONDS)
}

fn resolve_agent_launch() -> Result<AgentLaunch, String> {
    assert!(
        !DEFAULT_AGENT_PROMPT.trim().is_empty(),
        "built-in agent prompt must not be empty"
    );
    match std::env::var_os(TEST_AGENT_PROGRAM_VARIABLE).filter(|value| !value.is_empty()) {
        Some(raw) => {
            let path = PathBuf::from(raw);
            let canonical = path.canonicalize().map_err(|error| {
                format!(
                    "cannot use {TEST_AGENT_PROGRAM_VARIABLE} {}: {error}",
                    path.display()
                )
            })?;
            Ok(AgentLaunch::Custom(canonical))
        }
        None => Ok(AgentLaunch::BuiltIn),
    }
}

fn custom_agent_inside_package_error(program: &Path, package_inside: &str) -> String {
    format!(
        "{TEST_AGENT_PROGRAM_VARIABLE} {} is inside {package_inside}, which bwrap mounts for the problem package; move {TEST_AGENT_PROGRAM_VARIABLE} outside {package_inside}, or set sandbox to \"none\"",
        program.display()
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Part {
    First,
    Next,
    Drain {
        max_submissions: Option<NonZeroUsize>,
    },
}

#[derive(PartialEq, Eq)]
enum Standing {
    SingleDirection(Option<u64>),
    ParetoFrontier(Vec<u64>),
    Catalog(Vec<u64>),
}

enum Reason {
    Time,
    Budget,
    JudgeBudget,
    Stalled,
    UsageLimit {
        agent: u32,
        output_last_line: Option<String>,
    },
    JudgeUsageLimit {
        submission: u64,
        output_last_line: Option<String>,
    },
    Interrupted,
    AgentsEnded,
    AgentsFinished,
    Drained,
    DrainLimit,
}

impl Reason {
    fn name(&self) -> &'static str {
        match self {
            Reason::Time => "time",
            Reason::Budget => "budget",
            Reason::JudgeBudget => EXIT_JUDGE_BUDGET,
            Reason::Stalled => EXIT_STALLED,
            Reason::UsageLimit { .. } => EXIT_USAGE_LIMIT,
            Reason::JudgeUsageLimit { .. } => EXIT_JUDGE_USAGE_LIMIT,
            Reason::Interrupted => "interrupted",
            Reason::AgentsEnded => "agents_ended",
            Reason::AgentsFinished => "agents_finished",
            Reason::Drained => "drained",
            Reason::DrainLimit => "drain_limit",
        }
    }
}

#[derive(Clone)]
enum LegResetReason {
    LegBudget,
    ContextWindow,
    Referee {
        plateau_score: Option<u8>,
        diagnosis: String,
    },
}

impl LegResetReason {
    fn as_str(&self) -> &'static str {
        match self {
            LegResetReason::LegBudget => "leg_budget",
            LegResetReason::ContextWindow => "context_window",
            LegResetReason::Referee { .. } => "referee",
        }
    }
}

enum Life {
    Running(Running),
    WaitingCapReset {
        reason: LegResetReason,
        notice: Option<String>,
    },
    WaitingContinue {
        after: Instant,
    },
    WaitingRestart {
        after: Instant,
    },
    Ended,
    Finished,
    UsageLimited,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CredentialIdentity {
    provider: Provider,
    auth_file: PathBuf,
}

fn agent_credential(config: &Config, agent: u32) -> CredentialIdentity {
    let native = config.runner_for_agent(agent);
    CredentialIdentity {
        provider: native.provider,
        auth_file: resolve_auth_file_identity(native.auth_file),
    }
}

fn shares_credential(
    left: Option<&CredentialIdentity>,
    right: Option<&CredentialIdentity>,
) -> bool {
    matches!((left, right), (Some(left), Some(right)) if left == right)
}

struct Running {
    child: Child,
    unit: Option<String>,
    output: File,
    output_start: u64,
    started_at: Instant,
    start_tool_calls: u64,
}

impl Running {
    fn output_last_line(&mut self) -> std::io::Result<Option<String>> {
        read_output_last_line(&mut self.output, self.output_start)
    }
}

struct LegState {
    current: u64,
    starts: u64,
    submissions: u64,
    trace_start_offset: u64,
    start_at: u64,
    last_observed_tool_calls: u64,
    last_referee_tool_calls: u64,
    warned_context_wrap_up: bool,
    warned_budget_wrap_up: bool,
    quiesced_idle: bool,
    in_flight_referee: Option<InFlightReferee>,
    task_hints: LegTaskHints,
}

impl LegState {
    fn fresh(current: u64, trace_start_offset: u64, start_at: u64) -> Self {
        Self {
            current,
            starts: 0,
            submissions: 0,
            trace_start_offset,
            start_at,
            last_observed_tool_calls: 0,
            last_referee_tool_calls: 0,
            warned_context_wrap_up: false,
            warned_budget_wrap_up: false,
            quiesced_idle: false,
            in_flight_referee: None,
            task_hints: LegTaskHints::default(),
        }
    }
}

struct Agent {
    number: u32,
    leg: LegState,
    prior_legs_tool_calls: u64,
    referee_disabled: bool,
    credential: Option<CredentialIdentity>,
    session: PathBuf,
    has_session: bool,
    starts: u64,
    restart_times: VecDeque<Instant>,
    continue_streak: u32,
    unhealthy_streak: u32,
    had_success_exit: bool,
    had_prior_activity: bool,
    last_exit_failed: bool,
    last_failure_detail: Option<String>,
    last_journal_error: Option<String>,
    journal_rejections_this_start: usize,
    life: Life,
    journal: AgentJournal,
    spend_state: AgentSpendState,
}

impl Agent {
    fn is_active(&self) -> bool {
        matches!(
            self.life,
            Life::Running(_)
                | Life::WaitingCapReset { .. }
                | Life::WaitingContinue { .. }
                | Life::WaitingRestart { .. }
        )
    }
}

enum AgentLaunch {
    BuiltIn,
    Custom(PathBuf),
}

struct Setup {
    run: PathBuf,
    overlay_root: PathBuf,
    use_workspace_overlay: bool,
    config: Config,
    package: Package,
    effective_referee: RefereeSpec,
    brief_texts: BTreeMap<PathBuf, String>,
    brief_overrides: BTreeMap<u32, Option<String>>,
    accounts_dir: Option<PathBuf>,
    bwrap: Option<Bwrap>,
    proxy: Option<Proxy>,
    memory: Option<ResourceLimit>,
    judge_memory: Option<ResourceLimit>,
    referee_memory: Option<ResourceLimit>,
    executable: PathBuf,
    launch: Option<AgentLaunch>,
}

impl Setup {
    fn default_accounts_dir() -> Option<PathBuf> {
        accounts_root().ok()
    }

    fn launch_program(&self) -> Option<&Path> {
        match &self.launch {
            Some(AgentLaunch::BuiltIn) => Some(&self.executable),
            Some(AgentLaunch::Custom(program)) => Some(program),
            None => None,
        }
    }

    fn effective_brief(&self, agent: u32) -> Option<&str> {
        if let Some(override_text) = self.brief_overrides.get(&agent) {
            return override_text.as_deref();
        }
        self.config
            .slot(agent)
            .brief
            .as_ref()
            .and_then(|path| self.brief_texts.get(path))
            .map(String::as_str)
    }

    fn runner(&self, agent: u32) -> NativeRunner<'_> {
        self.config.runner_for_agent(agent)
    }

    fn slot_role_baton_leg(&self, agent: u32) -> Result<(&str, BatonMode, Option<f64>), String> {
        self.config
            .resolved_slot_role_and_baton(&self.package, agent)
    }

    fn baton_directory(&self) -> PathBuf {
        self.run
            .join(self.package.manifest.objective.baton_directory_name())
    }

    fn judge_runtime(&self) -> JudgeRuntime<'_> {
        JudgeRuntime {
            bwrap: self.bwrap.as_ref(),
            proxy: self.proxy.as_ref(),
            judge_model: self.config.judge_model.as_ref(),
            judge_prices: self.config.judge_model.as_ref().map(|spec| &spec.prices),
            judge_memory: self.judge_memory.as_ref(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Running,
    DrainingJudges,
    Ending,
}

struct Supervisor {
    setup: Setup,
    is_first_part: bool,
    is_drain: bool,
    journal: Journal,
    agents: Vec<Agent>,
    draining_referees: Vec<DrainingReferee>,
    quiesced_credentials: Vec<(CredentialIdentity, u32)>,
    results: Vec<Judged>,
    next_settled_seq: u64,
    standing: Standing,
    submissions: u64,
    pending: BTreeMap<u64, QueuedSubmission>,
    judging: Vec<InFlightJudging>,
    usage_limited: Vec<(u64, u32, u64, u64)>,
    in_flight_custom_referee: Option<InFlightCustomReferee>,
    last_custom_referee_swarm_tools: u64,
    last_custom_referee_settled_results: usize,
    referee_spent: f64,
    spend_at_last_move: f64,
    last_move_active_secs: Option<u64>,
    prior_active_seconds: u64,
    budget_dollars: f64,
    judge_budget_dollars: Option<f64>,
    part_start_at: u64,
    deadline: Instant,
    ends_at: Duration,
    phase: Phase,
    interrupted: Arc<AtomicBool>,
    control: Option<ControlSocket>,
    _lock: File,
}

impl Supervisor {
    fn initial_standing(objective: &Objective) -> Standing {
        match objective {
            Objective::SingleDirection { .. } => Standing::SingleDirection(None),
            Objective::ParetoFrontier { .. } => Standing::ParetoFrontier(Vec::new()),
            Objective::Catalog { .. } => Standing::Catalog(Vec::new()),
        }
    }

    pub(super) fn take_settled_seq(&mut self, number: u64) -> Result<u64, String> {
        if number == STARTING_RECORD_NUMBER {
            return Ok(0);
        }
        let current = self.next_settled_seq;
        let Some(next) = self.next_settled_seq.checked_add(1) else {
            return Err("settled sequence counter reached maximum value".to_owned());
        };
        self.next_settled_seq = next;
        Ok(current)
    }

    fn spawn_interrupt_watcher() -> Arc<AtomicBool> {
        let interrupted = Arc::new(AtomicBool::new(false));
        let closed = Arc::clone(&interrupted);
        std::thread::spawn(move || {
            let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
            closed.store(true, Ordering::Relaxed);
        });
        interrupted
    }

    fn slot_baton_mode(&self, agent: u32) -> BatonMode {
        self.setup
            .slot_role_baton_leg(agent)
            .map_or(BatonMode::Observe, |(_, baton, _)| baton)
    }

    fn slot_leg_dollars(&self, agent: u32) -> Option<f64> {
        self.setup
            .slot_role_baton_leg(agent)
            .ok()
            .and_then(|(_, _, leg)| leg)
    }

    fn total_swarm_tool_calls(&self) -> u64 {
        self.agents
            .iter()
            .map(|agent| {
                agent
                    .prior_legs_tool_calls
                    .saturating_add(agent.journal.tool_calls)
            })
            .sum()
    }

    fn is_quiesced_stalled(&self) -> bool {
        if !self.pending.is_empty() || !self.judging.is_empty() {
            return false;
        }
        let mut any_active = false;
        for agent in &self.agents {
            if agent.is_active() {
                any_active = true;
                if !agent.leg.quiesced_idle {
                    return false;
                }
            }
        }
        any_active
    }

    fn is_judge_budget_exceeded(&self) -> Result<bool, String> {
        let Some(proxy) = &self.setup.proxy else {
            return Ok(false);
        };
        let (Some(_jmodel), Some(jbudget)) =
            (&self.setup.config.judge_model, self.judge_budget_dollars)
        else {
            return Ok(false);
        };
        if proxy.judge_budget_exceeded() {
            return Ok(true);
        }
        let spent = proxy.judge_spent_dollars()?;
        Ok(reached_budget_cap(spent, jbudget))
    }

    fn spend(&mut self) -> Result<f64, String> {
        let mut dollars = self.referee_spent;
        for index in 0..self.agents.len() {
            self.agent_journal_read(index)?;
            let agent = &self.agents[index];
            let prices = self.setup.config.prices_for_agent(agent.number);
            let agent_dollars =
                agent
                    .spend_state
                    .total_dollars(agent.journal.tokens(), prices, agent.number)?;
            dollars = add_finite_dollars(dollars, agent_dollars, "total run spend")?;
        }
        Ok(dollars)
    }

    fn supervise(&mut self) -> Result<Reason, String> {
        loop {
            if self.interrupted.load(Ordering::Relaxed) {
                return Ok(Reason::Interrupted);
            }
            self.control_poll()?;
            if self.interrupted.load(Ordering::Relaxed) {
                return Ok(Reason::Interrupted);
            }
            if let Some(reason) = self.agents_poll()? {
                return Ok(reason);
            }
            if self.spend()? >= self.budget_dollars {
                return Ok(Reason::Budget);
            }
            if Instant::now() >= self.deadline {
                return Ok(Reason::Time);
            }
            self.spool_accept()?;
            if let Some(reason) = self.judge_step(DispatchBudget::Unlimited)? {
                return Ok(reason);
            }
            if self.is_quiesced_stalled() {
                return Ok(Reason::Stalled);
            }
            if let Some(stall_cap) = self.setup.config.stall_dollars
                && self.pending.is_empty()
                && self.judging.is_empty()
            {
                let latest_spend = self.spend()?;
                let since_move = (latest_spend - self.spend_at_last_move).max(0.0);
                if reached_budget_cap(since_move, stall_cap) {
                    return Ok(Reason::Stalled);
                }
            }
            if let Some(reason) = self.referee_poll()? {
                return Ok(reason);
            }
            std::thread::sleep(POLL_PAUSE);
        }
    }

    fn finish(&mut self, mut reason: Reason) -> Result<(), String> {
        self.interrupted.store(false, Ordering::Relaxed);
        let skip_judge_drain =
            matches!(reason, Reason::JudgeUsageLimit { .. } | Reason::JudgeBudget);
        self.phase = if skip_judge_drain {
            Phase::Ending
        } else {
            Phase::DrainingJudges
        };
        self.agents_end()?;
        self.spool_accept()?;
        let mut skip_referee_grace = false;
        if skip_judge_drain {
            self.control_poll()?;
            self.judging_end()?;
        } else {
            let mut drain_interrupted = false;
            loop {
                self.control_poll()?;
                self.poll_draining_referees()?;
                if !drain_interrupted && self.interrupted.load(Ordering::Relaxed) {
                    drain_interrupted = true;
                    skip_referee_grace = true;
                    self.phase = Phase::Ending;
                    reason = Reason::Interrupted;
                }
                let dispatch = if drain_interrupted {
                    DispatchBudget::Paused
                } else {
                    DispatchBudget::Unlimited
                };
                if let Some(limit_reason) = self.judge_step(dispatch)? {
                    self.judging_end()?;
                    reason = limit_reason;
                    break;
                }
                let can_dispatch = !drain_interrupted && !self.pending.is_empty();
                if self.judging.is_empty() && !can_dispatch {
                    break;
                }
                std::thread::sleep(POLL_PAUSE);
            }
            if !drain_interrupted
                && !matches!(reason, Reason::JudgeUsageLimit { .. } | Reason::JudgeBudget)
            {
                assert!(
                    self.pending.is_empty() && self.judging.is_empty(),
                    "all submissions settled before normal finish"
                );
            }
        }
        self.complete(reason, skip_referee_grace)
    }

    fn drain(&mut self, max_submissions: Option<NonZeroUsize>) -> Result<(), String> {
        assert_eq!(
            self.phase,
            Phase::DrainingJudges,
            "drain starts in DrainingJudges phase"
        );
        let mut remaining = max_submissions.map(NonZeroUsize::get);
        let mut was_interrupted = false;
        let reason = loop {
            self.control_poll()?;
            if !was_interrupted && self.interrupted.load(Ordering::Relaxed) {
                was_interrupted = true;
                self.phase = Phase::Ending;
            }
            let dispatch = if was_interrupted {
                DispatchBudget::Paused
            } else {
                match &mut remaining {
                    Some(left) => DispatchBudget::Capped(left),
                    None => DispatchBudget::Unlimited,
                }
            };
            if let Some(limit_reason) = self.judge_step(dispatch)? {
                self.judging_end()?;
                break limit_reason;
            }
            let has_retry_pending = self.pending.values().any(|item| item.attempts > 0);
            let can_dispatch = !was_interrupted
                && !self.pending.is_empty()
                && (remaining != Some(0) || has_retry_pending);
            if self.judging.is_empty() && !can_dispatch {
                if was_interrupted {
                    break Reason::Interrupted;
                }
                if self.pending.is_empty() {
                    break Reason::Drained;
                }
                assert!(
                    remaining == Some(0),
                    "unjudged submissions remain only when max_submissions was reached"
                );
                break Reason::DrainLimit;
            }
            std::thread::sleep(POLL_PAUSE);
        };
        self.complete(reason, was_interrupted)
    }

    fn complete(&mut self, mut reason: Reason, skip_referee_grace: bool) -> Result<(), String> {
        if self.drain_referees_bounded_on_shutdown(skip_referee_grace)? {
            reason = Reason::Interrupted;
        }
        self.phase = Phase::Ending;
        spool::clear_work_directory(&self.setup.run)?;
        clear_agent_tmp_root(&self.setup.run)?;
        remove_dir_all_safe(&self.setup.overlay_root)?;
        remove_dir_all_safe(&self.setup.run.join(BATON_STAGING_NAME))?;
        remove_dir_all_safe(&self.setup.run.join(JUDGE_BATON_DIRECTORY_NAME))?;
        let spend = self.spend()?;
        let (end_agent, end_submission, end_output) = match &reason {
            Reason::UsageLimit {
                agent,
                output_last_line,
            } => (Some(*agent), None, Some(output_last_line.clone())),
            Reason::JudgeUsageLimit {
                submission,
                output_last_line,
            } => (None, Some(*submission), Some(output_last_line.clone())),
            Reason::Time
            | Reason::Budget
            | Reason::JudgeBudget
            | Reason::Stalled
            | Reason::Interrupted
            | Reason::AgentsEnded
            | Reason::AgentsFinished
            | Reason::Drained
            | Reason::DrainLimit => (None, None, None),
        };
        let event = RunEvent::End {
            reason: reason.name().to_owned(),
            spend_dollars: Some(spend),
            agent: end_agent,
            submission: end_submission,
            output_last_line: end_output,
        };
        self.setup.proxy = None;
        self.control_drain_ending()?;
        self.control = None;
        self.journal.event(&event)?;
        let _ = self._lock.unlock();
        let _ = writeln!(
            std::io::stdout(),
            "smenos: the run ended: {}",
            reason.name()
        );
        if self.is_first_part
            && matches!(reason, Reason::AgentsEnded)
            && !self.agents.is_empty()
            && self.agents.iter().all(|agent| {
                agent.last_exit_failed
                    && !agent.had_success_exit
                    && !agent.had_prior_activity
                    && agent.journal.tool_calls == 0
                    && agent.leg.submissions == 0
                    && agent.journal.tokens() == TokenCounts::default()
            })
        {
            let mut details = Vec::new();
            for agent in &self.agents {
                if let Some(detail) = agent.last_failure_detail.as_deref() {
                    details.push(format!("agent {}: {detail}", agent.number));
                }
            }
            if details.is_empty() {
                return Err("all agents failed with 0 tool calls".to_owned());
            }
            return Err(format!(
                "all agents failed with 0 tool calls ({})",
                details.join("; ")
            ));
        }
        Ok(())
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        let _ = self.agents_end();
        let _ = self.judging_end();
    }
}

fn reached_budget_cap(leg_dollars: f64, leg_budget_dollars: f64) -> bool {
    if !leg_dollars.is_finite()
        || !leg_budget_dollars.is_finite()
        || leg_budget_dollars <= 0.0
        || leg_dollars < 0.0
    {
        return false;
    }
    let tolerance = leg_budget_dollars.max(leg_dollars) * (16.0 * f64::EPSILON);
    leg_dollars + tolerance >= leg_budget_dollars
}

#[cfg(test)]
mod tests {
    use super::{
        CredentialIdentity, pipeline::select_usage_limit, reached_budget_cap,
        resolve_auth_file_identity, shares_credential,
    };
    use crate::config::Provider;
    use std::path::PathBuf;

    #[test]
    fn budget_cap_helper_handles_ieee754_boundaries() {
        let exact_50k = (50_000.0 * 9.2) / 1_000_000.0;
        let below_50k = (49_999.0 * 9.2) / 1_000_000.0;
        let above_50k = (50_001.0 * 9.2) / 1_000_000.0;
        assert!(exact_50k < 0.46, "reproduces IEEE-754 underflow below 0.46");
        assert!(reached_budget_cap(exact_50k, 0.46));
        assert!(!reached_budget_cap(below_50k, 0.46));
        assert!(reached_budget_cap(above_50k, 0.46));

        let two_epoch_exact = (700_000.0 * 1.0) / 1_000_000.0 + (100_000.0 * 1.0) / 1_000_000.0;
        let two_epoch_below = (700_000.0 * 1.0) / 1_000_000.0 + (99_999.0 * 1.0) / 1_000_000.0;
        let two_epoch_above = (700_000.0 * 1.0) / 1_000_000.0 + (100_001.0 * 1.0) / 1_000_000.0;
        assert!(
            two_epoch_exact < 0.80,
            "reproduces IEEE-754 underflow below 0.80"
        );
        assert!(reached_budget_cap(two_epoch_exact, 0.80));
        assert!(!reached_budget_cap(two_epoch_below, 0.80));
        assert!(reached_budget_cap(two_epoch_above, 0.80));
    }

    #[test]
    fn select_usage_limit_keeps_lowest_submission_number() {
        let mut limit = None;
        select_usage_limit(&mut limit, 5, Some("fifth".to_owned()));
        select_usage_limit(&mut limit, 2, Some("second".to_owned()));
        select_usage_limit(&mut limit, 4, Some("fourth".to_owned()));
        assert_eq!(limit, Some((2, Some("second".to_owned()))));
    }

    #[test]
    fn shares_credential_never_groups_none_and_matches_exact_identity() {
        let openai_a = CredentialIdentity {
            provider: Provider::OpenAiResponses,
            auth_file: PathBuf::from("/creds/a.json"),
        };
        let openai_a_same = CredentialIdentity {
            provider: Provider::OpenAiResponses,
            auth_file: PathBuf::from("/creds/a.json"),
        };
        let openai_b = CredentialIdentity {
            provider: Provider::OpenAiResponses,
            auth_file: PathBuf::from("/creds/b.json"),
        };
        let anthropic_a = CredentialIdentity {
            provider: Provider::Anthropic,
            auth_file: PathBuf::from("/creds/a.json"),
        };
        assert!(!shares_credential(None, None));
        assert!(!shares_credential(Some(&openai_a), None));
        assert!(!shares_credential(None, Some(&openai_a)));
        assert!(shares_credential(Some(&openai_a), Some(&openai_a_same)));
        assert!(!shares_credential(Some(&openai_a), Some(&openai_b)));
        assert!(!shares_credential(Some(&openai_a), Some(&anthropic_a)));
    }

    #[test]
    fn resolve_auth_file_identity_falls_back_when_missing() {
        let missing = PathBuf::from("/nonexistent-smenos-test-path/auth.json");
        assert_eq!(resolve_auth_file_identity(&missing), missing);
    }
}

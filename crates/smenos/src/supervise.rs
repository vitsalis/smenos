mod baton;
mod control;
mod leg_ops;
mod lifecycle;
mod pipeline;
mod prior;
mod referee_ops;
mod start;
mod steering_ops;
mod task_prompt;

use crate::config::{
    BatonMode, Config, DEFAULT_CONTINUE_WAIT_SECONDS, LEG_BATON_DIRECTORY_NAME, Objective, Package,
    Provider, REFEREE_DIRECTORY_NAME, RefereeSpec, TEST_AGENT_PROGRAM_VARIABLE,
    TEST_CONTINUE_WAIT_SECONDS_VARIABLE,
};
use crate::events::{
    EXIT_JUDGE_BUDGET, EXIT_JUDGE_USAGE_LIMIT, EXIT_STALLED, EXIT_USAGE_LIMIT, Journal, RunEvent,
};
use crate::fs_safe::{clear_agent_tmp_root, remove_dir_all_safe};
use crate::judge::{JudgeRuntime, POLL_PAUSE};
use crate::proxy::Proxy;
use crate::results::Judged;
use crate::sandbox::{Bwrap, ResourceLimit, Seatbelt};
use crate::session_dir::{
    BATON_STAGING_NAME, LegSummaryCarryover, read_output_last_line, resolve_auth_file_identity,
};
use crate::spend::{
    AgentJournal, AgentSpendState, TokenCounts, add_finite_dollars, budget_cap_reached,
    referee_ledger_spend_dollars,
};
use crate::spool;
use control::ControlSocket;
pub(crate) use control::canonicalize_run_cli;
pub use control::{extend, modify, parse_drain_args, replace, stop};
use pipeline::{DispatchBudget, InFlightJudging, QueuedSubmission};
use referee_ops::{InFlightSlotReferee, InFlightSwarmReferee};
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
const INBOX_WRAP_UP_EXIT_KIND: &str = "wrap-up";
const INBOX_WRAP_UP_CONTEXT_KIND: &str = "wrap-up-context";
const INBOX_WRAP_UP_BUDGET_KIND: &str = "wrap-up-budget";
const INBOX_REFEREE_WARN_KIND: &str = "referee-warn";
const INBOX_REFUSAL_RECOVERY_KIND: &str = "refusal-recovery";
const INBOX_PERSIST_CONTINUE_KIND: &str = "persist-continue";
const INBOX_LEG_SUMMARY_LIMIT_KIND: &str = "leg-summary-limit";
const INBOX_CONTINUE_IMMEDIATE: &str = "Continue.\n";
const INBOX_CONTINUES: &str = "The run continues.\n";
const INBOX_CONTINUES_BACKOFF: &str = "The run continues. Do not end your turn just to wait, poll, or reset context (ending a turn does not reset $SMENOS_SESSION/transcript.json); pick concrete work consistent with your role and work in work/.\n";
const INBOX_CONTINUES_TASK_CHANGED_HEADER: &str = "The run continues. Your task instructions changed. Follow these updated task instructions (superseding any earlier task instructions or brief) before your next step:\n\n";
const INBOX_MODIFIED_TASK_CHANGED_HEADER: &str = "Your task instructions changed. Follow these updated task instructions (superseding any earlier task instructions or brief) before your next step:\n\n";
const INBOX_MODIFIED_BRIEF_CLEARED_HEADER: &str = "Your task instructions changed: your previous slot brief has been cleared. Follow these updated task instructions (superseding any earlier task instructions or brief) before your next step:\n\n";
const INBOX_OPERATOR_MESSAGE_DELIMITER: &str = "\n---\n\n## Operator Message\n\n";
const INBOX_REFUSAL_RECOVERY: &str = "Your session transcript was reset to a clean slate while preserving all files in work/. Inspect work/ and continue directly with concrete technical definitions, verification, and code.\n";
const INBOX_PERSIST_CONTINUE: &str = "This leg is below its minimum progress floor, and your files in work/ remain intact. Do not end your turn to rotate legs early: record any counterexample, failed reduction, or obstruction in LEG_SUMMARY.md, then either repair the missing step or test an orthogonal construction in work/.\n";
const INBOX_WRAP_UP_EXIT: &str = "If your current line of work is complete, call `submit` ONLY if you already have a candidate that passes all package validity checks; otherwise reply without tool calls on this turn to cleanly rotate to a fresh leg.\n";
const INBOX_WRAP_UP_CONTINUE: &str =
    "Continue, or reply without a tool call to end this leg cleanly and rotate to a fresh leg.\n";
const INBOX_WRAP_UP_CONTEXT: &str = "Wrap-up warning: this leg has reached 85% of its context window. Finish your current check: call `submit` ONLY if you already have a candidate that passes all package validity checks (do not submit candidates known to fail preflight); otherwise stop cleanly without starting new work before the leg resets to a clean workspace.\n";
const INBOX_WRAP_UP_BUDGET: &str = "Wrap-up warning: this leg has reached 85% of its leg budget. Finish your current check: call `submit` ONLY if you already have a candidate that passes all package validity checks (do not submit candidates known to fail preflight); otherwise stop cleanly without starting new work before the leg resets to a clean workspace.\n";
const STARTING_RECORD_NUMBER: u64 = 0;
const SECONDS_PER_MINUTE: u64 = 60;
const JUDGE_BATON_DIRECTORY_NAME: &str = "judge-baton";
const EMPTY_PUBLIC_DIRECTORY_NAME: &str = "empty-public";
const DEFAULT_AGENT_PROMPT: &str = include_str!("../../agent/prompt.md");

pub(super) fn format_task_changed_notice(
    header: &str,
    task_text: &str,
    operator_message: Option<&str>,
) -> Result<String, String> {
    let trimmed_task = task_text.trim_end_matches('\n');
    let mut notice = String::with_capacity(
        header.len()
            + trimmed_task.len()
            + 1
            + operator_message.map_or(0, |msg| INBOX_OPERATOR_MESSAGE_DELIMITER.len() + msg.len()),
    );
    notice.push_str(header);
    notice.push_str(trimmed_task);
    notice.push('\n');
    if let Some(message) = operator_message {
        notice.push_str(INBOX_OPERATOR_MESSAGE_DELIMITER);
        notice.push_str(message);
    }
    if notice.len() as u64 > agent::SESSION_FILE_BYTES_MAX {
        return Err(format!(
            "updated task notice exceeds the {}-byte agent session file limit ({} bytes); shorten brief.md, role brief, --brief, or --message",
            agent::SESSION_FILE_BYTES_MAX,
            notice.len()
        ));
    }
    Ok(notice)
}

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
    Stalled(Option<String>),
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
            Reason::Stalled(_) => EXIT_STALLED,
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

#[derive(Clone, PartialEq, Eq)]
enum LegResetReason {
    LegBudget,
    ContextWindow,
    Completed,
    Refusal { diagnosis: String },
    Referee { diagnosis: String },
}

impl LegResetReason {
    fn as_str(&self) -> &'static str {
        match self {
            LegResetReason::LegBudget => "leg_budget",
            LegResetReason::ContextWindow => "context_window",
            LegResetReason::Completed => "completed",
            LegResetReason::Refusal { .. } => "refusal",
            LegResetReason::Referee { .. } => "referee",
        }
    }
}

enum Life {
    Running(Running),
    WaitingCapReset {
        reason: LegResetReason,
        notice: Option<String>,
        valid_at_defer: Option<u64>,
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
    let slot = config.slot(agent);
    CredentialIdentity {
        provider: slot.provider,
        auth_file: resolve_auth_file_identity(&slot.auth_file),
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
    wrap_up_delivered: bool,
    started_in_wrap_up: bool,
}

impl Running {
    fn output_last_line(&mut self) -> std::io::Result<Option<String>> {
        read_output_last_line(&mut self.output, self.output_start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WrapUp {
    Active,
    PersistPending { zero_tool_exits: u32 },
    PersistPrompted { zero_tool_exits: u32 },
    ExitPending { low_tool_exits: u32 },
    ExitPrompted { low_tool_exits: u32 },
    CapWarned { low_tool_exits: u32 },
}

impl WrapUp {
    fn is_in_wrap_up(self) -> bool {
        matches!(self, WrapUp::ExitPrompted { .. } | WrapUp::CapWarned { .. })
    }
}

struct LegState {
    current: u64,
    starts: u64,
    submissions: u64,
    trace_start_offset: u64,
    start_at: u64,
    last_referee_tool_calls: u64,
    last_referee_check_at: Instant,
    referee_warn_count: u64,
    refusal_recoveries: u32,
    warned_context: bool,
    warned_budget: bool,
    wrap_up: WrapUp,
    quiesced_idle: bool,
    in_flight_referee: Option<InFlightSlotReferee>,
    seeded_line: Option<String>,
    pending_initial_notice: Option<String>,
    carried_leg_summary: Option<LegSummaryCarryover>,
    allow_archive_carryover: bool,
}

impl LegState {
    fn fresh(current: u64, trace_start_offset: u64, start_at: u64) -> Self {
        Self {
            current,
            starts: 0,
            submissions: 0,
            trace_start_offset,
            start_at,
            last_referee_tool_calls: 0,
            last_referee_check_at: Instant::now(),
            referee_warn_count: 0,
            refusal_recoveries: 0,
            warned_context: false,
            warned_budget: false,
            wrap_up: WrapUp::Active,
            quiesced_idle: false,
            in_flight_referee: None,
            seeded_line: None,
            pending_initial_notice: None,
            carried_leg_summary: None,
            allow_archive_carryover: true,
        }
    }
}

struct Agent {
    number: u32,
    leg: LegState,
    prior_legs_tool_calls: u64,
    zero_sub_completed_streak: u32,
    steering_generation: u64,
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
    seatbelt: Option<Seatbelt>,
    proxy: Option<Proxy>,
    memory: Option<ResourceLimit>,
    judge_memory: Option<ResourceLimit>,
    referee_memory: Option<ResourceLimit>,
    executable: PathBuf,
    launch: Option<AgentLaunch>,
}

impl Setup {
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

    fn slot_role_baton_leg(&self, agent: u32) -> Result<(&str, BatonMode, Option<f64>), String> {
        self.config
            .resolved_slot_role_and_baton(&self.package, agent)
    }

    fn baton_directory(&self) -> PathBuf {
        self.run
            .join(self.package.manifest.objective.baton_directory_name())
    }

    fn leg_baton_directory(&self, agent: u32) -> PathBuf {
        self.run
            .join(LEG_BATON_DIRECTORY_NAME)
            .join(agent.to_string())
    }

    fn judge_runtime(&self) -> JudgeRuntime<'_> {
        JudgeRuntime {
            bwrap: self.bwrap.as_ref(),
            seatbelt: self.seatbelt.as_ref(),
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
    quiesced_credentials: Vec<(CredentialIdentity, u32)>,
    results: Vec<Judged>,
    next_settled_seq: u64,
    standing: Standing,
    submissions: u64,
    pending: BTreeMap<u64, QueuedSubmission>,
    judging: Vec<InFlightJudging>,
    in_flight_swarm_referee: Option<InFlightSwarmReferee>,
    last_swarm_referee_at: Instant,
    last_swarm_referee_tool_calls: u64,
    referee_disabled: bool,
    referee_spent: f64,
    unledgered_prior_referee_spent: f64,
    baton_move_generation: u64,
    swarm_steering_generation: u64,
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

pub(crate) fn spawn_interrupt_watcher() -> Arc<AtomicBool> {
    let interrupted = Arc::new(AtomicBool::new(false));
    let closed = Arc::clone(&interrupted);
    std::thread::spawn(move || {
        let _ = std::io::copy(&mut std::io::stdin(), &mut std::io::sink());
        closed.store(true, Ordering::Relaxed);
    });
    interrupted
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

    fn slot_baton_mode(&self, agent: u32) -> BatonMode {
        let Ok((_, baton, _)) = self.setup.slot_role_baton_leg(agent) else {
            unreachable!("validated slot role/baton/leg");
        };
        baton
    }

    fn slot_leg_dollars(&self, agent: u32) -> Option<f64> {
        let Ok((_, _, leg)) = self.setup.slot_role_baton_leg(agent) else {
            unreachable!("validated slot role/baton/leg");
        };
        leg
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
        if self.setup.config.judge_model.is_none() {
            return Ok(false);
        }
        let Some(jbudget) = self.judge_budget_dollars else {
            return Ok(false);
        };
        let spent = proxy.judge_spent_dollars()?;
        Ok(proxy.judge_budget_exceeded() || budget_cap_reached(spent, jbudget))
    }

    fn worker_spend(&mut self) -> Result<f64, String> {
        let mut dollars = 0.0_f64;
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

    fn referee_spend(&self) -> Result<f64, String> {
        if let Some(proxy) = &self.setup.proxy
            && let Some(ledger_dollars) = proxy.referee_spent_dollars()?
        {
            let reconciled = add_finite_dollars(
                self.unledgered_prior_referee_spent,
                ledger_dollars,
                "referee spend",
            )?;
            return Ok(self.referee_spent.max(reconciled));
        }
        Ok(self.referee_spent)
    }

    fn spend(&mut self) -> Result<f64, String> {
        let workers = self.worker_spend()?;
        let referee = self.referee_spend()?;
        add_finite_dollars(workers, referee, "total run spend")
    }

    pub(super) fn budget_cap_reached(&mut self) -> Result<bool, String> {
        let spent = self.spend()?;
        Ok(budget_cap_reached(spent, self.budget_dollars))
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
            if self.budget_cap_reached()? {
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
                return Ok(Reason::Stalled(None));
            }
            if let Some(stall_cap) = self.setup.config.stall_dollars
                && self.pending.is_empty()
                && self.judging.is_empty()
            {
                let latest_spend = self.spend()?;
                let since_move = (latest_spend - self.spend_at_last_move).max(0.0);
                if budget_cap_reached(since_move, stall_cap) {
                    return Ok(Reason::Stalled(None));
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
        if skip_judge_drain {
            self.control_poll()?;
            self.judging_end()?;
        } else {
            let mut drain_interrupted = false;
            loop {
                self.control_poll()?;
                if !drain_interrupted && self.interrupted.load(Ordering::Relaxed) {
                    drain_interrupted = true;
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
        self.complete(reason)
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
        self.complete(reason)
    }

    fn complete(&mut self, reason: Reason) -> Result<(), String> {
        self.shutdown_referees()?;
        self.phase = Phase::Ending;
        spool::clear_work_directory(&self.setup.run)?;
        clear_agent_tmp_root(&self.setup.run)?;
        remove_dir_all_safe(&self.setup.overlay_root)?;
        remove_dir_all_safe(&self.setup.run.join(BATON_STAGING_NAME))?;
        remove_dir_all_safe(&self.setup.run.join(JUDGE_BATON_DIRECTORY_NAME))?;
        remove_dir_all_safe(&self.setup.run.join(REFEREE_DIRECTORY_NAME))?;
        remove_dir_all_safe(&self.setup.run.join(EMPTY_PUBLIC_DIRECTORY_NAME))?;
        self.setup.proxy = None;
        if let Some(spec) = &self.setup.config.referee_model {
            let ledger_dollars = referee_ledger_spend_dollars(&self.setup.run, Some(&spec.prices))?;
            let reconciled = add_finite_dollars(
                self.unledgered_prior_referee_spent,
                ledger_dollars,
                "referee spend",
            )?;
            self.referee_spent = self.referee_spent.max(reconciled);
        }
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
            Reason::Stalled(Some(stop_reason)) => (None, None, Some(Some(stop_reason.clone()))),
            Reason::Time
            | Reason::Budget
            | Reason::JudgeBudget
            | Reason::Stalled(None)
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

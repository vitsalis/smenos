use super::{
    Agent, AgentLaunch, CredentialIdentity, DEFAULT_AGENT_PROMPT, INBOX_CONTINUE_IMMEDIATE,
    INBOX_CONTINUES, INBOX_CONTINUES_BACKOFF, INBOX_WRAP_UP_CONTINUE, INBOX_WRAP_UP_EXIT,
    INBOX_WRAP_UP_EXIT_KIND, LegResetReason, LegState, Life, Phase, Reason, Running, Setup,
    Supervisor, WrapUp, continue_wait_seconds, shares_credential,
};
use crate::config::{
    AGENT_VARIABLE, BATON_VARIABLE, BIN_DIRECTORY_NAME, BatonMode, CATALOG_FILE_NAME, CONTINUE_MIN,
    DEFAULT_CONTINUE_MINUTES_MIN, DEFAULT_RESTARTS_MAX, Direction, FRONTIER_FILE_NAME, Objective,
    PACKAGE_VARIABLE, Prices, RECORD_FILE_NAME, REJECTED_FILE_NAME, RESTART_WINDOW,
    RESULTS_COMMAND, RUN_VARIABLE, SELF_SETTLED_FILE_NAME, SUBMIT_COMMAND, SandboxMode,
    scrub_proxy_env,
};
use crate::events::{
    EXIT_CONTINUE, EXIT_ENDED, EXIT_FINISHED, EXIT_REJECTED, EXIT_RESTART, EXIT_USAGE_LIMIT,
    RunEvent, SESSION_FAULT_REASON, since_epoch,
};
use crate::fs_safe::{
    agent_tmp_directory, open_dir_nofollow, prepare_agent_overlay_workdir,
    prepare_agent_tmp_directory, write_atomic_in_dir_nofollow,
};
use crate::proxy::PROXY_SOCKET_INSIDE;
use crate::sandbox::{
    BATON_INSIDE, Bind, Confinement, PACKAGE_INSIDE, ResourceLimit, SANDBOX_TMP, host_command,
    next_scope_unit_name, package_binds_for_agent,
};
use crate::session_dir::{
    HOME_DIRECTORY_NAME, TASK_FILE_NAME, WORK_DIRECTORY_NAME, begin_disk_leg_retirement,
    finish_disk_leg_retirement, inbox_put_to_session, open_agent_command_io,
    open_output_tail_handle, prepare_session_for_start, restore_session_files, session_directory,
    write_session_files,
};
use crate::spend::{AgentEpoch, AgentJournal, TokenCounts};
use crate::spool;
use agent::kill_process_group as group_kill;
use std::collections::VecDeque;
use std::ffi::OsStr;
use std::num::NonZeroUsize;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const CONTINUE_RAPID_FACTOR: u64 = 4;
const CONTINUE_BACKOFF_MAX_SHIFT: u32 = 5;
const AGENT_REPLIED_STATUS: i32 = 0;
const AGENT_FAILED_STATUS: i32 = 1;
const AGENT_USAGE_LIMIT_STATUS: i32 = 3;
const BYTES_PER_MIB: u64 = 1024 * 1024;
const AGENT_JOURNAL_REJECTED_PER_START_MAX: usize = 8;
pub(super) const LOW_TOOL_EXIT_MAX_CALLS: u64 = 2;
const MIN_REFUSAL_RESET_TURNS: u64 = 5;

static AGENT_UNIT_COUNTER: AtomicU64 = AtomicU64::new(0);

fn next_agent_unit_name() -> String {
    let seq = AGENT_UNIT_COUNTER.fetch_add(1, Ordering::Relaxed);
    next_scope_unit_name("agent", seq)
}

pub(super) fn backoff_wait_seconds(wait_base: u64, streak: u32) -> u64 {
    assert!(wait_base > 0, "backoff requires a positive wait base");
    assert!(streak > 0, "backoff requires a positive streak");
    let shift = (streak - 1).min(CONTINUE_BACKOFF_MAX_SHIFT);
    wait_base.saturating_mul(1_u64 << shift)
}

fn compute_exit_backoff(
    then: &str,
    elapsed: Duration,
    wait_base: u64,
    turn_tool_calls: u64,
    continue_streak: &mut u32,
    unhealthy_streak: &mut u32,
) -> Option<u64> {
    let rapid_or_idle = elapsed
        < Duration::from_secs(wait_base.saturating_mul(CONTINUE_RAPID_FACTOR))
        || turn_tool_calls == 0;
    match then {
        EXIT_CONTINUE => {
            *unhealthy_streak = 0;
            if wait_base > 0 && rapid_or_idle {
                *continue_streak = continue_streak.saturating_add(1);
                Some(backoff_wait_seconds(wait_base, *continue_streak))
            } else {
                *continue_streak = 0;
                None
            }
        }
        EXIT_RESTART => {
            *continue_streak = 0;
            if wait_base > 0 {
                if !rapid_or_idle {
                    *unhealthy_streak = 0;
                }
                *unhealthy_streak = unhealthy_streak.saturating_add(1);
                Some(backoff_wait_seconds(wait_base, *unhealthy_streak))
            } else {
                *unhealthy_streak = 0;
                None
            }
        }
        EXIT_FINISHED | EXIT_ENDED | EXIT_REJECTED | EXIT_USAGE_LIMIT => {
            *continue_streak = 0;
            *unhealthy_streak = 0;
            None
        }
        _ => unreachable!("every exit outcome is handled"),
    }
}

fn prune_restart_window(restart_times: &mut VecDeque<Instant>, now: Instant) {
    while restart_times
        .front()
        .is_some_and(|&oldest| now.saturating_duration_since(oldest) >= RESTART_WINDOW)
    {
        restart_times.pop_front();
    }
}

fn grant_restart_in_window(
    restart_times: &mut VecDeque<Instant>,
    now: Instant,
) -> (&'static str, u64) {
    prune_restart_window(restart_times, now);
    let allowed = u64::from(DEFAULT_RESTARTS_MAX);
    let then = if (restart_times.len() as u64) < allowed {
        restart_times.push_back(now);
        EXIT_RESTART
    } else {
        EXIT_ENDED
    };
    assert!(
        (restart_times.len() as u64) <= allowed,
        "granted restarts within window never exceed restarts_max"
    );
    (then, restart_times.len() as u64)
}

pub(super) fn inbox_deliver(agent: &mut Agent, kind: &str, text: &str) -> Result<(), String> {
    if !agent.has_session {
        return Ok(());
    }
    inbox_put_to_session(&agent.session, kind, text)?;
    agent.continue_streak = 0;
    agent.zero_sub_completed_streak = 0;
    agent.leg.quiesced_idle = false;
    match &mut agent.leg.wrap_up {
        WrapUp::ExitPending { .. } | WrapUp::ExitPrompted { .. } => {
            agent.leg.wrap_up = WrapUp::Active;
        }
        WrapUp::CapWarned { low_tool_exits } => {
            *low_tool_exits = 0;
        }
        WrapUp::Active => {}
    }
    if let Life::Running(running) = &mut agent.life {
        running.started_in_wrap_up = false;
    }
    if let Life::WaitingContinue { after } = &mut agent.life {
        *after = Instant::now();
    }
    Ok(())
}

pub(super) fn stop_running_agent(
    memory: Option<&ResourceLimit>,
    number: u32,
    mut running: Running,
) -> Result<(), String> {
    if let (Some(memory), Some(unit)) = (memory, running.unit.as_deref()) {
        memory.kill_unit(unit);
    }
    let _ = running.child.kill();
    let group_result = group_kill(running.child.id());
    let wait_result = running
        .child
        .wait()
        .map_err(|error| format!("cannot wait for agent {number}: {error}"));
    group_result?;
    wait_result?;
    Ok(())
}

pub(super) struct RetiredLegSnapshot {
    pub(super) agent: u32,
    pub(super) old_leg: u64,
    pub(super) new_leg: u64,
    pub(super) tokens: TokenCounts,
    pub(super) tool_calls: u64,
    pub(super) session_dollars: f64,
    pub(super) active_model: String,
    pub(super) active_prices: Prices,
    pub(super) trace_offset: u64,
}

impl Setup {
    fn package_seen(&self) -> &Path {
        match self.config.sandbox {
            SandboxMode::Bwrap => Path::new(PACKAGE_INSIDE),
            SandboxMode::None => self
                .package
                .public_dir
                .as_deref()
                .unwrap_or(&self.package.directory),
        }
    }

    fn baton_seen(&self) -> PathBuf {
        match self.config.sandbox {
            SandboxMode::Bwrap => PathBuf::from(BATON_INSIDE),
            SandboxMode::None => self.baton_directory(),
        }
    }

    pub(super) fn has_blind_self_settled(&self, baton_mode: BatonMode, current_leg: u64) -> bool {
        baton_mode == BatonMode::Blind
            && matches!(self.package.manifest.objective, Objective::Catalog { .. })
            && current_leg >= 2
    }

    pub(super) fn task(
        &self,
        agent: u32,
        current_leg: u64,
        seeded_line: Option<&str>,
    ) -> Result<String, String> {
        let config = &self.config;
        let run = &self.run;
        let (role_name, baton_mode, _) = self.slot_role_baton_leg(agent)?;
        let brief = self.effective_brief(agent);
        let submit_fact = format!(
            "- `{SUBMIT_COMMAND} <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `{RESULTS_COMMAND}`."
        );
        let results_fact = format!(
            "- `{RESULTS_COMMAND}` lists your settled submissions from this leg, newest first."
        );
        let end_fact = format!(
            "- Every agent is stopped when the run ends. Every submission whose files `{SUBMIT_COMMAND}` has copied by then and that was not retracted is still judged."
        );
        let work = session_directory(run, agent).join(WORK_DIRECTORY_NAME);
        let work_fact = match config.sandbox {
            SandboxMode::Bwrap => format!(
                "- Commands start in {}. Keep your files there or in {SANDBOX_TMP}.",
                work.display()
            ),
            SandboxMode::None => format!(
                "- Commands start in {}. Keep your files there.",
                work.display()
            ),
        };
        let package_fact = format!(
            "- The problem package is in {}.",
            self.package_seen().display()
        );
        let mut facts = vec![package_fact, work_fact, submit_fact, results_fact, end_fact];
        facts.push(if DEFAULT_CONTINUE_MINUTES_MIN >= config.minutes {
            "- A reply without a tool call ends your work: no message tells you to continue."
                .to_owned()
        } else {
            format!(
                "- A reply without a tool call pauses your turn: after tool calls it prompts wrap-up and rotates to a fresh leg, and repeated idle replies pause this slot, until the last {} min of the run.",
                DEFAULT_CONTINUE_MINUTES_MIN
            )
        });
        if config.sandbox == SandboxMode::Bwrap {
            facts.push(
                "- A job you leave running in the background is stopped when you reply without a tool call."
                    .to_owned(),
            );
        }
        facts.push(
            "- Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it."
                .to_owned(),
        );
        if baton_mode != BatonMode::Blind {
            let baton_path = self.baton_seen();
            let baton_label =
                if baton_mode == BatonMode::Seed && config.sandbox == SandboxMode::Bwrap {
                    "The leg-start snapshot of the"
                } else {
                    "The current"
                };
            let baton_fact = match &self.package.manifest.objective {
                Objective::SingleDirection { .. } => format!(
                    "- {baton_label} record metadata ({RECORD_FILE_NAME}), rejection log ({REJECTED_FILE_NAME}), and winning files are read-only in {} (${BATON_VARIABLE}).",
                    baton_path.display()
                ),
                Objective::ParetoFrontier { .. } => format!(
                    "- {baton_label} non-dominated frontier metadata ({FRONTIER_FILE_NAME}), rejection log ({REJECTED_FILE_NAME}), and entry directories (<id>/) are read-only in {} (${BATON_VARIABLE}).",
                    baton_path.display()
                ),
                Objective::Catalog { .. } => format!(
                    "- {baton_label} catalog of accepted findings ({CATALOG_FILE_NAME}), rejection log ({REJECTED_FILE_NAME}), and entry directories (<id>/) are read-only in {} (${BATON_VARIABLE}). Check key entries in {CATALOG_FILE_NAME} and {{id, code, feedback}} entries in {REJECTED_FILE_NAME} first to avoid duplicate work; inspect an entry directory only when challenging or extending it.",
                    baton_path.display()
                ),
            };
            facts.push(baton_fact);
            if baton_mode == BatonMode::Seed
                && let Some(seeded) = seeded_line
            {
                facts.push(seeded.to_owned());
            }
        } else {
            assert!(
                seeded_line.is_none(),
                "blind slots never carry seeded baton hints"
            );
            if self.has_blind_self_settled(baton_mode, current_leg) {
                let self_baton_path = match config.sandbox {
                    SandboxMode::Bwrap => PathBuf::from(BATON_INSIDE),
                    SandboxMode::None => self.leg_baton_directory(agent),
                };
                let hint = match &self.package.manifest.objective {
                    Objective::Catalog { rank: Some(spec) } => {
                        let dir_word = match spec.direction {
                            Direction::Higher => "higher",
                            Direction::Lower => "lower",
                        };
                        format!(
                            "- Your own accepted findings and best scores from earlier legs of this slot ({SELF_SETTLED_FILE_NAME}) are read-only in {} (${BATON_VARIABLE}); avoid resubmitting a key unless your new candidate achieves a {dir_word} score.",
                            self_baton_path.display()
                        )
                    }
                    _ => format!(
                        "- Your own accepted finding keys from earlier legs of this slot ({SELF_SETTLED_FILE_NAME}) are read-only in {} (${BATON_VARIABLE}); avoid resubmitting keys you already settled.",
                        self_baton_path.display()
                    ),
                };
                facts.push(hint);
            }
        }
        let host_cpus = std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(1);
        match config.agent_cpus {
            Some(cpus) => {
                facts.push(format!(
                    "- Each agent is allocated {cpus} CPU(s) (machine has {host_cpus} CPUs)."
                ));
            }
            None => {
                facts.push(format!("- The machine has {host_cpus} CPUs."));
            }
        }
        if let Some(bytes) = config.agent_memory_bytes {
            let limit = if bytes >= BYTES_PER_MIB {
                format!("{} MiB of memory ({bytes} bytes)", bytes / BYTES_PER_MIB)
            } else {
                format!("{bytes} bytes of memory")
            };
            facts.push(format!(
                "- Each agent is limited to {limit}; a process that exceeds it is killed."
            ));
        }
        let mut task = self.package.brief.trim_end().to_owned();
        if let Some(role_brief) = self.package.role_briefs.get(role_name) {
            let trimmed_role = role_brief.trim();
            if !trimmed_role.is_empty() {
                task.push_str(&format!("\n\n## Role: {role_name}\n\n{trimmed_role}"));
            }
        }
        task.push_str(&format!("\n\n## Facts\n\n{}\n", facts.join("\n")));
        if let Some(brief) = brief {
            task.push_str("\n## Brief\n\n");
            task.push_str(brief.trim());
            task.push('\n');
        }
        Ok(task)
    }

    fn proxy_socket_for_session(&self, agent: u32) -> Option<&Path> {
        match self.config.sandbox {
            SandboxMode::Bwrap => Some(Path::new(PROXY_SOCKET_INSIDE)),
            SandboxMode::None => self.proxy.as_ref().and_then(|p| p.agent_socket(agent)),
        }
    }

    pub(super) fn session_refresh(
        &self,
        agent: u32,
        current_leg: u64,
        seeded_line: Option<&str>,
    ) -> Result<bool, String> {
        let slot = self.config.slot(agent);
        let session_config = self
            .config
            .agent_config(slot, self.proxy_socket_for_session(agent));
        let next_task = self.task(agent, current_leg, seeded_line)?;
        write_session_files(
            &self.run,
            agent,
            &next_task,
            DEFAULT_AGENT_PROMPT,
            &session_config,
        )
    }

    pub(super) fn restore_session_config(
        &self,
        agent: u32,
        current_leg: u64,
        seeded_line: Option<&str>,
    ) {
        let slot = self.config.slot(agent);
        let session_config = self
            .config
            .agent_config(slot, self.proxy_socket_for_session(agent));
        restore_session_files(&self.run, agent, DEFAULT_AGENT_PROMPT, &session_config);
        if let Ok(task_text) = self.task(agent, current_leg, seeded_line) {
            let session = session_directory(&self.run, agent);
            if let Ok(session_dir) = open_dir_nofollow(&session) {
                let _ = write_atomic_in_dir_nofollow(
                    &session_dir,
                    &session,
                    TASK_FILE_NAME,
                    task_text.as_bytes(),
                );
            }
        }
    }

    pub(super) fn command(
        &self,
        agent: u32,
        current_leg: u64,
        unit: Option<&str>,
    ) -> Result<Command, String> {
        let run = &self.run;
        let session = session_directory(run, agent);
        let work = session.join(WORK_DIRECTORY_NAME);
        let bin = run.join(BIN_DIRECTORY_NAME);
        let agent_value = agent.to_string();
        let package = self.package_seen();
        let (_, baton_mode, _) = self.slot_role_baton_leg(agent)?;
        let host_baton_dir = self.baton_directory();
        let slot_baton_dir = self.leg_baton_directory(agent);
        let has_blind_self_settled = self.has_blind_self_settled(baton_mode, current_leg);
        let slot = self.config.slot(agent);
        let Some(launch) = &self.launch else {
            unreachable!("validated run has agent launch");
        };
        let (program, built_in) = match launch {
            AgentLaunch::BuiltIn => (self.executable.as_path(), true),
            AgentLaunch::Custom(custom) => (custom.as_path(), false),
        };
        let mut command = match self.config.sandbox {
            SandboxMode::None => {
                let mut path = vec![bin];
                if let Some(inherited) = std::env::var_os("PATH") {
                    path.extend(std::env::split_paths(&inherited));
                }
                let Ok(path) = std::env::join_paths(path) else {
                    return Err(format!(
                        "{} holds a colon, so it cannot be on PATH; move the run directory",
                        run.display()
                    ));
                };
                let mut command = host_command(program, self.memory.as_ref(), unit);
                scrub_proxy_env(&mut command);
                if built_in {
                    command.arg("agent");
                }
                command
                    .arg("run")
                    .arg(&session)
                    .env("PATH", path)
                    .env(RUN_VARIABLE, run)
                    .env(PACKAGE_VARIABLE, package)
                    .env(AGENT_VARIABLE, &agent_value);
                if baton_mode != BatonMode::Blind {
                    command.env(BATON_VARIABLE, &host_baton_dir);
                } else if has_blind_self_settled {
                    command.env(BATON_VARIABLE, &slot_baton_dir);
                }
                command
            }
            SandboxMode::Bwrap => {
                let Some(bwrap) = &self.bwrap else {
                    unreachable!("bwrap was probed for sandboxed agents");
                };
                let Some(proxy) = &self.proxy else {
                    unreachable!("bwrap agent runs with a host proxy");
                };
                let home = session.join(HOME_DIRECTORY_NAME);
                let tmp = agent_tmp_directory(run, agent);
                let mut binds = package_binds_for_agent(&self.package)?;
                binds.extend([
                    Bind::read_only(bin.clone()),
                    Bind::read_only(self.executable.clone()),
                    Bind::read_write(session.clone()),
                    Bind::read_write(spool::directory(run, agent)),
                ]);
                if self.use_workspace_overlay
                    && let Some(ws) = &self.package.workspace_dir
                {
                    let ovl_workdir = self.overlay_root.join(&agent_value).join("work");
                    binds.push(Bind::overlay(
                        ws.clone(),
                        work.clone(),
                        ovl_workdir,
                        work.clone(),
                    ));
                }
                let mut env: Vec<(&str, &OsStr)> = vec![
                    ("HOME", home.as_os_str()),
                    (RUN_VARIABLE, run.as_os_str()),
                    (PACKAGE_VARIABLE, package.as_os_str()),
                    (AGENT_VARIABLE, OsStr::new(&agent_value)),
                ];
                match baton_mode {
                    BatonMode::Observe => {
                        binds.push(Bind::read_only_mapped(
                            host_baton_dir,
                            PathBuf::from(BATON_INSIDE),
                        ));
                        env.push((BATON_VARIABLE, OsStr::new(BATON_INSIDE)));
                    }
                    BatonMode::Seed => {
                        binds.push(Bind::read_only_mapped(
                            slot_baton_dir,
                            PathBuf::from(BATON_INSIDE),
                        ));
                        env.push((BATON_VARIABLE, OsStr::new(BATON_INSIDE)));
                    }
                    BatonMode::Blind => {
                        if has_blind_self_settled {
                            binds.push(Bind::read_only_mapped(
                                slot_baton_dir,
                                PathBuf::from(BATON_INSIDE),
                            ));
                            env.push((BATON_VARIABLE, OsStr::new(BATON_INSIDE)));
                        }
                    }
                }
                binds.push(Bind::read_only_mapped(
                    proxy.socket_for_agent(agent).to_path_buf(),
                    PathBuf::from(PROXY_SOCKET_INSIDE),
                ));
                if !built_in && program != self.executable.as_path() {
                    binds.push(Bind::read_only(program.to_path_buf()));
                }
                let confinement = Confinement {
                    binds,
                    tmp: &tmp,
                    workdir: &work,
                    path_first: Some(&bin),
                };
                let built_in_args = [OsStr::new("agent"), OsStr::new("run"), session.as_os_str()];
                let custom_args = [OsStr::new("run"), session.as_os_str()];
                let arguments: &[&OsStr] = if built_in {
                    &built_in_args
                } else {
                    &custom_args
                };
                if slot.allow_host_network {
                    bwrap.command_with_host_network(
                        confinement,
                        &env,
                        self.memory.as_ref(),
                        unit,
                        program,
                        arguments,
                    )?
                } else {
                    bwrap.command(
                        confinement,
                        &env,
                        self.memory.as_ref(),
                        unit,
                        program,
                        arguments,
                    )?
                }
            }
        };
        let (trace, output) = open_agent_command_io(run, agent)?;
        command
            .current_dir(&work)
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(trace)
            .stderr(output);
        Ok(command)
    }
}

impl Supervisor {
    pub(super) fn stop_and_drain_for_leg_retirement(
        &mut self,
        index: usize,
    ) -> Result<RetiredLegSnapshot, String> {
        let agent = self.agents[index].number;
        let old_leg = self.agents[index].leg.current;
        let Some(new_leg) = old_leg.checked_add(1) else {
            return Err("agent leg counter reached maximum value".to_owned());
        };
        self.cancel_in_flight_referee(index);
        self.agents[index].leg.quiesced_idle = false;
        if let Life::Running(running) = std::mem::replace(&mut self.agents[index].life, Life::Ended)
        {
            stop_running_agent(self.setup.memory.as_ref(), agent, running)?;
        }
        self.agent_journal_read(index)?;
        self.spool_accept()?;
        let tokens = self.agents[index].journal.tokens();
        let session_dollars = self.agents[index].spend_state.current_session_dollars(
            tokens,
            self.setup.config.prices_for_agent(agent),
            agent,
        )?;
        let (active_model, active_prices) = match self.agents[index].spend_state.active_epoch() {
            Some(epoch) => (epoch.model.clone(), epoch.prices.clone()),
            None => unreachable!("live supervisor agent has an active spend epoch"),
        };
        let trace_offset = begin_disk_leg_retirement(&self.setup.run, agent, old_leg)?;
        let leg_tools = self.agents[index].journal.tool_calls;
        if leg_tools > 0
            || self.agents[index].leg.submissions > 0
            || tokens != TokenCounts::default()
        {
            self.agents[index].had_prior_activity = true;
        }
        self.agents[index].prior_legs_tool_calls = self.agents[index]
            .prior_legs_tool_calls
            .saturating_add(leg_tools);
        Ok(RetiredLegSnapshot {
            agent,
            old_leg,
            new_leg,
            tokens,
            tool_calls: leg_tools,
            session_dollars,
            active_model,
            active_prices,
            trace_offset,
        })
    }

    pub(super) fn complete_live_leg_retirement(
        &mut self,
        index: usize,
        snapshot: &RetiredLegSnapshot,
        new_epoch: &AgentEpoch,
    ) -> Result<(), String> {
        self.agents[index].leg = LegState::fresh(
            snapshot.new_leg,
            snapshot.trace_offset,
            since_epoch().as_secs(),
        );
        self.agents[index].journal = AgentJournal::new(&self.setup.run, snapshot.agent);
        self.agents[index].last_journal_error = None;
        self.agents[index].journal_rejections_this_start = 0;
        self.agents[index].spend_state.apply_replaced(
            snapshot.session_dollars,
            Some(new_epoch),
            snapshot.agent,
        )?;
        self.agents[index].has_session = false;
        self.agents[index].restart_times.clear();
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;
        finish_disk_leg_retirement(&self.setup.run, snapshot.agent, self.setup.proxy.as_ref())
    }

    fn emit_journal_rejection(&mut self, index: usize, error: String) -> Result<(), String> {
        let number = self.agents[index].number;
        let count = self.agents[index].journal_rejections_this_start;
        if count < AGENT_JOURNAL_REJECTED_PER_START_MAX {
            self.agents[index].journal_rejections_this_start = count + 1;
            self.journal.event(&RunEvent::AgentJournalRejected {
                agent: number,
                error,
            })
        } else if count == AGENT_JOURNAL_REJECTED_PER_START_MAX {
            self.agents[index].journal_rejections_this_start = count + 1;
            self.journal.event(&RunEvent::AgentJournalRejected {
                agent: number,
                error: "further rejected journal lines suppressed for this agent start".to_owned(),
            })
        } else {
            Ok(())
        }
    }

    fn record_journal_rejection_once(&mut self, index: usize, error: String) -> Result<(), String> {
        self.agents[index].journal.clear_last_end();
        if self.agents[index].last_journal_error.as_deref() == Some(error.as_str()) {
            return Ok(());
        }
        self.agents[index].last_journal_error = Some(error.clone());
        self.emit_journal_rejection(index, error)
    }

    pub(super) fn agent_journal_read(&mut self, index: usize) -> Result<(), String> {
        if !self.agents[index].has_session {
            return Ok(());
        }
        let rejected = match self.agents[index].journal.read() {
            Ok(rejected) => {
                self.agents[index].last_journal_error = None;
                rejected
            }
            Err(error) => return self.record_journal_rejection_once(index, error),
        };
        for error in rejected {
            self.emit_journal_rejection(index, error)?;
        }
        Ok(())
    }

    pub(super) fn handle_agent_session_fault(
        &mut self,
        index: usize,
        detail: String,
    ) -> Result<(), String> {
        let number = self.agents[index].number;
        self.cancel_in_flight_referee(index);
        self.agents[index].leg.quiesced_idle = false;
        if let Life::Running(running) = std::mem::replace(&mut self.agents[index].life, Life::Ended)
        {
            stop_running_agent(self.setup.memory.as_ref(), number, running)?;
        }
        let now = Instant::now();
        let (then, window_restarts) =
            grant_restart_in_window(&mut self.agents[index].restart_times, now);
        let wait_base = continue_wait_seconds();
        self.agents[index].continue_streak = 0;
        let wait_seconds = if then == EXIT_RESTART && wait_base > 0 {
            let agent = &mut self.agents[index];
            agent.unhealthy_streak = agent.unhealthy_streak.saturating_add(1);
            Some(backoff_wait_seconds(wait_base, agent.unhealthy_streak))
        } else {
            self.agents[index].unhealthy_streak = 0;
            None
        };
        self.agents[index].last_exit_failed = true;
        self.agents[index].last_failure_detail = Some(detail.clone());
        self.journal.event(&RunEvent::AgentExit {
            agent: number,
            reason: Some(SESSION_FAULT_REASON.to_owned()),
            exit: None,
            signal: None,
            then: then.to_owned(),
            window_restarts: Some(window_restarts),
            wait_seconds,
            output_last_line: Some(Some(detail)),
        })?;
        if then == EXIT_RESTART {
            let after = wait_seconds
                .and_then(|delay| now.checked_add(Duration::from_secs(delay)))
                .unwrap_or(now);
            self.agents[index].life = Life::WaitingRestart { after };
        }
        Ok(())
    }

    pub(super) fn put_inbox_or_fault(
        &mut self,
        index: usize,
        kind: &str,
        text: &str,
    ) -> Result<bool, String> {
        match inbox_put_to_session(&self.agents[index].session, kind, text) {
            Ok(()) => Ok(true),
            Err(error) => {
                self.handle_agent_session_fault(index, error)?;
                Ok(false)
            }
        }
    }

    fn try_agent_start(&mut self, index: usize) -> Result<Running, String> {
        let number = self.agents[index].number;
        if !self.agents[index].has_session {
            let leg = self.agents[index].leg.current;
            finish_disk_leg_retirement(&self.setup.run, number, self.setup.proxy.as_ref())?;
            self.prepare_fresh_leg_session(index, leg)?;
        }
        assert!(
            self.agents[index].has_session,
            "agent {number} must have an initialized session before starting"
        );
        let (session_dir, has_journal_entry) = prepare_session_for_start(&self.setup.run, number)?;
        self.agent_journal_read(index)?;
        if has_journal_entry {
            self.agents[index].journal.mark_process_start()?;
        } else {
            self.agents[index].journal.clear_last_end();
        }
        if self.setup.config.sandbox == SandboxMode::Bwrap {
            prepare_agent_tmp_directory(&self.setup.run, number)?;
            if self.setup.use_workspace_overlay {
                prepare_agent_overlay_workdir(&self.setup.overlay_root, number)?;
            }
        }
        let unit = self.setup.memory.as_ref().map(|_| next_agent_unit_name());
        let current_leg = self.agents[index].leg.current;
        let started_in_wrap_up = matches!(
            self.agents[index].leg.wrap_up,
            WrapUp::ExitPrompted { .. } | WrapUp::CapWarned { .. }
        );
        let mut command = self.setup.command(number, current_leg, unit.as_deref())?;
        let (output, output_start) =
            open_output_tail_handle(&session_dir, &self.agents[index].session)?;
        let Some(launch_program) = self.setup.launch_program() else {
            unreachable!("validated run has agent launch");
        };
        let child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                if let (Some(memory), Some(unit_name)) = (&self.setup.memory, unit.as_deref()) {
                    memory.kill_unit(unit_name);
                }
                return Err(format!(
                    "cannot start agent {number} with {}: {error}",
                    launch_program.display()
                ));
            }
        };
        Ok(Running {
            child,
            unit,
            output,
            output_start,
            started_at: Instant::now(),
            start_tool_calls: self.agents[index].journal.tool_calls,
            wrap_up_delivered: false,
            started_in_wrap_up,
        })
    }

    pub(super) fn agent_start(&mut self, index: usize) -> Result<(), String> {
        assert_eq!(
            self.phase,
            Phase::Running,
            "agents are only started while running"
        );
        let number = self.agents[index].number;
        match self.try_agent_start(index) {
            Ok(running) => {
                assert!(
                    self.agents[index].has_session,
                    "running agent {number} must have an initialized session"
                );
                let agent = &mut self.agents[index];
                agent.starts += 1;
                agent.leg.starts += 1;
                agent.leg.quiesced_idle = false;
                agent.journal_rejections_this_start = 0;
                agent.last_exit_failed = false;
                agent.last_failure_detail = None;
                agent.life = Life::Running(running);
                self.journal.event(&RunEvent::AgentStart {
                    agent: number,
                    start: agent.starts,
                })
            }
            Err(detail) => self.handle_agent_session_fault(index, detail),
        }
    }

    pub(super) fn launch_continuation(
        &mut self,
        index: usize,
        immediate: bool,
    ) -> Result<(), String> {
        if self.agents[index].leg.starts == 0 {
            return self.agent_start(index);
        }
        let number = self.agents[index].number;
        let current_leg = self.agents[index].leg.current;
        let has_unsettled = self.has_unsettled_submission(number, current_leg);
        let (kind, text, promoted_wrap_up) = match self.agents[index].leg.wrap_up {
            WrapUp::ExitPending { low_tool_exits } if !has_unsettled => (
                INBOX_WRAP_UP_EXIT_KIND,
                INBOX_WRAP_UP_EXIT,
                Some(WrapUp::ExitPrompted { low_tool_exits }),
            ),
            WrapUp::ExitPrompted { .. } | WrapUp::CapWarned { .. } if !has_unsettled => {
                (EXIT_CONTINUE, INBOX_WRAP_UP_CONTINUE, None)
            }
            _ if immediate => (EXIT_CONTINUE, INBOX_CONTINUE_IMMEDIATE, None),
            _ if self.agents[index].continue_streak > 0 => {
                (EXIT_CONTINUE, INBOX_CONTINUES_BACKOFF, None)
            }
            _ => (EXIT_CONTINUE, INBOX_CONTINUES, None),
        };
        if self.put_inbox_or_fault(index, kind, text)? {
            if let Some(next_wrap_up) = promoted_wrap_up {
                self.agents[index].leg.wrap_up = next_wrap_up;
                if next_wrap_up.is_in_wrap_up() {
                    self.cancel_in_flight_referee(index);
                }
            }
            self.agent_start(index)?;
        }
        Ok(())
    }

    fn agent_exited(&mut self, index: usize, status: ExitStatus) -> Result<Option<Reason>, String> {
        let Life::Running(mut running) =
            std::mem::replace(&mut self.agents[index].life, Life::Ended)
        else {
            unreachable!("only a running agent exits");
        };
        self.agent_journal_read(index)?;
        let number = self.agents[index].number;
        let fresh_rejected = status.code() == Some(AGENT_FAILED_STATUS)
            && self.agents[index].journal.ended_rejected();
        let fatal_end =
            status.code() == Some(AGENT_FAILED_STATUS) && self.agents[index].journal.ended_fatal();
        let refused_give_up = status.code() == Some(AGENT_FAILED_STATUS)
            && self.agents[index].journal.ended_refused();
        let journal_end_error = self.agents[index]
            .journal
            .last_end_error()
            .map(str::to_owned);
        self.agents[index].journal.clear_last_end();
        let mut output_last_line = None;
        let event_output_last_line = if status.code() != Some(AGENT_REPLIED_STATUS) {
            output_last_line = running
                .output_last_line()
                .map_err(|error| format!("cannot read the output of agent {number}: {error}"))?;
            self.agents[index].last_exit_failed = true;
            self.agents[index].last_failure_detail = output_last_line
                .clone()
                .or_else(|| journal_end_error.clone())
                .or_else(|| match (status.code(), status.signal()) {
                    (Some(code), _) => Some(format!("exit {code}")),
                    (None, Some(sig)) => Some(format!("signal {sig}")),
                    (None, None) => Some("exited without status".to_owned()),
                });
            Some(output_last_line.clone())
        } else {
            self.agents[index].had_success_exit = true;
            self.agents[index].last_exit_failed = false;
            self.agents[index].last_failure_detail = None;
            None
        };
        if refused_give_up && self.agents[index].journal.tool_calls >= MIN_REFUSAL_RESET_TURNS {
            self.agents[index].continue_streak = 0;
            self.agents[index].unhealthy_streak = 0;
            let diagnosis = journal_end_error
                .or_else(|| output_last_line.clone())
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
            return self.begin_or_defer_cap_reset(
                index,
                LegResetReason::Refusal { diagnosis },
                None,
            );
        }
        let now = Instant::now();
        let left = self.deadline.saturating_duration_since(now);
        let mut window_restarts = None;
        let turn_wrap_up_delivered = running.wrap_up_delivered;
        let then = match status.code() {
            Some(AGENT_REPLIED_STATUS) if left < CONTINUE_MIN => EXIT_FINISHED,
            Some(AGENT_REPLIED_STATUS) => EXIT_CONTINUE,
            Some(AGENT_USAGE_LIMIT_STATUS) => EXIT_USAGE_LIMIT,
            Some(AGENT_FAILED_STATUS) if fresh_rejected => EXIT_REJECTED,
            Some(AGENT_FAILED_STATUS) if fatal_end || refused_give_up => {
                prune_restart_window(&mut self.agents[index].restart_times, now);
                window_restarts = Some(self.agents[index].restart_times.len() as u64);
                EXIT_ENDED
            }
            Some(_) | None => {
                let (then, restarts) =
                    grant_restart_in_window(&mut self.agents[index].restart_times, now);
                window_restarts = Some(restarts);
                then
            }
        };
        let wait_base = continue_wait_seconds();
        let turn_tool_calls = self.agents[index]
            .journal
            .tool_calls
            .saturating_sub(running.start_tool_calls);
        let elapsed = now.saturating_duration_since(running.started_at);
        let agent = &mut self.agents[index];
        let wait_seconds = compute_exit_backoff(
            then,
            elapsed,
            wait_base,
            turn_tool_calls,
            &mut agent.continue_streak,
            &mut agent.unhealthy_streak,
        );
        self.journal.event(&RunEvent::AgentExit {
            agent: number,
            reason: None,
            exit: status.code(),
            signal: status.signal(),
            then: then.to_owned(),
            window_restarts,
            wait_seconds,
            output_last_line: event_output_last_line,
        })?;
        match then {
            EXIT_USAGE_LIMIT => {
                return self.handle_usage_limit(index, output_last_line);
            }
            EXIT_CONTINUE => {
                let wait_after = wait_seconds.map(|delay| {
                    now.checked_add(Duration::from_secs(delay))
                        .unwrap_or(self.deadline)
                });
                self.spool_accept()?;
                if self.budget_cap_reached()? {
                    self.agents[index].life = Life::WaitingContinue {
                        after: wait_after.unwrap_or(now),
                    };
                    return Ok(None);
                }
                if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                    return self.begin_or_defer_cap_reset(index, hard_reason, None);
                }
                let current_leg = self.agents[index].leg.current;
                let has_unsettled = self.has_unsettled_submission(number, current_leg);
                let leg_tool_calls = self.agents[index].journal.tool_calls;

                if has_unsettled {
                    self.agents[index].leg.quiesced_idle = false;
                    match &mut self.agents[index].leg.wrap_up {
                        WrapUp::ExitPending { .. } | WrapUp::ExitPrompted { .. } => {
                            self.agents[index].leg.wrap_up = WrapUp::Active;
                        }
                        WrapUp::CapWarned { low_tool_exits } => {
                            *low_tool_exits = 0;
                        }
                        WrapUp::Active => {}
                    }
                } else if leg_tool_calls > 0 {
                    self.agents[index].leg.quiesced_idle = false;
                    let prev_wrap = self.agents[index].leg.wrap_up;
                    let prev_streak = match prev_wrap {
                        WrapUp::Active => 0,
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
                    let should_rotate = (running.started_in_wrap_up && turn_tool_calls == 0)
                        || (already_prompted && next_streak >= 2);
                    if should_rotate {
                        if let Some(reason) =
                            self.begin_or_defer_cap_reset(index, LegResetReason::Completed, None)?
                        {
                            return Ok(Some(reason));
                        }
                        if self.is_quiesced_stalled() {
                            return Ok(Some(Reason::Stalled(None)));
                        }
                        return Ok(None);
                    }
                    self.agents[index].leg.wrap_up = match prev_wrap {
                        WrapUp::CapWarned { .. } => WrapUp::CapWarned {
                            low_tool_exits: next_streak,
                        },
                        WrapUp::ExitPrompted { .. }
                            if turn_tool_calls > LOW_TOOL_EXIT_MAX_CALLS =>
                        {
                            WrapUp::Active
                        }
                        WrapUp::ExitPrompted { .. } => WrapUp::ExitPrompted {
                            low_tool_exits: next_streak,
                        },
                        WrapUp::Active | WrapUp::ExitPending { .. } => WrapUp::ExitPending {
                            low_tool_exits: next_streak,
                        },
                    };
                    if self.agents[index].leg.wrap_up.is_in_wrap_up() {
                        self.cancel_in_flight_referee(index);
                    }
                }

                self.agents[index].life = Life::WaitingContinue {
                    after: wait_after.unwrap_or(now),
                };
                let delivered_wrap_up =
                    self.maybe_deliver_wrap_up_warnings(index)? || turn_wrap_up_delivered;
                if !matches!(self.agents[index].life, Life::WaitingContinue { .. }) {
                    return Ok(None);
                }
                if !delivered_wrap_up
                    && !has_unsettled
                    && leg_tool_calls == 0
                    && self.agents[index].leg.starts > 1
                {
                    self.agents[index].leg.quiesced_idle = true;
                    self.cancel_in_flight_referee(index);
                    if wait_after.is_none() {
                        self.agents[index].continue_streak =
                            self.agents[index].continue_streak.saturating_add(1);
                    }
                    self.agents[index].life = Life::WaitingContinue {
                        after: self.deadline,
                    };
                }
                if self.is_quiesced_stalled() {
                    return Ok(Some(Reason::Stalled(None)));
                }
                if !self.agents[index].leg.quiesced_idle
                    && wait_after.is_none()
                    && matches!(self.agents[index].life, Life::WaitingContinue { .. })
                {
                    self.launch_continuation(index, true)?;
                }
            }
            EXIT_RESTART => {
                self.spool_accept()?;
                if self.budget_cap_reached()? {
                    let after = wait_seconds
                        .and_then(|delay| now.checked_add(Duration::from_secs(delay)))
                        .unwrap_or(now);
                    self.agents[index].life = Life::WaitingRestart { after };
                    return Ok(None);
                }
                if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                    return self.begin_or_defer_cap_reset(index, hard_reason, None);
                }
                if let Some(delay) = wait_seconds {
                    let after = now
                        .checked_add(Duration::from_secs(delay))
                        .unwrap_or(self.deadline);
                    self.agents[index].life = Life::WaitingRestart { after };
                } else {
                    self.agent_start(index)?;
                }
            }
            EXIT_FINISHED => {
                self.agents[index].life = Life::Finished;
            }
            EXIT_ENDED | EXIT_REJECTED => {}
            _ => unreachable!("every exit outcome is handled"),
        }
        Ok(None)
    }

    pub(super) fn record_quiesced_credential(
        &mut self,
        credential: Option<&CredentialIdentity>,
        triggered_by: u32,
    ) {
        let Some(credential) = credential else {
            return;
        };
        if !self
            .quiesced_credentials
            .iter()
            .any(|(seen, _)| seen == credential)
        {
            self.quiesced_credentials
                .push((credential.clone(), triggered_by));
        }
    }

    pub(super) fn quiesced_triggered_by(
        &self,
        credential: Option<&CredentialIdentity>,
    ) -> Option<u32> {
        let credential = credential?;
        self.quiesced_credentials
            .iter()
            .find_map(|(seen, triggered_by)| (seen == credential).then_some(*triggered_by))
    }

    fn quiesce_agent_to_usage_limited(&mut self, index: usize) -> Result<(), String> {
        let number = self.agents[index].number;
        self.cancel_in_flight_referee(index);
        self.agents[index].leg.quiesced_idle = false;
        let previous = std::mem::replace(&mut self.agents[index].life, Life::UsageLimited);
        self.agents[index].continue_streak = 0;
        self.agents[index].unhealthy_streak = 0;
        if let Life::Running(running) = previous {
            stop_running_agent(self.setup.memory.as_ref(), number, running)?;
            self.agent_journal_read(index)?;
            self.agents[index].journal.clear_last_end();
        }
        Ok(())
    }

    pub(super) fn handle_usage_limit(
        &mut self,
        index: usize,
        output_last_line: Option<String>,
    ) -> Result<Option<Reason>, String> {
        let trigger_number = self.agents[index].number;
        let trigger_credential = self.agents[index].credential.clone();
        self.quiesce_agent_to_usage_limited(index)?;
        let has_healthy_other_credential =
            self.agents.iter().enumerate().any(|(other_index, other)| {
                other_index != index
                    && other.is_active()
                    && !shares_credential(trigger_credential.as_ref(), other.credential.as_ref())
            });
        if !has_healthy_other_credential {
            return Ok(Some(Reason::UsageLimit {
                agent: trigger_number,
                output_last_line,
            }));
        }
        self.record_quiesced_credential(trigger_credential.as_ref(), trigger_number);
        self.journal.event(&RunEvent::AgentQuiesced {
            agent: trigger_number,
            reason: EXIT_USAGE_LIMIT.to_owned(),
            triggered_by: trigger_number,
            output_last_line,
        })?;
        let sibling_indices: Vec<usize> = self
            .agents
            .iter()
            .enumerate()
            .filter_map(|(other_index, other)| {
                (other_index != index
                    && other.is_active()
                    && shares_credential(trigger_credential.as_ref(), other.credential.as_ref()))
                .then_some(other_index)
            })
            .collect();
        for sibling_index in sibling_indices {
            self.quiesce_sibling(sibling_index, trigger_number)?;
        }
        assert!(
            self.agents.iter().any(Agent::is_active),
            "partial usage_limit quiesce leaves at least one active agent on another credential"
        );
        Ok(None)
    }

    fn quiesce_sibling(&mut self, index: usize, triggered_by: u32) -> Result<(), String> {
        let number = self.agents[index].number;
        assert!(
            self.agents[index].is_active(),
            "only active siblings are quiesced"
        );
        self.quiesce_agent_to_usage_limited(index)?;
        self.journal.event(&RunEvent::AgentQuiesced {
            agent: number,
            reason: EXIT_USAGE_LIMIT.to_owned(),
            triggered_by,
            output_last_line: None,
        })
    }

    pub(super) fn agents_poll(&mut self) -> Result<Option<Reason>, String> {
        let now = Instant::now();
        let left = self.deadline.saturating_duration_since(now);
        for index in 0..self.agents.len() {
            let number = self.agents[index].number;
            match &mut self.agents[index].life {
                Life::WaitingCapReset { .. } => {}
                Life::Running(running) => {
                    let waited = running
                        .child
                        .try_wait()
                        .map_err(|error| format!("cannot wait for agent {number}: {error}"))?;
                    if let Some(status) = waited
                        && let Some(reason) = self.agent_exited(index, status)?
                    {
                        return Ok(Some(reason));
                    }
                }
                Life::WaitingContinue { after } => {
                    let after = *after;
                    if left < CONTINUE_MIN {
                        self.agents[index].life = Life::Finished;
                        self.agents[index].continue_streak = 0;
                        self.agents[index].leg.quiesced_idle = false;
                        self.journal
                            .event(&RunEvent::AgentFinished { agent: number })?;
                    } else if !self.agents[index].leg.quiesced_idle
                        && now >= after
                        && now < self.deadline
                    {
                        if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                            if let Some(reason) =
                                self.begin_or_defer_cap_reset(index, hard_reason, None)?
                            {
                                return Ok(Some(reason));
                            }
                        } else {
                            self.launch_continuation(index, false)?;
                        }
                    }
                }
                Life::WaitingRestart { after } => {
                    let after = *after;
                    if now >= after && now < self.deadline {
                        if let Some(hard_reason) = self.hard_leg_cap_reason(index)? {
                            if let Some(reason) =
                                self.begin_or_defer_cap_reset(index, hard_reason, None)?
                            {
                                return Ok(Some(reason));
                            }
                        } else {
                            self.agent_start(index)?;
                        }
                    }
                }
                Life::Ended | Life::Finished | Life::UsageLimited => {}
            }
        }
        if self.agents.iter().any(Agent::is_active) {
            return Ok(None);
        }
        if self.budget_cap_reached()? {
            return Ok(Some(Reason::Budget));
        }
        if self
            .agents
            .iter()
            .any(|agent| matches!(agent.life, Life::Finished))
        {
            return Ok(Some(Reason::AgentsFinished));
        }
        Ok(Some(Reason::AgentsEnded))
    }

    pub(super) fn deliver_to_agent_if_leg(
        &mut self,
        agent: u32,
        leg: u64,
        kind: &str,
        text: &str,
    ) -> Result<(), String> {
        if let Some(index) = self
            .agents
            .iter()
            .position(|entry| entry.number == agent && entry.leg.current == leg)
        {
            if matches!(self.agents[index].life, Life::WaitingCapReset { .. }) {
                return Ok(());
            }
            if let Err(error) = inbox_deliver(&mut self.agents[index], kind, text) {
                if self.agents[index].is_active() {
                    self.handle_agent_session_fault(index, error)?;
                } else {
                    self.agents[index].last_failure_detail = Some(error);
                }
            }
        }
        Ok(())
    }

    pub(super) fn agents_end(&mut self) -> Result<(), String> {
        self.cancel_in_flight_swarm_referee();
        let mut first_error: Option<String> = None;
        for index in 0..self.agents.len() {
            self.cancel_in_flight_referee(index);
            self.agents[index].leg.quiesced_idle = false;
            if self.agents[index].is_active()
                && let Life::Running(running) =
                    std::mem::replace(&mut self.agents[index].life, Life::Ended)
                && let Err(error) = stop_running_agent(
                    self.setup.memory.as_ref(),
                    self.agents[index].number,
                    running,
                )
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_backoff_escalates_on_rapid_crashes_and_caps() {
        let mut continue_streak = 2;
        let mut unhealthy_streak = 0;
        let waits: Vec<Option<u64>> = (0..8)
            .map(|_| {
                compute_exit_backoff(
                    EXIT_RESTART,
                    Duration::from_secs(1),
                    2,
                    1,
                    &mut continue_streak,
                    &mut unhealthy_streak,
                )
            })
            .collect();
        assert_eq!(continue_streak, 0);
        assert_eq!(unhealthy_streak, 8);
        assert_eq!(
            waits,
            vec![
                Some(2),
                Some(4),
                Some(8),
                Some(16),
                Some(32),
                Some(64),
                Some(64),
                Some(64),
            ]
        );
    }

    #[test]
    fn exit_backoff_healthy_turn_resets_unhealthy_streak_while_idle_long_turn_does_not() {
        let mut continue_streak = 0;
        let mut unhealthy_streak = 3;
        let after_idle_long = compute_exit_backoff(
            EXIT_RESTART,
            Duration::from_secs(100),
            10,
            0,
            &mut continue_streak,
            &mut unhealthy_streak,
        );
        assert_eq!(unhealthy_streak, 4);
        assert_eq!(after_idle_long, Some(80));

        let after_healthy = compute_exit_backoff(
            EXIT_RESTART,
            Duration::from_secs(40),
            10,
            1,
            &mut continue_streak,
            &mut unhealthy_streak,
        );
        assert_eq!(unhealthy_streak, 1);
        assert_eq!(after_healthy, Some(10));
    }

    #[test]
    fn exit_backoff_continue_resets_streaks_after_healthy_turn() {
        let mut continue_streak = 0;
        let mut unhealthy_streak = 3;
        let rapid = compute_exit_backoff(
            EXIT_CONTINUE,
            Duration::from_secs(5),
            10,
            1,
            &mut continue_streak,
            &mut unhealthy_streak,
        );
        assert_eq!(unhealthy_streak, 0);
        assert_eq!(continue_streak, 1);
        assert_eq!(rapid, Some(10));

        let idle_long = compute_exit_backoff(
            EXIT_CONTINUE,
            Duration::from_secs(60),
            10,
            0,
            &mut continue_streak,
            &mut unhealthy_streak,
        );
        assert_eq!(continue_streak, 2);
        assert_eq!(idle_long, Some(20));

        let healthy = compute_exit_backoff(
            EXIT_CONTINUE,
            Duration::from_secs(40),
            10,
            2,
            &mut continue_streak,
            &mut unhealthy_streak,
        );
        assert_eq!(continue_streak, 0);
        assert_eq!(unhealthy_streak, 0);
        assert_eq!(healthy, None);
    }
}

use crate::config::{
    AGENTS_DIRECTORY_NAME, Config, Direction, JOURNAL_FILE_NAME, Objective, Package, SandboxMode,
};
use crate::fs_safe::visit_regular_lines_streaming;
use crate::results::{self, Judged, Verdict, author};
use crate::spend::{
    AgentEpoch, AgentJournal, add_finite_dollars, agent_spend_state, referee_spend_total,
};
use crate::supervise::{
    AGENT_JOURNAL_FILE_NAME, EVENT_AGENT_EXIT, EVENT_AGENT_FINISHED, EVENT_AGENT_MODIFIED,
    EVENT_AGENT_QUIESCED, EVENT_AGENT_REPLACED, EVENT_AGENT_START, EVENT_AGENT_WAITING_CAP,
    EVENT_CATALOG, EVENT_END, EVENT_FRONTIER, EVENT_JUDGE_COMMAND, EVENT_LEG_RESET, EVENT_RECHECK,
    EVENT_RECORD, EVENT_RECORD_NONE, EVENT_RESULT, EVENT_RETRACTED, EVENT_RUN_EXTENDED,
    EVENT_START, EVENT_SUBMISSION, EXIT_CONTINUE, EXIT_ENDED, EXIT_FINISHED,
    EXIT_JUDGE_USAGE_LIMIT, EXIT_REJECTED, EXIT_RESTART, EXIT_USAGE_LIMIT, SESSION_FAULT_REASON,
    canonicalize_run_cli, read_session_leg,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{File, TryLockError};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const SECONDS_PER_MINUTE: u64 = 60;
const STATUS_USAGE: &str = "smenos status <run> [--json]";

#[derive(Deserialize)]
pub struct Event {
    pub event: String,
    pub at: u64,
    pub part: Option<u64>,
    pub agent: Option<u32>,
    pub from_leg: Option<u64>,
    pub leg: Option<u64>,
    pub leg_number: Option<u64>,
    pub number: Option<u64>,
    pub numbers: Option<Vec<u64>>,
    pub agents: Option<u32>,
    pub ends_at: Option<u64>,
    pub budget_dollars: Option<f64>,
    pub isolated: Option<bool>,
    pub sandbox: Option<SandboxMode>,
    pub roles: Option<Vec<String>>,
    pub role: Option<String>,
    pub model: Option<String>,
    pub agent_epochs: Option<Vec<AgentEpoch>>,
    pub new_epoch: Option<AgentEpoch>,
    pub agent_epoch: Option<AgentEpoch>,
    pub dollars: Option<f64>,
    pub judge_spend_dollars: Option<f64>,
    pub command_spend_dollars: Option<f64>,
    pub referee_spend_dollars: Option<f64>,
    pub withdrawn_by: Option<u64>,
    pub trace_offset: Option<u64>,
    #[serde(default)]
    pub drain: bool,
    #[serde(default)]
    pub live: bool,
    pub restarted: Option<bool>,
    exit: Option<i32>,
    signal: Option<i32>,
    then: Option<String>,
    window_restarts: Option<u64>,
    pub reason: Option<String>,
    triggered_by: Option<u32>,
    output_last_line: Option<String>,
}

const OUTPUT_NOT_SHOWN: &str = "-";
const OUTPUT_EMPTY: &str = "none";
const BASH_TIMEOUT_SECONDS_MAX_KEY: &str = "bash_timeout_seconds_max";
const MODEL_CALL_SECONDS_MAX_KEY: &str = "model_call_seconds_max";

#[derive(Clone, Default)]
enum OutputDisplay {
    #[default]
    NotShown,
    Empty,
    Line(String),
}

impl OutputDisplay {
    fn from_line(line: Option<&str>) -> Self {
        match line {
            Some(line) => OutputDisplay::Line(collapse_single_line(line)),
            None => OutputDisplay::Empty,
        }
    }

    fn human(&self) -> String {
        match self {
            OutputDisplay::NotShown => OUTPUT_NOT_SHOWN.to_owned(),
            OutputDisplay::Empty => OUTPUT_EMPTY.to_owned(),
            OutputDisplay::Line(line) => serde_json::Value::from(line.as_str()).to_string(),
        }
    }

    fn json(&self) -> Option<&str> {
        match self {
            OutputDisplay::NotShown | OutputDisplay::Empty => None,
            OutputDisplay::Line(line) => Some(line.as_str()),
        }
    }
}

#[derive(Default)]
enum AgentState {
    #[default]
    Running,
    NotStarted,
    WaitingCapReset {
        reason: String,
    },
    PendingContinue {
        how: String,
        output: OutputDisplay,
    },
    PendingRestart {
        how: String,
        output: OutputDisplay,
    },
    Terminal {
        state: String,
        output: OutputDisplay,
    },
    Quiesced {
        reason: String,
        output: OutputDisplay,
    },
}

struct AgentRow {
    role: Option<String>,
    model: String,
    leg: u64,
    leg_resets: u64,
    starts: u64,
    restarts: u64,
    restart_ats: VecDeque<u64>,
    last_start_at: Option<u64>,
    state: AgentState,
}

impl AgentRow {
    fn new(model: String) -> Self {
        Self {
            role: None,
            model,
            leg: 1,
            leg_resets: 0,
            starts: 0,
            restarts: 0,
            restart_ats: VecDeque::new(),
            last_start_at: None,
            state: AgentState::default(),
        }
    }
}

fn window_count(restart_ats: &VecDeque<u64>, at: u64, window_secs: f64) -> u64 {
    restart_ats
        .iter()
        .filter(|&&restart_at| (at.saturating_sub(restart_at) as f64) < window_secs)
        .count() as u64
}

fn live_restart_suffix(window: u64, total: u64, restarts_max: u32) -> String {
    if total > window {
        format!(" ({window}/{restarts_max} restarts, {total} total)")
    } else {
        format!(" ({window}/{restarts_max} restarts)")
    }
}

pub(crate) fn collapse_single_line(text: &str) -> String {
    if !text.contains(['\n', '\r']) {
        return text.to_owned();
    }
    text.split(['\n', '\r'])
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn format_measure(value: f64) -> String {
    let abs = value.abs();
    if abs != 0.0 && !(1e-4..1e9).contains(&abs) {
        let formatted = format!("{value:.6e}");
        if let Some((mantissa, exponent)) = formatted.split_once('e') {
            let trimmed = mantissa.trim_end_matches('0').trim_end_matches('.');
            return format!("{trimmed}e{exponent}");
        }
        return formatted;
    }
    value.to_string()
}

pub(crate) fn format_sub_cent_dollars(amount: f64) -> String {
    if amount > 0.0 && amount < 0.01 {
        format!("${amount:.4}")
    } else {
        format!("${amount:.2}")
    }
}

fn output_cell(line: Option<&str>) -> String {
    match line {
        Some(line) => serde_json::Value::from(collapse_single_line(line)).to_string(),
        None => OUTPUT_EMPTY.to_owned(),
    }
}

pub fn part_last(events: &[Event]) -> Option<(&Event, Option<&Event>)> {
    let index = events
        .iter()
        .rposition(|event| event.event == EVENT_START)?;
    let end = events[index..]
        .iter()
        .find(|event| event.event == EVENT_END);
    Some((&events[index], end))
}

pub fn frontier_movement(events: &[Event], running_until: Option<u64>) -> (u64, Option<u64>) {
    let mut accumulated: u64 = 0;
    let mut part_start: Option<u64> = None;
    let mut part_last_at: Option<u64> = None;
    let mut last_move: Option<u64> = None;
    for event in events {
        match event.event.as_str() {
            EVENT_START => {
                if let (Some(start), Some(last)) = (part_start, part_last_at) {
                    accumulated = accumulated.saturating_add(last.saturating_sub(start));
                }
                part_start = Some(event.at);
                part_last_at = Some(event.at);
            }
            EVENT_END => {
                if let Some(start) = part_start.take() {
                    accumulated = accumulated.saturating_add(event.at.saturating_sub(start));
                }
                part_last_at = None;
            }
            EVENT_RECORD | EVENT_RECORD_NONE | EVENT_FRONTIER | EVENT_CATALOG => {
                if let Some(start) = part_start {
                    last_move = Some(accumulated.saturating_add(event.at.saturating_sub(start)));
                    part_last_at = Some(event.at);
                }
            }
            other if !(other == EVENT_AGENT_REPLACED && !event.live) && part_start.is_some() => {
                part_last_at = Some(event.at);
            }
            _ => {}
        }
    }
    if let Some(start) = part_start {
        let end = match running_until {
            Some(until) => until,
            None => part_last_at.unwrap_or(start),
        };
        accumulated = accumulated.saturating_add(end.saturating_sub(start));
    }
    (accumulated, last_move)
}

fn read_events_streaming(run: &Path) -> Result<(u64, Vec<Event>), String> {
    let path = run.join(JOURNAL_FILE_NAME);
    if !path.exists() {
        return Err(format!(
            "{} never ran; start it with `smenos run`",
            run.display()
        ));
    }
    let mut parsed = Vec::new();
    let (complete_bytes, _) = visit_regular_lines_streaming(&path, |_, line| {
        let ev: Event = serde_json::from_str(line).map_err(|error| {
            format!(
                "{} has a line that is not an event: {error}",
                path.display()
            )
        })?;
        parsed.push(ev);
        Ok(())
    })?;
    Ok((complete_bytes, parsed))
}

pub fn events(run: &Path) -> Result<Vec<Event>, String> {
    read_events_streaming(run).map(|(_, parsed)| parsed)
}

fn expected_agent_legs(agents: u32, events: &[Event]) -> Vec<u64> {
    let mut legs = vec![1_u64; agents as usize];
    for event in events {
        if (event.event == EVENT_AGENT_REPLACED || event.event == EVENT_LEG_RESET)
            && let Some(agent) = event.agent
            && let Some(slot) = agent
                .checked_sub(1)
                .and_then(|index| legs.get_mut(index as usize))
        {
            *slot = event.leg.unwrap_or(slot.saturating_add(1));
        }
    }
    legs
}

enum RunState<'a> {
    Running,
    Draining,
    Ended {
        reason: &'a str,
        output_last_line: Option<&'a str>,
    },
    Crashed,
}

fn try_shared_lock(run: &Path) -> Result<Option<File>, String> {
    let dir = File::open(run).map_err(|error| format!("cannot open {}: {error}", run.display()))?;
    match dir.try_lock_shared() {
        Ok(()) => Ok(Some(dir)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => {
            Err(format!("cannot check lock on {}: {error}", run.display()))
        }
    }
}

struct StatusSnapshot {
    events: Vec<Event>,
    supervisor_alive: bool,
    judged: Vec<Judged>,
    journals: Vec<AgentJournal>,
    journal_errors: Vec<Option<String>>,
}

fn has_unflushed_result_event(judged: &[Judged], events: &[Event]) -> bool {
    let seen: HashSet<u64> = events
        .iter()
        .filter(|ev| ev.event == EVENT_RESULT || ev.event == EVENT_RETRACTED)
        .filter_map(|ev| ev.number)
        .collect();
    judged.iter().any(|res| !seen.contains(&res.number))
}

fn consistent_snapshot(run: &Path, agents: u32) -> Result<StatusSnapshot, String> {
    assert!(agents >= 1, "validated agents is at least one");
    let max_attempts = (agents as usize).saturating_add(1).saturating_mul(8);
    let mut last_snapshot: Option<StatusSnapshot> = None;
    for _ in 0..max_attempts {
        let (mut bytes_before, mut events) = read_events_streaming(run)?;
        let mut supervisor_alive = true;
        if let Some((_, None)) = part_last(&events)
            && let Some(shared_lock) = try_shared_lock(run)?
        {
            (bytes_before, events) = read_events_streaming(run)?;
            drop(shared_lock);
            supervisor_alive = false;
        }
        let expected_legs = expected_agent_legs(agents, &events);
        let mut journals = Vec::with_capacity(agents as usize);
        let mut journal_errors = Vec::with_capacity(agents as usize);
        let mut leg_changed = false;
        for (index, &expected_leg) in expected_legs.iter().enumerate() {
            let number = index as u32 + 1;
            let leg_before = read_session_leg(run, number)?;
            let mut journal = AgentJournal::new(
                run.join(AGENTS_DIRECTORY_NAME)
                    .join(number.to_string())
                    .join(AGENT_JOURNAL_FILE_NAME),
            );
            let slot_err = if leg_before.is_none_or(|dir_leg| dir_leg == expected_leg) {
                journal.read_for_status()?
            } else {
                None
            };
            let leg_after = read_session_leg(run, number)?;
            if leg_after != leg_before {
                leg_changed = true;
                break;
            }
            journals.push(journal);
            journal_errors.push(slot_err);
        }
        if leg_changed {
            continue;
        }
        let judged = results::read_all(run)?;
        let (bytes_after, events_after) = read_events_streaming(run)?;
        if bytes_after == bytes_before {
            if supervisor_alive && has_unflushed_result_event(&judged, &events) {
                let (_, reread_events) = read_events_streaming(run)?;
                events = reread_events;
            }
            return Ok(StatusSnapshot {
                events,
                supervisor_alive,
                judged,
                journals,
                journal_errors,
            });
        }
        last_snapshot = Some(StatusSnapshot {
            events: events_after,
            supervisor_alive,
            judged,
            journals,
            journal_errors,
        });
    }
    if let Some(snapshot) = last_snapshot {
        return Ok(snapshot);
    }
    Err(format!(
        "{} kept changing across {max_attempts} concurrent status reads; run `smenos status {}` again",
        run.join(JOURNAL_FILE_NAME).display(),
        run.display()
    ))
}

pub(crate) fn read_results_snapshot(run: &Path) -> Result<(Vec<Event>, bool, Vec<Judged>), String> {
    let max_attempts = 32_usize;
    let mut last_snapshot: Option<(Vec<Event>, bool, Vec<Judged>)> = None;
    for _ in 0..max_attempts {
        let (mut bytes_before, mut events) = read_events_streaming(run)?;
        let mut supervisor_alive = true;
        if let Some((_, None)) = part_last(&events)
            && let Some(shared_lock) = try_shared_lock(run)?
        {
            (bytes_before, events) = read_events_streaming(run)?;
            drop(shared_lock);
            supervisor_alive = false;
        }
        let judged = results::read_all(run)?;
        let (bytes_after, events_after) = read_events_streaming(run)?;
        if bytes_after == bytes_before {
            if supervisor_alive && has_unflushed_result_event(&judged, &events) {
                let (_, reread_events) = read_events_streaming(run)?;
                events = reread_events;
            }
            return Ok((events, supervisor_alive, judged));
        }
        last_snapshot = Some((events_after, supervisor_alive, judged));
    }
    if let Some(snapshot) = last_snapshot {
        return Ok(snapshot);
    }
    Err(format!(
        "{} kept changing across {max_attempts} concurrent reads; run `smenos results {}` again",
        run.join(JOURNAL_FILE_NAME).display(),
        run.display()
    ))
}

pub(crate) fn fold_judge_spend(
    run: &Path,
    events: &[Event],
    judged: &[Judged],
) -> Result<(Option<f64>, BTreeMap<u64, f64>), String> {
    let journal_path = run.join(JOURNAL_FILE_NAME);
    let mut total: Option<f64> = None;
    let mut by_id: BTreeMap<u64, f64> = BTreeMap::new();
    let mut pending_cmd: BTreeMap<u64, f64> = BTreeMap::new();
    let mut logged_results: HashSet<u64> = HashSet::new();

    let mut commit_spend =
        |number: Option<u64>, dollars: f64, ev_name: &str| -> Result<(), String> {
            if !dollars.is_finite() || dollars < 0.0 {
                return Err(format!(
                    "{} has a {ev_name} event with invalid judge_spend_dollars {dollars}",
                    journal_path.display()
                ));
            }
            let next = total.unwrap_or(0.0) + dollars;
            if !next.is_finite() {
                return Err(format!(
                    "{} has overflowing judge_spend_dollars total",
                    journal_path.display()
                ));
            }
            total = Some(next);
            if let Some(id) = number {
                let entry = by_id.entry(id).or_insert(0.0);
                let next_id = *entry + dollars;
                if !next_id.is_finite() {
                    return Err(format!(
                        "{} has overflowing judge_spend_dollars for submission {id}",
                        journal_path.display()
                    ));
                }
                *entry = next_id;
            }
            Ok(())
        };

    for event in events {
        match event.event.as_str() {
            EVENT_START => {
                for (id, dollars) in std::mem::take(&mut pending_cmd) {
                    commit_spend(Some(id), dollars, EVENT_JUDGE_COMMAND)?;
                }
            }
            EVENT_JUDGE_COMMAND => {
                if let Some(dollars) = event.judge_spend_dollars {
                    if !dollars.is_finite() || dollars < 0.0 {
                        return Err(format!(
                            "{} has a {EVENT_JUDGE_COMMAND} event with invalid judge_spend_dollars {dollars}",
                            journal_path.display()
                        ));
                    }
                    if let Some(number) = event.number {
                        pending_cmd.insert(number, dollars);
                    }
                }
            }
            EVENT_RECHECK => {
                if let Some(dollars) = event.command_spend_dollars {
                    if !dollars.is_finite() || dollars < 0.0 {
                        return Err(format!(
                            "{} has a {EVENT_RECHECK} event with invalid command_spend_dollars {dollars}",
                            journal_path.display()
                        ));
                    }
                    if let Some(number) = event.number {
                        pending_cmd.entry(number).or_insert(dollars);
                    }
                }
            }
            EVENT_RESULT => {
                if let Some(number) = event.number {
                    logged_results.insert(number);
                    pending_cmd.remove(&number);
                }
                if let Some(dollars) = event.judge_spend_dollars {
                    commit_spend(event.number, dollars, EVENT_RESULT)?;
                }
            }
            EVENT_RETRACTED => {
                if let Some(number) = event.number {
                    logged_results.insert(number);
                }
            }
            _ => {}
        }
    }
    for res in judged {
        if !logged_results.contains(&res.number)
            && let Some(dollars) = results::read_unlogged_result_spend(run, res.agent, res.number)?
        {
            pending_cmd.remove(&res.number);
            commit_spend(Some(res.number), dollars, EVENT_RESULT)?;
        }
    }
    for (id, dollars) in pending_cmd {
        commit_spend(Some(id), dollars, EVENT_JUDGE_COMMAND)?;
    }
    Ok((total, by_id))
}

pub fn print_cli(run_raw: &str, arguments: &[String]) -> Result<(), String> {
    let run = canonicalize_run_cli(run_raw)?;
    let mut json_mode = false;
    for arg in arguments {
        if arg == "--json" {
            if json_mode {
                return Err("--json was given more than once".to_owned());
            }
            json_mode = true;
        } else if arg.starts_with("--") {
            return Err(format!("unknown flag {arg:?}; use `{STATUS_USAGE}`"));
        } else {
            return Err(format!("unexpected argument {arg:?}; use `{STATUS_USAGE}`"));
        }
    }
    print_with_format(&run, json_mode)
}

fn print_with_format(run: &Path, json_mode: bool) -> Result<(), String> {
    let config = Config::read(run)?;
    let package = Package::read(&config.package)?;
    let StatusSnapshot {
        events,
        supervisor_alive,
        judged,
        journals,
        journal_errors,
    } = consistent_snapshot(run, config.agents)?;
    results::check_objective(&judged, &package.judge.objective)?;
    let Some(start_index) = events.iter().rposition(|event| event.event == EVENT_START) else {
        return Err(format!(
            "{} has no start event",
            run.join(JOURNAL_FILE_NAME).display()
        ));
    };
    let latest_part = &events[start_index..];
    let started = &latest_part[0];
    let end = latest_part.iter().find(|event| event.event == EVENT_END);
    let run_state = match end {
        Some(end) => {
            let Some(reason) = end.reason.as_deref() else {
                return Err(format!(
                    "{} has an end event without a reason",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            };
            RunState::Ended {
                reason,
                output_last_line: end.output_last_line.as_deref(),
            }
        }
        None if !supervisor_alive => RunState::Crashed,
        None if started.drain => RunState::Draining,
        None => RunState::Running,
    };
    let is_live = matches!(run_state, RunState::Running | RunState::Draining);
    let mut effective_ends_at = started.ends_at;
    let mut effective_budget = started.budget_dollars;
    for event in &latest_part[1..] {
        if event.event == EVENT_END {
            break;
        }
        if event.event == EVENT_RUN_EXTENDED {
            if let Some(ends_at) = event.ends_at {
                effective_ends_at = Some(ends_at);
            }
            if let Some(budget) = event.budget_dollars {
                effective_budget = Some(budget);
            }
        }
    }
    let effective_minutes = effective_ends_at
        .map(|ends_at| ends_at.saturating_sub(started.at) as f64 / SECONDS_PER_MINUTE as f64)
        .unwrap_or(config.minutes);
    let effective_budget = effective_budget.unwrap_or(config.budget_dollars);
    let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        unreachable!("the clock is after 1970");
    };
    let until = match run_state {
        RunState::Ended { .. } => {
            let Some(end) = end else {
                unreachable!("ended run has an end event");
            };
            end.at
        }
        RunState::Running | RunState::Draining => now.as_secs(),
        RunState::Crashed => latest_part
            .iter()
            .rfind(|event| !(event.event == EVENT_AGENT_REPLACED && !event.live))
            .map_or(started.at, |event| event.at),
    };
    let window_secs = config.restart_window().as_secs_f64();
    let mut rows: Vec<AgentRow> = (1..=config.agents)
        .map(|number| AgentRow::new(config.model_for_agent(number).to_owned()))
        .collect();
    for event in &events {
        if event.event == EVENT_START {
            for (index, row) in rows.iter_mut().enumerate() {
                row.role = event
                    .roles
                    .as_ref()
                    .and_then(|roles| roles.get(index))
                    .cloned();
                row.restarts = 0;
                row.restart_ats.clear();
                row.last_start_at = None;
                row.state = if event.drain {
                    AgentState::NotStarted
                } else {
                    AgentState::Running
                };
            }
            if let Some(epochs) = &event.agent_epochs {
                for epoch in epochs {
                    if let Some(row) = epoch
                        .agent
                        .checked_sub(1)
                        .and_then(|index| rows.get_mut(index as usize))
                    {
                        row.model = epoch.model.clone();
                    }
                }
            }
        }
        if event.event == EVENT_AGENT_QUIESCED {
            let Some(agent) = event.agent else {
                return Err(format!(
                    "{} has an {EVENT_AGENT_QUIESCED} event without an agent",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            };
            if agent == 0 {
                return Err(format!(
                    "{} has an {EVENT_AGENT_QUIESCED} event for agent 0; agent numbers start at 1",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            }
            if event
                .reason
                .as_deref()
                .is_none_or(|reason| reason.trim().is_empty())
            {
                return Err(format!(
                    "{} has an {EVENT_AGENT_QUIESCED} event without a reason",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            }
        }
        let Some(agent) = event.agent else {
            continue;
        };
        let Some(row) = agent
            .checked_sub(1)
            .and_then(|index| rows.get_mut(index as usize))
        else {
            continue;
        };
        match (event.event.as_str(), event.then.as_deref()) {
            (EVENT_AGENT_REPLACED, _) => {
                if let Some(role) = &event.role {
                    row.role = Some(role.clone());
                }
                if let Some(epoch) = &event.new_epoch {
                    row.model = epoch.model.clone();
                }
                row.leg = event.leg.unwrap_or(row.leg.saturating_add(1));
                if event.live {
                    row.restarts = 0;
                    row.restart_ats.clear();
                    row.last_start_at = None;
                    row.state = AgentState::NotStarted;
                }
            }
            (EVENT_LEG_RESET, _) => {
                row.leg = event.leg.unwrap_or(row.leg.saturating_add(1));
                row.leg_resets = row.leg_resets.saturating_add(1);
                row.restarts = 0;
                row.restart_ats.clear();
                row.last_start_at = None;
                row.state = AgentState::NotStarted;
            }
            (EVENT_AGENT_WAITING_CAP, _) => {
                let reason = event
                    .reason
                    .clone()
                    .filter(|text| !text.trim().is_empty())
                    .unwrap_or_else(|| "leg_cap".to_owned());
                row.state = AgentState::WaitingCapReset { reason };
            }
            (EVENT_AGENT_MODIFIED, _) => {
                if let Some(role) = &event.role {
                    row.role = Some(role.clone());
                }
                if let Some(model) = &event.model {
                    row.model = model.clone();
                } else if let Some(epoch) = &event.agent_epoch {
                    row.model = epoch.model.clone();
                }
                if event.restarted == Some(true) {
                    row.restarts = 0;
                    row.restart_ats.clear();
                }
            }
            (EVENT_AGENT_START, _) => {
                row.starts += 1;
                row.last_start_at = Some(event.at);
                row.state = AgentState::Running;
            }
            (EVENT_AGENT_FINISHED, _) => {
                row.state = AgentState::Terminal {
                    state: EXIT_FINISHED.to_owned(),
                    output: OutputDisplay::NotShown,
                };
            }
            (EVENT_AGENT_QUIESCED, _) => {
                let Some(reason) = event.reason.as_deref() else {
                    unreachable!("validated agent_quiesced event has a reason");
                };
                let output = match event.output_last_line.as_deref() {
                    Some(line) => OutputDisplay::from_line(Some(line)),
                    None => match &row.state {
                        AgentState::Terminal { output, .. }
                            if event.triggered_by == Some(agent) =>
                        {
                            output.clone()
                        }
                        _ => OutputDisplay::NotShown,
                    },
                };
                row.state = AgentState::Quiesced {
                    reason: reason.to_owned(),
                    output,
                };
            }
            (EVENT_AGENT_EXIT, Some(then)) => {
                if then == EXIT_RESTART {
                    row.restarts += 1;
                    row.restart_ats.push_back(event.at);
                    if let Some(window) = event.window_restarts {
                        while (row.restart_ats.len() as u64) > window {
                            row.restart_ats.pop_front();
                        }
                    }
                }
                let how = match (event.exit, event.signal) {
                    (Some(code), _) => format!("exit {code}"),
                    (None, Some(signal)) => format!("signal {signal}"),
                    (None, None) if event.reason.as_deref() == Some(SESSION_FAULT_REASON) => {
                        "session fault".to_owned()
                    }
                    (None, None) => "no status".to_owned(),
                };
                let output = match then {
                    EXIT_CONTINUE | EXIT_FINISHED => OutputDisplay::NotShown,
                    _ => OutputDisplay::from_line(event.output_last_line.as_deref()),
                };
                row.state = match then {
                    EXIT_CONTINUE => AgentState::PendingContinue { how, output },
                    EXIT_RESTART => AgentState::PendingRestart { how, output },
                    EXIT_ENDED => {
                        let window = event.window_restarts.unwrap_or_else(|| {
                            window_count(&row.restart_ats, event.at, window_secs)
                        });
                        let state = if row.restarts > window {
                            format!(
                                "ended: {how} after {window} restarts in window ({} total)",
                                row.restarts
                            )
                        } else {
                            format!("ended: {how} after {window} restarts")
                        };
                        AgentState::Terminal { state, output }
                    }
                    EXIT_REJECTED => AgentState::Terminal {
                        state: "ended: rejected".to_owned(),
                        output,
                    },
                    EXIT_USAGE_LIMIT => AgentState::Terminal {
                        state: "ended: usage limit".to_owned(),
                        output,
                    },
                    EXIT_FINISHED => AgentState::Terminal {
                        state: EXIT_FINISHED.to_owned(),
                        output,
                    },
                    other => AgentState::Terminal {
                        state: format!("{other} after {how}"),
                        output,
                    },
                };
            }
            _ => {}
        }
    }
    let judged_numbers: HashSet<u64> = judged.iter().map(|result| result.number).collect();
    let mut seen_submissions: HashSet<u64> = HashSet::new();
    let mut pending: usize = 0;
    for event in &events {
        if event.event == EVENT_SUBMISSION {
            let (Some(number), Some(_)) = (event.number, event.agent) else {
                return Err(format!(
                    "{} has a submission event without a number or an agent",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            };
            if number == 0 {
                return Err(format!(
                    "{} has a submission event with number 0; submission numbers start at 1",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            }
            if !seen_submissions.insert(number) {
                return Err(format!(
                    "{} has duplicate submission event for number {number}; remove the duplicate event",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            }
            let (Some(leg), Some(leg_number)) = (event.leg, event.leg_number) else {
                return Err(format!(
                    "{} has a submission event for number {number} without leg or leg_number",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            };
            if leg == 0 || leg_number == 0 {
                return Err(format!(
                    "{} has a submission event for number {number} with zero leg or leg_number; leg and leg_number start at 1",
                    run.join(JOURNAL_FILE_NAME).display()
                ));
            }
            if !judged_numbers.contains(&number) {
                pending += 1;
            }
        }
    }
    let global_frontier = results::frontier(&judged, &package.judge.objective);
    let stall_threshold = config
        .agent
        .get(BASH_TIMEOUT_SECONDS_MAX_KEY)
        .and_then(serde_json::Value::as_u64)
        .zip(
            config
                .agent
                .get(MODEL_CALL_SECONDS_MAX_KEY)
                .and_then(serde_json::Value::as_u64),
        )
        .map(|(bash_max, model_max)| bash_max.saturating_add(model_max));
    let (judge_spend_total, _) = fold_judge_spend(run, &events, &judged)?;
    let referee_spend = referee_spend_total(run, &events)?;
    let mut spend_total = referee_spend;
    let mut submissions = 0;
    let mut valid_count = 0;
    let mut withdrawn_count = 0;
    let mut invalid_count = 0;
    let mut retracted_count = 0;
    let mut failure_reasons: BTreeMap<&'static str, usize> = BTreeMap::new();
    let header = match &package.judge.objective {
        Objective::SingleDirection { .. } => {
            "agent\trole\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput"
        }
        Objective::ParetoFrontier { .. } => {
            "agent\trole\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput"
        }
        Objective::Catalog => {
            "agent\trole\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfindings\tidle\toutput"
        }
    };
    let mut lines = vec![header.to_owned()];
    let mut json_agents: Vec<Value> = Vec::with_capacity(config.agents as usize);
    for (((number, row), journal), slot_journal_err) in (1..=config.agents)
        .zip(&rows)
        .zip(&journals)
        .zip(&journal_errors)
    {
        let prices = config.prices_for_agent(number);
        let spend_state = agent_spend_state(run, &events, number)?;
        let spend = spend_state.total_dollars(journal.tokens(), prices, number)?;
        spend_total = add_finite_dollars(spend_total, spend, "total run spend")?;
        let own: Vec<_> = judged
            .iter()
            .filter(|result| result.agent == Some(number))
            .collect();
        submissions += own.len();
        let mut own_valid = 0_usize;
        for result in &own {
            match result.verdict {
                Verdict::Valid { .. } => {
                    valid_count += 1;
                    own_valid += 1;
                }
                Verdict::Withdrawn { .. } => withdrawn_count += 1,
                Verdict::Invalid { failure_reason, .. } => {
                    invalid_count += 1;
                    *failure_reasons.entry(failure_reason.as_str()).or_insert(0) += 1;
                }
                Verdict::Retracted { .. } => retracted_count += 1,
            }
        }
        let role = row.role.as_deref().unwrap_or("-");
        let (state, output_display) = match (&row.state, is_live) {
            (AgentState::Terminal { state, output }, _) => (state.clone(), output),
            (AgentState::Quiesced { reason, output }, _) => {
                (format!("quiesced ({reason})"), output)
            }
            (AgentState::WaitingCapReset { reason }, true) => (
                format!("waiting reset ({reason})"),
                &OutputDisplay::NotShown,
            ),
            (AgentState::WaitingCapReset { .. } | AgentState::NotStarted, _) => {
                ("stopped".to_owned(), &OutputDisplay::NotShown)
            }
            (AgentState::PendingContinue { how, output }, true) => {
                (format!("starting after {how}"), output)
            }
            (AgentState::PendingRestart { how, output }, true) => {
                let window = window_count(&row.restart_ats, now.as_secs(), window_secs);
                let suffix = live_restart_suffix(window, row.restarts, config.restarts_max);
                (format!("starting after {how}{suffix}"), output)
            }
            (AgentState::PendingRestart { output, .. }, false) => ("stopped".to_owned(), output),
            (AgentState::PendingContinue { .. } | AgentState::Running, false) => {
                ("stopped".to_owned(), &OutputDisplay::NotShown)
            }
            (AgentState::Running, true) => {
                let state = if row.restarts > 0 {
                    let window = window_count(&row.restart_ats, now.as_secs(), window_secs);
                    let suffix = live_restart_suffix(window, row.restarts, config.restarts_max);
                    format!("running{suffix}")
                } else {
                    "running".to_owned()
                };
                (state, &OutputDisplay::NotShown)
            }
        };
        let idle_seconds_opt = if matches!((&row.state, is_live), (AgentState::Running, true)) {
            let floor = row.last_start_at.unwrap_or(started.at);
            let last_activity = journal.last_at.map_or(floor, |at| at.max(floor));
            Some(now.as_secs().saturating_sub(last_activity))
        } else {
            None
        };
        let idle = match idle_seconds_opt {
            Some(idle_secs) => {
                let idle_mins = idle_secs / SECONDS_PER_MINUTE;
                if stall_threshold.is_some_and(|threshold| idle_secs > threshold) {
                    format!("{idle_mins}m (stalled)")
                } else {
                    format!("{idle_mins}m")
                }
            }
            None => OUTPUT_NOT_SHOWN.to_owned(),
        };
        let last_event = journal.last_event.clone().or_else(|| {
            events
                .iter()
                .rfind(|ev| ev.agent == Some(number))
                .map(|ev| ev.event.clone())
        });
        let (standing, standing_json) = match &package.judge.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => {
                let best = results::record(own.iter().copied(), *direction, *min_delta)
                    .and_then(|result| result.measure());
                (best.map_or("-".to_owned(), format_measure), json!(best))
            }
            Objective::ParetoFrontier { .. } | Objective::Catalog => {
                let count = global_frontier
                    .iter()
                    .filter(|result| result.agent == Some(number))
                    .count();
                let label = if count == 0 {
                    "-".to_owned()
                } else {
                    count.to_string()
                };
                (label, json!(count))
            }
        };
        let journal_err_display = slot_journal_err
            .as_deref()
            .map(|msg| OutputDisplay::from_line(Some(msg)));
        let effective_output = match &journal_err_display {
            Some(err_disp) => err_disp,
            None => output_display,
        };
        if json_mode {
            json_agents.push(json!({
                "id": number,
                "role": row.role,
                "model": row.model,
                "state": state,
                "leg": row.leg,
                "calls": journal.tool_calls,
                "spend_dollars": spend,
                "submissions": own.len(),
                "valid": own_valid,
                "standing": standing_json,
                "idle_seconds": idle_seconds_opt,
                "restarts": row.restarts,
                "last_event": last_event,
                "output": effective_output.json(),
            }));
        } else {
            lines.push(format!(
                "{number}\t{role}\t{}\t{state}\t{}\t${spend:.2}\t{}\t{own_valid}\t{standing}\t{idle}\t{}",
                row.model,
                row.starts,
                own.len(),
                effective_output.human(),
            ));
        }
    }
    assert_eq!(
        valid_count + withdrawn_count + invalid_count + retracted_count,
        submissions,
        "settled agent submissions partition into valid, withdrawn, invalid and retracted"
    );
    let part_num = started.part.unwrap_or_else(|| {
        events
            .iter()
            .filter(|event| event.event == EVENT_START)
            .count() as u64
    });
    let part_elapsed_seconds = until.saturating_sub(started.at);
    let part_limit_seconds = (!started.drain).then(|| {
        effective_ends_at
            .map(|ends_at| ends_at.saturating_sub(started.at))
            .unwrap_or_else(|| (config.minutes * SECONDS_PER_MINUTE as f64).round() as u64)
    });
    let remaining_seconds = (is_live && !started.drain).then(|| {
        effective_ends_at.map_or_else(
            || {
                part_limit_seconds
                    .unwrap_or(0)
                    .saturating_sub(part_elapsed_seconds)
            },
            |ends_at| ends_at.saturating_sub(until),
        )
    });
    let (active_secs, last_move_secs) = frontier_movement(&events, is_live.then_some(until));
    if json_mode {
        let (state_label, ended_reason, last_error) = match run_state {
            RunState::Running => ("running", None, None),
            RunState::Draining => ("draining", None, None),
            RunState::Ended {
                reason,
                output_last_line,
            } => (
                "ended",
                Some(reason),
                output_last_line
                    .map(collapse_single_line)
                    .filter(|line| !line.is_empty()),
            ),
            RunState::Crashed => ("crashed", None, None),
        };
        let objective_json = match &package.judge.objective {
            Objective::SingleDirection { direction, .. } => {
                let dir_label = match direction {
                    Direction::Higher => "higher",
                    Direction::Lower => "lower",
                };
                let record_val = global_frontier.first().map(|result| {
                    json!({
                        "number": result.number,
                        "agent": author(result.agent),
                        "measure": result.measure(),
                    })
                });
                json!({
                    "kind": "single-direction",
                    "direction": dir_label,
                    "record": record_val,
                })
            }
            Objective::ParetoFrontier { .. } => {
                let entries: Vec<Value> = global_frontier
                    .iter()
                    .map(|result| {
                        let Some(metrics) = result.metrics() else {
                            unreachable!("a frontier result has metrics");
                        };
                        json!({
                            "id": result.number,
                            "metrics": metrics,
                        })
                    })
                    .collect();
                json!({
                    "kind": "pareto-frontier",
                    "frontier_count": entries.len(),
                    "frontier": entries,
                })
            }
            Objective::Catalog => {
                let entries: Vec<Value> = global_frontier
                    .iter()
                    .map(|result| {
                        let Some((dedup_key, tags)) = result.finding() else {
                            unreachable!("a catalog result has a finding");
                        };
                        json!({
                            "id": result.number,
                            "dedup_key": dedup_key,
                            "tags": tags,
                        })
                    })
                    .collect();
                json!({
                    "kind": "catalog",
                    "catalog_count": entries.len(),
                    "catalog": entries,
                })
            }
        };
        let mut root = Map::new();
        root.insert("state".to_owned(), json!(state_label));
        if let Some(reason) = ended_reason {
            root.insert("ended_reason".to_owned(), json!(reason));
        }
        if let Some(error) = last_error {
            root.insert("last_error".to_owned(), json!(error));
        }
        root.insert("part".to_owned(), json!(part_num));
        root.insert("elapsed_seconds".to_owned(), json!(part_elapsed_seconds));
        root.insert(
            "part_elapsed_seconds".to_owned(),
            json!(part_elapsed_seconds),
        );
        root.insert("total_elapsed_seconds".to_owned(), json!(active_secs));
        root.insert("part_limit_seconds".to_owned(), json!(part_limit_seconds));
        if let Some(remaining) = remaining_seconds {
            root.insert("remaining_seconds".to_owned(), json!(remaining));
        }
        root.insert("spend_dollars".to_owned(), json!(spend_total));
        root.insert("budget_dollars".to_owned(), json!(effective_budget));
        root.insert("referee_spend_dollars".to_owned(), json!(referee_spend));
        root.insert(
            "judge_spend_dollars".to_owned(),
            json!(judge_spend_total.unwrap_or(0.0)),
        );
        root.insert("objective".to_owned(), objective_json);
        root.insert(
            "submissions".to_owned(),
            json!({
                "total": submissions + pending,
                "settled": submissions,
                "pending": pending,
                "valid": valid_count,
                "invalid": invalid_count,
                "withdrawn": withdrawn_count,
                "retracted": retracted_count,
                "failure_reasons": failure_reasons,
            }),
        );
        root.insert("agents".to_owned(), Value::Array(json_agents));
        let Ok(rendered) = serde_json::to_string(&Value::Object(root)) else {
            unreachable!("status JSON object serializes");
        };
        println!("{rendered}");
        return Ok(());
    }
    let state = match run_state {
        RunState::Ended {
            reason: reason @ (EXIT_USAGE_LIMIT | EXIT_JUDGE_USAGE_LIMIT),
            output_last_line,
        } => format!("ended: {reason}\t{}", output_cell(output_last_line)),
        RunState::Ended { reason, .. } => format!("ended: {reason}"),
        RunState::Draining => "draining".to_owned(),
        RunState::Running => "running".to_owned(),
        RunState::Crashed => "crashed".to_owned(),
    };
    println!("run\t{state}");
    if started.drain {
        if part_num > 1 {
            println!(
                "time\tpart {part_num} · {:.1} min (total {:.1} min)",
                part_elapsed_seconds as f64 / SECONDS_PER_MINUTE as f64,
                active_secs as f64 / SECONDS_PER_MINUTE as f64,
            );
        } else {
            println!(
                "time\t{:.1} min",
                part_elapsed_seconds as f64 / SECONDS_PER_MINUTE as f64,
            );
        }
    } else if part_num > 1 {
        println!(
            "time\tpart {part_num} · {:.1} / {:.1} min (total {:.1} min)",
            part_elapsed_seconds as f64 / SECONDS_PER_MINUTE as f64,
            effective_minutes,
            active_secs as f64 / SECONDS_PER_MINUTE as f64,
        );
    } else {
        println!(
            "time\t{:.1} / {:.1} min",
            part_elapsed_seconds as f64 / SECONDS_PER_MINUTE as f64,
            effective_minutes
        );
    }
    println!("spend\t${spend_total:.2} / ${effective_budget:.2}");
    if let Some(judge_spend) = judge_spend_total {
        println!("judge_spend\t{}", format_sub_cent_dollars(judge_spend));
    }
    if referee_spend > 0.0 {
        println!("referee_spend\t{}", format_sub_cent_dollars(referee_spend));
    }
    let total_leg_resets: u64 = rows.iter().map(|row| row.leg_resets).sum();
    if config.relay.is_some() || total_leg_resets > 0 {
        let per_agent: Vec<String> = (1..=config.agents)
            .zip(&rows)
            .map(|(number, row)| format!("agent {number}: leg {}", row.leg))
            .collect();
        let reset_label = if total_leg_resets == 1 {
            "1 reset".to_owned()
        } else {
            format!("{total_leg_resets} resets")
        };
        println!("legs\t{} ({reset_label})", per_agent.join(", "));
    }
    let mut quiesced_by_reason: BTreeMap<&str, Vec<u32>> = BTreeMap::new();
    for (number, row) in (1..=config.agents).zip(&rows) {
        if let AgentState::Quiesced { reason, .. } = &row.state {
            quiesced_by_reason
                .entry(reason.as_str())
                .or_default()
                .push(number);
        }
    }
    let quiesced_total: usize = quiesced_by_reason.values().map(Vec::len).sum();
    if quiesced_total > 0 {
        let details: Vec<String> = quiesced_by_reason
            .iter()
            .map(|(reason, agents)| {
                if agents.len() == 1 {
                    format!("{reason}: agent {}", agents[0])
                } else {
                    let list = agents
                        .iter()
                        .map(u32::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("{reason}: agents {list}")
                }
            })
            .collect();
        println!("quiesced\t{quiesced_total} ({})", details.join("; "));
    }
    let mut summary_parts = Vec::new();
    if pending > 0 {
        summary_parts.push(format!("{pending} pending"));
    }
    if retracted_count > 0 {
        summary_parts.push(format!("{retracted_count} retracted"));
    }
    if let Some(failures) =
        results::format_non_rejected_failures(judged.iter().filter(|result| result.agent.is_some()))
    {
        summary_parts.push(failures);
    }
    if summary_parts.is_empty() {
        println!("submissions\t{submissions}");
    } else {
        println!("submissions\t{submissions} ({})", summary_parts.join("; "));
    }
    match &package.judge.objective {
        Objective::SingleDirection { .. } => {
            let record = match global_frontier.first() {
                Some(result) => format!(
                    "result {}, agent {}, measure {}",
                    result.number,
                    author(result.agent),
                    result.measure().map_or("-".to_owned(), format_measure)
                ),
                None => "none".to_owned(),
            };
            println!("record\t{record}");
        }
        Objective::ParetoFrontier { .. } => {
            if global_frontier.is_empty() {
                println!("frontier\tnone");
            } else {
                for result in &global_frontier {
                    let Some(metrics) = result.metrics() else {
                        unreachable!("a frontier result has metrics");
                    };
                    let formatted = metrics
                        .iter()
                        .map(|(name, value)| format!("{name}={}", format_measure(*value)))
                        .collect::<Vec<_>>()
                        .join(" ");
                    println!(
                        "frontier\tresult {}, agent {}, {formatted}",
                        result.number,
                        author(result.agent),
                    );
                }
            }
        }
        Objective::Catalog => {
            if global_frontier.is_empty() {
                println!("findings\tnone");
            } else {
                match results::format_tag_counts(global_frontier.iter().copied()) {
                    Some(summary) => println!("findings\t{} ({summary})", global_frontier.len()),
                    None => println!("findings\t{}", global_frontier.len()),
                }
                let older = global_frontier
                    .len()
                    .saturating_sub(results::DEFAULT_STATUS_FINDINGS);
                for result in &global_frontier[older..] {
                    let Some((dedup_key, tags)) = result.finding() else {
                        unreachable!("a catalog result has a finding");
                    };
                    if tags.is_empty() {
                        println!(
                            "finding\tresult {}, agent {}, {dedup_key}",
                            result.number,
                            author(result.agent),
                        );
                    } else {
                        println!(
                            "finding\tresult {}, agent {}, {dedup_key}, {}",
                            result.number,
                            author(result.agent),
                            results::format_tags(tags),
                        );
                    }
                }
                if older > 0 {
                    println!("findings_folded\t{older} older");
                }
            }
        }
    }
    let last_move = match last_move_secs {
        Some(moved) => format!(
            "{}m ago",
            active_secs.saturating_sub(moved) / SECONDS_PER_MINUTE
        ),
        None => "none".to_owned(),
    };
    println!("last_move\t{last_move}");
    println!("{}", lines.join("\n"));
    Ok(())
}

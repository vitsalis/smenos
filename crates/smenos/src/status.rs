use crate::cli::STATUS_USAGE;
use crate::config::{
    AGENTS_DIRECTORY_NAME, Config, DEFAULT_MODEL_CALL_SECONDS_MAX, DEFAULT_RESTARTS_MAX, Direction,
    JOURNAL_FILE_NAME, MIN_BASH_TIMEOUT_SECONDS_MAX, Objective, Package, RESTART_WINDOW,
};
use crate::events::{
    EVENT_AGENT_QUIESCED, EVENT_JUDGE_COMMAND, EVENT_RECHECK, EVENT_RESULT, EXIT_CONTINUE,
    EXIT_ENDED, EXIT_FINISHED, EXIT_JUDGE_USAGE_LIMIT, EXIT_REJECTED, EXIT_RESTART,
    EXIT_USAGE_LIMIT, JournalRecord, RunEvent, SESSION_FAULT_REASON, part_last,
    read_events_streaming, since_epoch, validate_submission_event,
};
use crate::results::{self, Judged, Verdict, author};
use crate::session_dir::{
    AGENT_JOURNAL_FILE_NAME, SessionLegMarker, read_session_leg, try_shared_lock,
};
use crate::spend::{AgentJournal, add_finite_dollars, agent_spend_state, referee_spend_total};
use crate::supervise::canonicalize_run_cli;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::path::Path;

const SECONDS_PER_MINUTE: u64 = 60;
const OUTPUT_NOT_SHOWN: &str = "-";
const OUTPUT_EMPTY: &str = "none";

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
    name: Option<String>,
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
            name: None,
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

pub fn frontier_movement(
    events: &[JournalRecord],
    running_until: Option<u64>,
) -> (u64, Option<u64>) {
    let mut accumulated: u64 = 0;
    let mut part_start: Option<u64> = None;
    let mut part_last_at: Option<u64> = None;
    let mut last_move: Option<u64> = None;
    for rec in events {
        match &rec.event {
            RunEvent::Start { .. } => {
                if let (Some(start), Some(last)) = (part_start, part_last_at) {
                    accumulated = accumulated.saturating_add(last.saturating_sub(start));
                }
                part_start = Some(rec.at);
                part_last_at = Some(rec.at);
            }
            RunEvent::End { .. } => {
                if let Some(start) = part_start.take() {
                    accumulated = accumulated.saturating_add(rec.at.saturating_sub(start));
                }
                part_last_at = None;
            }
            RunEvent::Record { .. }
            | RunEvent::RecordNone
            | RunEvent::Frontier { .. }
            | RunEvent::Catalog { .. } => {
                if let Some(start) = part_start {
                    last_move = Some(accumulated.saturating_add(rec.at.saturating_sub(start)));
                    part_last_at = Some(rec.at);
                }
            }
            other if !other.is_offline_replace() && part_start.is_some() => {
                part_last_at = Some(rec.at);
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

fn expected_agent_legs(agents: u32, events: &[JournalRecord]) -> Vec<u64> {
    let mut legs = vec![1_u64; agents as usize];
    for rec in events {
        match &rec.event {
            RunEvent::AgentReplaced { agent, leg, .. } | RunEvent::LegReset { agent, leg, .. } => {
                if let Some(slot) = agent
                    .checked_sub(1)
                    .and_then(|index| legs.get_mut(index as usize))
                {
                    *slot = *leg;
                }
            }
            _ => {}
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

struct StatusSnapshot {
    events: Vec<JournalRecord>,
    supervisor_alive: bool,
    judged: Vec<Judged>,
    journals: Vec<AgentJournal>,
    journal_errors: Vec<Option<String>>,
}

fn has_unflushed_result_event(judged: &[Judged], events: &[JournalRecord]) -> bool {
    let seen: HashSet<u64> = events
        .iter()
        .filter_map(|rec| match &rec.event {
            RunEvent::Result { number, .. } | RunEvent::Retracted { number, .. } => Some(*number),
            _ => None,
        })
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
            let slot_err =
                if leg_before.is_none_or(|marker| marker == SessionLegMarker::Leg(expected_leg)) {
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

pub(crate) fn read_results_snapshot(
    run: &Path,
) -> Result<(Vec<JournalRecord>, bool, Vec<Judged>), String> {
    let max_attempts = 32_usize;
    let mut last_snapshot: Option<(Vec<JournalRecord>, bool, Vec<Judged>)> = None;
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
    events: &[JournalRecord],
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

    for rec in events {
        match &rec.event {
            RunEvent::Start { .. } => {
                for (id, dollars) in std::mem::take(&mut pending_cmd) {
                    commit_spend(Some(id), dollars, EVENT_JUDGE_COMMAND)?;
                }
            }
            RunEvent::JudgeCommand {
                number,
                judge_spend_dollars: dollars,
            } => {
                if !dollars.is_finite() || *dollars < 0.0 {
                    return Err(format!(
                        "{} has a {EVENT_JUDGE_COMMAND} event with invalid judge_spend_dollars {dollars}",
                        journal_path.display()
                    ));
                }
                pending_cmd.insert(*number, *dollars);
            }
            RunEvent::Recheck {
                number,
                command_spend_dollars: Some(dollars),
                ..
            } => {
                if !dollars.is_finite() || *dollars < 0.0 {
                    return Err(format!(
                        "{} has a {EVENT_RECHECK} event with invalid command_spend_dollars {dollars}",
                        journal_path.display()
                    ));
                }
                pending_cmd.entry(*number).or_insert(*dollars);
            }
            RunEvent::Result {
                number,
                judge_spend_dollars,
                ..
            } => {
                logged_results.insert(*number);
                pending_cmd.remove(number);
                if let Some(dollars) = judge_spend_dollars {
                    commit_spend(Some(*number), *dollars, EVENT_RESULT)?;
                }
            }
            RunEvent::Retracted { number, .. } => {
                logged_results.insert(*number);
            }
            _ => {}
        }
    }
    for res in judged {
        if !logged_results.contains(&res.number)
            && let Some(dollars) =
                results::read_unlogged_result_spend(run, res.agent(), res.number)?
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
    let journal_path = run.join(JOURNAL_FILE_NAME);
    results::check_objective(&judged, &package.judge.objective)?;
    let Some(start_index) = events
        .iter()
        .rposition(|rec| matches!(rec.event, RunEvent::Start { .. }))
    else {
        return Err(format!("{} has no start event", journal_path.display()));
    };
    let latest_part = &events[start_index..];
    let started_at = latest_part[0].at;
    let RunEvent::Start {
        part: started_part,
        ends_at: started_ends_at,
        budget_dollars: started_budget,
        drain: started_drain,
        ..
    } = &latest_part[0].event
    else {
        unreachable!("start_index points to a Start event");
    };
    let end_rec = latest_part
        .iter()
        .find(|rec| matches!(rec.event, RunEvent::End { .. }));
    let run_state = match end_rec {
        Some(rec) => {
            let RunEvent::End {
                reason,
                output_last_line,
                ..
            } = &rec.event
            else {
                unreachable!("end_rec points to an End event");
            };
            if reason.trim().is_empty() {
                return Err(format!(
                    "{} has an end event without a reason",
                    journal_path.display()
                ));
            }
            RunState::Ended {
                reason: reason.as_str(),
                output_last_line: output_last_line.as_ref().and_then(Option::as_deref),
            }
        }
        None if !supervisor_alive => RunState::Crashed,
        None if *started_drain => RunState::Draining,
        None => RunState::Running,
    };
    let is_live = matches!(run_state, RunState::Running | RunState::Draining);
    let mut effective_ends_at = *started_ends_at;
    let mut effective_budget = *started_budget;
    for rec in &latest_part[1..] {
        match &rec.event {
            RunEvent::End { .. } => break,
            RunEvent::RunExtended {
                ends_at,
                budget_dollars,
                ..
            } => {
                if let Some(ends_at) = ends_at {
                    effective_ends_at = Some(*ends_at);
                }
                if let Some(budget) = budget_dollars {
                    effective_budget = Some(*budget);
                }
            }
            _ => {}
        }
    }
    let effective_minutes = effective_ends_at
        .map(|ends_at| ends_at.saturating_sub(started_at) as f64 / SECONDS_PER_MINUTE as f64)
        .unwrap_or(config.minutes);
    let effective_budget = effective_budget.unwrap_or(config.budget_dollars);
    let now = since_epoch();
    let until = match run_state {
        RunState::Ended { .. } => {
            let Some(end_rec) = end_rec else {
                unreachable!("ended run has an end event");
            };
            end_rec.at
        }
        RunState::Running | RunState::Draining => now.as_secs(),
        RunState::Crashed => latest_part
            .iter()
            .rfind(|rec| !rec.event.is_offline_replace())
            .map_or(started_at, |rec| rec.at),
    };
    let window_secs = RESTART_WINDOW.as_secs_f64();
    let mut rows: Vec<AgentRow> = (1..=config.agents)
        .map(|number| AgentRow::new(config.model_for_agent(number).to_owned()))
        .collect();
    for rec in &events {
        match &rec.event {
            RunEvent::Start {
                names,
                drain,
                agent_epochs,
                ..
            } => {
                for (index, row) in rows.iter_mut().enumerate() {
                    row.name = names.get(index).cloned().flatten();
                    row.restarts = 0;
                    row.restart_ats.clear();
                    row.last_start_at = None;
                    row.state = if *drain {
                        AgentState::NotStarted
                    } else {
                        AgentState::Running
                    };
                }
                for epoch in agent_epochs {
                    if let Some(row) = epoch
                        .agent
                        .checked_sub(1)
                        .and_then(|index| rows.get_mut(index as usize))
                    {
                        row.model.clone_from(&epoch.model);
                    }
                }
            }
            RunEvent::AgentReplaced {
                agent,
                leg,
                live,
                name,
                new_epoch,
                ..
            } => {
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    row.name.clone_from(name);
                    if let Some(epoch) = new_epoch {
                        row.model.clone_from(&epoch.model);
                    }
                    row.leg = *leg;
                    if *live {
                        row.restarts = 0;
                        row.restart_ats.clear();
                        row.last_start_at = None;
                        row.state = AgentState::NotStarted;
                    }
                }
            }
            RunEvent::LegReset { agent, leg, .. } => {
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    row.leg = *leg;
                    row.leg_resets = row.leg_resets.saturating_add(1);
                    row.restarts = 0;
                    row.restart_ats.clear();
                    row.last_start_at = None;
                    row.state = AgentState::NotStarted;
                }
            }
            RunEvent::AgentWaitingCap { agent, reason, .. } => {
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    let effective_reason = if reason.trim().is_empty() {
                        "leg_cap".to_owned()
                    } else {
                        reason.clone()
                    };
                    row.state = AgentState::WaitingCapReset {
                        reason: effective_reason,
                    };
                }
            }
            RunEvent::AgentModified {
                agent,
                name,
                model,
                restarted,
                agent_epoch,
                ..
            } => {
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    row.name.clone_from(name);
                    if !model.is_empty() {
                        row.model.clone_from(model);
                    } else if let Some(epoch) = agent_epoch {
                        row.model.clone_from(&epoch.model);
                    }
                    if *restarted {
                        row.restarts = 0;
                        row.restart_ats.clear();
                    }
                }
            }
            RunEvent::AgentStart { agent, .. } => {
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    row.starts += 1;
                    row.last_start_at = Some(rec.at);
                    row.state = AgentState::Running;
                }
            }
            RunEvent::AgentFinished { agent } => {
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    row.state = AgentState::Terminal {
                        state: EXIT_FINISHED.to_owned(),
                        output: OutputDisplay::NotShown,
                    };
                }
            }
            RunEvent::AgentQuiesced {
                agent,
                reason,
                triggered_by,
                output_last_line,
            } => {
                if *agent == 0 {
                    return Err(format!(
                        "{} has an {EVENT_AGENT_QUIESCED} event for agent 0; agent numbers start at 1",
                        journal_path.display()
                    ));
                }
                if reason.trim().is_empty() {
                    return Err(format!(
                        "{} has an {EVENT_AGENT_QUIESCED} event without a reason",
                        journal_path.display()
                    ));
                }
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    let output = match output_last_line.as_deref() {
                        Some(line) => OutputDisplay::from_line(Some(line)),
                        None => match &row.state {
                            AgentState::Terminal { output, .. } if triggered_by == agent => {
                                output.clone()
                            }
                            _ => OutputDisplay::NotShown,
                        },
                    };
                    row.state = AgentState::Quiesced {
                        reason: reason.clone(),
                        output,
                    };
                }
            }
            RunEvent::AgentExit {
                agent,
                reason,
                exit,
                signal,
                then,
                window_restarts,
                output_last_line,
                ..
            } => {
                if let Some(row) = agent
                    .checked_sub(1)
                    .and_then(|index| rows.get_mut(index as usize))
                {
                    if then == EXIT_RESTART {
                        row.restarts += 1;
                        row.restart_ats.push_back(rec.at);
                        if let Some(window) = window_restarts {
                            while (row.restart_ats.len() as u64) > *window {
                                row.restart_ats.pop_front();
                            }
                        }
                    }
                    let how = match (exit, signal) {
                        (Some(code), _) => format!("exit {code}"),
                        (None, Some(sig)) => format!("signal {sig}"),
                        (None, None) if reason.as_deref() == Some(SESSION_FAULT_REASON) => {
                            "session fault".to_owned()
                        }
                        (None, None) => "no status".to_owned(),
                    };
                    let output = match then.as_str() {
                        EXIT_CONTINUE | EXIT_FINISHED => OutputDisplay::NotShown,
                        _ => OutputDisplay::from_line(
                            output_last_line.as_ref().and_then(Option::as_deref),
                        ),
                    };
                    row.state = match then.as_str() {
                        EXIT_CONTINUE => AgentState::PendingContinue { how, output },
                        EXIT_RESTART => AgentState::PendingRestart { how, output },
                        EXIT_ENDED => {
                            let window = window_restarts.unwrap_or_else(|| {
                                window_count(&row.restart_ats, rec.at, window_secs)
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
            }
            _ => {}
        }
    }
    let judged_numbers: HashSet<u64> = judged.iter().map(|result| result.number).collect();
    let mut seen_submissions: HashSet<u64> = HashSet::new();
    let mut pending: usize = 0;
    for rec in &events {
        if let RunEvent::Submission {
            number,
            agent,
            leg,
            leg_number,
        } = rec.event
        {
            validate_submission_event(
                &journal_path,
                &mut seen_submissions,
                number,
                agent,
                leg,
                leg_number,
            )?;
            if !judged_numbers.contains(&number) {
                pending += 1;
            }
        }
    }
    let global_frontier = results::frontier(&judged, &package.judge.objective);
    let stall_threshold = config
        .bash_timeout_seconds
        .max(MIN_BASH_TIMEOUT_SECONDS_MAX)
        .saturating_add(DEFAULT_MODEL_CALL_SECONDS_MAX);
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
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tbest\tidle\toutput"
        }
        Objective::ParetoFrontier { .. } => {
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfrontier\tidle\toutput"
        }
        Objective::Catalog => {
            "agent\tname\tmodel\tstate\tstarts\tspend\tsubmissions\tvalid\tfindings\tidle\toutput"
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
            .filter(|result| result.agent() == Some(number))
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
        let name_cell = row.name.as_deref().unwrap_or("-");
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
                let suffix = live_restart_suffix(window, row.restarts, DEFAULT_RESTARTS_MAX);
                (format!("starting after {how}{suffix}"), output)
            }
            (AgentState::PendingRestart { output, .. }, false) => ("stopped".to_owned(), output),
            (AgentState::PendingContinue { .. } | AgentState::Running, false) => {
                ("stopped".to_owned(), &OutputDisplay::NotShown)
            }
            (AgentState::Running, true) => {
                let state = if row.restarts > 0 {
                    let window = window_count(&row.restart_ats, now.as_secs(), window_secs);
                    let suffix = live_restart_suffix(window, row.restarts, DEFAULT_RESTARTS_MAX);
                    format!("running{suffix}")
                } else {
                    "running".to_owned()
                };
                (state, &OutputDisplay::NotShown)
            }
        };
        let idle_seconds_opt = if matches!((&row.state, is_live), (AgentState::Running, true)) {
            let floor = row.last_start_at.unwrap_or(started_at);
            let last_activity = journal.last_at.map_or(floor, |at| at.max(floor));
            Some(now.as_secs().saturating_sub(last_activity))
        } else {
            None
        };
        let idle = match idle_seconds_opt {
            Some(idle_secs) => {
                let idle_mins = idle_secs / SECONDS_PER_MINUTE;
                if idle_secs > stall_threshold {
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
                .rfind(|rec| rec.event.agent() == Some(number))
                .map(|rec| rec.event.event_name().to_owned())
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
                    .filter(|result| result.agent() == Some(number))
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
                "name": row.name,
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
                "{number}\t{name_cell}\t{}\t{state}\t{}\t${spend:.2}\t{}\t{own_valid}\t{standing}\t{idle}\t{}",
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
    let part_num = started_part.unwrap_or_else(|| {
        events
            .iter()
            .filter(|rec| matches!(rec.event, RunEvent::Start { .. }))
            .count() as u64
    });
    let part_elapsed_seconds = until.saturating_sub(started_at);
    let part_limit_seconds = (!started_drain).then(|| {
        effective_ends_at
            .map(|ends_at| ends_at.saturating_sub(started_at))
            .unwrap_or_else(|| (config.minutes * SECONDS_PER_MINUTE as f64).round() as u64)
    });
    let remaining_seconds = (is_live && !started_drain).then(|| {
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
    let last_move_seconds = last_move_secs.map(|moved| active_secs.saturating_sub(moved));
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
                        "agent": author(result.agent()),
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
        root.insert(
            "part_elapsed_seconds".to_owned(),
            json!(part_elapsed_seconds),
        );
        root.insert("total_elapsed_seconds".to_owned(), json!(active_secs));
        root.insert("part_limit_seconds".to_owned(), json!(part_limit_seconds));
        if let Some(remaining) = remaining_seconds {
            root.insert("remaining_seconds".to_owned(), json!(remaining));
        }
        root.insert("last_move_seconds".to_owned(), json!(last_move_seconds));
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
    if *started_drain {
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
    if let Some(failures) = results::format_non_rejected_failures(
        judged.iter().filter(|result| result.agent().is_some()),
    ) {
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
                    author(result.agent()),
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
                        author(result.agent()),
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
                            author(result.agent()),
                        );
                    } else {
                        println!(
                            "finding\tresult {}, agent {}, {dedup_key}, {}",
                            result.number,
                            author(result.agent()),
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
    let last_move = match last_move_seconds {
        Some(age_secs) => format!("{}m ago", age_secs / SECONDS_PER_MINUTE),
        None => "none".to_owned(),
    };
    println!("last_move\t{last_move}");
    println!("{}", lines.join("\n"));
    Ok(())
}

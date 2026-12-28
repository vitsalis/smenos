use super::{LegResetReason, STARTING_RECORD_NUMBER, leg_ops::waiting_cap_reason_from_str};
use crate::config::{Config, JOURNAL_FILE_NAME, files_regular};
use crate::events::{
    EVENT_AGENT_REPLACED, EVENT_LEG_RESET, EXIT_STALLED, JournalRecord, RunEvent, events,
    part_last, validate_submission_event,
};
use crate::results::{self, Judged, Verdict, files_directory};
use crate::session_dir::{session_directory, session_matches_expected_leg, session_provider};
use crate::spend::{referee_events_spend_total, referee_ledger_spend_dollars};
use crate::spool::Accepted;
use serde_json::json;
use std::collections::{HashSet, VecDeque};
use std::path::Path;

pub(super) const LEGACY_REFEREE_WATERMARK_SENTINEL: u64 = u64::MAX;

pub(super) struct Prior {
    pub(super) ended: bool,
    pub(super) ended_stalled: bool,
    pub(super) spend_at_last_move: f64,
    pub(super) last_move_active_secs: Option<u64>,
    pub(super) prior_active_seconds: u64,
    pub(super) start_count: u64,
    pub(super) agents: u32,
    pub(super) effective_names: Vec<Option<String>>,
    pub(super) events: Vec<JournalRecord>,
    pub(super) last_event_at: u64,
    pub(super) starts: Vec<u64>,
    pub(super) leg_starts: Vec<u64>,
    pub(super) current_legs: Vec<u64>,
    pub(super) leg_start_ats: Vec<Option<u64>>,
    pub(super) leg_trace_offsets: Vec<u64>,
    pub(super) leg_submissions: Vec<u64>,
    pub(super) prior_legs_tool_calls: Vec<u64>,
    pub(super) leg_referee_warn_counts: Vec<u64>,
    pub(super) last_referee_tool_calls: Vec<Option<u64>>,
    pub(super) slot_referee_elapsed_secs: Vec<u64>,
    pub(super) last_swarm_referee_tool_calls: Option<u64>,
    pub(super) swarm_referee_elapsed_secs: u64,
    pub(super) pending_waiting_caps: Vec<Option<(LegResetReason, Option<u64>)>>,
    pub(super) allow_archive_carryover: Vec<bool>,
    pub(super) referee_spent: f64,
    pub(super) unledgered_prior_referee_spent: f64,
    pub(super) submissions: u64,
    pub(super) unjudged: VecDeque<Accepted>,
    pub(super) record: Option<u64>,
    pub(super) frontier: Vec<u64>,
    pub(super) catalog: Vec<u64>,
    pub(super) results: Vec<Judged>,
}

pub(super) fn prior(run: &Path, config: &Config, is_drain: bool) -> Result<Prior, String> {
    let journal = run.join(JOURNAL_FILE_NAME);
    let records = events(run)?;
    let Some((started_rec, end_rec)) = part_last(&records) else {
        return Err(format!(
            "{} has no start event, so the run never started; remove it and start the run with `smenos run`",
            journal.display()
        ));
    };
    let RunEvent::Start {
        agents,
        sandbox,
        names,
        ..
    } = &started_rec.event
    else {
        unreachable!("part_last returned a Start event");
    };
    let agents = *agents;
    let sandbox = *sandbox;
    if config.agents < agents {
        return Err(format!(
            "agents is {} but the run had {agents}; the results and the spend of every agent stay in the run, so agents may grow, never shrink: set it to {agents} or more",
            config.agents
        ));
    }
    if config.sandbox != sandbox {
        return Err(format!(
            "sandbox is {} but the run started with {}; its sessions hold the paths that value shows: set it back",
            json!(config.sandbox),
            json!(sandbox)
        ));
    }
    if !names.is_empty() && names.len() != agents as usize {
        return Err(format!(
            "the last start event of {} has {} names for {agents} agents; fix that event to list one name per agent",
            journal.display(),
            names.len()
        ));
    }
    let mut effective_names: Vec<Option<String>> = if names.is_empty() {
        vec![None; agents as usize]
    } else {
        names.clone()
    };
    if let Some(start_index) = records
        .iter()
        .rposition(|rec| matches!(rec.event, RunEvent::Start { .. }))
    {
        for rec in &records[start_index + 1..] {
            match &rec.event {
                RunEvent::AgentReplaced { agent, name, .. }
                | RunEvent::AgentModified { agent, name, .. } => {
                    if let Some(slot) = agent
                        .checked_sub(1)
                        .and_then(|index| effective_names.get_mut(index as usize))
                    {
                        slot.clone_from(name);
                    }
                }
                _ => {}
            }
        }
    }
    let mut current_legs = vec![1_u64; config.agents as usize];
    let mut leg_start_ats: Vec<Option<u64>> = vec![None; config.agents as usize];
    let mut leg_trace_offsets = vec![0_u64; config.agents as usize];
    let mut leg_starts = vec![0_u64; config.agents as usize];
    let mut prior_legs_tool_calls = vec![0_u64; config.agents as usize];
    let mut leg_referee_warn_counts = vec![0_u64; config.agents as usize];
    let mut last_referee_tool_calls: Vec<Option<u64>> = vec![None; config.agents as usize];
    let mut last_swarm_referee_tool_calls: Option<u64> = None;
    let mut pending_waiting_caps: Vec<Option<(LegResetReason, Option<u64>)>> =
        vec![None; config.agents as usize];
    let mut allow_archive_carryover = vec![true; config.agents as usize];
    for rec in &records {
        match &rec.event {
            RunEvent::Start {
                agents: ev_agents, ..
            } => {
                let n = (*ev_agents as usize).min(leg_start_ats.len());
                for slot in &mut leg_start_ats[..n] {
                    if slot.is_none() {
                        *slot = Some(rec.at);
                    }
                }
            }
            RunEvent::AgentStart { agent, .. } => {
                if let Some(idx) = agent
                    .checked_sub(1)
                    .map(|i| i as usize)
                    .filter(|&i| i < leg_starts.len())
                {
                    leg_starts[idx] = leg_starts[idx].saturating_add(1);
                    if leg_start_ats[idx].is_none() {
                        leg_start_ats[idx] = Some(rec.at);
                    }
                    pending_waiting_caps[idx] = None;
                }
            }
            RunEvent::AgentWaitingCap {
                agent,
                leg,
                reason,
                diagnosis,
                valid_at_defer,
            } => {
                if let Some(idx) = agent.checked_sub(1).map(|i| i as usize)
                    && current_legs.get(idx) == Some(leg)
                {
                    pending_waiting_caps[idx] = Some((
                        waiting_cap_reason_from_str(reason, diagnosis.as_deref()),
                        *valid_at_defer,
                    ));
                }
            }
            RunEvent::AgentReplaced {
                agent,
                leg,
                trace_offset,
                tool_calls,
                ..
            } => {
                if *agent == 0 {
                    return Err(format!(
                        "{} has a {EVENT_AGENT_REPLACED} event for agent 0",
                        journal.display()
                    ));
                }
                let idx = *agent as usize - 1;
                if let Some(slot) = current_legs.get_mut(idx) {
                    let Some(next) = slot.checked_add(1) else {
                        return Err("agent leg counter reached maximum value".to_owned());
                    };
                    if *leg != next {
                        return Err(format!(
                            "{} has a {EVENT_AGENT_REPLACED} event for agent {agent} with leg {leg}, expected {next}",
                            journal.display()
                        ));
                    }
                    *slot = next;
                    leg_starts[idx] = 0;
                    leg_start_ats[idx] = Some(rec.at);
                    leg_trace_offsets[idx] = *trace_offset;
                    prior_legs_tool_calls[idx] =
                        prior_legs_tool_calls[idx].saturating_add(tool_calls.unwrap_or(0));
                    leg_referee_warn_counts[idx] = 0;
                    last_referee_tool_calls[idx] = None;
                    pending_waiting_caps[idx] = None;
                    allow_archive_carryover[idx] = false;
                }
            }
            RunEvent::LegReset {
                agent,
                from_leg,
                leg,
                trace_offset,
                tool_calls,
                ..
            } => {
                if *agent == 0 {
                    return Err(format!(
                        "{} has a {EVENT_LEG_RESET} event for agent 0",
                        journal.display()
                    ));
                }
                let idx = *agent as usize - 1;
                if let Some(slot) = current_legs.get_mut(idx) {
                    if *from_leg != *slot {
                        return Err(format!(
                            "{} has a leg_reset event for agent {agent} with from_leg {from_leg}, expected {}",
                            journal.display(),
                            *slot
                        ));
                    }
                    let Some(next) = slot.checked_add(1) else {
                        return Err("agent leg counter reached maximum value".to_owned());
                    };
                    if *leg != next {
                        return Err(format!(
                            "{} has a {EVENT_LEG_RESET} event for agent {agent} with leg {leg}, expected {next}",
                            journal.display()
                        ));
                    }
                    *slot = next;
                    leg_starts[idx] = 0;
                    leg_start_ats[idx] = Some(rec.at);
                    leg_trace_offsets[idx] = *trace_offset;
                    prior_legs_tool_calls[idx] =
                        prior_legs_tool_calls[idx].saturating_add(tool_calls.unwrap_or(0));
                    leg_referee_warn_counts[idx] = 0;
                    last_referee_tool_calls[idx] = None;
                    pending_waiting_caps[idx] = None;
                    allow_archive_carryover[idx] = true;
                }
            }
            RunEvent::AgentModified {
                agent,
                task_changed,
                restarted,
                ..
            } => {
                if (*task_changed || *restarted)
                    && let Some(slot) = agent
                        .checked_sub(1)
                        .and_then(|idx| last_referee_tool_calls.get_mut(idx as usize))
                {
                    *slot = Some(LEGACY_REFEREE_WATERMARK_SENTINEL);
                }
            }
            RunEvent::RefereeCheck {
                agent,
                leg,
                trigger,
                tool_calls,
                warned_agents,
                cancelled: false,
                ..
            } => {
                if let (Some(agent), Some(leg)) = (agent, leg)
                    && let Some(idx) = agent.checked_sub(1).map(|i| i as usize)
                    && current_legs.get(idx) == Some(leg)
                {
                    last_referee_tool_calls[idx] =
                        Some(tool_calls.unwrap_or(LEGACY_REFEREE_WATERMARK_SENTINEL));
                } else if trigger == "swarm" {
                    last_swarm_referee_tool_calls =
                        Some(tool_calls.unwrap_or(LEGACY_REFEREE_WATERMARK_SENTINEL));
                }
                if let Some(warned) = warned_agents {
                    for &warned_agent in warned {
                        if let Some(idx) = warned_agent
                            .checked_sub(1)
                            .map(|i| i as usize)
                            .filter(|&i| i < leg_referee_warn_counts.len())
                            && leg.is_none_or(|ev_leg| current_legs[idx] == ev_leg)
                        {
                            leg_referee_warn_counts[idx] =
                                leg_referee_warn_counts[idx].saturating_add(1);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    if !is_drain {
        for number in 1..=agents {
            let expected_leg = current_legs[number as usize - 1];
            if !session_directory(run, number).is_dir()
                || !session_matches_expected_leg(run, number, expected_leg)?
            {
                continue;
            }
            let old_name = effective_names
                .get(number as usize - 1)
                .and_then(Option::as_deref);
            let new_name = config.slot_name(number);
            match (old_name, new_name) {
                (Some(old), Some(new)) if old != new => {
                    return Err(format!(
                        "agent {number} ran as \"{old}\" and is now \"{new}\"; keep its name in agents, or run `smenos replace {} {number}` first",
                        run.display()
                    ));
                }
                (Some(old), None) => {
                    return Err(format!(
                        "agent {number} ran as \"{old}\" and now has no name; keep its name in agents, or run `smenos replace {} {number}` first",
                        run.display()
                    ));
                }
                (None, Some(new)) => {
                    return Err(format!(
                        "agent {number} ran without a name and is now \"{new}\"; omit its name, or run `smenos replace {} {number}` first",
                        run.display()
                    ));
                }
                (Some(_), Some(_)) | (None, None) => {}
            }
        }
        for number in 1..=config.agents {
            let session = session_directory(run, number);
            let expected_leg = current_legs[number as usize - 1];
            if !session.is_dir() || !session_matches_expected_leg(run, number, expected_leg)? {
                continue;
            }
            let Some(old_provider) = session_provider(&session)? else {
                continue;
            };
            let new_slot = config.slot(number);
            if old_provider != new_slot.provider {
                return Err(format!(
                    "agent {number} ran with provider \"{}\" and is now \"{}\"; keep its provider, or run `smenos replace {} {number}` first",
                    old_provider.as_str(),
                    new_slot.provider.as_str(),
                    run.display()
                ));
            }
        }
    }
    let referee_events_spent = referee_events_spend_total(run, &records)?;
    let referee_ledger_spent =
        referee_ledger_spend_dollars(run, config.referee_model.as_ref().map(|spec| &spec.prices))?;
    let referee_spent = referee_events_spent.max(referee_ledger_spent);
    let unledgered_prior_referee_spent = (referee_events_spent - referee_ledger_spent).max(0.0);
    let mut results = results::read_all_reconciling(run)?;
    results::hydrate_from_events(&mut results, &records);
    for rec in &records {
        if let RunEvent::Withdrawn {
            number,
            withdrawn_by,
            ..
        } = rec.event
            && let Some(res) = results.iter_mut().find(|r| r.number == number)
            && let Verdict::Valid {
                withdrawn_by: slot, ..
            } = &mut res.verdict
            && slot.is_none()
        {
            *slot = Some(withdrawn_by);
            res.write(run)?;
        }
    }
    let mut leg_submissions = vec![0_u64; config.agents as usize];
    let mut seen_submissions = HashSet::new();
    let mut unjudged = VecDeque::new();
    let mut submissions = STARTING_RECORD_NUMBER;
    let mut record = None;
    let mut frontier = Vec::new();
    let mut catalog = Vec::new();
    let mut checkpoint_spend: f64 = 0.0;
    let mut post_checkpoint_spend: f64 = 0.0;
    let mut had_agent_move = false;
    let mut spend_at_last_move: f64 = 0.0;
    for rec in &records {
        match &rec.event {
            RunEvent::End {
                spend_dollars: Some(dollars),
                ..
            } if dollars.is_finite() && *dollars >= 0.0 => {
                checkpoint_spend = *dollars;
                post_checkpoint_spend = 0.0;
            }
            RunEvent::AgentReplaced { dollars, .. } | RunEvent::LegReset { dollars, .. }
                if dollars.is_finite() && *dollars >= 0.0 =>
            {
                post_checkpoint_spend += *dollars;
            }
            RunEvent::RefereeCheck {
                referee_spend_dollars: dollars,
                ..
            } if dollars.is_finite() && *dollars >= 0.0 => {
                post_checkpoint_spend += *dollars;
            }
            RunEvent::Submission {
                number,
                agent,
                leg,
                leg_number,
                role,
                baton,
            } => {
                validate_submission_event(
                    &journal,
                    &mut seen_submissions,
                    *number,
                    *agent,
                    *leg,
                    *leg_number,
                )?;
                submissions = submissions.max(*number);
                if let Some(index) = agent.checked_sub(1).map(|idx| idx as usize)
                    && current_legs.get(index) == Some(leg)
                {
                    leg_submissions[index] = leg_submissions[index].max(*leg_number);
                }
                if results.iter().all(|result| result.number != *number) {
                    let (Some(role), Some(baton)) = (role, baton) else {
                        return Err(format!(
                            "{} has an unjudged submission event {number} without role or baton",
                            journal.display()
                        ));
                    };
                    unjudged.push_back(Accepted {
                        number: *number,
                        agent: *agent,
                        leg: *leg,
                        leg_number: *leg_number,
                        role: role.clone(),
                        baton: *baton,
                        files: files_regular(&files_directory(run, Some(*agent), *number))?,
                    });
                }
            }
            RunEvent::Record { spend_dollars, .. }
            | RunEvent::RecordNone { spend_dollars }
            | RunEvent::Frontier { spend_dollars, .. }
            | RunEvent::Catalog { spend_dollars, .. } => {
                let is_initial_baseline = match &rec.event {
                    RunEvent::Record { number, agent, .. } => {
                        let initial = !had_agent_move
                            && record.is_none()
                            && *number == STARTING_RECORD_NUMBER
                            && agent.is_none();
                        record = Some(*number);
                        initial
                    }
                    RunEvent::RecordNone { .. } => {
                        record = None;
                        false
                    }
                    RunEvent::Frontier { numbers, .. } => {
                        let initial = !had_agent_move
                            && frontier.is_empty()
                            && numbers.as_slice() == [STARTING_RECORD_NUMBER];
                        frontier.clone_from(numbers);
                        initial
                    }
                    RunEvent::Catalog { numbers, .. } => {
                        let initial = !had_agent_move
                            && catalog.is_empty()
                            && numbers.as_slice() == [STARTING_RECORD_NUMBER];
                        catalog.clone_from(numbers);
                        initial
                    }
                    _ => unreachable!("matched standing event"),
                };
                if !is_initial_baseline {
                    had_agent_move = true;
                    spend_at_last_move = spend_dollars
                        .filter(|d| d.is_finite() && *d >= 0.0)
                        .unwrap_or(checkpoint_spend + post_checkpoint_spend);
                }
            }
            _ => {}
        }
    }
    let starts = (1..=config.agents)
        .map(|agent| {
            records
                .iter()
                .filter(|rec| {
                    matches!(rec.event, RunEvent::AgentStart { agent: started, .. } if started == agent)
                })
                .count() as u64
        })
        .collect();
    let Some(last_event_at) = records
        .iter()
        .rposition(|rec| matches!(rec.event, RunEvent::Start { .. }))
        .and_then(|start| {
            records[start..]
                .iter()
                .rfind(|rec| !rec.event.is_offline_replace())
                .map(|rec| rec.at)
        })
    else {
        unreachable!("part_last confirmed a non-offline-replace Start event exists");
    };
    let ended = end_rec.is_some();
    let (prior_active_seconds, prior_last_move_secs) =
        crate::status::frontier_movement(&records, None);
    let mut active_accum: u64 = 0;
    let mut active_part_start: Option<u64> = None;
    let mut active_part_last: Option<u64> = None;
    let mut last_swarm_active_secs: Option<u64> = None;
    let mut slot_ref_legs = vec![1_u64; config.agents as usize];
    let mut slot_last_ref_active_secs: Vec<Option<u64>> = vec![None; config.agents as usize];
    for rec in &records {
        let now_active = match &rec.event {
            RunEvent::Start { .. } => {
                if let (Some(start), Some(last)) = (active_part_start, active_part_last) {
                    active_accum = active_accum.saturating_add(last.saturating_sub(start));
                }
                active_part_start = Some(rec.at);
                active_part_last = Some(rec.at);
                active_accum
            }
            RunEvent::End { .. } => {
                if let Some(start) = active_part_start.take() {
                    active_accum = active_accum.saturating_add(rec.at.saturating_sub(start));
                }
                active_part_last = None;
                active_accum
            }
            other => {
                if !other.is_offline_replace()
                    && let Some(start) = active_part_start
                {
                    active_part_last = Some(rec.at);
                    active_accum.saturating_add(rec.at.saturating_sub(start))
                } else {
                    active_accum
                }
            }
        };
        match &rec.event {
            RunEvent::Start {
                agents: ev_agents, ..
            } => {
                let n = (*ev_agents as usize).min(slot_last_ref_active_secs.len());
                for slot in &mut slot_last_ref_active_secs[..n] {
                    if slot.is_none() {
                        *slot = Some(now_active);
                    }
                }
            }
            RunEvent::AgentStart { agent, .. } => {
                if let Some(idx) = agent
                    .checked_sub(1)
                    .map(|i| i as usize)
                    .filter(|&i| i < slot_last_ref_active_secs.len())
                    && slot_last_ref_active_secs[idx].is_none()
                {
                    slot_last_ref_active_secs[idx] = Some(now_active);
                }
            }
            RunEvent::AgentReplaced { agent, leg, .. } | RunEvent::LegReset { agent, leg, .. } => {
                if let Some(idx) = agent
                    .checked_sub(1)
                    .map(|i| i as usize)
                    .filter(|&i| i < slot_last_ref_active_secs.len())
                {
                    slot_ref_legs[idx] = *leg;
                    slot_last_ref_active_secs[idx] = Some(now_active);
                }
            }
            RunEvent::AgentModified { agent, .. } => {
                if let Some(idx) = agent
                    .checked_sub(1)
                    .map(|i| i as usize)
                    .filter(|&i| i < slot_last_ref_active_secs.len())
                {
                    slot_last_ref_active_secs[idx] = Some(now_active);
                }
            }
            RunEvent::RefereeCheck {
                agent: Some(agent),
                leg: Some(leg),
                cancelled: false,
                ..
            } => {
                if let Some(idx) = agent
                    .checked_sub(1)
                    .map(|i| i as usize)
                    .filter(|&i| i < slot_last_ref_active_secs.len())
                    && slot_ref_legs[idx] == *leg
                {
                    slot_last_ref_active_secs[idx] = Some(now_active);
                }
            }
            RunEvent::RefereeCheck {
                trigger,
                cancelled: false,
                ..
            } if trigger == "swarm" && active_part_start.is_some() => {
                last_swarm_active_secs = Some(now_active);
            }
            _ => {}
        }
    }
    let swarm_referee_elapsed_secs =
        prior_active_seconds.saturating_sub(last_swarm_active_secs.unwrap_or(0));
    let slot_referee_elapsed_secs: Vec<u64> = slot_last_ref_active_secs
        .into_iter()
        .map(|mark| match mark {
            Some(at) => prior_active_seconds.saturating_sub(at),
            None => 0,
        })
        .collect();
    let ended_stalled = matches!(
        end_rec.map(|rec| &rec.event),
        Some(RunEvent::End { reason, .. }) if reason == EXIT_STALLED
    );
    let last_move_active_secs = had_agent_move.then_some(prior_last_move_secs).flatten();
    let start_count = records
        .iter()
        .filter(|rec| matches!(rec.event, RunEvent::Start { .. }))
        .count() as u64;
    assert!(start_count >= 1, "prior run has at least one start event");
    Ok(Prior {
        ended,
        ended_stalled,
        spend_at_last_move,
        last_move_active_secs,
        prior_active_seconds,
        start_count,
        agents,
        effective_names,
        events: records,
        last_event_at,
        starts,
        leg_starts,
        current_legs,
        leg_start_ats,
        leg_trace_offsets,
        leg_submissions,
        prior_legs_tool_calls,
        leg_referee_warn_counts,
        last_referee_tool_calls,
        slot_referee_elapsed_secs,
        last_swarm_referee_tool_calls,
        swarm_referee_elapsed_secs,
        pending_waiting_caps,
        allow_archive_carryover,
        referee_spent,
        unledgered_prior_referee_spent,
        submissions,
        unjudged,
        record,
        frontier,
        catalog,
        results,
    })
}

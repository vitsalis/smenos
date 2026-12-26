use super::{
    AGENT_JOURNAL_FILE_NAME, Agent, AgentLaunch, INBOX_CONTINUES, INBOX_CONTINUES_TASK_CHANGED,
    INBOX_PART_KIND, JUDGE_BATON_DIRECTORY_NAME, LegState, Life, Part, Phase, Reason,
    STARTING_RECORD_NUMBER, Setup, Standing, Supervisor, agent_credential,
    control::{ControlSocket, canonicalize_run_arg},
    custom_agent_inside_package_error,
    lifecycle::inbox_deliver,
    pipeline::{MAX_JUDGE_ATTEMPTS, settled},
    reached_budget_cap, resolve_agent_launch,
};
use crate::auth::validate_and_canonicalize_account_auth;
use crate::config::{
    BIN_DIRECTORY_NAME, BatonMode, CATALOG_FILE_NAME, CONFIG_FILE_NAME, Config, FRONTIER_FILE_NAME,
    JOURNAL_FILE_NAME, JUDGE_DIRECTORY_NAME, Objective, PROXY_USAGE_DIRECTORY_NAME, Package,
    REJECTED_FILE_NAME, RESULTS_COMMAND, RefereeSpec, SUBMIT_COMMAND, SandboxMode,
    WRAP_UP_FRACTION, directory_create, file_write_atomic, files_copy, files_regular,
    relative_package_hint,
};
use crate::events::{
    EVENT_AGENT_REPLACED, EVENT_LEG_RESET, EXIT_STALLED, JournalRecord, RunEvent, events,
    part_last, since_epoch, validate_submission_event,
};
use crate::fs_safe::{prepare_agent_overlay_workdir, remove_dir_all_safe};
use crate::judge::{JudgeInput, Judging, Judgment, Outcome};
use crate::proxy::Proxy;
use crate::results::{self, FaultKind, Judged, Verdict, author_directory, files_directory};
use crate::sandbox::{Bwrap, OomPolicy, PACKAGE_INSIDE, ResourceLimit, package_binds_for_agent};
use crate::session_dir::{
    AGENT_OVERLAY_DIRECTORY_NAME, LegTaskHints, SessionLegMarker, TRACES_DIRECTORY_NAME,
    link_bin_command, lock_run_exclusive, open_journal_append, open_journal_create_new,
    paths_overlap, read_existing_task_hints, reset_agent_spool_directory, retire_session_directory,
    session_directory, session_matches_expected_leg, session_provider, sweep_agents_directory,
    sweep_inbox_atomic_temp_files, trace_file_len, write_session_leg,
};
use crate::spend::{
    AgentEpoch, AgentJournal, TokenCounts, add_finite_dollars, agent_spend_state,
    judge_spend_dollars, referee_spend_total,
};
use crate::spool::{self, Accepted};
use serde_json::json;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

struct Prior {
    ended: bool,
    ended_stalled: bool,
    spend_at_last_move: f64,
    last_move_active_secs: Option<u64>,
    prior_active_seconds: u64,
    start_count: u64,
    agents: u32,
    effective_names: Vec<Option<String>>,
    events: Vec<JournalRecord>,
    last_event_at: Option<u64>,
    starts: Vec<u64>,
    leg_starts: Vec<u64>,
    current_legs: Vec<u64>,
    leg_trace_offsets: Vec<u64>,
    leg_submissions: Vec<u64>,
    last_referee_tool_calls: Vec<Option<u64>>,
    referee_spent: f64,
    submissions: u64,
    unjudged: VecDeque<Accepted>,
    record: Option<u64>,
    frontier: Vec<u64>,
    catalog: Vec<u64>,
    results: Vec<Judged>,
}

const LEGACY_REFEREE_WATERMARK_SENTINEL: u64 = u64::MAX;

fn prior(run: &Path, config: &Config, package: &Package, is_drain: bool) -> Result<Prior, String> {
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
    let mut leg_trace_offsets = vec![0_u64; config.agents as usize];
    let mut leg_starts = vec![0_u64; config.agents as usize];
    let mut last_referee_tool_calls: Vec<Option<u64>> = vec![None; config.agents as usize];
    for rec in &records {
        match &rec.event {
            RunEvent::AgentStart { agent, .. } => {
                if let Some(slot) = agent
                    .checked_sub(1)
                    .and_then(|idx| leg_starts.get_mut(idx as usize))
                {
                    *slot = slot.saturating_add(1);
                }
            }
            RunEvent::AgentReplaced {
                agent,
                leg,
                trace_offset,
                ..
            } => {
                if *agent == 0 {
                    return Err(format!(
                        "{} has a {EVENT_AGENT_REPLACED} event for agent 0",
                        journal.display()
                    ));
                }
                if let Some(slot) = current_legs.get_mut(*agent as usize - 1) {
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
                    leg_starts[*agent as usize - 1] = 0;
                    leg_trace_offsets[*agent as usize - 1] = *trace_offset;
                    last_referee_tool_calls[*agent as usize - 1] = None;
                }
            }
            RunEvent::LegReset {
                agent,
                from_leg,
                leg,
                trace_offset,
                ..
            } => {
                if *agent == 0 {
                    return Err(format!(
                        "{} has a {EVENT_LEG_RESET} event for agent 0",
                        journal.display()
                    ));
                }
                if let Some(slot) = current_legs.get_mut(*agent as usize - 1) {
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
                    leg_starts[*agent as usize - 1] = 0;
                    leg_trace_offsets[*agent as usize - 1] = *trace_offset;
                    last_referee_tool_calls[*agent as usize - 1] = None;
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
                agent: Some(agent),
                leg: Some(leg),
                tool_calls,
                cancelled: false,
                ..
            } => {
                if let Some(idx) = agent.checked_sub(1).map(|i| i as usize)
                    && current_legs.get(idx) == Some(leg)
                {
                    last_referee_tool_calls[idx] =
                        Some(tool_calls.unwrap_or(LEGACY_REFEREE_WATERMARK_SENTINEL));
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
            let new_native = config.runner_for_agent(number);
            if old_provider != new_native.provider {
                return Err(format!(
                    "agent {number} ran with provider \"{}\" and is now \"{}\"; keep its provider, or run `smenos replace {} {number}` first",
                    old_provider.as_str(),
                    new_native.provider.as_str(),
                    run.display()
                ));
            }
        }
    }
    let referee_spent = referee_spend_total(run, &records)?;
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
                    let (fallback_role, fallback_baton) = if *agent <= config.agents {
                        config
                            .resolved_slot_role_and_baton(package, *agent)
                            .map_or_else(
                                |_| ("worker".to_owned(), BatonMode::Observe),
                                |(r, b, _)| (r.to_owned(), b),
                            )
                    } else {
                        ("worker".to_owned(), BatonMode::Observe)
                    };
                    unjudged.push_back(Accepted {
                        number: *number,
                        agent: *agent,
                        leg: *leg,
                        leg_number: *leg_number,
                        role: role.clone().unwrap_or(fallback_role),
                        baton: baton.unwrap_or(fallback_baton),
                        files: files_regular(&files_directory(run, Some(*agent), *number))?,
                    });
                }
            }
            RunEvent::Record {
                number,
                agent,
                spend_dollars,
                ..
            } => {
                let is_initial_baseline = !had_agent_move
                    && record.is_none()
                    && *number == STARTING_RECORD_NUMBER
                    && agent.is_none();
                record = Some(*number);
                if !is_initial_baseline {
                    had_agent_move = true;
                    spend_at_last_move = spend_dollars
                        .filter(|d| d.is_finite() && *d >= 0.0)
                        .unwrap_or(checkpoint_spend + post_checkpoint_spend);
                }
            }
            RunEvent::RecordNone { spend_dollars } => {
                record = None;
                had_agent_move = true;
                spend_at_last_move = spend_dollars
                    .filter(|d| d.is_finite() && *d >= 0.0)
                    .unwrap_or(checkpoint_spend + post_checkpoint_spend);
            }
            RunEvent::Frontier {
                numbers,
                spend_dollars,
            } => {
                let is_initial_baseline = !had_agent_move
                    && frontier.is_empty()
                    && numbers.as_slice() == [STARTING_RECORD_NUMBER];
                frontier.clone_from(numbers);
                if !is_initial_baseline {
                    had_agent_move = true;
                    spend_at_last_move = spend_dollars
                        .filter(|d| d.is_finite() && *d >= 0.0)
                        .unwrap_or(checkpoint_spend + post_checkpoint_spend);
                }
            }
            RunEvent::Catalog {
                numbers,
                spend_dollars,
            } => {
                let is_initial_baseline = !had_agent_move
                    && catalog.is_empty()
                    && numbers.as_slice() == [STARTING_RECORD_NUMBER];
                catalog.clone_from(numbers);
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
    let last_event_at = records
        .iter()
        .rposition(|rec| matches!(rec.event, RunEvent::Start { .. }))
        .and_then(|start| {
            records[start..]
                .iter()
                .rfind(|rec| !rec.event.is_offline_replace())
                .map(|rec| rec.at)
        });
    let ended = end_rec.is_some();
    let (prior_active_seconds, prior_last_move_secs) =
        crate::status::frontier_movement(&records, None);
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
        leg_trace_offsets,
        leg_submissions,
        last_referee_tool_calls,
        referee_spent,
        submissions,
        unjudged,
        record,
        frontier,
        catalog,
        results,
    })
}

fn judge_baseline_synchronously(
    setup: &Setup,
    kept: &Path,
    baton_dir: &Path,
    interrupted: &AtomicBool,
) -> Result<Judgment, String> {
    let runtime = setup.judge_runtime();
    for attempt in 1..=MAX_JUDGE_ATTEMPTS {
        let input = JudgeInput {
            submission_id: STARTING_RECORD_NUMBER,
            agent: None,
            role: None,
            leg: None,
        };
        let outcome = Judging::start(
            &setup.run,
            &setup.package,
            input,
            kept,
            baton_dir,
            0,
            &runtime,
        )?
        .wait_interruptible(&runtime, interrupted)?;
        match outcome {
            Outcome::Settled(judgment) => return Ok(judgment),
            Outcome::Retry { feedback } => {
                if attempt == MAX_JUDGE_ATTEMPTS {
                    return Ok(Judgment::JudgeFault {
                        fault: FaultKind::JudgeError,
                        feedback: format!(
                            "judge requested retry {MAX_JUDGE_ATTEMPTS} times: {feedback}"
                        ),
                        spend_dollars: None,
                    });
                }
            }
            Outcome::UsageLimit(detail) => {
                return Err(format!(
                    "the judge reached its usage limit on the package's baseline ({detail}); try again later"
                ));
            }
        }
    }
    unreachable!("loop returns by MAX_JUDGE_ATTEMPTS")
}

pub fn run(run: &Path, part: Part) -> Result<(), String> {
    let is_drain = matches!(part, Part::Drain { .. });
    let run = canonicalize_run_arg(run)?;
    let lock = lock_run_exclusive(&run, "watch it with `smenos status`")?;
    let journal_path = run.join(JOURNAL_FILE_NAME);
    if part == Part::First && journal_path.exists() {
        return Err(format!(
            "{} already ran; continue it with `smenos continue`, or start a new run in a new directory",
            run.display()
        ));
    }
    let journal = match part {
        Part::First => None,
        Part::Next | Part::Drain { .. } => Some(open_journal_append(&run)?),
    };
    let mut config = Config::read(&run)?;
    let package = Package::read_for_run(&config.package, config.package_raw(), &run)?;
    if paths_overlap(&run, &package.directory) {
        let hint = relative_package_hint(config.package_raw(), &run);
        return Err(format!(
            "the run directory {} and the package directory {} overlap; place the run directory outside the package directory{hint}",
            run.display(),
            package.directory.display()
        ));
    }
    let warnings = config.validate_against_package(&package)?;
    for warning in warnings {
        eprintln!("smenos: warning: {warning}");
    }
    let prior = match part {
        Part::First => None,
        Part::Next | Part::Drain { .. } => Some(prior(&run, &config, &package, is_drain)?),
    };
    let part_number = match &prior {
        None => 1,
        Some(prior) => {
            let Some(next) = prior.start_count.checked_add(1) else {
                unreachable!("part counter does not overflow");
            };
            next
        }
    };
    if let Some(prior) = &prior {
        results::check_objective(&prior.results, &package.manifest.objective)?;
    }
    let brief_texts = if is_drain {
        BTreeMap::new()
    } else {
        config.briefs_read()?
    };
    let launch = if !is_drain {
        Some(resolve_agent_launch()?)
    } else {
        None
    };
    let effective_referee = config.effective_referee(&package).clone();
    let needs_agent_bwrap = !is_drain && config.sandbox == SandboxMode::Bwrap;
    let needs_referee_bwrap = !is_drain && effective_referee.needs_bwrap();
    let bwrap = if needs_agent_bwrap || package.manifest.judge.needs_bwrap() || needs_referee_bwrap
    {
        Some(Bwrap::find()?)
    } else {
        None
    };
    if let Some(bwrap) = &bwrap {
        if run.starts_with(PACKAGE_INSIDE) {
            return Err(format!(
                "{} is inside {PACKAGE_INSIDE}, which bwrap mounts for the problem package; move the run directory outside {PACKAGE_INSIDE}, or set sandbox to \"none\"",
                run.display()
            ));
        }
        if bwrap.is_system_or_tmp(&run) {
            return Err(format!(
                "{} is inside /tmp or a system directory, which bwrap mounts itself; move the run directory, or set sandbox to \"none\"",
                run.display()
            ));
        }
        if bwrap.overlaps_system(&package.directory) {
            return Err(format!(
                "package {} overlaps a system directory that bwrap mounts read-only, which would expose judge files at their host path; move the package directory outside system directories, or set sandbox to \"none\"",
                package.directory.display()
            ));
        }
    }
    if needs_agent_bwrap {
        if let Some(AgentLaunch::Custom(program)) = &launch
            && program.starts_with(PACKAGE_INSIDE)
        {
            return Err(custom_agent_inside_package_error(program, PACKAGE_INSIDE));
        }
        let _ = package_binds_for_agent(&package)?;
    }
    let accounts_dir = Setup::default_accounts_dir();
    if !is_drain {
        for group in &mut config.groups {
            let canonical = validate_and_canonicalize_account_auth(
                &group.slot.auth_file,
                &group.slot.account,
                group.slot.provider,
            )?;
            group.slot.auth_file = canonical;
        }
        if let Some(ref_spec) = &mut config.referee_model {
            let canonical = validate_and_canonicalize_account_auth(
                &ref_spec.auth_file,
                &ref_spec.account,
                ref_spec.provider,
            )
            .map_err(|error| format!("referee_model: {error}"))?;
            ref_spec.auth_file = canonical;
        }
    }
    if let Some(judge_spec) = &mut config.judge_model {
        let canonical = validate_and_canonicalize_account_auth(
            &judge_spec.auth_file,
            &judge_spec.account,
            judge_spec.provider,
        )
        .map_err(|error| format!("judge_model: {error}"))?;
        judge_spec.auth_file = canonical;
    }
    if !is_drain && let Some(accounts_dir) = &accounts_dir {
        let accounts_canonical = accounts_dir
            .canonicalize()
            .unwrap_or_else(|_| accounts_dir.clone());
        let mut first_agent: u32 = 1;
        for group in &config.groups {
            let slot = &group.slot;
            if let Some(brief) = &slot.brief {
                let label = match &slot.name {
                    Some(name) => format!("agent \"{name}\""),
                    None => format!("agent {first_agent}"),
                };
                let canonical = brief.canonicalize().map_err(|error| {
                    format!(
                        "cannot resolve brief {} of {label}: {error}",
                        brief.display()
                    )
                })?;
                if paths_overlap(brief, accounts_dir)
                    || paths_overlap(&canonical, accounts_dir)
                    || paths_overlap(&canonical, &accounts_canonical)
                {
                    return Err(format!(
                        "brief {} of {label} overlaps the protected accounts directory {}; place briefs outside credential directories",
                        brief.display(),
                        accounts_dir.display()
                    ));
                }
            }
            first_agent = first_agent.saturating_add(group.count);
        }
    }
    let executable = std::env::current_exe()
        .and_then(|path| path.canonicalize())
        .map_err(|error| format!("cannot find this program: {error}"))?;
    if needs_agent_bwrap && executable.starts_with(PACKAGE_INSIDE) {
        return Err(format!(
            "smenos executable {} is inside {PACKAGE_INSIDE}, which bwrap mounts for the problem package; move smenos outside {PACKAGE_INSIDE}, or set sandbox to \"none\"",
            executable.display()
        ));
    }
    let memory = if is_drain {
        None
    } else {
        ResourceLimit::new(
            config.agent_memory_bytes,
            config.agent_cpus,
            OomPolicy::Continue,
        )?
    };
    let judge_memory = ResourceLimit::new(
        Some(package.manifest.judge.memory_bytes),
        None,
        OomPolicy::Kill,
    )?;
    let referee_memory = match (&effective_referee, is_drain) {
        (RefereeSpec::Command { memory_bytes, .. }, false) => {
            ResourceLimit::new(Some(*memory_bytes), None, OomPolicy::Kill)?
        }
        _ => None,
    };
    let prior_events: &[JournalRecord] =
        prior.as_ref().map_or(&[], |prior| prior.events.as_slice());
    if !is_drain {
        let expected_legs: Vec<u64> = (0..config.agents as usize)
            .map(|idx| {
                prior
                    .as_ref()
                    .and_then(|prior| prior.current_legs.get(idx).copied())
                    .unwrap_or(1)
            })
            .collect();
        sweep_agents_directory(&run, &expected_legs)?;
    }
    let mut agents = Vec::with_capacity(config.agents as usize);
    let mut agent_epochs = Vec::with_capacity(config.agents as usize);
    let prior_referee_spent = prior.as_ref().map_or(0.0, |prior| prior.referee_spent);
    let mut spent = prior_referee_spent;
    let boot_at = since_epoch().as_secs();
    for number in 1..=config.agents {
        let idx = number as usize - 1;
        let (_, baton_mode, slot_leg_cap) =
            config.resolved_slot_role_and_baton(&package, number)?;
        let is_grown_slot = prior.as_ref().is_some_and(|prior| number > prior.agents);
        let current_leg = prior
            .as_ref()
            .and_then(|prior| prior.current_legs.get(idx).copied())
            .unwrap_or(1);
        let session_matches_leg =
            !is_grown_slot && session_matches_expected_leg(&run, number, current_leg)?;
        let session = session_directory(&run, number);
        let fresh =
            part == Part::First || is_grown_slot || !session_matches_leg || !session.is_dir();
        let mut journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
        if session_matches_leg {
            match part {
                Part::Next => {
                    journal.read()?;
                }
                Part::Drain { .. } => {
                    if let Some(warning) = journal.read_for_replace()? {
                        eprintln!(
                            "smenos: warning: agent {number} journal could not be fully read during drain ({warning}); spend recorded for this session may be incomplete"
                        );
                    }
                }
                Part::First => {}
            }
        }
        let fallback_prices = config.prices_for_agent(number);
        let mut spend_state = agent_spend_state(&run, prior_events, number)?;
        let tokens = journal.tokens();
        let leg_session_spent =
            spend_state.current_session_dollars(tokens, fallback_prices, number)?;
        let agent_spent = spend_state.total_dollars(tokens, fallback_prices, number)?;
        spent = add_finite_dollars(spent, agent_spent, "total run spend")?;
        let (epoch_model, epoch_prices) = if is_drain {
            match spend_state.active_epoch() {
                Some(active) => (active.model.clone(), active.prices.clone()),
                None => (
                    config.model_for_agent(number).to_owned(),
                    fallback_prices.clone(),
                ),
            }
        } else {
            (
                config.model_for_agent(number).to_owned(),
                fallback_prices.clone(),
            )
        };
        let epoch = AgentEpoch {
            agent: number,
            model: epoch_model,
            prices: epoch_prices,
            tokens,
        };
        spend_state.apply_start_epoch(&epoch)?;
        agent_epochs.push(epoch);
        let has_session = if is_drain { !fresh } else { true };
        let credential = (!is_drain).then(|| agent_credential(&config, number));
        let leg_submissions = prior
            .as_ref()
            .and_then(|prior| prior.leg_submissions.get(idx).copied())
            .unwrap_or(0);
        let leg_starts = if fresh {
            0
        } else {
            prior
                .as_ref()
                .and_then(|prior| prior.leg_starts.get(idx).copied())
                .unwrap_or(0)
        };
        if !fresh && !is_drain {
            sweep_inbox_atomic_temp_files(&session);
        }
        let leg_trace_start_offset = if fresh {
            trace_file_len(&run, number)
        } else {
            prior
                .as_ref()
                .and_then(|prior| prior.leg_trace_offsets.get(idx).copied())
                .unwrap_or(0)
        };
        let task_hints = if fresh || is_drain {
            LegTaskHints::default()
        } else {
            read_existing_task_hints(&session, baton_mode)?
        };
        let initial_tools = journal.tool_calls;
        let last_referee_tool_calls = if fresh {
            0
        } else {
            match prior
                .as_ref()
                .and_then(|prior| prior.last_referee_tool_calls.get(idx).copied().flatten())
            {
                None => 0,
                Some(LEGACY_REFEREE_WATERMARK_SENTINEL) => initial_tools,
                Some(recorded) => recorded.min(initial_tools),
            }
        };
        let window = config.context_window_for_agent(number);
        let ctx_threshold = (WRAP_UP_FRACTION * window as f64) as u64;
        let peak_ctx = journal.peak_context_tokens();
        let warned_context_wrap_up =
            !fresh && !is_drain && ctx_threshold > 0 && peak_ctx >= ctx_threshold;
        let warned_budget_wrap_up = !fresh
            && !is_drain
            && slot_leg_cap
                .is_some_and(|cap| reached_budget_cap(leg_session_spent, WRAP_UP_FRACTION * cap));
        agents.push((
            Agent {
                number,
                leg: LegState {
                    current: current_leg,
                    starts: leg_starts,
                    submissions: leg_submissions,
                    trace_start_offset: leg_trace_start_offset,
                    start_at: boot_at,
                    last_observed_tool_calls: initial_tools,
                    last_referee_tool_calls,
                    warned_context_wrap_up,
                    warned_budget_wrap_up,
                    quiesced_idle: false,
                    in_flight_referee: None,
                    task_hints,
                    pending_initial_notice: None,
                },
                prior_legs_tool_calls: 0,
                referee_disabled: false,
                credential,
                journal,
                spend_state,
                session,
                has_session,
                starts: prior
                    .as_ref()
                    .and_then(|prior| prior.starts.get(idx).copied())
                    .unwrap_or(0),
                restart_times: VecDeque::new(),
                continue_streak: 0,
                unhealthy_streak: 0,
                had_success_exit: false,
                had_prior_activity: false,
                last_exit_failed: false,
                last_failure_detail: None,
                last_journal_error: None,
                journal_rejections_this_start: 0,
                life: Life::Ended,
            },
            fresh,
            session_matches_leg,
        ));
    }
    if part == Part::Next && reached_budget_cap(spent, config.budget_dollars) {
        return Err(format!(
            "the run has spent ${spent:.2} and budget_dollars is {}; raise budget_dollars in {} to continue",
            config.budget_dollars,
            run.join(CONFIG_FILE_NAME).display()
        ));
    }
    if matches!(part, Part::Next | Part::Drain { .. })
        && let (Some(jmodel), Some(jbudget)) = (&config.judge_model, config.judge_budget_dollars)
    {
        let prior_judge_spent = judge_spend_dollars(&run, Some(&jmodel.prices), prior_events)?;
        if reached_budget_cap(prior_judge_spent, jbudget) {
            return Err(format!(
                "the judge has spent ${prior_judge_spent:.2} and judge_budget_dollars is {jbudget}; raise judge_budget_dollars in {} to continue",
                run.join(CONFIG_FILE_NAME).display()
            ));
        }
    }
    let judge = run.join(JUDGE_DIRECTORY_NAME);
    remove_dir_all_safe(&judge)?;
    remove_dir_all_safe(&run.join(JUDGE_BATON_DIRECTORY_NAME))?;
    if matches!(part, Part::Next | Part::Drain { .. }) {
        spool::clear_work_directory(&run)?;
    }
    let baton_dir = run.join(package.manifest.objective.baton_directory_name());
    let mut directories = vec![
        run.join(JUDGE_DIRECTORY_NAME),
        author_directory(&run, None),
        baton_dir.clone(),
    ];
    if !is_drain {
        directories.push(run.join(BIN_DIRECTORY_NAME));
        directories.push(run.join(TRACES_DIRECTORY_NAME));
        directories.push(spool::work_directory(&run));
    }
    for agent in 1..=config.agents {
        directories.push(author_directory(&run, Some(agent)));
    }
    for directory in &directories {
        directory_create(directory)?;
    }
    if !is_drain {
        spool::directories_create(&run, config.agents)?;
        for name in [SUBMIT_COMMAND, RESULTS_COMMAND] {
            link_bin_command(&run, &executable, name)?;
        }
    }
    let overlay_root = run.join(AGENT_OVERLAY_DIRECTORY_NAME);
    let has_no_overlay_metachar = |path: &Path| {
        !path
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .any(|&byte| byte == b',' || byte == b':')
    };
    let use_workspace_overlay = if let (false, SandboxMode::Bwrap, Some(bwrap_inst), Some(ws)) = (
        is_drain,
        config.sandbox,
        bwrap.as_ref(),
        package.workspace_dir.as_ref(),
    ) {
        if has_no_overlay_metachar(ws) && has_no_overlay_metachar(&run) {
            directory_create(&overlay_root)?;
            bwrap_inst.supports_overlay(&overlay_root)
        } else {
            false
        }
    } else {
        false
    };
    let authoritative_builtin = matches!(launch, Some(AgentLaunch::BuiltIn));
    let start_agent_proxies =
        !is_drain && (config.sandbox == SandboxMode::Bwrap || authoritative_builtin);
    let judge_proxy_spec = match (&config.judge_model, config.judge_budget_dollars) {
        (Some(spec), Some(jbudget)) => Some((spec, package.manifest.judge.concurrency, jbudget)),
        (None, None) => None,
        _ => unreachable!("validated config has judge_model and judge_budget_dollars together"),
    };
    if !is_drain && part != Part::First {
        for (agent, _, session_matches_leg) in &agents {
            if !*session_matches_leg {
                retire_session_directory(&run, agent.number)?;
                if prior
                    .as_ref()
                    .is_some_and(|prior| agent.number > prior.agents)
                {
                    reset_agent_spool_directory(&run, agent.number)?;
                }
            }
        }
    }
    let proxy = if start_agent_proxies || judge_proxy_spec.is_some() {
        let seed_tokens: Vec<TokenCounts> = agent_epochs.iter().map(|e| e.tokens).collect();
        let usage_dir = if !is_drain || judge_proxy_spec.is_some() {
            Some(run.join(PROXY_USAGE_DIRECTORY_NAME))
        } else {
            None
        };
        let started_proxy = Proxy::start(
            &config,
            judge_proxy_spec,
            package.manifest.judge.time_limit_seconds,
            start_agent_proxies,
            usage_dir,
            authoritative_builtin,
            &seed_tokens,
        )?;
        if config.judge_model.is_some() {
            assert_eq!(
                started_proxy.judge_slot_count(),
                package.manifest.judge.concurrency as usize,
                "proxy judge slot count matches manifest judge.concurrency"
            );
        }
        Some(started_proxy)
    } else {
        None
    };
    let setup = Setup {
        run,
        overlay_root,
        use_workspace_overlay,
        config,
        package,
        effective_referee,
        brief_texts,
        brief_overrides: BTreeMap::new(),
        accounts_dir,
        bwrap,
        proxy,
        memory,
        judge_memory,
        referee_memory,
        executable,
        launch,
    };
    if part == Part::First {
        file_write_atomic(&baton_dir.join(REJECTED_FILE_NAME), b"[]\n")?;
        match &setup.package.manifest.objective {
            Objective::SingleDirection { .. } => {}
            Objective::ParetoFrontier { .. } => {
                file_write_atomic(&baton_dir.join(FRONTIER_FILE_NAME), b"[]\n")?;
            }
            Objective::Catalog { .. } => {
                file_write_atomic(&baton_dir.join(CATALOG_FILE_NAME), b"[]\n")?;
            }
        }
    }
    let interrupted = Supervisor::spawn_interrupt_watcher();
    let starting = match (&setup.package.baseline, part) {
        (Some(files), Part::First) => {
            let kept = files_directory(&setup.run, None, STARTING_RECORD_NUMBER);
            remove_dir_all_safe(&kept)?;
            let eval_starting = || -> Result<Judgment, String> {
                files_copy(&setup.package.baseline_directory(), files, &kept)?;
                let raw_judgment =
                    judge_baseline_synchronously(&setup, &kept, &baton_dir, &interrupted)?;
                let judgment = settled(
                    &[],
                    STARTING_RECORD_NUMBER,
                    None,
                    BatonMode::Observe,
                    &setup.package.manifest.objective,
                    raw_judgment,
                );
                match &judgment {
                    Judgment::Valid { .. } => Ok(judgment),
                    Judgment::Invalid { code, feedback, .. } => {
                        let suffix = code
                            .as_deref()
                            .map_or_else(String::new, |c| format!(" (code: {c})"));
                        Err(format!(
                            "the judge does not accept the package's baseline ({feedback}); fix {} or remove it{suffix}",
                            setup.package.baseline_directory().display(),
                        ))
                    }
                    Judgment::JudgeFault {
                        fault, feedback, ..
                    } => Err(format!(
                        "the judge faulted on the package's baseline ({feedback}); fix {} or the judge ({})",
                        setup.package.baseline_directory().display(),
                        fault.as_str(),
                    )),
                }
            };
            match eval_starting() {
                Ok(judgment) => Some((files.clone(), judgment)),
                Err(error) => {
                    let _ = remove_dir_all_safe(&kept);
                    return Err(error);
                }
            }
        }
        (Some(_), Part::Next | Part::Drain { .. }) | (None, _) => None,
    };
    let mut notices: Vec<Option<String>> = Vec::new();
    if !is_drain {
        notices.reserve(agents.len());
        for (agent, fresh, _) in &agents {
            let notice = if *fresh {
                write_session_leg(&setup.run, agent.number, SessionLegMarker::Unseeded)?;
                setup.session_create_dirs(agent.number)?;
                if setup.config.sandbox == SandboxMode::Bwrap && setup.use_workspace_overlay {
                    let _ = prepare_agent_overlay_workdir(&setup.overlay_root, agent.number)?;
                }
                setup.session_refresh_with_hints(agent.number, &agent.leg.task_hints)?;
                None
            } else {
                if setup.config.sandbox == SandboxMode::Bwrap && setup.use_workspace_overlay {
                    let _ = prepare_agent_overlay_workdir(&setup.overlay_root, agent.number)?;
                }
                let changed =
                    setup.session_refresh_with_hints(agent.number, &agent.leg.task_hints)?;
                write_session_leg(
                    &setup.run,
                    agent.number,
                    SessionLegMarker::Leg(agent.leg.current),
                )?;
                if changed {
                    Some(INBOX_CONTINUES_TASK_CHANGED.to_owned())
                } else {
                    Some(INBOX_CONTINUES.to_owned())
                }
            };
            let _ = setup.command(agent.number, None)?;
            notices.push(notice);
        }
    }
    let now_secs = since_epoch().as_secs();
    let control = ControlSocket::bind(&setup.run, &lock)?;
    let start_epoch = since_epoch();
    let part_start_at = start_epoch.as_secs();
    let journal = match journal {
        Some(journal) => journal,
        None => open_journal_create_new(&setup.run)?,
    };
    let initial_standing = Supervisor::initial_standing(&setup.package.manifest.objective);
    let (deadline, ends_at, phase) = match part {
        Part::First | Part::Next => {
            let duration = setup.config.duration();
            (
                Instant::now() + duration,
                start_epoch + duration,
                Phase::Running,
            )
        }
        Part::Drain { .. } => (Instant::now(), start_epoch, Phase::DrainingJudges),
    };
    let budget_dollars = setup.config.budget_dollars;
    let judge_budget_dollars = setup.config.judge_budget_dollars;
    let prior_active_seconds = prior.as_ref().map_or(0, |p| p.prior_active_seconds);
    let (initial_spend_at_last_move, initial_last_move_active_secs) = match &prior {
        Some(p) if p.ended_stalled => (spent, Some(prior_active_seconds)),
        Some(p) => (p.spend_at_last_move.min(spent), p.last_move_active_secs),
        None => (0.0, None),
    };
    let next_settled_seq = prior
        .as_ref()
        .and_then(|p| {
            p.results
                .iter()
                .filter(|r| r.number > STARTING_RECORD_NUMBER)
                .map(|r| r.settled_seq.unwrap_or(r.number))
                .max()
        })
        .map_or(1, |max_seq| max_seq.saturating_add(1));
    let mut supervisor = Supervisor {
        setup,
        is_first_part: part == Part::First,
        is_drain,
        journal,
        agents: Vec::new(),
        draining_referees: Vec::new(),
        quiesced_credentials: Vec::new(),
        results: Vec::new(),
        next_settled_seq,
        standing: initial_standing,
        submissions: STARTING_RECORD_NUMBER,
        pending: BTreeMap::new(),
        judging: Vec::new(),
        usage_limited: Vec::new(),
        in_flight_custom_referee: None,
        last_custom_referee_swarm_tools: 0,
        last_custom_referee_settled_results: 0,
        referee_spent: prior_referee_spent,
        spend_at_last_move: initial_spend_at_last_move,
        last_move_active_secs: initial_last_move_active_secs,
        prior_active_seconds,
        budget_dollars,
        judge_budget_dollars,
        part_start_at,
        deadline,
        ends_at,
        phase,
        interrupted,
        control: Some(control),
        _lock: lock,
    };
    if let Some(prior) = prior.as_ref() {
        let logged_results: HashSet<u64> = prior
            .events
            .iter()
            .filter_map(|rec| match &rec.event {
                RunEvent::Result { number, .. } | RunEvent::Retracted { number, .. } => {
                    Some(*number)
                }
                _ => None,
            })
            .collect();
        let logged_withdrawals: HashSet<(u64, u64)> = prior
            .events
            .iter()
            .filter_map(|rec| match &rec.event {
                RunEvent::Withdrawn {
                    number,
                    withdrawn_by,
                    ..
                } => Some((*number, *withdrawn_by)),
                _ => None,
            })
            .collect();
        let mut max_reconciled_at = prior.last_event_at.unwrap_or(now_secs);
        for res in &prior.results {
            if !logged_results.contains(&res.number) {
                max_reconciled_at = max_reconciled_at.max(res.at);
                if let Verdict::Retracted { replaced_by, .. } = &res.verdict {
                    let Some(author) = res.author else {
                        unreachable!("validated retracted result has an author");
                    };
                    supervisor.journal.event_at(
                        &RunEvent::Retracted {
                            number: res.number,
                            agent: author.agent,
                            leg: author.leg,
                            leg_number: author.leg_number,
                            replaced_by: *replaced_by,
                        },
                        res.at,
                    )?;
                } else {
                    let ev = RunEvent::from_judged(res, res.judge_spend_dollars);
                    supervisor.journal.event_at(&ev, res.at)?;
                }
            }
        }
        for res in &prior.results {
            if let Some(withdrawn_by) = res.withdrawn_by()
                && !logged_withdrawals.contains(&(res.number, withdrawn_by))
            {
                let w_at = prior
                    .results
                    .iter()
                    .find(|item| item.number == withdrawn_by)
                    .map_or(res.at, |item| item.at);
                max_reconciled_at = max_reconciled_at.max(w_at);
                supervisor.journal.event_at(
                    &RunEvent::Withdrawn {
                        number: res.number,
                        agent: res.agent(),
                        withdrawn_by,
                    },
                    w_at,
                )?;
            }
        }
        if !prior.ended {
            supervisor.journal.event_at(
                &RunEvent::End {
                    reason: Reason::Interrupted.name().to_owned(),
                    spend_dollars: Some(spent),
                    agent: None,
                    submission: None,
                    output_last_line: None,
                },
                max_reconciled_at,
            )?;
        }
    }
    let start_agents = if is_drain {
        prior
            .as_ref()
            .map_or(supervisor.setup.config.agents, |prior| prior.agents)
    } else {
        supervisor.setup.config.agents
    };
    let start_epochs = if is_drain {
        &agent_epochs[..start_agents as usize]
    } else {
        &agent_epochs[..]
    };
    let start_names = if is_drain {
        prior.as_ref().map_or_else(
            || supervisor.setup.config.agent_names(),
            |prior| prior.effective_names.clone(),
        )
    } else {
        supervisor.setup.config.agent_names()
    };
    let start_event = RunEvent::Start {
        part: Some(part_number),
        ends_at: (!is_drain).then_some(supervisor.ends_at.as_secs()),
        budget_dollars: Some(supervisor.budget_dollars),
        judge_budget_dollars: supervisor.judge_budget_dollars,
        agents: start_agents,
        sandbox: supervisor.setup.config.sandbox,
        agent_epochs: start_epochs.to_vec(),
        names: start_names,
        drain: is_drain,
        max_submissions: match part {
            Part::Drain { max_submissions } => max_submissions.map(NonZeroUsize::get),
            Part::First | Part::Next => None,
        },
    };
    supervisor.journal.event_at(&start_event, part_start_at)?;
    if let Some((files, judgment)) = starting {
        supervisor.result_add(STARTING_RECORD_NUMBER, None, None, files, judgment)?;
    }
    let mut fresh_flags = Vec::with_capacity(agents.len());
    for (agent, fresh, _) in agents {
        supervisor.agents.push(agent);
        fresh_flags.push(fresh);
    }
    if let Some(prior) = prior {
        supervisor.results = prior.results;
        supervisor.standing = match supervisor.setup.package.manifest.objective {
            Objective::SingleDirection { .. } => Standing::SingleDirection(prior.record),
            Objective::ParetoFrontier { .. } => Standing::ParetoFrontier(prior.frontier),
            Objective::Catalog { .. } => Standing::Catalog(prior.catalog),
        };
        supervisor.submissions = prior.submissions;
        for accepted in prior.unjudged {
            supervisor.enqueue_accepted(accepted);
        }
        supervisor.standing_refresh()?;
        for (agent, notice) in supervisor.agents.iter_mut().zip(notices) {
            if let Some(text) = notice {
                inbox_deliver(agent, INBOX_PART_KIND, &text)?;
            }
        }
    }
    supervisor.sync_baton_disk()?;
    supervisor.last_custom_referee_swarm_tools = supervisor.total_swarm_tool_calls();
    supervisor.last_custom_referee_settled_results = supervisor.results.len();
    match part {
        Part::First | Part::Next => {
            for (index, fresh) in fresh_flags.into_iter().enumerate() {
                if fresh {
                    supervisor.seed_leg_workspace(index)?;
                    supervisor.setup.session_refresh_with_hints(
                        supervisor.agents[index].number,
                        &supervisor.agents[index].leg.task_hints,
                    )?;
                    write_session_leg(
                        &supervisor.setup.run,
                        supervisor.agents[index].number,
                        SessionLegMarker::Leg(supervisor.agents[index].leg.current),
                    )?;
                    supervisor.agent_start(index)?;
                } else if let Some(hard_reason) = supervisor.hard_leg_cap_reason(index)? {
                    if let Some(reason) =
                        supervisor.begin_or_defer_cap_reset(index, hard_reason, None)?
                    {
                        return supervisor.finish(reason);
                    }
                } else {
                    supervisor.agent_start(index)?;
                }
            }
            let reason = supervisor.supervise()?;
            supervisor.finish(reason)
        }
        Part::Drain { max_submissions } => supervisor.drain(max_submissions),
    }
}

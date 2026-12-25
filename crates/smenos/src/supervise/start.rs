use super::{
    AGENT_JOURNAL_FILE_NAME, Agent, AgentLaunch, INBOX_CONTINUES, INBOX_CONTINUES_TASK_CHANGED,
    INBOX_PART_KIND, LegState, Life, Part, Phase, Reason, STARTING_RECORD_NUMBER, Setup, Standing,
    Supervisor, agent_credential, control::ControlSocket, control::canonicalize_run_arg,
    custom_agent_inside_package_error, lifecycle::inbox_deliver, pipeline::settled,
    resolve_agent_launch,
};
use crate::auth::validate_and_canonicalize_account_auth;
use crate::config::{
    BIN_DIRECTORY_NAME, CONFIG_FILE_NAME, Config, JOURNAL_FILE_NAME, JUDGE_DIRECTORY_NAME,
    Objective, PROXY_USAGE_DIRECTORY_NAME, Package, RESULTS_COMMAND, SUBMIT_COMMAND, SandboxMode,
    directory_create, files_copy, files_regular, relative_package_hint,
};
use crate::events::{
    EVENT_AGENT_REPLACED, EVENT_LEG_RESET, JournalRecord, RunEvent, events, part_last, since_epoch,
    validate_submission_event,
};
use crate::fs_safe::remove_dir_all_safe;
use crate::judge::{Judging, Judgment, Outcome, PreflightOutcome, Preflighting, SubmissionFiles};
use crate::proxy::Proxy;
use crate::results::{self, Judged, Verdict, author_directory, files_directory};
use crate::sandbox::{Bwrap, MemoryLimit, OomPolicy, PACKAGE_INSIDE, package_binds_for_agent};
use crate::session_dir::{
    LegTaskHints, SessionLegMarker, TRACES_DIRECTORY_NAME, link_bin_command, lock_run_exclusive,
    open_journal_append, open_journal_create_new, paths_overlap, read_existing_task_hints,
    reset_agent_spool_directory, retire_session_directory, session_directory,
    session_matches_expected_leg, session_provider, sweep_agents_directory,
    sweep_inbox_atomic_temp_files, trace_file_len, write_session_leg,
};
use crate::spend::{
    AgentEpoch, AgentJournal, TokenCounts, add_finite_dollars, agent_spend_state,
    referee_spend_total,
};
use crate::spool::{self, Accepted};
use serde_json::json;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::path::Path;
use std::time::Instant;

struct Prior {
    ended: bool,
    start_count: u64,
    agents: u32,
    effective_names: Vec<Option<String>>,
    events: Vec<JournalRecord>,
    last_event_at: Option<u64>,
    starts: Vec<u64>,
    current_legs: Vec<u64>,
    leg_trace_offsets: Vec<u64>,
    leg_submissions: Vec<u64>,
    referee_spent: f64,
    submissions: u64,
    unjudged: VecDeque<Accepted>,
    record: Option<u64>,
    frontier: Vec<u64>,
    catalog: Vec<u64>,
    results: Vec<Judged>,
    unlogged_spends: BTreeMap<u64, f64>,
}

fn prior(run: &Path, config: &Config, is_drain: bool) -> Result<Prior, String> {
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
        isolated,
        sandbox,
        names,
        ..
    } = &started_rec.event
    else {
        unreachable!("part_last returned a Start event");
    };
    let agents = *agents;
    let isolated = *isolated;
    let sandbox = *sandbox;
    if config.agents < agents {
        return Err(format!(
            "agents is {} but the run had {agents}; the results and the spend of every agent stay in the run, so agents may grow, never shrink: set it to {agents} or more",
            config.agents
        ));
    }
    if config.isolated != isolated {
        return Err(format!(
            "isolated is {} but the run started with {}; its sessions hold the paths that value shows: set it back",
            json!(config.isolated),
            json!(isolated)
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
    for rec in &records {
        match &rec.event {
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
                    leg_trace_offsets[*agent as usize - 1] = *trace_offset;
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
                    leg_trace_offsets[*agent as usize - 1] = *trace_offset;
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
    let journal_withdrawals: Vec<(u64, u64)> = records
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
    let (results, mut unlogged_spends) =
        results::read_all_and_reconcile(run, &journal_withdrawals)?;
    let mut leg_submissions = vec![0_u64; config.agents as usize];
    let mut seen_submissions = HashSet::new();
    let mut unjudged = VecDeque::new();
    let mut submissions = STARTING_RECORD_NUMBER;
    let mut record = None;
    let mut frontier = Vec::new();
    let mut catalog = Vec::new();
    for rec in &records {
        match &rec.event {
            RunEvent::Submission {
                number,
                agent,
                leg,
                leg_number,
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
                    unjudged.push_back(Accepted {
                        number: *number,
                        agent: *agent,
                        leg: *leg,
                        leg_number: *leg_number,
                        files: files_regular(&files_directory(run, Some(*agent), *number))?,
                    });
                }
            }
            RunEvent::Record { number, .. } => {
                record = Some(*number);
            }
            RunEvent::RecordNone => {
                record = None;
            }
            RunEvent::Frontier { numbers } => {
                frontier.clone_from(numbers);
            }
            RunEvent::Catalog { numbers } => {
                catalog.clone_from(numbers);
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
    let start_count = records
        .iter()
        .filter(|rec| matches!(rec.event, RunEvent::Start { .. }))
        .count() as u64;
    assert!(start_count >= 1, "prior run has at least one start event");
    let logged_result_ids: HashSet<u64> = records
        .iter()
        .filter_map(|rec| match &rec.event {
            RunEvent::Result { number, .. } | RunEvent::Retracted { number, .. } => Some(*number),
            _ => None,
        })
        .collect();
    unlogged_spends.retain(|num, _| !logged_result_ids.contains(num));
    Ok(Prior {
        ended,
        start_count,
        agents,
        effective_names,
        events: records,
        last_event_at,
        starts,
        current_legs,
        leg_trace_offsets,
        leg_submissions,
        referee_spent,
        submissions,
        unjudged,
        record,
        frontier,
        catalog,
        results,
        unlogged_spends,
    })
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
    let prior = match part {
        Part::First => None,
        Part::Next | Part::Drain { .. } => Some(prior(&run, &config, is_drain)?),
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
    let package = Package::read_for_run(&config.package, config.package_raw(), &run)?;
    if paths_overlap(&run, &package.directory) {
        let hint = relative_package_hint(config.package_raw(), &run);
        return Err(format!(
            "the run directory {} and the package directory {} overlap; place the run directory outside the package directory{hint}",
            run.display(),
            package.directory.display()
        ));
    }
    package.judge.check_concurrency(config.judge_concurrency)?;
    if let Some(prior) = &prior {
        results::check_objective(&prior.results, &package.judge.objective)?;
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
    if config.judge_proxy.is_some() && package.judge.sandbox != SandboxMode::Bwrap {
        return Err(
            "judge_proxy requires judge sandbox \"bwrap\" in judge.json; set sandbox to \"bwrap\" in judge.json or remove judge_proxy"
                .to_owned(),
        );
    }
    let needs_agent_bwrap = !is_drain && config.sandbox == SandboxMode::Bwrap;
    let bwrap = if needs_agent_bwrap || package.judge.needs_bwrap() {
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
    }
    let agent_bwrap = needs_agent_bwrap.then_some(bwrap.as_ref()).flatten();
    if let Some(agent_bwrap) = agent_bwrap {
        if agent_bwrap.overlaps_system(&package.directory) {
            return Err(format!(
                "package {} overlaps a system directory that bwrap mounts read-only, which would expose judge files at their host path; move the package directory outside system directories, or set sandbox to \"none\"",
                package.directory.display()
            ));
        }
        if let Some(AgentLaunch::Custom(program)) = &launch
            && program.starts_with(PACKAGE_INSIDE)
        {
            return Err(custom_agent_inside_package_error(program, PACKAGE_INSIDE));
        }
        package_binds_for_agent(&package.directory)?;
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
    }
    if let Some(judge_proxy) = &mut config.judge_proxy {
        assert!(
            !judge_proxy.is_empty(),
            "validated judge_proxy has at least one endpoint"
        );
        assert!(bwrap.is_some(), "judge_proxy requires bwrap to be probed");
        for (name, endpoint) in judge_proxy.iter_mut() {
            let canonical = validate_and_canonicalize_account_auth(
                &endpoint.auth_file,
                &endpoint.auth_account,
                endpoint.provider,
            )
            .map_err(|error| format!("judge_proxy.{name}: {error}"))?;
            endpoint.auth_file = canonical;
        }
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
    let memory = match (is_drain, config.agent_memory_bytes) {
        (true, _) | (false, None) => None,
        (false, Some(bytes)) => Some(MemoryLimit::probe(
            bytes,
            "agent_memory_bytes",
            OomPolicy::Continue,
        )?),
    };
    let judge_memory = MemoryLimit::probe(
        package.judge.limits.memory_bytes,
        "judge.memory_bytes",
        OomPolicy::Kill,
    )?;
    let preflight_memory = match &package.judge.preflight {
        Some(preflight) => Some(MemoryLimit::probe(
            preflight.memory_bytes,
            "judge.preflight.memory_bytes",
            OomPolicy::Kill,
        )?),
        None => None,
    };
    let recheck_memory = match &package.judge.recheck {
        Some(recheck) => Some(MemoryLimit::probe(
            recheck.memory_bytes,
            "judge.recheck.memory_bytes",
            OomPolicy::Kill,
        )?),
        None => None,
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
    let boot_instant = Instant::now();
    for number in 1..=config.agents {
        let idx = number as usize - 1;
        let is_grown_slot = prior.as_ref().is_some_and(|prior| number > prior.agents);
        if !is_drain && is_grown_slot {
            retire_session_directory(&run, number)?;
            reset_agent_spool_directory(&run, number)?;
        }
        let current_leg = prior
            .as_ref()
            .and_then(|prior| prior.current_legs.get(idx).copied())
            .unwrap_or(1);
        let session_matches_leg =
            !is_grown_slot && session_matches_expected_leg(&run, number, current_leg)?;
        let session = session_directory(&run, number);
        let mut journal = AgentJournal::new(session.join(AGENT_JOURNAL_FILE_NAME));
        if matches!(part, Part::Next | Part::Drain { .. }) && session_matches_leg {
            journal.read()?;
        }
        let fallback_prices = config.prices_for_agent(number);
        let mut spend_state = agent_spend_state(&run, prior_events, number)?;
        let tokens = journal.tokens();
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
        let fresh =
            part == Part::First || is_grown_slot || !session_matches_leg || !session.is_dir();
        let has_session = if is_drain { !fresh } else { true };
        let credential = (!is_drain).then(|| agent_credential(&config, number));
        let leg_submissions = prior
            .as_ref()
            .and_then(|prior| prior.leg_submissions.get(idx).copied())
            .unwrap_or(0);
        let leg_resumed = !fresh;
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
            read_existing_task_hints(&session)?
        };
        let initial_tools = journal.tool_calls;
        agents.push((
            Agent {
                number,
                leg: LegState {
                    current: current_leg,
                    submissions: leg_submissions,
                    resumed: leg_resumed,
                    trace_start_offset: leg_trace_start_offset,
                    start_at: boot_at,
                    last_referee_tool_calls: initial_tools,
                    last_referee_at: boot_instant,
                    in_flight_referee: None,
                    pending_referee_reset: None,
                    task_hints,
                },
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
        ));
    }
    if part == Part::Next && spent >= config.budget_dollars {
        return Err(format!(
            "the run has spent ${spent:.2} and budget_dollars is {}; raise budget_dollars in {} to continue",
            config.budget_dollars,
            run.join(CONFIG_FILE_NAME).display()
        ));
    }
    let judge = run.join(JUDGE_DIRECTORY_NAME);
    remove_dir_all_safe(&judge)?;
    if matches!(part, Part::Next | Part::Drain { .. }) {
        spool::clear_work_directory(&run)?;
    }
    let mut directories = vec![
        run.join(JUDGE_DIRECTORY_NAME),
        author_directory(&run, None),
        run.join(package.judge.objective.baton_directory_name()),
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
    let authoritative_builtin = matches!(launch, Some(AgentLaunch::BuiltIn));
    let start_agent_proxies =
        !is_drain && (config.sandbox == SandboxMode::Bwrap || authoritative_builtin);
    let proxy = if start_agent_proxies || config.judge_proxy.is_some() {
        let judge_timeout = package.judge.limits.time_limit_seconds.max(
            package
                .judge
                .recheck
                .as_ref()
                .map_or(0, |recheck| recheck.time_limit_seconds),
        );
        let seed_tokens: Vec<TokenCounts> = agent_epochs.iter().map(|e| e.tokens).collect();
        Some(Proxy::start(
            &config,
            judge_timeout,
            start_agent_proxies,
            (!is_drain).then(|| run.join(PROXY_USAGE_DIRECTORY_NAME)),
            authoritative_builtin,
            &seed_tokens,
        )?)
    } else {
        None
    };
    let setup = Setup {
        run,
        config,
        package,
        brief_texts,
        brief_overrides: BTreeMap::new(),
        accounts_dir,
        bwrap,
        proxy,
        memory,
        judge_memory,
        preflight_memory,
        recheck_memory,
        executable,
        launch,
    };
    let starting = match (&setup.package.record, part) {
        (Some(files), Part::First) => {
            let kept = files_directory(&setup.run, None, STARTING_RECORD_NUMBER);
            remove_dir_all_safe(&kept)?;
            let eval_starting = || -> Result<Judgment, String> {
                files_copy(&setup.package.record_directory(), files, &kept)?;
                let runtime = setup.judge_runtime();
                let submission = SubmissionFiles {
                    number: STARTING_RECORD_NUMBER,
                    directory: &kept,
                    names: files,
                };
                let preflight_rejection = if setup.package.judge.preflight.is_some() {
                    match Preflighting::start(&setup.run, &setup.package, submission, &runtime)?
                        .wait(&runtime)?
                    {
                        PreflightOutcome::Passed => None,
                        PreflightOutcome::Rejected(judgment) => Some(judgment),
                    }
                } else {
                    None
                };
                let judgment = match preflight_rejection {
                    Some(judgment) => judgment,
                    None => match Judging::start(
                        &setup.run,
                        &setup.package,
                        submission,
                        false,
                        &runtime,
                    )?
                    .wait(&runtime)?
                    {
                        Outcome::Judged(judgment) => judgment,
                        Outcome::UsageLimit(Some(line)) => {
                            return Err(format!(
                                "the judge reached its usage limit on the package's starting record ({line}); try again later"
                            ));
                        }
                        Outcome::UsageLimit(None) => {
                            return Err(
                                "the judge reached its usage limit on the package's starting record; try again later"
                                    .to_owned(),
                            );
                        }
                    },
                };
                let judgment = settled(
                    &[],
                    STARTING_RECORD_NUMBER,
                    None,
                    setup.config.isolated,
                    judgment,
                );
                if let Verdict::Invalid {
                    failure_reason,
                    notes,
                } = &judgment.verdict
                {
                    return Err(format!(
                        "the judge does not accept the package's starting record ({notes}); fix {} or remove it (failure_reason: {})",
                        setup.package.record_directory().display(),
                        failure_reason.as_str()
                    ));
                }
                Ok(judgment)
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
        for (agent, fresh) in &agents {
            let notice = if *fresh {
                if part != Part::First {
                    retire_session_directory(&setup.run, agent.number)?;
                }
                write_session_leg(&setup.run, agent.number, SessionLegMarker::Unseeded)?;
                setup.session_create_with_hints(agent.number, &agent.leg.task_hints)?;
                if setup.config.relay.is_none() {
                    write_session_leg(
                        &setup.run,
                        agent.number,
                        SessionLegMarker::Leg(agent.leg.current),
                    )?;
                }
                None
            } else if setup.session_refresh_with_hints(agent.number, &agent.leg.task_hints)? {
                write_session_leg(
                    &setup.run,
                    agent.number,
                    SessionLegMarker::Leg(agent.leg.current),
                )?;
                Some(INBOX_CONTINUES_TASK_CHANGED.to_owned())
            } else {
                write_session_leg(
                    &setup.run,
                    agent.number,
                    SessionLegMarker::Leg(agent.leg.current),
                )?;
                Some(INBOX_CONTINUES.to_owned())
            };
            setup.command(agent.number, None)?;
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
    let initial_standing = Supervisor::initial_standing(&setup.package.judge.objective);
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
    let judge_concurrency = setup.config.judge_concurrency;
    assert!(
        judge_concurrency > 0,
        "validated judge_concurrency is at least one"
    );
    let mut supervisor = Supervisor {
        setup,
        is_first_part: part == Part::First,
        is_drain,
        journal,
        agents: Vec::new(),
        draining_referees: Vec::new(),
        quiesced_credentials: Vec::new(),
        results: Vec::new(),
        standing: initial_standing,
        submissions: STARTING_RECORD_NUMBER,
        pipeline: BTreeMap::new(),
        commit_version: 0,
        result_commit_versions: BTreeMap::new(),
        withdrawal_commit_versions: Vec::new(),
        referee_spent: prior_referee_spent,
        budget_dollars,
        judge_concurrency,
        part_start_at,
        deadline,
        ends_at,
        phase,
        interrupted: Supervisor::spawn_interrupt_watcher(),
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
        let mut prior_cmd_spends: BTreeMap<u64, f64> = BTreeMap::new();
        for rec in &prior.events {
            match &rec.event {
                RunEvent::JudgeCommand {
                    number,
                    judge_spend_dollars,
                } => {
                    prior_cmd_spends.insert(*number, *judge_spend_dollars);
                }
                RunEvent::Recheck {
                    number,
                    command_spend_dollars: Some(d),
                    ..
                } => {
                    prior_cmd_spends.entry(*number).or_insert(*d);
                }
                _ => {}
            }
        }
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
                    let spend = prior
                        .unlogged_spends
                        .get(&res.number)
                        .or_else(|| prior_cmd_spends.get(&res.number))
                        .copied();
                    let ev = RunEvent::from_judged(res, spend);
                    supervisor.journal.event_at(&ev, res.at)?;
                }
            }
        }
        for res in &prior.results {
            if let Verdict::Withdrawn { withdrawn_by, .. } = &res.verdict
                && !logged_withdrawals.contains(&(res.number, *withdrawn_by))
            {
                let w_at = prior
                    .results
                    .iter()
                    .find(|item| item.number == *withdrawn_by)
                    .map_or(res.at, |item| item.at);
                max_reconciled_at = max_reconciled_at.max(w_at);
                supervisor.journal.event_at(
                    &RunEvent::Withdrawn {
                        number: res.number,
                        agent: res.agent(),
                        withdrawn_by: *withdrawn_by,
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
        agents: start_agents,
        isolated: supervisor.setup.config.isolated,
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
        supervisor.result_add(STARTING_RECORD_NUMBER, None, files, judgment)?;
    }
    let mut fresh_flags = Vec::with_capacity(agents.len());
    for (agent, fresh) in agents {
        supervisor.agents.push(agent);
        fresh_flags.push(fresh);
    }
    if let Some(prior) = prior {
        supervisor.results = prior.results;
        supervisor.standing = match supervisor.setup.package.judge.objective {
            Objective::SingleDirection { .. } => Standing::SingleDirection(prior.record),
            Objective::ParetoFrontier { .. } => Standing::ParetoFrontier(prior.frontier),
            Objective::Catalog => Standing::Catalog(prior.catalog),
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
    match part {
        Part::First | Part::Next => {
            for (index, fresh) in fresh_flags.into_iter().enumerate() {
                if fresh && supervisor.setup.config.relay.is_some() {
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

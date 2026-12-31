use super::{
    Agent, AgentLaunch, EMPTY_PUBLIC_DIRECTORY_NAME, INBOX_CONTINUES,
    INBOX_CONTINUES_TASK_CHANGED_HEADER, INBOX_PART_KIND, JUDGE_BATON_DIRECTORY_NAME,
    LegResetReason, LegState, Life, Part, Phase, Reason, STARTING_RECORD_NUMBER, Setup, Standing,
    Supervisor, WrapUp, agent_credential,
    control::{ControlSocket, canonicalize_run_cli},
    custom_agent_inside_package_error, format_task_changed_notice,
    leg_ops::should_forgive_deferred_referee_reset,
    lifecycle::inbox_deliver,
    prior::{LEGACY_REFEREE_WATERMARK_SENTINEL, prior},
    resolve_agent_launch, spawn_interrupt_watcher,
};
use crate::auth::{accounts_root, validate_and_canonicalize_account_auth};
use crate::config::{
    BIN_DIRECTORY_NAME, CONFIG_FILE_NAME, Config, JOURNAL_FILE_NAME, JUDGE_DIRECTORY_NAME,
    Objective, PROXY_USAGE_DIRECTORY_NAME, Package, REFEREE_DIRECTORY_NAME, RESULTS_COMMAND,
    RefereeScope, RefereeSpec, SUBMIT_COMMAND, SandboxMode, WRAP_UP_FRACTION, directory_create,
    files_copy, relative_package_hint,
};
use crate::events::{JournalRecord, RunEvent, since_epoch};
use crate::fs_safe::{
    chmod_dir_exact_nofollow, prepare_agent_overlay_workdir, prepare_agent_tmp_directory,
    probe_descriptor_fs, remove_dir_all_safe,
};
use crate::judge::{Judgment, evaluate_baseline_synchronously, prepare_empty_baton_dir};
use crate::proxy::Proxy;
use crate::results::{self, Verdict, author_directory, files_directory};
use crate::sandbox::{
    Bwrap, OomPolicy, PACKAGE_INSIDE, ResourceLimit, Seatbelt, is_bwrap_reserved_path,
    is_seatbelt_reserved_path, judge_denied_package_paths, package_binds_for_agent,
    path_has_overlay_metachar, referee_allowed_package_dirs, validate_agent_public_package,
};
use crate::scaffold::check_macos_nested_judge_sandbox;
#[cfg(target_os = "macos")]
use crate::session_dir::write_macos_nohup_shim;
use crate::session_dir::{
    AGENT_OVERLAY_DIRECTORY_NAME, SessionLegMarker, TRACES_DIRECTORY_NAME, create_session_subdirs,
    link_bin_command, lock_run_exclusive, open_journal_append, open_journal_create_new,
    paths_overlap, read_existing_seeded_line, reset_agent_spool_directory,
    retire_session_directory, session_directory, session_matches_expected_leg,
    session_task_differs, sweep_agents_directory, sweep_inbox_atomic_temp_files, trace_file_len,
    validate_task_bytes, write_session_leg,
};
use crate::spend::{
    AgentEpoch, AgentJournal, add_finite_dollars, agent_spend_state, budget_cap_reached,
    judge_spend_dollars,
};
use crate::spool;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

pub fn run(run_raw: &str, part: Part) -> Result<(), String> {
    let is_drain = matches!(part, Part::Drain { .. });
    let run = canonicalize_run_cli(run_raw)?;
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
    probe_descriptor_fs(&run)?;
    probe_descriptor_fs(&package.directory)?;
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
        Part::Next | Part::Drain { .. } => Some(prior(&run, &config, is_drain)?),
    };
    if is_drain {
        package
            .manifest
            .judge
            .sandbox
            .check_host_supported("judge.sandbox")?;
    } else {
        config.check_host_supported(&package)?;
    }
    check_macos_nested_judge_sandbox(&package)?;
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
        if is_bwrap_reserved_path(&run) {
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
    let needs_agent_seatbelt = !is_drain && config.sandbox == SandboxMode::Seatbelt;
    let needs_referee_seatbelt = !is_drain && effective_referee.needs_seatbelt();
    let seatbelt = if needs_agent_seatbelt
        || package.manifest.judge.needs_seatbelt()
        || needs_referee_seatbelt
    {
        Some(Seatbelt::probe()?)
    } else {
        None
    };
    if let Some(seatbelt) = &seatbelt {
        if is_seatbelt_reserved_path(&run) {
            return Err(format!(
                "{} is inside a system directory reserved by seatbelt; move the run directory, or set sandbox to \"none\"",
                run.display()
            ));
        }
        if seatbelt.overlaps_system(&package.directory) {
            return Err(format!(
                "package {} overlaps a system or toolchain directory that seatbelt exposes read-only, which would expose judge files at their host path; move the package directory outside system directories, or set sandbox to \"none\"",
                package.directory.display()
            ));
        }
    }
    if needs_agent_seatbelt {
        let _ = validate_agent_public_package(&package)?;
    }
    if package.manifest.judge.needs_seatbelt() {
        let _ = judge_denied_package_paths(&package.directory)?;
    }
    if needs_referee_seatbelt {
        let _ = referee_allowed_package_dirs(&package.directory)?;
    }
    let accounts_dir = accounts_root().ok();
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
        match &prior {
            Some(prior) => sweep_agents_directory(&run, &prior.current_legs)?,
            None => sweep_agents_directory(&run, &vec![1_u64; config.agents as usize])?,
        }
    }
    let mut agents = Vec::with_capacity(config.agents as usize);
    let mut agent_epochs = Vec::with_capacity(config.agents as usize);
    let prior_referee_spent = prior.as_ref().map_or(0.0, |prior| prior.referee_spent);
    let unledgered_prior_referee_spent = prior
        .as_ref()
        .map_or(0.0, |prior| prior.unledgered_prior_referee_spent);
    let mut worker_spent = 0.0_f64;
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
        let mut journal = AgentJournal::new(&run, number);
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
        let agent_spent = spend_state.total_dollars(tokens, fallback_prices, number)?;
        worker_spent = add_finite_dollars(worker_spent, agent_spent, "total run spend")?;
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
        let leg_start_at = if fresh {
            boot_at
        } else {
            prior
                .as_ref()
                .and_then(|prior| prior.leg_start_ats.get(idx).copied().flatten())
                .unwrap_or(boot_at)
        };
        let seeded_line = if fresh || is_drain {
            None
        } else {
            read_existing_seeded_line(&session, baton_mode)?
        };
        let initial_tools = journal.tool_calls;
        let last_referee_tool_calls = if fresh {
            0
        } else {
            prior
                .as_ref()
                .and_then(|prior| prior.last_referee_tool_calls.get(idx).copied().flatten())
                .map_or(0, |recorded| recorded.min(initial_tools))
        };
        let last_referee_check_at = if fresh {
            Instant::now()
        } else {
            let elapsed = prior
                .as_ref()
                .and_then(|prior| prior.slot_referee_elapsed_secs.get(idx).copied())
                .unwrap_or(0);
            Instant::now()
                .checked_sub(Duration::from_secs(elapsed))
                .unwrap_or_else(Instant::now)
        };
        let referee_warn_count = if fresh {
            0
        } else {
            prior
                .as_ref()
                .and_then(|prior| prior.leg_referee_warn_counts.get(idx).copied())
                .unwrap_or(0)
        };
        let prior_legs_tool_calls = prior
            .as_ref()
            .and_then(|prior| prior.prior_legs_tool_calls.get(idx).copied())
            .unwrap_or(0);
        let window = config.context_window_for_agent(number);
        let ctx_threshold = (WRAP_UP_FRACTION * window as f64) as u64;
        let warned_context = !fresh
            && !is_drain
            && ctx_threshold > 0
            && journal.peak_context_tokens() >= ctx_threshold;
        let warned_budget = if !fresh
            && !is_drain
            && let Some(leg_cap) = slot_leg_cap
        {
            let leg_spend = spend_state.current_session_dollars(tokens, fallback_prices, number)?;
            let threshold = WRAP_UP_FRACTION * leg_cap;
            threshold > 0.0 && budget_cap_reached(leg_spend, threshold)
        } else {
            false
        };
        let allow_archive_carryover = prior
            .as_ref()
            .and_then(|prior| prior.allow_archive_carryover.get(idx).copied())
            .unwrap_or(true);
        let wrap_up = if warned_context || warned_budget {
            WrapUp::CapWarned { low_tool_exits: 0 }
        } else {
            WrapUp::Active
        };
        agents.push((
            Agent {
                number,
                leg: LegState {
                    current: current_leg,
                    starts: leg_starts,
                    submissions: leg_submissions,
                    trace_start_offset: leg_trace_start_offset,
                    start_at: leg_start_at,
                    last_referee_tool_calls,
                    last_referee_check_at,
                    referee_warn_count,
                    refusal_recoveries: 0,
                    warned_context,
                    warned_budget,
                    wrap_up,
                    quiesced_idle: false,
                    in_flight_referee: None,
                    seeded_line,
                    pending_initial_notice: None,
                    carried_leg_summary: None,
                    allow_archive_carryover,
                },
                prior_legs_tool_calls,
                zero_sub_completed_streak: 0,
                steering_generation: 0,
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
    let spent = add_finite_dollars(worker_spent, prior_referee_spent, "total run spend")?;
    if part == Part::Next && budget_cap_reached(spent, config.budget_dollars) {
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
        if budget_cap_reached(prior_judge_spent, jbudget) {
            return Err(format!(
                "the judge has spent ${prior_judge_spent:.2} and judge_budget_dollars is {jbudget}; raise judge_budget_dollars in {} to continue",
                run.join(CONFIG_FILE_NAME).display()
            ));
        }
    }
    let judge = run.join(JUDGE_DIRECTORY_NAME);
    remove_dir_all_safe(&judge)?;
    remove_dir_all_safe(&run.join(JUDGE_BATON_DIRECTORY_NAME))?;
    remove_dir_all_safe(&run.join(REFEREE_DIRECTORY_NAME))?;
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
        #[cfg(target_os = "macos")]
        write_macos_nohup_shim(&run)?;
        if config.sandbox == SandboxMode::Seatbelt && package.public_dir.is_none() {
            let empty_pub = run.join(EMPTY_PUBLIC_DIRECTORY_NAME);
            remove_dir_all_safe(&empty_pub)?;
            directory_create(&empty_pub)?;
            chmod_dir_exact_nofollow(&empty_pub, 0o555)?;
        }
    }
    let overlay_root = run.join(AGENT_OVERLAY_DIRECTORY_NAME);
    let use_workspace_overlay = if let (false, SandboxMode::Bwrap, Some(bwrap_inst), Some(ws)) = (
        is_drain,
        config.sandbox,
        bwrap.as_ref(),
        package.workspace_dir.as_ref(),
    ) {
        if !path_has_overlay_metachar(ws) && !path_has_overlay_metachar(&run) {
            directory_create(&overlay_root)?;
            bwrap_inst.supports_overlay(&overlay_root)
        } else {
            false
        }
    } else {
        false
    };
    let authoritative_builtin = matches!(launch, Some(AgentLaunch::BuiltIn));
    let start_agent_proxies = !is_drain && (config.sandbox.is_isolated() || authoritative_builtin);
    let judge_proxy_spec = match (&config.judge_model, config.judge_budget_dollars) {
        (Some(spec), Some(jbudget)) => Some((
            spec,
            package.manifest.judge.concurrency,
            jbudget,
            package.manifest.judge.time_limit_seconds,
        )),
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
    let referee_proxy_spec = match (&effective_referee, &config.referee_model, is_drain) {
        (
            RefereeSpec::Command {
                scope,
                sandbox,
                time_limit_seconds,
                ..
            },
            Some(spec),
            false,
        ) if sandbox.is_isolated() => {
            let slot_count = match scope {
                RefereeScope::Swarm => 1,
                RefereeScope::Slot => config.agents as usize,
            };
            let ceiling =
                (config.budget_dollars - worker_spent - unledgered_prior_referee_spent).max(0.0);
            Some((spec, slot_count, ceiling, *time_limit_seconds))
        }
        _ => None,
    };
    let proxy = if start_agent_proxies || judge_proxy_spec.is_some() || referee_proxy_spec.is_some()
    {
        let usage_dir = Some(run.join(PROXY_USAGE_DIRECTORY_NAME));
        let started_proxy = Proxy::start(
            &config,
            judge_proxy_spec,
            referee_proxy_spec,
            start_agent_proxies,
            usage_dir,
            authoritative_builtin,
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
        seatbelt,
        proxy,
        memory,
        judge_memory,
        referee_memory,
        executable,
        launch,
    };
    if part == Part::First {
        prepare_empty_baton_dir(&baton_dir, &setup.package.manifest.objective)?;
    }
    let interrupted = spawn_interrupt_watcher();
    let starting = match (&setup.package.baseline, part) {
        (Some(files), Part::First) => {
            let kept = files_directory(&setup.run, None, STARTING_RECORD_NUMBER);
            remove_dir_all_safe(&kept)?;
            let eval_starting = || -> Result<Judgment, String> {
                files_copy(&setup.package.baseline_directory(), files, &kept)?;
                let runtime = setup.judge_runtime();
                evaluate_baseline_synchronously(
                    &setup.run,
                    &setup.package,
                    &kept,
                    &baton_dir,
                    &runtime,
                    &interrupted,
                )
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
    let mut pending_waiting_caps: Vec<Option<(LegResetReason, Option<u64>)>> =
        prior.as_ref().map_or_else(
            || vec![None; agents.len()],
            |p| p.pending_waiting_caps.clone(),
        );
    let mut task_changed_notices: Vec<Option<String>> = vec![None; agents.len()];
    let mut notices: Vec<Option<String>> = Vec::new();
    if !is_drain {
        let mut planned_changes: Vec<Option<String>> = Vec::with_capacity(agents.len());
        for (agent, fresh, _) in &agents {
            let next_task = setup.task(
                agent.number,
                agent.leg.current,
                agent.leg.seeded_line.as_deref(),
                setup.effective_brief(agent.number),
            )?;
            validate_task_bytes(&next_task)?;
            let changed_notice = if *fresh || agent.leg.starts == 0 {
                None
            } else if session_task_differs(&setup.run, agent.number, &next_task)? {
                Some(format_task_changed_notice(
                    INBOX_CONTINUES_TASK_CHANGED_HEADER,
                    &next_task,
                    None,
                )?)
            } else {
                None
            };
            planned_changes.push(changed_notice);
        }
        notices.reserve(agents.len());
        for (idx, ((agent, fresh, _), changed_notice)) in
            agents.iter().zip(planned_changes).enumerate()
        {
            let notice = if *fresh {
                write_session_leg(&setup.run, agent.number, SessionLegMarker::Unseeded)?;
                create_session_subdirs(&setup.run, agent.number)?;
                let _ = setup.session_refresh(
                    agent.number,
                    agent.leg.current,
                    agent.leg.seeded_line.as_deref(),
                )?;
                None
            } else {
                let _ = setup.session_refresh(
                    agent.number,
                    agent.leg.current,
                    agent.leg.seeded_line.as_deref(),
                )?;
                task_changed_notices[idx].clone_from(&changed_notice);
                write_session_leg(
                    &setup.run,
                    agent.number,
                    SessionLegMarker::Leg(agent.leg.current),
                )?;
                if agent.leg.starts == 0
                    || pending_waiting_caps
                        .get(idx)
                        .and_then(Option::as_ref)
                        .is_some()
                {
                    None
                } else if let Some(notice) = changed_notice {
                    Some(notice)
                } else {
                    Some(INBOX_CONTINUES.to_owned())
                }
            };
            if setup.config.sandbox.is_isolated() {
                let tmp_leg =
                    (setup.config.sandbox == SandboxMode::Seatbelt).then_some(agent.leg.current);
                prepare_agent_tmp_directory(&setup.run, agent.number, tmp_leg)?;
            }
            if setup.use_workspace_overlay {
                prepare_agent_overlay_workdir(&setup.overlay_root, agent.number)?;
            }
            let _ = setup.command(agent.number, agent.leg.current, None)?;
            notices.push(notice);
        }
    }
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
        quiesced_credentials: Vec::new(),
        results: Vec::new(),
        next_settled_seq,
        standing: initial_standing,
        submissions: STARTING_RECORD_NUMBER,
        pending: BTreeMap::new(),
        judging: Vec::new(),
        in_flight_swarm_referee: None,
        last_swarm_referee_at: Instant::now(),
        last_swarm_referee_tool_calls: 0,
        referee_disabled: false,
        referee_spent: prior_referee_spent,
        unledgered_prior_referee_spent,
        baton_move_generation: 0,
        swarm_steering_generation: 0,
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
        let mut max_reconciled_at = prior.last_event_at;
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
                    let ev = RunEvent::from_judged(res);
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
    let (start_agents, start_epochs, start_names) = match (is_drain, &prior) {
        (true, Some(prior)) => (
            prior.agents,
            &agent_epochs[..prior.agents as usize],
            prior.effective_names.clone(),
        ),
        (true, None) => unreachable!("drain requires prior run state"),
        (false, _) => (
            supervisor.setup.config.agents,
            &agent_epochs[..],
            supervisor.setup.config.agent_names(),
        ),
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
        supervisor.result_add(STARTING_RECORD_NUMBER, None, files, judgment)?;
    }
    let mut fresh_flags = Vec::with_capacity(agents.len());
    for (agent, fresh, _) in agents {
        supervisor.agents.push(agent);
        fresh_flags.push(fresh);
    }
    let prior_swarm_tools = prior.as_ref().and_then(|p| p.last_swarm_referee_tool_calls);
    let prior_swarm_elapsed_secs = prior.as_ref().map_or(0, |p| p.swarm_referee_elapsed_secs);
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
    let current_swarm_tools = supervisor.total_swarm_tool_calls();
    supervisor.last_swarm_referee_tool_calls = match prior_swarm_tools {
        None => 0,
        Some(LEGACY_REFEREE_WATERMARK_SENTINEL) => current_swarm_tools,
        Some(recorded) => recorded.min(current_swarm_tools),
    };
    supervisor.last_swarm_referee_at = Instant::now()
        .checked_sub(Duration::from_secs(prior_swarm_elapsed_secs))
        .unwrap_or_else(Instant::now);
    match part {
        Part::First | Part::Next => {
            for (index, fresh) in fresh_flags.into_iter().enumerate() {
                if fresh {
                    supervisor.seed_leg_workspace(index)?;
                    supervisor.write_leg_carryover_files(index)?;
                    let _ = supervisor.setup.session_refresh(
                        supervisor.agents[index].number,
                        supervisor.agents[index].leg.current,
                        supervisor.agents[index].leg.seeded_line.as_deref(),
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
                } else if let Some((reset_reason, valid_at_defer)) =
                    pending_waiting_caps.get_mut(index).and_then(Option::take)
                {
                    let number = supervisor.agents[index].number;
                    let current_leg = supervisor.agents[index].leg.current;
                    let forgiven = !supervisor.has_unsettled_submission(number, current_leg)
                        && should_forgive_deferred_referee_reset(
                            &reset_reason,
                            valid_at_defer,
                            supervisor.leg_settled_valid_submissions(number, current_leg),
                        );
                    if forgiven {
                        let text = task_changed_notices[index]
                            .as_deref()
                            .unwrap_or(INBOX_CONTINUES);
                        inbox_deliver(&mut supervisor.agents[index], INBOX_PART_KIND, text)?;
                        supervisor.sync_slot_leg_baton(index, true)?;
                        let _ = supervisor.setup.session_refresh(
                            number,
                            current_leg,
                            supervisor.agents[index].leg.seeded_line.as_deref(),
                        )?;
                        supervisor.agent_start(index)?;
                    } else {
                        if matches!(reset_reason, LegResetReason::Referee { .. })
                            && supervisor.has_unsettled_submission(number, current_leg)
                            && let Some(text) = task_changed_notices[index].as_deref()
                        {
                            inbox_deliver(&mut supervisor.agents[index], INBOX_PART_KIND, text)?;
                        }
                        if let Some(reason) = supervisor.begin_or_defer_cap_reset_with_valid(
                            index,
                            reset_reason,
                            None,
                            valid_at_defer,
                        )? {
                            return supervisor.finish(reason);
                        }
                    }
                } else {
                    supervisor.sync_slot_leg_baton(index, true)?;
                    let _ = supervisor.setup.session_refresh(
                        supervisor.agents[index].number,
                        supervisor.agents[index].leg.current,
                        supervisor.agents[index].leg.seeded_line.as_deref(),
                    )?;
                    supervisor.agent_start(index)?;
                }
            }
            let reason = supervisor.supervise()?;
            supervisor.finish(reason)
        }
        Part::Drain { max_submissions } => supervisor.drain(max_submissions),
    }
}

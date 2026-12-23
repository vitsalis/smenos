use crate::config::{
    Config, Direction, JUDGE_FILE_NAME, Objective, PARTS_DIRECTORY_NAME, PROBLEM_FILE_NAME,
    Package, Prices, Provider, SandboxMode,
};
use crate::fs_safe::remove_dir_all_safe;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{DirBuilder, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};

const SNAPSHOT_FILE_NAME: &str = "snapshot.json";
const AGENT_PROMPT_SNAPSHOT_NAME: &str = "agent_prompt.md";
const OPERATING_PRINCIPLE_SNAPSHOT_NAME: &str = "operating_principle.md";
const BRIEFS_DIRECTORY_NAME: &str = "briefs";
const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SnapshotMode {
    Run,
    Continue,
    Drain,
}

#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
enum SnapshotObjective<'a> {
    SingleDirection {
        direction: Direction,
        #[serde(skip_serializing_if = "Option::is_none")]
        min_delta: Option<f64>,
    },
    ParetoFrontier {
        metrics: &'a BTreeMap<String, Direction>,
        #[serde(skip_serializing_if = "BTreeMap::is_empty")]
        epsilon: &'a BTreeMap<String, f64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_entries: Option<usize>,
    },
    Catalog,
}

#[derive(Serialize)]
struct SnapshotPreflight {
    time_limit_seconds: u64,
    memory_bytes: u64,
}

#[derive(Serialize)]
struct SnapshotRecheck {
    time_limit_seconds: u64,
    memory_bytes: u64,
}

#[derive(Serialize)]
struct SnapshotProxyEndpoint<'a> {
    name: &'a str,
    provider: Provider,
    api_base: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<u64>,
}

#[derive(Serialize)]
struct SnapshotJudge<'a> {
    sandbox: SandboxMode,
    mount_results: bool,
    objective: SnapshotObjective<'a>,
    time_limit_seconds: u64,
    memory_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    preflight: Option<SnapshotPreflight>,
    #[serde(skip_serializing_if = "Option::is_none")]
    recheck: Option<SnapshotRecheck>,
    proxy_endpoints: Vec<SnapshotProxyEndpoint<'a>>,
}

#[derive(Serialize)]
struct SnapshotAgent<'a> {
    agent: u32,
    role: Option<&'a str>,
    provider: Provider,
    model: &'a str,
    reasoning_effort: &'a str,
    api_base: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    prices: Prices,
    allow_host_network: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    brief_snapshot: Option<String>,
}

#[derive(Serialize)]
struct SnapshotRelay<'a> {
    leg_budget_dollars: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    leg_cap_warning_percent: Option<u8>,
    plateau_threshold: u8,
    min_tool_calls: u64,
    referee_interval_seconds: u64,
    referee_reasoning_effort: &'a str,
    stretch_targets: bool,
    hint_first_leg: bool,
}

#[derive(Serialize)]
struct PartSnapshot<'a> {
    part: u64,
    at: u64,
    mode: SnapshotMode,
    package: &'a Path,
    agents: u32,
    minutes: f64,
    budget_dollars: f64,
    judge_concurrency: u32,
    isolated: bool,
    sandbox: SandboxMode,
    max_pending_per_agent: usize,
    restarts_max: u32,
    restart_window_minutes: f64,
    continue_minutes_min: f64,
    continue_wait_seconds: u64,
    end_warning_minutes: f64,
    agent_memory_bytes: Option<u64>,
    allow_host_network: Option<bool>,
    continue_message: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_submissions: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    relay: Option<SnapshotRelay<'a>>,
    roles_and_agents: Vec<SnapshotAgent<'a>>,
    judge: SnapshotJudge<'a>,
}

pub struct PartAssets<'a> {
    pub problem: &'a [u8],
    pub judge_json: &'a [u8],
    pub agent_prompt: Option<&'a [u8]>,
    pub operating_principle: Option<&'a [u8]>,
    pub role_briefs: Option<Vec<Option<&'a [u8]>>>,
}

fn parts_root(run: &Path) -> PathBuf {
    run.join(PARTS_DIRECTORY_NAME)
}

fn part_directory(run: &Path, part: u64) -> PathBuf {
    assert!(part >= 1, "part numbers are 1-indexed");
    parts_root(run).join(part.to_string())
}

fn check_parts_root(root: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(root) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symlink; part snapshots require a real directory",
            root.display()
        )),
        Ok(metadata) if metadata.file_type().is_dir() => Ok(true),
        Ok(_) => Err(format!(
            "{} exists and is not a directory; part snapshots require a directory",
            root.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(format!("cannot inspect {}: {error}", root.display())),
    }
}

pub fn check_target(run: &Path, part: u64) -> Result<(), String> {
    assert!(part >= 1, "part numbers are 1-indexed");
    let root = parts_root(run);
    if !check_parts_root(&root)? {
        return Ok(());
    }
    let directory = part_directory(run, part);
    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symlink; part {part} snapshot directory must not exist",
            directory.display()
        )),
        Ok(_) => Err(format!(
            "{} already exists; part {part} snapshots are immutable",
            directory.display()
        )),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect {}: {error}", directory.display())),
    }
}

fn create_private_dir(path: &Path) -> Result<(), String> {
    DirBuilder::new()
        .mode(PRIVATE_DIR_MODE)
        .create(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))
}

fn ensure_parts_root(root: &Path) -> Result<(), String> {
    if check_parts_root(root)? {
        return Ok(());
    }
    match DirBuilder::new().mode(PRIVATE_DIR_MODE).create(root) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            if check_parts_root(root)? {
                Ok(())
            } else {
                Err(format!("{} disappeared while creating it", root.display()))
            }
        }
        Err(error) => Err(format!("cannot create {}: {error}", root.display())),
    }
}

fn write_immutable_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(PRIVATE_FILE_MODE)
        .open(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
    file.write_all(bytes)
        .and_then(|()| file.flush())
        .map_err(|error| format!("cannot write {}: {error}", path.display()))
}

fn safe_brief_stem(role_name: &str) -> String {
    let sanitized: String = role_name
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric()
                || character == '_'
                || character == '-'
                || character == '.'
            {
                character
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_start_matches('.');
    if trimmed.is_empty() {
        "role".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn is_single_normal_filename(name: &str) -> bool {
    let mut components = Path::new(name).components();
    matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none()
}

#[allow(clippy::too_many_arguments)]
pub fn write(
    run: &Path,
    part: u64,
    at: u64,
    mode: SnapshotMode,
    max_submissions: Option<usize>,
    config: &Config,
    package: &Package,
    assets: &PartAssets<'_>,
) -> Result<(), String> {
    check_target(run, part)?;
    let root = parts_root(run);
    ensure_parts_root(&root)?;
    let part_dir = part_directory(run, part);
    create_private_dir(&part_dir)?;
    match write_contents(
        &part_dir,
        part,
        at,
        mode,
        max_submissions,
        config,
        package,
        assets,
    ) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = remove_dir_all_safe(&part_dir);
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn write_contents(
    part_dir: &Path,
    part: u64,
    at: u64,
    mode: SnapshotMode,
    max_submissions: Option<usize>,
    config: &Config,
    package: &Package,
    assets: &PartAssets<'_>,
) -> Result<(), String> {
    write_immutable_file(&part_dir.join(PROBLEM_FILE_NAME), assets.problem)?;
    write_immutable_file(&part_dir.join(JUDGE_FILE_NAME), assets.judge_json)?;
    if let Some(prompt) = assets.agent_prompt {
        write_immutable_file(&part_dir.join(AGENT_PROMPT_SNAPSHOT_NAME), prompt)?;
    }
    if let Some(principle) = assets.operating_principle {
        write_immutable_file(&part_dir.join(OPERATING_PRINCIPLE_SNAPSHOT_NAME), principle)?;
    }

    let mut brief_snapshots: Vec<Option<String>> = vec![None; config.agents as usize];
    if let Some(role_briefs) = &assets.role_briefs {
        assert_eq!(
            role_briefs.len(),
            config.agents as usize,
            "role briefs match configured agent count"
        );
        let briefs_dir = part_dir.join(BRIEFS_DIRECTORY_NAME);
        let mut briefs_dir_created = false;
        let mut written_by_key: HashMap<(String, Vec<u8>), String> = HashMap::new();
        let mut used_filenames: HashSet<String> = HashSet::new();
        for agent in 1..=config.agents {
            let index = agent as usize - 1;
            let Some(brief_bytes) = role_briefs[index] else {
                continue;
            };
            let Some(role_name) = config.role_name_for_agent(agent) else {
                unreachable!("agent with role brief has a configured role");
            };
            let stem = safe_brief_stem(role_name);
            let key = (stem.clone(), brief_bytes.to_vec());
            let relative = if let Some(existing) = written_by_key.get(&key) {
                existing.clone()
            } else {
                if !briefs_dir_created {
                    create_private_dir(&briefs_dir)?;
                    briefs_dir_created = true;
                }
                let mut file_name = format!("{stem}.md");
                let mut suffix: u32 = 2;
                while !used_filenames.insert(file_name.clone()) {
                    file_name = format!("{stem}-{suffix}.md");
                    let Some(next_suffix) = suffix.checked_add(1) else {
                        unreachable!("brief filename suffix does not overflow");
                    };
                    suffix = next_suffix;
                }
                assert!(
                    is_single_normal_filename(&file_name),
                    "sanitized brief filename {file_name:?} must stay inside briefs/"
                );
                write_immutable_file(&briefs_dir.join(&file_name), brief_bytes)?;
                let relative = format!("{BRIEFS_DIRECTORY_NAME}/{file_name}");
                written_by_key.insert(key, relative.clone());
                relative
            };
            brief_snapshots[index] = Some(relative);
        }
    }

    let mut roles_and_agents = Vec::with_capacity(config.agents as usize);
    for agent in 1..=config.agents {
        let index = agent as usize - 1;
        let role = config.role_name_for_agent(agent);
        let prices = config.prices_for_agent(agent).clone();
        let brief_snapshot = brief_snapshots[index].clone();
        let native = config.runner_for_agent(agent);
        roles_and_agents.push(SnapshotAgent {
            agent,
            role,
            provider: native.provider,
            model: native.model,
            reasoning_effort: native.reasoning_effort,
            api_base: native.api_base,
            max_output_tokens: native.max_output_tokens,
            prices,
            allow_host_network: native.allow_host_network,
            brief_snapshot,
        });
    }
    assert_eq!(
        roles_and_agents.len(),
        config.agents as usize,
        "snapshot records every configured agent slot"
    );

    let objective = match &package.judge.objective {
        Objective::SingleDirection {
            direction,
            min_delta,
        } => SnapshotObjective::SingleDirection {
            direction: *direction,
            min_delta: *min_delta,
        },
        Objective::ParetoFrontier {
            metrics,
            epsilon,
            max_entries,
        } => SnapshotObjective::ParetoFrontier {
            metrics,
            epsilon,
            max_entries: *max_entries,
        },
        Objective::Catalog => SnapshotObjective::Catalog,
    };
    let preflight = package
        .judge
        .preflight
        .as_ref()
        .map(|preflight| SnapshotPreflight {
            time_limit_seconds: preflight.time_limit_seconds,
            memory_bytes: preflight.memory_bytes,
        });
    let recheck = package
        .judge
        .recheck
        .as_ref()
        .map(|recheck| SnapshotRecheck {
            time_limit_seconds: recheck.time_limit_seconds,
            memory_bytes: recheck.memory_bytes,
        });
    let proxy_endpoints = config
        .judge_proxy
        .as_ref()
        .map(|endpoints| {
            endpoints
                .iter()
                .map(|(name, endpoint)| SnapshotProxyEndpoint {
                    name: name.as_str(),
                    provider: endpoint.provider,
                    api_base: endpoint.api_base.as_str(),
                    timeout_seconds: endpoint.timeout_seconds,
                })
                .collect()
        })
        .unwrap_or_default();

    let relay = config.relay.as_ref().map(|relay| SnapshotRelay {
        leg_budget_dollars: relay.leg_budget_dollars,
        leg_cap_warning_percent: relay.leg_cap_warning_percent,
        plateau_threshold: relay.plateau_threshold,
        min_tool_calls: relay.min_tool_calls,
        referee_interval_seconds: relay.referee_interval_seconds,
        referee_reasoning_effort: relay.referee_reasoning_effort.as_str(),
        stretch_targets: relay.stretch_targets,
        hint_first_leg: relay.hint_first_leg,
    });

    let snapshot = PartSnapshot {
        part,
        at,
        mode,
        package: &package.directory,
        agents: config.agents,
        minutes: config.minutes,
        budget_dollars: config.budget_dollars,
        judge_concurrency: config.judge_concurrency,
        isolated: config.isolated,
        sandbox: config.sandbox,
        max_pending_per_agent: config.max_pending_per_agent,
        restarts_max: config.restarts_max,
        restart_window_minutes: config.restart_window_minutes,
        continue_minutes_min: config.continue_minutes_min,
        continue_wait_seconds: config.continue_wait_seconds,
        end_warning_minutes: config.end_warning_minutes,
        agent_memory_bytes: config.agent_memory_bytes,
        allow_host_network: config.allow_host_network,
        continue_message: config.continue_message.as_deref(),
        max_submissions,
        relay,
        roles_and_agents,
        judge: SnapshotJudge {
            sandbox: package.judge.sandbox,
            mount_results: package.judge.mount_results,
            objective,
            time_limit_seconds: package.judge.time_limit_seconds,
            memory_bytes: package.judge.memory_bytes,
            preflight,
            recheck,
            proxy_endpoints,
        },
    };

    let Ok(mut bytes) = serde_json::to_vec_pretty(&snapshot) else {
        unreachable!("part snapshot serializes to JSON");
    };
    bytes.push(b'\n');
    write_immutable_file(&part_dir.join(SNAPSHOT_FILE_NAME), &bytes)
}

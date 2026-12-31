#[cfg(target_os = "macos")]
use super::{
    PsEntry, macos_footprint_bytes, macos_kill_targets, macos_maxprocperuid,
    macos_physical_memory_bytes, macos_ps_snapshot, new_command,
};
#[cfg(target_os = "linux")]
use super::{
    SCOPE_TASKS_MAX_PROPERTY, SYSTEMCTL_KILL_TIMEOUT, SYSTEMCTL_POLL_INTERVAL, SYSTEMCTL_PROGRAM,
    SYSTEMD_RUN_PROGRAM, apply_systemd_user_env, new_command, program_find,
};
#[cfg(target_os = "linux")]
use crate::fs_safe::proc_self_uid;
#[cfg(target_os = "macos")]
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::process::Command;
#[cfg(target_os = "linux")]
use std::process::Stdio;
#[cfg(target_os = "macos")]
use std::sync::{Condvar, Mutex, OnceLock};
#[cfg(target_os = "macos")]
use std::time::Duration;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OomPolicy {
    Continue,
    Kill,
}

#[cfg(target_os = "linux")]
impl OomPolicy {
    fn systemd_value(self) -> &'static str {
        match self {
            OomPolicy::Continue => "OOMPolicy=continue",
            OomPolicy::Kill => "OOMPolicy=kill",
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum SystemdArgMode {
    NoExpandFlag,
    EscapeDollar,
    Literal,
}

#[cfg(target_os = "linux")]
#[derive(Clone)]
pub struct ResourceLimit {
    program: PathBuf,
    systemctl: PathBuf,
    bytes: Option<u64>,
    cpus: Option<f64>,
    oom_policy: OomPolicy,
    runtime_dir: Option<PathBuf>,
    pub(super) arg_mode: SystemdArgMode,
}

#[cfg(target_os = "macos")]
#[derive(Clone)]
pub struct ResourceLimit {
    bytes: Option<u64>,
    oom_policy: OomPolicy,
    tasks_max: u32,
}

#[cfg(target_os = "linux")]
fn runtime_dir_fallback() -> Option<PathBuf> {
    if std::env::var_os("XDG_RUNTIME_DIR").is_some()
        || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_some()
    {
        return None;
    }
    let uid = proc_self_uid()?;
    let directory = PathBuf::from(format!("/run/user/{uid}"));
    directory.join("bus").exists().then_some(directory)
}

#[cfg(target_os = "macos")]
const MACOS_SAMPLER_INTERVAL: Duration = Duration::from_millis(100);
#[cfg(target_os = "macos")]
const MACOS_FOOTPRINT_INTERVAL: Duration = Duration::from_millis(600);
#[cfg(target_os = "macos")]
const MACOS_PS_KILL_RETRIES: usize = 4;
#[cfg(target_os = "macos")]
const MACOS_PS_RETRY_WAIT: Duration = Duration::from_millis(15);
#[cfg(target_os = "macos")]
const MACOS_UID_PROC_HEADROOM: u64 = 512;

#[cfg(target_os = "macos")]
struct TrackedScope {
    root_pid: u32,
    root_lstart: Option<String>,
    memory_bytes: Option<u64>,
    oom_policy: OomPolicy,
    tasks_max: u32,
    last_footprint_at: Option<Instant>,
    tracked: BTreeMap<u32, (u32, String)>,
    recycled_leaders: BTreeSet<u32>,
}

#[cfg(target_os = "macos")]
struct FootprintQuery {
    unit: String,
    pids: Vec<u32>,
    owned_pgids: BTreeSet<u32>,
    limit_bytes: u64,
    policy: OomPolicy,
    root_pid: u32,
}

#[cfg(target_os = "macos")]
struct MacosWatcher {
    supervisor_pid: u32,
    supervisor_pgid: u32,
    state: Mutex<BTreeMap<String, TrackedScope>>,
    wake: Condvar,
}

#[cfg(target_os = "macos")]
static MACOS_WATCHER: OnceLock<MacosWatcher> = OnceLock::new();

#[cfg(target_os = "macos")]
pub fn compute_macos_tasks_cap() -> Result<u32, String> {
    let max_uid = macos_maxprocperuid().ok_or_else(|| {
        "cannot query `/usr/sbin/sysctl -n kern.maxprocperuid` on macOS".to_owned()
    })?;
    if max_uid <= MACOS_UID_PROC_HEADROOM {
        return Err(format!(
            "kern.maxprocperuid ({max_uid}) must exceed host process headroom ({MACOS_UID_PROC_HEADROOM})"
        ));
    }
    let available = max_uid - MACOS_UID_PROC_HEADROOM;
    u32::try_from(available).map_err(|_| {
        format!("kern.maxprocperuid ({max_uid}) exceeds u32 task limit representation")
    })
}

#[cfg(target_os = "macos")]
fn collect_other_scope_claims(
    scopes: &BTreeMap<String, TrackedScope>,
    current_unit: &str,
    snapshot: &BTreeMap<u32, PsEntry>,
) -> BTreeSet<u32> {
    let mut claimed = BTreeSet::new();
    for (unit, other) in scopes {
        if unit == current_unit {
            continue;
        }
        match (&other.root_lstart, snapshot.get(&other.root_pid)) {
            (None, _) => {
                claimed.insert(other.root_pid);
            }
            (Some(expected), Some(live)) if &live.lstart == expected => {
                claimed.insert(other.root_pid);
            }
            _ => {}
        }
        for (&pid, (_, rec_lstart)) in &other.tracked {
            if snapshot
                .get(&pid)
                .is_some_and(|live| &live.lstart == rec_lstart)
            {
                claimed.insert(pid);
            }
        }
    }
    claimed
}

#[cfg(target_os = "macos")]
fn is_owned_scope_group(
    scope: &TrackedScope,
    snapshot: &BTreeMap<u32, PsEntry>,
    claimed_by_others: &BTreeSet<u32>,
    supervisor_pid: u32,
    supervisor_pgid: u32,
    pgid: u32,
) -> bool {
    if pgid <= 1
        || pgid == supervisor_pid
        || pgid == supervisor_pgid
        || scope.recycled_leaders.contains(&pgid)
        || claimed_by_others.contains(&pgid)
    {
        return false;
    }
    let Some((_, leader_lstart)) = scope.tracked.get(&pgid) else {
        return pgid == scope.root_pid
            && scope.root_lstart.is_none()
            && !snapshot.contains_key(&pgid);
    };
    match snapshot.get(&pgid) {
        Some(live_leader) => &live_leader.lstart == leader_lstart,
        None => true,
    }
}

#[cfg(target_os = "macos")]
fn expand_ppid_descendants(
    scope: &mut TrackedScope,
    snapshot: &BTreeMap<u32, PsEntry>,
    claimed_by_others: &BTreeSet<u32>,
    supervisor_pid: u32,
) {
    loop {
        let mut added = false;
        for (&pid, entry) in snapshot {
            if pid <= 1
                || pid == supervisor_pid
                || claimed_by_others.contains(&pid)
                || scope.tracked.contains_key(&pid)
            {
                continue;
            }
            let parent_verified = scope.tracked.get(&entry.ppid).is_some_and(|(_, p_lstart)| {
                snapshot
                    .get(&entry.ppid)
                    .is_some_and(|live_parent| &live_parent.lstart == p_lstart)
            });
            if parent_verified {
                scope.recycled_leaders.remove(&pid);
                scope
                    .tracked
                    .insert(pid, (entry.pgid, entry.lstart.clone()));
                added = true;
            }
        }
        if !added {
            break;
        }
    }
}

#[cfg(target_os = "macos")]
fn merge_scope_ppid_from_ps(
    scope: &mut TrackedScope,
    snapshot: &BTreeMap<u32, PsEntry>,
    claimed_by_others: &BTreeSet<u32>,
    supervisor_pid: u32,
) {
    let stale_pids: Vec<u32> = scope
        .tracked
        .iter()
        .filter_map(|(&pid, (_, rec_lstart))| {
            snapshot
                .get(&pid)
                .is_some_and(|live| &live.lstart != rec_lstart)
                .then_some(pid)
        })
        .collect();
    for pid in stale_pids {
        scope.tracked.remove(&pid);
        scope.recycled_leaders.insert(pid);
    }

    if scope.root_pid > 1
        && scope.root_pid != supervisor_pid
        && !claimed_by_others.contains(&scope.root_pid)
        && let Some(root_entry) = snapshot.get(&scope.root_pid)
    {
        let root_ok = match &scope.root_lstart {
            Some(expected) => &root_entry.lstart == expected,
            None => {
                if root_entry.ppid == supervisor_pid || scope.tracked.is_empty() {
                    scope.root_lstart = Some(root_entry.lstart.clone());
                    true
                } else {
                    false
                }
            }
        };
        if root_ok {
            scope.recycled_leaders.remove(&scope.root_pid);
            scope
                .tracked
                .entry(scope.root_pid)
                .or_insert_with(|| (root_entry.pgid, root_entry.lstart.clone()));
        }
    }

    expand_ppid_descendants(scope, snapshot, claimed_by_others, supervisor_pid);
}

#[cfg(target_os = "macos")]
fn merge_scope_orphan_groups_from_ps(
    scope: &mut TrackedScope,
    snapshot: &BTreeMap<u32, PsEntry>,
    claimed_by_others: &BTreeSet<u32>,
    supervisor_pid: u32,
    supervisor_pgid: u32,
) {
    let mut group_members = Vec::new();
    for (&pid, entry) in snapshot {
        if pid <= 1
            || entry.ppid > 1
            || pid == supervisor_pid
            || claimed_by_others.contains(&pid)
            || scope.tracked.contains_key(&pid)
        {
            continue;
        }
        if is_owned_scope_group(
            scope,
            snapshot,
            claimed_by_others,
            supervisor_pid,
            supervisor_pgid,
            entry.pgid,
        ) {
            group_members.push((pid, entry.pgid, entry.lstart.clone()));
        }
    }
    if !group_members.is_empty() {
        for (pid, pgid, lstart) in group_members {
            scope.recycled_leaders.remove(&pid);
            scope.tracked.insert(pid, (pgid, lstart));
        }
        expand_ppid_descendants(scope, snapshot, claimed_by_others, supervisor_pid);
    }
}

#[cfg(target_os = "macos")]
fn merge_scope_from_ps(
    scope: &mut TrackedScope,
    snapshot: &BTreeMap<u32, PsEntry>,
    claimed_by_others: &BTreeSet<u32>,
    supervisor_pid: u32,
    supervisor_pgid: u32,
) {
    merge_scope_ppid_from_ps(scope, snapshot, claimed_by_others, supervisor_pid);
    merge_scope_orphan_groups_from_ps(
        scope,
        snapshot,
        claimed_by_others,
        supervisor_pid,
        supervisor_pgid,
    );
}

#[cfg(target_os = "macos")]
fn verified_live_targets(
    scope: &TrackedScope,
    snapshot: &BTreeMap<u32, PsEntry>,
    claimed_by_others: &BTreeSet<u32>,
    supervisor_pid: u32,
    supervisor_pgid: u32,
) -> (Vec<u32>, Vec<u32>) {
    let mut pids = BTreeSet::new();
    let mut pgids = BTreeSet::new();
    for (&pid, (pgid, recorded_lstart)) in &scope.tracked {
        if claimed_by_others.contains(&pid) {
            continue;
        }
        let Some(live) = snapshot.get(&pid) else {
            continue;
        };
        if &live.lstart != recorded_lstart {
            continue;
        }
        if pid > 1 && pid != supervisor_pid {
            pids.insert(pid);
        }
        for candidate_pgid in [live.pgid, *pgid] {
            if is_owned_scope_group(
                scope,
                snapshot,
                claimed_by_others,
                supervisor_pid,
                supervisor_pgid,
                candidate_pgid,
            ) {
                pgids.insert(candidate_pgid);
            }
        }
    }
    (pids.into_iter().collect(), pgids.into_iter().collect())
}

#[cfg(target_os = "macos")]
impl MacosWatcher {
    fn global() -> &'static Self {
        MACOS_WATCHER.get_or_init(|| {
            let supervisor_pid = std::process::id();
            let supervisor_pgid = macos_ps_snapshot()
                .and_then(|snap| snap.get(&supervisor_pid).map(|e| e.pgid))
                .unwrap_or(supervisor_pid);
            let watcher = Self {
                supervisor_pid,
                supervisor_pgid,
                state: Mutex::new(BTreeMap::new()),
                wake: Condvar::new(),
            };
            let _ = std::thread::Builder::new()
                .name("smenos-macos-watcher".to_owned())
                .spawn(|| Self::global().run_loop());
            watcher
        })
    }

    fn register(
        &self,
        unit: String,
        root_pid: u32,
        memory_bytes: Option<u64>,
        oom_policy: OomPolicy,
        tasks_max: u32,
    ) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.insert(
            unit,
            TrackedScope {
                root_pid,
                root_lstart: None,
                memory_bytes,
                oom_policy,
                tasks_max,
                last_footprint_at: None,
                tracked: BTreeMap::new(),
                recycled_leaders: BTreeSet::new(),
            },
        );
        self.wake.notify_all();
    }

    fn kill_and_remove(&self, unit: &str) {
        for attempt in 0..MACOS_PS_KILL_RETRIES {
            if let Some(snapshot) = macos_ps_snapshot() {
                let targets = {
                    let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    let claimed = collect_other_scope_claims(&guard, unit, &snapshot);
                    let Some(mut scope) = guard.remove(unit) else {
                        return;
                    };
                    merge_scope_from_ps(
                        &mut scope,
                        &snapshot,
                        &claimed,
                        self.supervisor_pid,
                        self.supervisor_pgid,
                    );
                    verified_live_targets(
                        &scope,
                        &snapshot,
                        &claimed,
                        self.supervisor_pid,
                        self.supervisor_pgid,
                    )
                };
                macos_kill_targets(&targets.1, &targets.0);
                return;
            }
            let fallback_pids: Vec<u32> = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                let is_last = attempt + 1 >= MACOS_PS_KILL_RETRIES;
                let scope_opt = if is_last { guard.remove(unit) } else { None };
                let borrow = scope_opt.as_ref().or_else(|| guard.get(unit));
                let Some(scope) = borrow else {
                    return;
                };
                let mut pids: BTreeSet<u32> = scope
                    .tracked
                    .keys()
                    .copied()
                    .filter(|&pid| pid > 1 && pid != self.supervisor_pid)
                    .collect();
                if scope.root_pid > 1 && scope.root_pid != self.supervisor_pid {
                    pids.insert(scope.root_pid);
                }
                pids.into_iter().collect()
            };
            macos_kill_targets(&[], &fallback_pids);
            if attempt + 1 < MACOS_PS_KILL_RETRIES {
                std::thread::sleep(MACOS_PS_RETRY_WAIT);
            }
        }
    }

    fn run_loop(&self) {
        loop {
            let has_scopes = {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                while guard.is_empty() {
                    guard = self.wake.wait(guard).unwrap_or_else(|e| e.into_inner());
                }
                let (_g, _) = self
                    .wake
                    .wait_timeout(guard, MACOS_SAMPLER_INTERVAL)
                    .unwrap_or_else(|e| e.into_inner());
                true
            };
            if !has_scopes {
                continue;
            }
            self.sample_tick();
        }
    }

    fn sample_tick(&self) {
        let Some(snapshot) = macos_ps_snapshot() else {
            return;
        };
        let now = Instant::now();
        let mut footprint_queries: Vec<FootprintQuery> = Vec::new();
        let mut immediate_kills: Vec<(Vec<u32>, Vec<u32>)> = Vec::new();

        {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let units: Vec<String> = guard.keys().cloned().collect();
            for unit in &units {
                let claimed = collect_other_scope_claims(&guard, unit, &snapshot);
                if let Some(scope) = guard.get_mut(unit) {
                    merge_scope_ppid_from_ps(scope, &snapshot, &claimed, self.supervisor_pid);
                }
            }
            for unit in units {
                let claimed = collect_other_scope_claims(&guard, &unit, &snapshot);
                let Some(scope) = guard.get_mut(&unit) else {
                    continue;
                };
                merge_scope_orphan_groups_from_ps(
                    scope,
                    &snapshot,
                    &claimed,
                    self.supervisor_pid,
                    self.supervisor_pgid,
                );
                let (live_pids, live_pgids) = verified_live_targets(
                    scope,
                    &snapshot,
                    &claimed,
                    self.supervisor_pid,
                    self.supervisor_pgid,
                );
                if live_pids.is_empty() {
                    continue;
                }
                if live_pids.len() > scope.tasks_max as usize {
                    match scope.oom_policy {
                        OomPolicy::Kill => immediate_kills.push((live_pgids, live_pids)),
                        OomPolicy::Continue => {
                            let child_pids: Vec<u32> = live_pids
                                .into_iter()
                                .filter(|&pid| pid != scope.root_pid)
                                .collect();
                            let child_pgids: Vec<u32> = live_pgids
                                .into_iter()
                                .filter(|&pgid| pgid != scope.root_pid)
                                .collect();
                            immediate_kills.push((child_pgids, child_pids));
                        }
                    }
                    continue;
                }
                if let Some(limit_bytes) = scope.memory_bytes {
                    let rss_total: u64 = live_pids
                        .iter()
                        .filter_map(|pid| snapshot.get(pid).map(|e| e.rss_bytes))
                        .fold(0_u64, u64::saturating_add);
                    let due_footprint = scope.last_footprint_at.is_none_or(|prev| {
                        now.saturating_duration_since(prev) >= MACOS_FOOTPRINT_INTERVAL
                    });
                    if rss_total > limit_bytes / 2 || due_footprint {
                        scope.last_footprint_at = Some(now);
                        footprint_queries.push(FootprintQuery {
                            unit,
                            pids: live_pids,
                            owned_pgids: live_pgids.into_iter().collect(),
                            limit_bytes,
                            policy: scope.oom_policy,
                            root_pid: scope.root_pid,
                        });
                    }
                }
            }
        }

        for (pgids, pids) in immediate_kills {
            macos_kill_targets(&pgids, &pids);
        }

        if !footprint_queries.is_empty() {
            let union_pids: Vec<u32> = footprint_queries
                .iter()
                .flat_map(|q| q.pids.iter().copied())
                .collect::<BTreeSet<u32>>()
                .into_iter()
                .collect();
            let footprints = macos_footprint_bytes(&union_pids);
            for query in footprint_queries {
                let mut total_bytes: u64 = 0;
                let mut best_child: Option<(u32, u64)> = None;
                for &pid in &query.pids {
                    let proc_bytes = footprints
                        .get(&pid)
                        .copied()
                        .or_else(|| snapshot.get(&pid).map(|e| e.rss_bytes))
                        .unwrap_or(0);
                    total_bytes = total_bytes.saturating_add(proc_bytes);
                    if pid != query.root_pid
                        && best_child.is_none_or(|(_, best_b)| proc_bytes > best_b)
                    {
                        best_child = Some((pid, proc_bytes));
                    }
                }
                if total_bytes <= query.limit_bytes {
                    continue;
                }
                match query.policy {
                    OomPolicy::Kill => {
                        self.kill_and_remove(&query.unit);
                    }
                    OomPolicy::Continue => {
                        if let Some((victim_pid, _)) = best_child {
                            let victim_pgid =
                                snapshot.get(&victim_pid).map(|e| e.pgid).filter(|&pgid| {
                                    pgid != query.root_pid && query.owned_pgids.contains(&pgid)
                                });
                            let pgids: Vec<u32> = victim_pgid.into_iter().collect();
                            macos_kill_targets(&pgids, &[victim_pid]);
                        } else if query.root_pid > 1 && query.root_pid != self.supervisor_pid {
                            macos_kill_targets(&[], &[query.root_pid]);
                        }
                    }
                }
            }
        }
    }
}

pub fn register_spawned_scope(
    unit: Option<&str>,
    root_pid: u32,
    resource: Option<&ResourceLimit>,
    force_track: bool,
) {
    #[cfg(target_os = "linux")]
    {
        let _ = (unit, root_pid, resource, force_track);
    }
    #[cfg(target_os = "macos")]
    {
        let Some(unit_name) = unit else {
            return;
        };
        if resource.is_none() && !force_track {
            return;
        }
        let (memory_bytes, oom_policy, tasks_max) = match resource {
            Some(limit) => (limit.bytes, limit.oom_policy, limit.tasks_max),
            None => {
                let tasks_max = compute_macos_tasks_cap()
                    .unwrap_or_else(|err| panic!("validated macOS task cap unavailable: {err}"));
                (None, OomPolicy::Continue, tasks_max)
            }
        };
        MacosWatcher::global().register(
            unit_name.to_owned(),
            root_pid,
            memory_bytes,
            oom_policy,
            tasks_max,
        );
    }
}

pub fn kill_tracked_scope(unit: Option<&str>, resource: Option<&ResourceLimit>) {
    let Some(unit_name) = unit else {
        return;
    };
    if let Some(limit) = resource {
        limit.kill_unit(unit_name);
    } else {
        #[cfg(target_os = "macos")]
        MacosWatcher::global().kill_and_remove(unit_name);
    }
}

pub fn untrack_scope_without_kill(unit: Option<&str>) {
    #[cfg(target_os = "linux")]
    {
        let _ = unit;
    }
    #[cfg(target_os = "macos")]
    {
        let Some(unit_name) = unit else {
            return;
        };
        let mut guard = MacosWatcher::global()
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.remove(unit_name);
    }
}

impl ResourceLimit {
    pub fn new(
        bytes: Option<u64>,
        cpus: Option<f64>,
        oom_policy: OomPolicy,
    ) -> Result<Option<Self>, String> {
        let key = match (bytes.is_some(), cpus.is_some(), oom_policy) {
            (false, false, _) => return Ok(None),
            (true, false, OomPolicy::Continue) => "agent_memory_bytes",
            (true, false, OomPolicy::Kill) => "memory_bytes",
            (false, true, _) => "agent_cpus",
            (true, true, _) => "agent_memory_bytes and agent_cpus",
        };
        Self::probe_resources(bytes, cpus, key, oom_policy)
    }

    pub fn probe_resources(
        bytes: Option<u64>,
        cpus: Option<f64>,
        key: &str,
        oom_policy: OomPolicy,
    ) -> Result<Option<Self>, String> {
        assert!(
            bytes.is_some() || cpus.is_some(),
            "resource probe requires a memory or cpu limit"
        );
        if let Some(b) = bytes
            && b == 0
        {
            return Err(format!("{key} is 0; give bytes above zero"));
        }
        if let Some(c) = cpus
            && (!c.is_finite() || c < 0.01)
        {
            return Err(format!(
                "{key} is {c}; give a finite number of at least 0.01"
            ));
        }
        #[cfg(target_os = "macos")]
        {
            if cpus.is_some() {
                return Err(
                    "agent_cpus is not supported on native macOS (macOS has no unprivileged CPU quota); omit agent_cpus or run inside a Linux Lima VM (`limactl clone base <name>`)"
                        .to_owned(),
                );
            }
            if macos_physical_memory_bytes().is_none() {
                return Err(format!(
                    "{key} requires `/usr/sbin/sysctl -n hw.memsize` on macOS, which failed"
                ));
            }
            if macos_ps_snapshot().is_none() {
                return Err(format!(
                    "{key} requires `/bin/ps` process sampling on macOS, which failed"
                ));
            }
            let tasks_max = compute_macos_tasks_cap()?;
            Ok(Some(Self {
                bytes,
                oom_policy,
                tasks_max,
            }))
        }
        #[cfg(target_os = "linux")]
        {
            let path_variable = std::env::var("PATH").unwrap_or_default();
            let remedy = if key.starts_with("agent_") {
                format!(", or omit {key} to run without a resource limit")
            } else {
                String::new()
            };
            let Some(program) = program_find(SYSTEMD_RUN_PROGRAM, &path_variable) else {
                return Err(format!(
                    "{key} is set but {SYSTEMD_RUN_PROGRAM} is not on PATH; install systemd{remedy}"
                ));
            };
            let Some(systemctl) = program_find(SYSTEMCTL_PROGRAM, &path_variable) else {
                return Err(format!(
                    "{key} is set but {SYSTEMCTL_PROGRAM} is not on PATH; install systemd{remedy}"
                ));
            };
            let mut limit = Self {
                program,
                systemctl,
                bytes,
                cpus,
                oom_policy,
                runtime_dir: runtime_dir_fallback(),
                arg_mode: SystemdArgMode::NoExpandFlag,
            };
            let run_probe = |cfg: &Self, prog: &Path, args: &[&str]| {
                let mut cmd = cfg.command_in_unit(prog, None);
                cmd.args(args);
                apply_systemd_user_env(&mut cmd, cfg.runtime_dir.as_deref());
                cmd.output()
                    .map_err(|error| format!("cannot run {SYSTEMD_RUN_PROGRAM}: {error}"))
            };
            let mut output = run_probe(&limit, Path::new("true"), &[])?;
            if !output.status.success() {
                limit.arg_mode = SystemdArgMode::Literal;
                output = run_probe(&limit, Path::new("true"), &[])?;
                if output.status.success()
                    && run_probe(
                        &limit,
                        Path::new("sh"),
                        &["-c", "printf %s \"$1\"", "_", "$$"],
                    )
                    .is_ok_and(|out| out.status.success() && out.stdout == b"$")
                {
                    limit.arg_mode = SystemdArgMode::EscapeDollar;
                }
            }
            if !output.status.success() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                let detail = stderr.trim();
                let fix = if key.starts_with("agent_") {
                    format!("fix user systemd or adjust the resource limit, or omit {key}")
                } else {
                    "fix user systemd or adjust the resource limit".to_owned()
                };
                return Err(if detail.is_empty() {
                    format!(
                        "{key} needs `systemd-run --user --scope`, which failed ({}); {fix}",
                        output.status
                    )
                } else {
                    format!(
                        "{key} needs `systemd-run --user --scope`, which failed: {detail}; {fix}"
                    )
                });
            }
            Ok(Some(limit))
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) fn systemd_runtime_dir(&self) -> Option<&Path> {
        self.runtime_dir.as_deref()
    }

    #[cfg(target_os = "macos")]
    pub(super) fn systemd_runtime_dir(&self) -> Option<&Path> {
        None
    }

    pub(super) fn command_in_unit(&self, program: &Path, unit: Option<&str>) -> Command {
        #[cfg(target_os = "macos")]
        {
            let _ = unit;
            new_command(program)
        }
        #[cfg(target_os = "linux")]
        {
            let mut command = new_command(&self.program);
            if let Some(directory) = &self.runtime_dir {
                command.env("XDG_RUNTIME_DIR", directory);
            }
            command.args(["--user", "--scope", "--quiet", "--collect"]);
            if self.arg_mode == SystemdArgMode::NoExpandFlag {
                command.arg("--expand-environment=no");
            }
            if let Some(unit) = unit {
                command.arg(format!("--unit={unit}"));
            }
            command.args(["-p", SCOPE_TASKS_MAX_PROPERTY]);
            if let Some(bytes) = self.bytes {
                command.args([
                    "-p",
                    &format!("MemoryMax={bytes}"),
                    "-p",
                    "MemorySwapMax=0",
                    "-p",
                    self.oom_policy.systemd_value(),
                ]);
                if self.oom_policy == OomPolicy::Kill {
                    command.args(["-p", "KillSignal=SIGKILL"]);
                }
            }
            if let Some(cpus) = self.cpus {
                let pct = (cpus * 100.0).round() as u64;
                assert!(
                    pct >= 1,
                    "validated CPUQuota percentage must be at least 1%"
                );
                command.args(["-p", &format!("CPUQuota={pct}%")]);
            }
            command.arg("--").arg(program);
            command
        }
    }

    pub fn kill_unit(&self, unit: &str) {
        #[cfg(target_os = "macos")]
        {
            MacosWatcher::global().kill_and_remove(unit);
        }
        #[cfg(target_os = "linux")]
        {
            let mut command = new_command(&self.systemctl);
            apply_systemd_user_env(&mut command, self.runtime_dir.as_deref());
            let Ok(mut child) = command
                .args(["--user", "kill", "--kill-whom=all", "-s", "KILL", unit])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            else {
                return;
            };
            let deadline = Instant::now() + SYSTEMCTL_KILL_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) | Err(_) => return,
                    Ok(None) => {
                        if Instant::now() >= deadline {
                            let _ = child.kill();
                            let _ = child.wait();
                            return;
                        }
                        std::thread::sleep(SYSTEMCTL_POLL_INTERVAL);
                    }
                }
            }
        }
    }
}

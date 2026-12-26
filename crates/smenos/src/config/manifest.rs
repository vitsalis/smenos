use super::{
    BASELINE_DIRECTORY_NAME, BRIEF_FILE_NAME, CATALOG_DIRECTORY_NAME, DEFAULT_CHECK_EVERY_TURNS,
    DEFAULT_JUDGE_CONCURRENCY, DEFAULT_REFEREE_MEMORY_BYTES, DEFAULT_REFEREE_TIME_LIMIT_SECONDS,
    Direction, FRONTIER_DIRECTORY_NAME, JUDGE_DIRECTORY_NAME, MANIFEST_FILE_NAME,
    PUBLIC_DIRECTORY_NAME, RECORD_DIRECTORY_NAME, RECORD_FILE_NAME, REFEREE_DIRECTORY_NAME,
    REJECTED_FILE_NAME, ROLES_DIRECTORY_NAME, SandboxMode, WORKSPACE_DIRECTORY_NAME,
    duration_fits_instant, files_regular, relative_package_hint, validate_metric_name,
    validate_role_name,
};
use crate::fs_safe::{
    canonicalize_dir_or_file, collect_tree_inodes, file_read_regular_nofollow,
    is_real_dir_nofollow, open_dir_nofollow, read_optional_utf8_regular_nofollow,
    scan_tree_no_escaping_symlinks_or_forbidden_inodes, scan_tree_regular_only_no_forbidden_inodes,
    sorted_dir_children_safe, symlink_metadata_nofollow, text_read_regular_nofollow,
};
use serde::de::{IgnoredAny, MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

const GIT_ENTRY_NAME: &str = ".git";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BatonMode {
    Blind,
    Observe,
    Seed,
}

impl BatonMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BatonMode::Blind => "blind",
            BatonMode::Observe => "observe",
            BatonMode::Seed => "seed",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MetricSpec {
    pub direction: Direction,
    pub min_delta: Option<f64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawMetricSpecObj {
    direction: Direction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    min_delta: Option<f64>,
}

impl Serialize for MetricSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.min_delta {
            None => self.direction.serialize(serializer),
            Some(min_delta) => RawMetricSpecObj {
                direction: self.direction,
                min_delta: Some(min_delta),
            }
            .serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for MetricSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct MetricSpecVisitor;

        impl<'de> Visitor<'de> for MetricSpecVisitor {
            type Value = MetricSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "metric spec must be \"higher\", \"lower\", or {\"direction\", \"min_delta\"?}",
                )
            }

            fn visit_str<E: serde::de::Error>(self, value: &str) -> Result<Self::Value, E> {
                let direction =
                    Direction::deserialize(serde::de::value::StrDeserializer::<E>::new(value))?;
                Ok(MetricSpec {
                    direction,
                    min_delta: None,
                })
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Self::Value, M::Error> {
                let raw = RawMetricSpecObj::deserialize(
                    serde::de::value::MapAccessDeserializer::new(map),
                )?;
                if let Some(delta) = raw.min_delta
                    && (!delta.is_finite() || delta < 0.0)
                {
                    return Err(serde::de::Error::custom(format!(
                        "min_delta is {delta}; give a finite number zero or more"
                    )));
                }
                Ok(MetricSpec {
                    direction: raw.direction,
                    min_delta: raw.min_delta,
                })
            }
        }

        deserializer.deserialize_any(MetricSpecVisitor)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Objective {
    SingleDirection {
        direction: Direction,
        min_delta: Option<f64>,
    },
    ParetoFrontier {
        metrics: BTreeMap<String, MetricSpec>,
        max_entries: Option<usize>,
    },
    Catalog {
        rank: Option<MetricSpec>,
    },
}

impl Objective {
    pub fn baton_directory_name(&self) -> &'static str {
        match self {
            Objective::SingleDirection { .. } => RECORD_DIRECTORY_NAME,
            Objective::ParetoFrontier { .. } => FRONTIER_DIRECTORY_NAME,
            Objective::Catalog { .. } => CATALOG_DIRECTORY_NAME,
        }
    }
}

fn deserialize_unique_btreemap<'de, D, V>(deserializer: D) -> Result<BTreeMap<String, V>, D::Error>
where
    D: Deserializer<'de>,
    V: Deserialize<'de>,
{
    struct UniqueMapVisitor<V>(std::marker::PhantomData<V>);

    impl<'de, V: Deserialize<'de>> Visitor<'de> for UniqueMapVisitor<V> {
        type Value = BTreeMap<String, V>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a JSON object with unique metric keys")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut access: M) -> Result<Self::Value, M::Error> {
            let mut map = BTreeMap::new();
            while let Some((key, value)) = access.next_entry::<String, V>()? {
                if map.insert(key.clone(), value).is_some() {
                    return Err(serde::de::Error::custom(format!(
                        "duplicate metric key {key:?}"
                    )));
                }
            }
            Ok(map)
        }
    }

    deserializer.deserialize_map(UniqueMapVisitor(std::marker::PhantomData))
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum RawObjective {
    SingleDirection {
        direction: Direction,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_delta: Option<f64>,
    },
    ParetoFrontier {
        #[serde(deserialize_with = "deserialize_unique_btreemap")]
        metrics: BTreeMap<String, MetricSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_entries: Option<usize>,
    },
    Catalog {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rank: Option<MetricSpec>,
    },
}

impl RawObjective {
    fn into_objective(self) -> Result<Objective, String> {
        match self {
            RawObjective::SingleDirection {
                direction,
                min_delta,
            } => {
                if let Some(delta) = min_delta
                    && (!delta.is_finite() || delta < 0.0)
                {
                    return Err(format!(
                        "objective.min_delta is {delta}; give a finite number zero or more"
                    ));
                }
                Ok(Objective::SingleDirection {
                    direction,
                    min_delta,
                })
            }
            RawObjective::ParetoFrontier {
                metrics,
                max_entries,
            } => {
                if metrics.is_empty() {
                    return Err("objective.metrics is empty; give at least one metric".to_owned());
                }
                for name in metrics.keys() {
                    validate_metric_name(name)?;
                }
                if max_entries == Some(0) {
                    return Err(
                        "objective.max_entries is 0; give an integer of at least 1 or omit max_entries"
                            .to_owned(),
                    );
                }
                Ok(Objective::ParetoFrontier {
                    metrics,
                    max_entries,
                })
            }
            RawObjective::Catalog { rank } => Ok(Objective::Catalog { rank }),
        }
    }
}

impl Serialize for Objective {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let raw = match self {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => RawObjective::SingleDirection {
                direction: *direction,
                min_delta: *min_delta,
            },
            Objective::ParetoFrontier {
                metrics,
                max_entries,
            } => RawObjective::ParetoFrontier {
                metrics: metrics.clone(),
                max_entries: *max_entries,
            },
            Objective::Catalog { rank } => RawObjective::Catalog { rank: *rank },
        };
        raw.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Objective {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawObjective::deserialize(deserializer)?;
        raw.into_objective().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requires {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_bytes: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_tokens: Option<u64>,
}

fn default_judge_sandbox() -> SandboxMode {
    SandboxMode::Bwrap
}

fn default_judge_concurrency() -> u32 {
    DEFAULT_JUDGE_CONCURRENCY
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawJudge {
    command: String,
    #[serde(default = "default_judge_concurrency")]
    concurrency: u32,
    #[serde(default = "default_judge_sandbox")]
    sandbox: SandboxMode,
    time_limit_seconds: u64,
    memory_bytes: u64,
}

const MAX_JUDGE_CONCURRENCY: u32 = 64;

impl RawJudge {
    fn into_judge(self) -> Result<Judge, String> {
        if self.command.trim().is_empty() {
            return Err(
                "judge.command is empty; give the shell command that judges a submission"
                    .to_owned(),
            );
        }
        if self.concurrency == 0 || self.concurrency > MAX_JUDGE_CONCURRENCY {
            return Err(format!(
                "judge.concurrency is {}; give an integer in 1..={MAX_JUDGE_CONCURRENCY}",
                self.concurrency
            ));
        }
        if self.time_limit_seconds == 0 || self.memory_bytes == 0 {
            return Err(
                "judge has a zero time_limit_seconds or memory_bytes; give both above zero"
                    .to_owned(),
            );
        }
        if !duration_fits_instant(Duration::from_secs(self.time_limit_seconds)) {
            return Err(format!(
                "judge.time_limit_seconds is {}, which is too large to time; give fewer",
                self.time_limit_seconds
            ));
        }
        Ok(Judge {
            command: self.command,
            concurrency: self.concurrency,
            sandbox: self.sandbox,
            time_limit_seconds: self.time_limit_seconds,
            memory_bytes: self.memory_bytes,
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Judge {
    pub command: String,
    pub concurrency: u32,
    pub sandbox: SandboxMode,
    pub time_limit_seconds: u64,
    pub memory_bytes: u64,
}

impl Judge {
    pub fn needs_bwrap(&self) -> bool {
        self.sandbox == SandboxMode::Bwrap
    }
}

impl Serialize for Judge {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RawJudge {
            command: self.command.clone(),
            concurrency: self.concurrency,
            sandbox: self.sandbox,
            time_limit_seconds: self.time_limit_seconds,
            memory_bytes: self.memory_bytes,
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Judge {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawJudge::deserialize(deserializer)?;
        raw.into_judge().map_err(serde::de::Error::custom)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RefereeSpec {
    Relay,
    Plateau {
        check_every_turns: u64,
    },
    Command {
        command: String,
        sandbox: SandboxMode,
        time_limit_seconds: u64,
        memory_bytes: u64,
    },
}

impl RefereeSpec {
    pub fn needs_bwrap(&self) -> bool {
        matches!(
            self,
            RefereeSpec::Command {
                sandbox: SandboxMode::Bwrap,
                ..
            }
        )
    }
}

fn default_referee_spec() -> RefereeSpec {
    RefereeSpec::Relay
}

impl Serialize for RefereeSpec {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            RefereeSpec::Relay => serializer.serialize_str("relay"),
            RefereeSpec::Plateau { check_every_turns }
                if *check_every_turns == DEFAULT_CHECK_EVERY_TURNS =>
            {
                serializer.serialize_str("plateau")
            }
            RefereeSpec::Plateau { check_every_turns } => {
                let mut map = serializer.serialize_map(Some(2))?;
                map.serialize_entry("kind", "plateau")?;
                map.serialize_entry("check_every_turns", check_every_turns)?;
                map.end()
            }
            RefereeSpec::Command {
                command,
                sandbox,
                time_limit_seconds,
                memory_bytes,
            } => {
                let mut len = 2;
                if *time_limit_seconds != DEFAULT_REFEREE_TIME_LIMIT_SECONDS {
                    len += 1;
                }
                if *memory_bytes != DEFAULT_REFEREE_MEMORY_BYTES {
                    len += 1;
                }
                let mut map = serializer.serialize_map(Some(len))?;
                map.serialize_entry("command", command)?;
                map.serialize_entry("sandbox", sandbox)?;
                if *time_limit_seconds != DEFAULT_REFEREE_TIME_LIMIT_SECONDS {
                    map.serialize_entry("time_limit_seconds", time_limit_seconds)?;
                }
                if *memory_bytes != DEFAULT_REFEREE_MEMORY_BYTES {
                    map.serialize_entry("memory_bytes", memory_bytes)?;
                }
                map.end()
            }
        }
    }
}

impl<'de> Deserialize<'de> for RefereeSpec {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RefereeSpecVisitor;

        impl<'de> Visitor<'de> for RefereeSpecVisitor {
            type Value = RefereeSpec;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str(
                    "\"relay\", \"plateau\", or an object {\"kind\": ...} / {\"command\": ...}",
                )
            }

            fn visit_str<E: serde::de::Error>(self, raw: &str) -> Result<Self::Value, E> {
                match raw {
                    "relay" => Ok(RefereeSpec::Relay),
                    "plateau" => Ok(RefereeSpec::Plateau {
                        check_every_turns: DEFAULT_CHECK_EVERY_TURNS,
                    }),
                    _ => Err(serde::de::Error::custom(format!(
                        "unknown referee {raw:?}; use \"relay\", \"plateau\", {{\"kind\": \"plateau\", ...}} or {{\"command\": ...}}"
                    ))),
                }
            }

            fn visit_map<M: MapAccess<'de>>(self, mut access: M) -> Result<Self::Value, M::Error> {
                let mut kind: Option<String> = None;
                let mut check_every_turns: Option<u64> = None;
                let mut command: Option<String> = None;
                let mut sandbox: Option<SandboxMode> = None;
                let mut time_limit_seconds: Option<u64> = None;
                let mut memory_bytes: Option<u64> = None;
                let mut first_unknown: Option<String> = None;
                let mut seen_unknown: HashSet<String> = HashSet::new();

                while let Some(key) = access.next_key::<String>()? {
                    match key.as_str() {
                        "kind" => {
                            if kind.is_some() {
                                return Err(serde::de::Error::duplicate_field("kind"));
                            }
                            kind = Some(access.next_value::<String>().map_err(|_| {
                                serde::de::Error::custom("referee.kind must be a string")
                            })?);
                        }
                        "check_every_turns" => {
                            if check_every_turns.is_some() {
                                return Err(serde::de::Error::duplicate_field("check_every_turns"));
                            }
                            check_every_turns =
                                Some(access.next_value::<u64>().map_err(|error| {
                                    serde::de::Error::custom(format!(
                                        "referee.check_every_turns: {error}"
                                    ))
                                })?);
                        }
                        "command" => {
                            if command.is_some() {
                                return Err(serde::de::Error::duplicate_field("command"));
                            }
                            command = Some(access.next_value::<String>().map_err(|error| {
                                serde::de::Error::custom(format!("referee.command: {error}"))
                            })?);
                        }
                        "sandbox" => {
                            if sandbox.is_some() {
                                return Err(serde::de::Error::duplicate_field("sandbox"));
                            }
                            sandbox =
                                Some(access.next_value::<SandboxMode>().map_err(|error| {
                                    serde::de::Error::custom(format!("referee.sandbox: {error}"))
                                })?);
                        }
                        "time_limit_seconds" => {
                            if time_limit_seconds.is_some() {
                                return Err(serde::de::Error::duplicate_field(
                                    "time_limit_seconds",
                                ));
                            }
                            time_limit_seconds =
                                Some(access.next_value::<u64>().map_err(|error| {
                                    serde::de::Error::custom(format!(
                                        "referee.time_limit_seconds: {error}"
                                    ))
                                })?);
                        }
                        "memory_bytes" => {
                            if memory_bytes.is_some() {
                                return Err(serde::de::Error::duplicate_field("memory_bytes"));
                            }
                            memory_bytes = Some(access.next_value::<u64>().map_err(|error| {
                                serde::de::Error::custom(format!("referee.memory_bytes: {error}"))
                            })?);
                        }
                        _ => {
                            let _ = access.next_value::<IgnoredAny>()?;
                            if !seen_unknown.insert(key.clone()) {
                                return Err(serde::de::Error::custom(format!(
                                    "duplicate field {key:?}"
                                )));
                            }
                            if first_unknown.is_none() {
                                first_unknown = Some(key);
                            }
                        }
                    }
                }

                match (kind, command) {
                    (Some(_), Some(_)) => Err(serde::de::Error::custom(
                        "referee object cannot specify both \"kind\" and \"command\"",
                    )),
                    (None, None) => Err(serde::de::Error::custom(
                        "referee object must specify either \"kind\" (\"relay\" or \"plateau\") or \"command\"",
                    )),
                    (Some(kind), None) => {
                        if sandbox.is_some() {
                            return Err(serde::de::Error::custom(
                                "referee.sandbox is only valid when \"command\" is set, not with \"kind\"",
                            ));
                        }
                        match kind.as_str() {
                            "relay" => {
                                let extra = check_every_turns
                                    .map(|_| "check_every_turns".to_owned())
                                    .or_else(|| {
                                        time_limit_seconds.map(|_| "time_limit_seconds".to_owned())
                                    })
                                    .or_else(|| memory_bytes.map(|_| "memory_bytes".to_owned()))
                                    .or(first_unknown);
                                if let Some(extra) = extra {
                                    return Err(serde::de::Error::custom(format!(
                                        "unknown field {extra:?} for referee kind \"relay\""
                                    )));
                                }
                                Ok(RefereeSpec::Relay)
                            }
                            "plateau" => {
                                let extra = time_limit_seconds
                                    .map(|_| "time_limit_seconds".to_owned())
                                    .or_else(|| memory_bytes.map(|_| "memory_bytes".to_owned()))
                                    .or(first_unknown);
                                if let Some(extra) = extra {
                                    return Err(serde::de::Error::custom(format!(
                                        "unknown field {extra:?} for referee kind \"plateau\""
                                    )));
                                }
                                let turns = check_every_turns.unwrap_or(DEFAULT_CHECK_EVERY_TURNS);
                                if turns == 0 {
                                    return Err(serde::de::Error::custom(
                                        "referee.check_every_turns is 0; give at least 1",
                                    ));
                                }
                                Ok(RefereeSpec::Plateau {
                                    check_every_turns: turns,
                                })
                            }
                            _ => Err(serde::de::Error::custom(format!(
                                "unknown referee.kind {kind:?}; use \"relay\" or \"plateau\""
                            ))),
                        }
                    }
                    (None, Some(command)) => {
                        if command.trim().is_empty() {
                            return Err(serde::de::Error::custom(
                                "referee.command is empty; give a shell command",
                            ));
                        }
                        let extra = check_every_turns
                            .map(|_| "check_every_turns".to_owned())
                            .or(first_unknown);
                        if let Some(extra) = extra {
                            return Err(serde::de::Error::custom(format!(
                                "unknown field {extra:?} for command referee"
                            )));
                        }
                        let sandbox = sandbox.unwrap_or(SandboxMode::Bwrap);
                        let time_limit_seconds =
                            time_limit_seconds.unwrap_or(DEFAULT_REFEREE_TIME_LIMIT_SECONDS);
                        let memory_bytes = memory_bytes.unwrap_or(DEFAULT_REFEREE_MEMORY_BYTES);
                        if time_limit_seconds == 0 || memory_bytes == 0 {
                            return Err(serde::de::Error::custom(
                                "referee has a zero time_limit_seconds or memory_bytes; give both above zero",
                            ));
                        }
                        if !duration_fits_instant(Duration::from_secs(time_limit_seconds)) {
                            return Err(serde::de::Error::custom(format!(
                                "referee.time_limit_seconds is {time_limit_seconds}, which is too large to time; give fewer"
                            )));
                        }
                        Ok(RefereeSpec::Command {
                            command,
                            sandbox,
                            time_limit_seconds,
                            memory_bytes,
                        })
                    }
                }
            }
        }

        deserializer.deserialize_any(RefereeSpecVisitor)
    }
}

#[derive(Clone, Debug, PartialEq)]
struct OrderedRoles(Vec<(String, BatonMode)>);

impl Serialize for OrderedRoles {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.0.len()))?;
        for (role, baton) in &self.0 {
            map.serialize_entry(role, baton)?;
        }
        map.end()
    }
}

struct OrderedRolesVisitor;

impl<'de> Visitor<'de> for OrderedRolesVisitor {
    type Value = OrderedRoles;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a non-empty JSON object mapping role names to baton modes")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut access: M) -> Result<Self::Value, M::Error> {
        let mut roles = Vec::new();
        let mut seen = HashSet::new();
        while let Some((role, baton)) = access.next_entry::<String, BatonMode>()? {
            validate_role_name(&role).map_err(serde::de::Error::custom)?;
            if !seen.insert(role.clone()) {
                return Err(serde::de::Error::custom(format!(
                    "duplicate role {role:?} in manifest roles"
                )));
            }
            roles.push((role, baton));
        }
        if roles.is_empty() {
            return Err(serde::de::Error::custom(
                "roles is empty; declare at least one role in manifest.json",
            ));
        }
        Ok(OrderedRoles(roles))
    }
}

impl<'de> Deserialize<'de> for OrderedRoles {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_map(OrderedRolesVisitor)
    }
}

fn default_baton_for_objective(objective: &Objective) -> BatonMode {
    match objective {
        Objective::SingleDirection { .. } | Objective::ParetoFrontier { .. } => BatonMode::Seed,
        Objective::Catalog { .. } => BatonMode::Observe,
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    roles: Option<OrderedRoles>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    requires: Option<Requires>,
    objective: Objective,
    judge: Judge,
    #[serde(default = "default_referee_spec")]
    referee: RefereeSpec,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Manifest {
    pub roles: Vec<(String, BatonMode)>,
    pub requires: Option<Requires>,
    pub objective: Objective,
    pub judge: Judge,
    pub referee: RefereeSpec,
}

impl Manifest {
    pub fn role_baton(&self, role: &str) -> Option<BatonMode> {
        self.roles
            .iter()
            .find_map(|(name, baton)| (name == role).then_some(*baton))
    }
}

fn validate_manifest(manifest: &Manifest) -> Result<(), String> {
    if manifest.roles.is_empty() {
        return Err("roles is empty; declare at least one role in manifest.json".to_owned());
    }
    for (role, baton) in &manifest.roles {
        validate_role_name(role)?;
        if *baton == BatonMode::Seed && matches!(manifest.objective, Objective::Catalog { .. }) {
            return Err(format!(
                "role {role:?} uses baton mode \"seed\" on a catalog objective; catalog packages only support \"blind\" or \"observe\""
            ));
        }
    }
    if let Some(requires) = &manifest.requires {
        if let Some(cpus) = requires.cpus
            && (!cpus.is_finite() || cpus < 0.01 || (cpus * 100.0).round() < 1.0)
        {
            return Err(format!(
                "requires.cpus is {cpus}; give a finite number of at least 0.01"
            ));
        }
        if requires.memory_bytes == Some(0) {
            return Err("requires.memory_bytes is 0; give bytes above zero".to_owned());
        }
        if requires.context_tokens == Some(0) {
            return Err("requires.context_tokens is 0; give tokens above zero".to_owned());
        }
    }
    Ok(())
}

impl Serialize for Manifest {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        RawManifest {
            roles: Some(OrderedRoles(self.roles.clone())),
            requires: self.requires.clone(),
            objective: self.objective.clone(),
            judge: self.judge.clone(),
            referee: self.referee.clone(),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Manifest {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawManifest::deserialize(deserializer)?;
        let roles = match raw.roles {
            Some(ordered) => ordered.0,
            None => vec![(
                "worker".to_owned(),
                default_baton_for_objective(&raw.objective),
            )],
        };
        let manifest = Manifest {
            roles,
            requires: raw.requires,
            objective: raw.objective,
            judge: raw.judge,
            referee: raw.referee,
        };
        validate_manifest(&manifest).map_err(serde::de::Error::custom)?;
        Ok(manifest)
    }
}

pub struct Package {
    pub directory: PathBuf,
    pub manifest: Manifest,
    pub brief: String,
    pub role_briefs: BTreeMap<String, String>,
    pub public_dir: Option<PathBuf>,
    pub workspace_dir: Option<PathBuf>,
    pub baseline: Option<Vec<String>>,
}

fn validate_confined_package_subdir(
    dir: &Path,
    forbidden_inodes: &HashSet<(u64, u64)>,
) -> Result<(), String> {
    scan_tree_no_escaping_symlinks_or_forbidden_inodes(dir, forbidden_inodes)?;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for child in sorted_dir_children_safe(&cur)? {
            let meta = symlink_metadata_nofollow(&child)
                .map_err(|error| format!("cannot inspect {}: {error}", child.display()))?;
            let kind = meta.file_type();
            if kind.is_dir() {
                stack.push(child);
            } else if kind.is_symlink() {
                let resolved = canonicalize_dir_or_file(&child)
                    .map_err(|error| format!("cannot resolve {}: {error}", child.display()))?;
                let target_meta = symlink_metadata_nofollow(&resolved)
                    .map_err(|error| format!("cannot inspect {}: {error}", resolved.display()))?;
                if !target_meta.file_type().is_file() && !target_meta.file_type().is_dir() {
                    return Err(format!(
                        "{} points to {}, which is not a regular file or directory",
                        child.display(),
                        resolved.display()
                    ));
                }
            } else if !kind.is_file() {
                return Err(format!(
                    "{} is not a regular file or directory",
                    child.display()
                ));
            }
        }
    }
    Ok(())
}

impl Package {
    pub fn read(directory: &Path) -> Result<Self, String> {
        Self::read_with_hint(directory, "")
    }

    pub fn read_for_run(directory: &Path, raw: &Path, run: &Path) -> Result<Self, String> {
        let hint = relative_package_hint(raw, run);
        Self::read_with_hint(directory, &hint)
    }

    fn read_with_hint(directory: &Path, hint: &str) -> Result<Self, String> {
        let directory = canonicalize_dir_or_file(directory).map_err(|error| {
            format!(
                "cannot use the package {}: {error}{hint}",
                directory.display()
            )
        })?;
        let _dir_fd = open_dir_nofollow(&directory)?;
        let manifest_path = directory.join(MANIFEST_FILE_NAME);
        let manifest_bytes = file_read_regular_nofollow(&manifest_path)?;
        let manifest: Manifest = serde_json::from_slice(&manifest_bytes).map_err(|error| {
            format!(
                "{} is not a valid package manifest: {error}",
                manifest_path.display()
            )
        })?;
        let brief = text_read_regular_nofollow(&directory.join(BRIEF_FILE_NAME))?;
        let mut role_briefs = BTreeMap::new();
        let roles_dir = directory.join(ROLES_DIRECTORY_NAME);
        if is_real_dir_nofollow(&roles_dir)? {
            for (role, _) in &manifest.roles {
                let role_path = roles_dir.join(format!("{role}.md"));
                if let Some(content) = read_optional_utf8_regular_nofollow(&role_path)? {
                    role_briefs.insert(role.clone(), content);
                }
            }
        }
        let empty_inodes = HashSet::new();
        let candidate_judge = directory.join(JUDGE_DIRECTORY_NAME);
        if is_real_dir_nofollow(&candidate_judge)? {
            validate_confined_package_subdir(&candidate_judge, &empty_inodes)?;
        }
        let candidate_referee = directory.join(REFEREE_DIRECTORY_NAME);
        if is_real_dir_nofollow(&candidate_referee)? {
            validate_confined_package_subdir(&candidate_referee, &empty_inodes)?;
        }
        let mut forbidden_inodes = collect_tree_inodes(&candidate_judge)?;
        forbidden_inodes.extend(collect_tree_inodes(&candidate_referee)?);
        forbidden_inodes.extend(collect_tree_inodes(&manifest_path)?);
        forbidden_inodes.extend(collect_tree_inodes(&directory.join(GIT_ENTRY_NAME))?);
        let candidate_public = directory.join(PUBLIC_DIRECTORY_NAME);
        let public_dir = if is_real_dir_nofollow(&candidate_public)? {
            validate_confined_package_subdir(&candidate_public, &forbidden_inodes)?;
            Some(candidate_public)
        } else {
            None
        };
        let candidate_workspace = directory.join(WORKSPACE_DIRECTORY_NAME);
        let workspace_dir = if is_real_dir_nofollow(&candidate_workspace)? {
            scan_tree_regular_only_no_forbidden_inodes(&candidate_workspace, &forbidden_inodes)?;
            Some(candidate_workspace)
        } else {
            None
        };
        let candidate_baseline = directory.join(BASELINE_DIRECTORY_NAME);
        let baseline = if is_real_dir_nofollow(&candidate_baseline)? {
            scan_tree_regular_only_no_forbidden_inodes(&candidate_baseline, &forbidden_inodes)?;
            let files = files_regular(&candidate_baseline)?;
            if matches!(manifest.objective, Objective::SingleDirection { .. }) {
                for reserved in [RECORD_FILE_NAME, REJECTED_FILE_NAME] {
                    if files.iter().any(|name| name == reserved) {
                        return Err(format!(
                            "{} cannot contain {reserved} on a single-direction package because {reserved} is reserved for record metadata; rename that file",
                            candidate_baseline.display()
                        ));
                    }
                }
            }
            Some(files)
        } else {
            None
        };
        Ok(Self {
            directory,
            manifest,
            brief,
            role_briefs,
            public_dir,
            workspace_dir,
            baseline,
        })
    }

    pub fn baseline_directory(&self) -> PathBuf {
        self.directory.join(BASELINE_DIRECTORY_NAME)
    }
}

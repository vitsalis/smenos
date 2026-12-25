mod pareto;

use crate::cli::{RESULTS_USAGE, split_flag, take_flag_value};
use crate::config::{
    BatonMode, Config, JOURNAL_FILE_NAME, JUDGE_DIRECTORY_NAME, MANIFEST_FILE_NAME, Objective,
    Package, RESULTS_DIRECTORY_NAME, file_read, file_write_atomic,
};
use crate::events::{RunEvent, part_last, validate_submission_event};
use crate::status::{self, collapse_single_line, format_measure, format_sub_cent_dollars};
use crate::supervise::canonicalize_run_cli;
pub use pareto::{
    blind_visible_results, frontier, frontier_by_crowding, historical_milestones,
    hydrate_from_events, record,
};
use pareto::{build_rejected_entries, canonical_zero};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const PACKAGE_AUTHOR: &str = "package";
pub const DEFAULT_STATUS_FINDINGS: usize = 12;
const RESULT_EXTENSION: &str = "json";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Score {
    Measure {
        measure: f64,
    },
    Metrics {
        metrics: BTreeMap<String, f64>,
    },
    Finding {
        key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        score: Option<f64>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultKind {
    JudgeError,
    JudgeTimeout,
    InvalidOutput,
    InvalidWithdrawal,
}

impl FaultKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FaultKind::JudgeError => "judge_error",
            FaultKind::JudgeTimeout => "judge_timeout",
            FaultKind::InvalidOutput => "invalid_output",
            FaultKind::InvalidWithdrawal => "invalid_withdrawal",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum Verdict {
    Valid {
        #[serde(flatten)]
        score: Score,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        withdraws: Vec<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        withdrawn_by: Option<u64>,
        #[serde(default, skip_serializing_if = "String::is_empty")]
        feedback: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Invalid {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        feedback: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    JudgeFault {
        fault: FaultKind,
        feedback: String,
    },
    Retracted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaced_by: Option<u64>,
        feedback: String,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RejectedEntry {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    pub feedback: String,
}

impl Verdict {
    pub fn label(&self) -> String {
        match self {
            Verdict::Valid {
                withdrawn_by: None, ..
            } => "valid".to_owned(),
            Verdict::Valid {
                withdrawn_by: Some(_),
                ..
            } => "withdrawn".to_owned(),
            Verdict::Invalid {
                code: Some(code), ..
            } => format!("invalid ({code})"),
            Verdict::Invalid { code: None, .. } => "invalid".to_owned(),
            Verdict::JudgeFault { fault, .. } => format!("judge_fault ({})", fault.as_str()),
            Verdict::Retracted { .. } => "retracted".to_owned(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SubmissionAuthor {
    pub agent: u32,
    pub leg: u64,
    pub leg_number: u64,
}

pub(crate) mod author_serde {
    use super::SubmissionAuthor;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct RawAuthor {
        agent: Option<u32>,
        leg: Option<u64>,
        leg_number: Option<u64>,
    }

    pub fn serialize<S: Serializer>(
        author: &Option<SubmissionAuthor>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        let raw = match author {
            Some(author) => RawAuthor {
                agent: Some(author.agent),
                leg: Some(author.leg),
                leg_number: Some(author.leg_number),
            },
            None => RawAuthor {
                agent: None,
                leg: None,
                leg_number: None,
            },
        };
        raw.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<SubmissionAuthor>, D::Error> {
        let raw = RawAuthor::deserialize(deserializer)?;
        match (raw.agent, raw.leg, raw.leg_number) {
            (None, None, None) => Ok(None),
            (Some(agent), Some(leg), Some(leg_number)) => {
                if agent == 0 {
                    return Err(serde::de::Error::custom("agent numbers start at 1"));
                }
                if leg == 0 || leg_number == 0 {
                    return Err(serde::de::Error::custom("leg and leg_number start at 1"));
                }
                Ok(Some(SubmissionAuthor {
                    agent,
                    leg,
                    leg_number,
                }))
            }
            _ => Err(serde::de::Error::custom(
                "agent, leg and leg_number must either all be set or all be null",
            )),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Judged {
    pub number: u64,
    #[serde(flatten, with = "author_serde")]
    pub author: Option<SubmissionAuthor>,
    pub at: u64,
    pub files: Vec<String>,
    #[serde(skip)]
    pub settled_seq: Option<u64>,
    #[serde(skip)]
    pub judge_spend_dollars: Option<f64>,
    #[serde(skip)]
    pub baton: Option<BatonMode>,
    #[serde(flatten)]
    pub verdict: Verdict,
}

pub fn author(agent: Option<u32>) -> String {
    match agent {
        Some(agent) => agent.to_string(),
        None => PACKAGE_AUTHOR.to_owned(),
    }
}

pub fn author_directory(run: &Path, agent: Option<u32>) -> PathBuf {
    run.join(RESULTS_DIRECTORY_NAME).join(author(agent))
}

pub fn files_directory(run: &Path, agent: Option<u32>, number: u64) -> PathBuf {
    author_directory(run, agent).join(number.to_string())
}

pub fn path(run: &Path, agent: Option<u32>, number: u64) -> PathBuf {
    author_directory(run, agent).join(format!("{number}.{RESULT_EXTENSION}"))
}

impl Judged {
    pub fn agent(&self) -> Option<u32> {
        self.author.map(|a| a.agent)
    }

    pub fn leg(&self) -> Option<u64> {
        self.author.map(|a| a.leg)
    }

    pub fn leg_number(&self) -> Option<u64> {
        self.author.map(|a| a.leg_number)
    }

    pub fn measure(&self) -> Option<f64> {
        match self.verdict {
            Verdict::Valid {
                score: Score::Measure { measure },
                withdrawn_by: None,
                ..
            } => Some(measure),
            _ => None,
        }
    }

    pub fn metrics(&self) -> Option<&BTreeMap<String, f64>> {
        match &self.verdict {
            Verdict::Valid {
                score: Score::Metrics { metrics },
                withdrawn_by: None,
                ..
            } => Some(metrics),
            _ => None,
        }
    }

    pub fn key(&self) -> Option<&str> {
        match &self.verdict {
            Verdict::Valid {
                score: Score::Finding { key, .. },
                withdrawn_by: None,
                ..
            } => Some(key.as_str()),
            _ => None,
        }
    }

    pub fn finding(&self) -> Option<(&str, Option<f64>)> {
        match &self.verdict {
            Verdict::Valid {
                score: Score::Finding { key, score },
                withdrawn_by: None,
                ..
            } => Some((key.as_str(), *score)),
            _ => None,
        }
    }

    pub fn score(&self) -> Option<&Score> {
        match &self.verdict {
            Verdict::Valid { score, .. } => Some(score),
            Verdict::Invalid { .. } | Verdict::JudgeFault { .. } | Verdict::Retracted { .. } => {
                None
            }
        }
    }

    pub fn is_valid(&self) -> bool {
        matches!(
            self.verdict,
            Verdict::Valid {
                withdrawn_by: None,
                ..
            }
        )
    }

    pub fn is_withdrawn(&self) -> bool {
        matches!(
            self.verdict,
            Verdict::Valid {
                withdrawn_by: Some(_),
                ..
            }
        )
    }

    pub fn withdrawn_by(&self) -> Option<u64> {
        match self.verdict {
            Verdict::Valid { withdrawn_by, .. } => withdrawn_by,
            _ => None,
        }
    }

    pub fn withdraws(&self) -> &[u64] {
        match &self.verdict {
            Verdict::Valid { withdraws, .. } => withdraws.as_slice(),
            _ => &[],
        }
    }

    pub fn invalid_code(&self) -> Option<&str> {
        match &self.verdict {
            Verdict::Invalid { code, .. } => code.as_deref(),
            _ => None,
        }
    }

    pub fn fault(&self) -> Option<FaultKind> {
        match self.verdict {
            Verdict::JudgeFault { fault, .. } => Some(fault),
            _ => None,
        }
    }

    pub fn feedback(&self) -> &str {
        match &self.verdict {
            Verdict::Valid { feedback, .. }
            | Verdict::Invalid { feedback, .. }
            | Verdict::JudgeFault { feedback, .. }
            | Verdict::Retracted { feedback, .. } => feedback,
        }
    }

    pub fn summary(&self) -> Option<&str> {
        match &self.verdict {
            Verdict::Valid { summary, .. } | Verdict::Invalid { summary, .. } => summary.as_deref(),
            Verdict::JudgeFault { .. } | Verdict::Retracted { .. } => None,
        }
    }

    pub fn to_json_value(&self) -> serde_json::Value {
        if let Some(author) = self.author {
            assert!(
                author.agent >= 1 && author.leg >= 1 && author.leg_number >= 1,
                "agent result {} must have positive agent, leg and leg_number",
                self.number
            );
        }
        let Ok(value) = serde_json::to_value(self) else {
            unreachable!("a result serializes");
        };
        match &self.verdict {
            Verdict::Valid {
                withdraws,
                withdrawn_by,
                ..
            } => {
                assert!(
                    value.get("code").is_none()
                        && value.get("fault").is_none()
                        && value.get("replaced_by").is_none(),
                    "valid result never carries code, fault or replaced_by"
                );
                assert!(
                    withdraws.iter().all(|&w| w < self.number),
                    "valid result {} withdraws must reference earlier results",
                    self.number
                );
                if let Some(by) = withdrawn_by {
                    assert!(
                        *by > self.number,
                        "withdrawn_by {by} must be greater than result {}",
                        self.number
                    );
                }
            }
            Verdict::Invalid { .. } => {
                assert!(
                    value.get("fault").is_none()
                        && value.get("replaced_by").is_none()
                        && value.get("withdraws").is_none()
                        && value.get("withdrawn_by").is_none(),
                    "invalid result never carries fault, replaced_by or withdrawal fields"
                );
            }
            Verdict::JudgeFault { fault, .. } => {
                assert_eq!(
                    value.get("fault").and_then(Value::as_str),
                    Some(fault.as_str()),
                    "judge_fault result carries its typed fault"
                );
                assert!(
                    value.get("code").is_none()
                        && value.get("summary").is_none()
                        && value.get("replaced_by").is_none(),
                    "judge_fault result never carries code, summary or replaced_by"
                );
            }
            Verdict::Retracted { replaced_by, .. } => {
                assert!(
                    self.author.is_some(),
                    "retracted result always belongs to an agent"
                );
                assert!(
                    value.get("code").is_none()
                        && value.get("fault").is_none()
                        && value.get("summary").is_none()
                        && value.get("measure").is_none()
                        && value.get("metrics").is_none()
                        && value.get("key").is_none()
                        && value.get("score").is_none()
                        && value.get("withdraws").is_none()
                        && value.get("withdrawn_by").is_none(),
                    "retracted result never carries score, fault or withdrawal fields"
                );
                if let Some(replacement) = replaced_by {
                    assert!(
                        *replacement > 0 && *replacement != self.number,
                        "retracted result replaced_by must name a distinct positive submission"
                    );
                }
            }
        }
        value
    }

    pub fn write(&self, run: &Path) -> Result<(), String> {
        let value = self.to_json_value();
        let Ok(bytes) = serde_json::to_vec(&value) else {
            unreachable!("a result serializes");
        };
        file_write_atomic(&path(run, self.agent(), self.number), &bytes)
    }
}

pub fn rejected_entries(results: &[Judged]) -> Vec<RejectedEntry> {
    build_rejected_entries(results)
}

pub fn withdrawable(results: &[Judged], number: u64, withdraws: &[u64]) -> Result<(), String> {
    for (index, withdrawn) in withdraws.iter().enumerate() {
        if withdraws[..index].contains(withdrawn) {
            return Err(format!("it names {withdrawn} twice"));
        }
        if *withdrawn == number {
            return Err(format!("{withdrawn} is the submission being judged"));
        }
        let Some(result) = results.iter().find(|result| result.number == *withdrawn) else {
            return Err(format!("there is no result {withdrawn}"));
        };
        if *withdrawn > number {
            return Err(format!(
                "result {withdrawn} was submitted after submission {number}"
            ));
        }
        match result.verdict {
            Verdict::Valid {
                withdrawn_by: None, ..
            } => {}
            Verdict::Valid {
                withdrawn_by: Some(by),
                ..
            } => {
                return Err(format!(
                    "result {withdrawn} was already withdrawn by submission {by}"
                ));
            }
            Verdict::Invalid { .. } => return Err(format!("result {withdrawn} is invalid")),
            Verdict::JudgeFault { .. } => {
                return Err(format!("result {withdrawn} had a judge fault"));
            }
            Verdict::Retracted { .. } => {
                return Err(format!("result {withdrawn} was retracted"));
            }
        }
    }
    Ok(())
}

impl Score {
    fn canonicalize_zeros(&mut self) {
        match self {
            Score::Measure { measure } => {
                *measure = canonical_zero(*measure);
            }
            Score::Metrics { metrics } => {
                for value in metrics.values_mut() {
                    *value = canonical_zero(*value);
                }
            }
            Score::Finding {
                score: Some(value), ..
            } => {
                *value = canonical_zero(*value);
            }
            Score::Finding { score: None, .. } => {}
        }
    }
}

pub fn duplicate_key<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    key: &str,
    withdraws: &[u64],
) -> Option<u64> {
    results
        .into_iter()
        .find(|result| !withdraws.contains(&result.number) && result.key() == Some(key))
        .map(|result| result.number)
}

pub fn check_objective(results: &[Judged], objective: &Objective) -> Result<(), String> {
    let expected = match objective {
        Objective::SingleDirection { .. } => "single-direction",
        Objective::ParetoFrontier { .. } => "pareto-frontier",
        Objective::Catalog { rank: None } => "catalog",
        Objective::Catalog { rank: Some(_) } => "ranked catalog",
    };
    for result in results {
        let score = match &result.verdict {
            Verdict::Valid { score, .. } => score,
            Verdict::Invalid { .. } | Verdict::JudgeFault { .. } | Verdict::Retracted { .. } => {
                continue;
            }
        };
        let found = match (objective, score) {
            (Objective::SingleDirection { .. }, Score::Measure { measure }) => {
                if !measure.is_finite() {
                    return Err(format!("result {} has a non-finite measure", result.number));
                }
                continue;
            }
            (Objective::ParetoFrontier { metrics: spec, .. }, Score::Metrics { metrics }) => {
                if spec.len() != metrics.len()
                    || spec.keys().any(|name| !metrics.contains_key(name))
                    || metrics.values().any(|value| !value.is_finite())
                {
                    return Err(format!(
                        "result {} has metrics that do not match {MANIFEST_FILE_NAME}; restore {MANIFEST_FILE_NAME} or start a new run",
                        result.number
                    ));
                }
                continue;
            }
            (Objective::Catalog { rank: None }, Score::Finding { score: None, .. }) => continue,
            (
                Objective::Catalog { rank: Some(_) },
                Score::Finding {
                    score: Some(value), ..
                },
            ) => {
                if !value.is_finite() {
                    return Err(format!(
                        "result {} has a non-finite catalog rank score",
                        result.number
                    ));
                }
                continue;
            }
            (_, Score::Measure { .. }) => "a measure",
            (_, Score::Metrics { .. }) => "metrics",
            (_, Score::Finding { score: Some(_), .. }) => "a ranked catalog finding",
            (_, Score::Finding { score: None, .. }) => "an unranked catalog finding",
        };
        return Err(format!(
            "result {} has {found}, which does not match this package's {expected} objective in {MANIFEST_FILE_NAME}; restore {MANIFEST_FILE_NAME} or start a new run",
            result.number
        ));
    }
    Ok(())
}

pub fn format_metrics(metrics: &BTreeMap<String, f64>) -> String {
    metrics
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn format_fault_counts<'a>(results: impl IntoIterator<Item = &'a Judged>) -> Option<String> {
    let mut counts: BTreeMap<FaultKind, usize> = BTreeMap::new();
    for result in results {
        if let Some(fault) = result.fault() {
            *counts.entry(fault).or_insert(0) += 1;
        }
    }
    if counts.is_empty() {
        return None;
    }
    let mut entries: Vec<(&str, usize)> = counts
        .into_iter()
        .map(|(fault, count)| (fault.as_str(), count))
        .collect();
    entries.sort_by_key(|&(fault, count)| (Reverse(count), fault));
    let formatted: Vec<String> = entries
        .into_iter()
        .map(|(fault, count)| format!("{fault}={count}"))
        .collect();
    Some(formatted.join(", "))
}

pub fn read(directories: &[PathBuf]) -> Result<Vec<Judged>, String> {
    read_with_dirty(directories).map(|(results, _)| results)
}

fn read_with_dirty(directories: &[PathBuf]) -> Result<(Vec<Judged>, HashSet<u64>), String> {
    let mut results = Vec::new();
    let mut seen_numbers: BTreeMap<u64, PathBuf> = BTreeMap::new();
    for directory in directories {
        let unreadable = |error| format!("cannot read {}: {error}", directory.display());
        let mut paths = Vec::new();
        for entry in std::fs::read_dir(directory).map_err(unreadable)? {
            let path = entry.map_err(unreadable)?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == RESULT_EXTENSION)
            {
                paths.push(path);
            }
        }
        paths.sort();
        for path in paths {
            let raw: serde_json::Value = serde_json::from_slice(&file_read(&path)?)
                .map_err(|error| format!("{} is not a result: {error}", path.display()))?;
            let mut result: Judged = serde_json::from_value(raw.clone())
                .map_err(|error| format!("{} is not a result: {error}", path.display()))?;
            validate_deserialized_verdict(&path, &raw, &result)?;
            if let Some(previous) = seen_numbers.insert(result.number, path.clone()) {
                return Err(format!(
                    "duplicate result number {} in {} and {}",
                    result.number,
                    previous.display(),
                    path.display()
                ));
            }
            if let Verdict::Valid { score, .. } = &mut result.verdict {
                score.canonicalize_zeros();
            }
            results.push(result);
        }
    }
    results.sort_by_key(|result| result.number);
    let dirty = reconcile_withdrawals(&mut results);
    Ok((results, dirty))
}

fn reconcile_withdrawals(results: &mut [Judged]) -> HashSet<u64> {
    let claims: Vec<(u64, Vec<u64>)> = results
        .iter()
        .filter_map(|result| match &result.verdict {
            Verdict::Valid { withdraws, .. } if !withdraws.is_empty() => {
                Some((result.number, withdraws.clone()))
            }
            _ => None,
        })
        .collect();
    let mut dirty = HashSet::new();
    for (withdrawing, targets) in claims {
        for target in targets {
            if target < withdrawing
                && let Some(entry) = results.iter_mut().find(|entry| entry.number == target)
                && let Verdict::Valid { withdrawn_by, .. } = &mut entry.verdict
                && withdrawn_by.is_none()
            {
                *withdrawn_by = Some(withdrawing);
                dirty.insert(target);
            }
        }
    }
    dirty
}

fn validate_deserialized_verdict(
    path: &Path,
    raw: &serde_json::Value,
    result: &Judged,
) -> Result<(), String> {
    if let Some(dollars) = result.judge_spend_dollars
        && (!dollars.is_finite() || dollars < 0.0)
    {
        return Err(format!(
            "{} is not a result: judge_spend_dollars must be finite and non-negative",
            path.display()
        ));
    }
    if !matches!(result.verdict, Verdict::Invalid { .. }) && raw.get("code").is_some() {
        return Err(format!(
            "{} is not a result: code is only allowed on invalid results",
            path.display()
        ));
    }
    if !matches!(result.verdict, Verdict::JudgeFault { .. }) && raw.get("fault").is_some() {
        return Err(format!(
            "{} is not a result: fault is only allowed on judge_fault results",
            path.display()
        ));
    }
    if !matches!(result.verdict, Verdict::Retracted { .. }) && raw.get("replaced_by").is_some() {
        return Err(format!(
            "{} is not a result: replaced_by is only allowed on retracted results",
            path.display()
        ));
    }
    if !matches!(result.verdict, Verdict::Valid { .. }) {
        for forbidden in [
            "measure",
            "metrics",
            "key",
            "score",
            "withdraws",
            "withdrawn_by",
        ] {
            if raw.get(forbidden).is_some() {
                return Err(format!(
                    "{} is not a result: {forbidden} is only allowed on valid results",
                    path.display()
                ));
            }
        }
    }
    match &result.verdict {
        Verdict::Valid {
            withdraws,
            withdrawn_by,
            ..
        } => {
            if let Some(by) = withdrawn_by
                && *by <= result.number
            {
                return Err(format!(
                    "{} is not a result: withdrawn_by {by} must exceed {}",
                    path.display(),
                    result.number
                ));
            }
            if withdraws.iter().any(|&w| w >= result.number) {
                return Err(format!(
                    "{} is not a result: withdraws must reference earlier results",
                    path.display()
                ));
            }
        }
        Verdict::Invalid { .. } => {}
        Verdict::JudgeFault { .. } => {
            if raw.get("summary").is_some() {
                return Err(format!(
                    "{} is not a result: summary is not allowed on judge_fault results",
                    path.display()
                ));
            }
        }
        Verdict::Retracted { replaced_by, .. } => {
            if result.author.is_none() {
                return Err(format!(
                    "{} is not a result: retracted result must have an agent",
                    path.display()
                ));
            }
            if let Some(replacement) = replaced_by
                && (*replacement == 0 || *replacement == result.number)
            {
                return Err(format!(
                    "{} is not a result: invalid replaced_by {replacement}",
                    path.display()
                ));
            }
            if raw.get("summary").is_some() {
                return Err(format!(
                    "{} is not a result: summary is not allowed on retracted results",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

pub fn read_all(run: &Path) -> Result<Vec<Judged>, String> {
    let directories = author_directories(run)?;
    read(&directories)
}

fn author_directories(run: &Path) -> Result<Vec<PathBuf>, String> {
    let root = run.join(RESULTS_DIRECTORY_NAME);
    let unreadable = |error| format!("cannot read {}: {error}", root.display());
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(&root).map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        if entry.file_type().map_err(unreadable)?.is_dir() {
            directories.push(entry.path());
        }
    }
    directories.sort();
    Ok(directories)
}

pub fn read_all_reconciling(run: &Path) -> Result<Vec<Judged>, String> {
    let directories = author_directories(run)?;
    let (results, dirty_set) = read_with_dirty(&directories)?;
    let mut dirty: Vec<u64> = dirty_set.into_iter().collect();
    dirty.sort_unstable();
    for number in dirty {
        if let Some(entry) = results.iter().find(|entry| entry.number == number) {
            entry.write(run)?;
        }
    }
    Ok(results)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultsFilter {
    All,
    Valid,
    Invalid,
    ById(u64),
}

enum HostEntryKind {
    Settled(Box<Judged>),
    Pending {
        agent: u32,
        leg: u64,
        leg_number: u64,
        at: u64,
        judging: bool,
    },
}

struct HostEntry {
    id: u64,
    kind: HostEntryKind,
    files: Vec<String>,
    spend_dollars: Option<f64>,
    standing: Option<&'static str>,
}

impl HostEntry {
    fn author(&self) -> String {
        match &self.kind {
            HostEntryKind::Settled(judged) => author(judged.agent()),
            HostEntryKind::Pending { agent, .. } => agent.to_string(),
        }
    }

    fn agent(&self) -> Option<u32> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.agent(),
            HostEntryKind::Pending { agent, .. } => Some(*agent),
        }
    }

    fn leg(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.leg(),
            HostEntryKind::Pending { leg, .. } => Some(*leg),
        }
    }

    fn leg_number(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.leg_number(),
            HostEntryKind::Pending { leg_number, .. } => Some(*leg_number),
        }
    }

    fn at(&self) -> u64 {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.at,
            HostEntryKind::Pending { at, .. } => *at,
        }
    }

    fn status_label(&self) -> String {
        match &self.kind {
            HostEntryKind::Settled(judged) => match &judged.verdict {
                Verdict::Valid {
                    withdrawn_by: None, ..
                } => "valid".to_owned(),
                Verdict::Valid {
                    withdrawn_by: Some(_),
                    ..
                } => "withdrawn".to_owned(),
                Verdict::Invalid {
                    code: Some(code), ..
                } => format!("invalid ({code})"),
                Verdict::Invalid { code: None, .. } => "invalid".to_owned(),
                Verdict::JudgeFault { fault, .. } => fault.as_str().to_owned(),
                Verdict::Retracted { .. } => "retracted".to_owned(),
            },
            HostEntryKind::Pending { judging: true, .. } => "judging".to_owned(),
            HostEntryKind::Pending { judging: false, .. } => "pending".to_owned(),
        }
    }

    fn verdict_label(&self) -> &'static str {
        match &self.kind {
            HostEntryKind::Settled(judged) => match &judged.verdict {
                Verdict::Valid {
                    withdrawn_by: None, ..
                } => "valid",
                Verdict::Valid {
                    withdrawn_by: Some(_),
                    ..
                } => "withdrawn",
                Verdict::Invalid { .. } => "invalid",
                Verdict::JudgeFault { .. } => "judge_fault",
                Verdict::Retracted { .. } => "retracted",
            },
            HostEntryKind::Pending { judging: true, .. } => "judging",
            HostEntryKind::Pending { judging: false, .. } => "pending",
        }
    }

    fn code(&self) -> Option<&str> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.invalid_code(),
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn fault(&self) -> Option<&'static str> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.fault().map(FaultKind::as_str),
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn withdraws(&self) -> &[u64] {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.withdraws(),
            HostEntryKind::Pending { .. } => &[],
        }
    }

    fn withdrawn_by(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.withdrawn_by(),
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn replaced_by(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(judged) => match &judged.verdict {
                Verdict::Retracted { replaced_by, .. } => *replaced_by,
                _ => None,
            },
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn score(&self) -> Option<&Score> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.score(),
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn feedback(&self) -> &str {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.feedback(),
            HostEntryKind::Pending { .. } => "",
        }
    }

    fn summary(&self) -> Option<&str> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.summary(),
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn table_text(&self) -> &str {
        let fb = self.feedback();
        if !fb.trim().is_empty() {
            fb
        } else {
            self.summary().unwrap_or("")
        }
    }

    fn is_valid_settled(&self) -> bool {
        matches!(&self.kind, HostEntryKind::Settled(judged) if judged.is_valid())
    }

    fn is_invalid_settled(&self) -> bool {
        matches!(
            &self.kind,
            HostEntryKind::Settled(judged)
                if matches!(
                    judged.verdict,
                    Verdict::Invalid { .. } | Verdict::JudgeFault { .. }
                )
        )
    }

    fn to_json(&self) -> Value {
        let mut obj = Map::new();
        obj.insert("id".to_owned(), json!(self.id));
        obj.insert("author".to_owned(), json!(self.author()));
        obj.insert("agent".to_owned(), json!(self.agent()));
        obj.insert("leg".to_owned(), json!(self.leg()));
        obj.insert("leg_number".to_owned(), json!(self.leg_number()));
        obj.insert("at".to_owned(), json!(self.at()));
        obj.insert("status".to_owned(), json!(self.status_label()));
        obj.insert("verdict".to_owned(), json!(self.verdict_label()));
        obj.insert("code".to_owned(), json!(self.code()));
        obj.insert("fault".to_owned(), json!(self.fault()));
        if !self.withdraws().is_empty() {
            obj.insert("withdraws".to_owned(), json!(self.withdraws()));
        }
        obj.insert("withdrawn_by".to_owned(), json!(self.withdrawn_by()));
        obj.insert("replaced_by".to_owned(), json!(self.replaced_by()));
        match self.score() {
            Some(Score::Measure { measure }) => {
                obj.insert("measure".to_owned(), json!(measure));
            }
            Some(Score::Metrics { metrics }) => {
                obj.insert("metrics".to_owned(), json!(metrics));
            }
            Some(Score::Finding { key, score }) => {
                obj.insert("key".to_owned(), json!(key));
                if let Some(value) = score {
                    obj.insert("score".to_owned(), json!(value));
                }
            }
            None => {}
        }
        obj.insert("standing".to_owned(), json!(self.standing));
        obj.insert("spend_dollars".to_owned(), json!(self.spend_dollars));
        obj.insert("files".to_owned(), json!(self.files));
        obj.insert("feedback".to_owned(), json!(self.feedback()));
        obj.insert("summary".to_owned(), json!(self.summary()));
        Value::Object(obj)
    }
}

fn read_submission_files_list(directory: &Path, fallback: &[String]) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        let mut names = fallback.to_vec();
        names.sort();
        return names;
    };
    let mut names = Vec::new();
    for entry in entries.flatten() {
        if let Ok(name) = entry.file_name().into_string() {
            names.push(name);
        }
    }
    names.sort();
    names
}

fn collapse_table_text(text: &str) -> String {
    let single = collapse_single_line(text).replace('\t', " ");
    let trimmed = single.trim();
    if trimmed.is_empty() {
        "-".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn parse_submission_id(raw: &str) -> Result<u64, String> {
    raw.parse::<u64>()
        .map_err(|_| format!("--id expects a submission number, got {raw:?}"))
}

pub fn print_cli(run_raw: &str, arguments: &[String]) -> Result<(), String> {
    let run = canonicalize_run_cli(run_raw)?;
    let mut valid_flag = false;
    let mut invalid_flag = false;
    let mut id_flag: Option<u64> = None;
    let mut json_mode = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        index += 1;
        if let Some((flag, inline)) = split_flag(arg) {
            match flag {
                "--valid" => {
                    if inline.is_some() {
                        return Err("--valid does not take a value".to_owned());
                    }
                    if valid_flag {
                        return Err("--valid was given more than once".to_owned());
                    }
                    valid_flag = true;
                }
                "--invalid" => {
                    if inline.is_some() {
                        return Err("--invalid does not take a value".to_owned());
                    }
                    if invalid_flag {
                        return Err("--invalid was given more than once".to_owned());
                    }
                    invalid_flag = true;
                }
                "--json" => {
                    if inline.is_some() {
                        return Err("--json does not take a value".to_owned());
                    }
                    if json_mode {
                        return Err("--json was given more than once".to_owned());
                    }
                    json_mode = true;
                }
                "--id" => {
                    let value =
                        take_flag_value(flag, inline, arguments, &mut index).map_err(|_| {
                            format!("--id requires a submission number; use `{RESULTS_USAGE}`")
                        })?;
                    if id_flag.is_some() {
                        return Err("--id was given more than once".to_owned());
                    }
                    id_flag = Some(parse_submission_id(value)?);
                }
                _ => {
                    return Err(format!("unknown flag {arg:?}; use `{RESULTS_USAGE}`"));
                }
            }
        } else if arg.starts_with('-') {
            return Err(format!("unknown flag {arg:?}; use `{RESULTS_USAGE}`"));
        } else {
            return Err(format!(
                "unexpected argument {arg:?}; use `{RESULTS_USAGE}`"
            ));
        }
    }
    if valid_flag && invalid_flag {
        return Err("--valid and --invalid cannot be used together".to_owned());
    }
    if id_flag.is_some() && (valid_flag || invalid_flag) {
        return Err("--id cannot be combined with --valid or --invalid".to_owned());
    }
    let filter = if let Some(id) = id_flag {
        ResultsFilter::ById(id)
    } else if valid_flag {
        ResultsFilter::Valid
    } else if invalid_flag {
        ResultsFilter::Invalid
    } else {
        ResultsFilter::All
    };

    let config = Config::read(&run)?;
    let package = Package::read(&config.package)?;
    let objective = &package.manifest.objective;
    let (events, supervisor_alive, judged) = status::read_results_snapshot(&run)?;
    check_objective(&judged, objective)?;
    let is_live = matches!(part_last(&events), Some((_, None))) && supervisor_alive;
    let journal_path = run.join(JOURNAL_FILE_NAME);
    let mut spend_by_id: BTreeMap<u64, f64> = BTreeMap::new();
    for record in &events {
        if let RunEvent::Result {
            number,
            judge_spend_dollars: Some(dollars),
            ..
        } = record.event
        {
            if !dollars.is_finite() || dollars < 0.0 {
                return Err(format!(
                    "{} has a result event with invalid judge_spend_dollars {dollars}",
                    journal_path.display()
                ));
            }
            spend_by_id.insert(number, dollars);
        }
    }
    let active_baton: HashSet<u64> = frontier(&judged, objective)
        .into_iter()
        .map(|result| result.number)
        .collect();
    let baton_label = match objective {
        Objective::SingleDirection { .. } => "record",
        Objective::ParetoFrontier { .. } => "frontier",
        Objective::Catalog { .. } => "catalog",
    };
    let mut settled_ids: HashSet<u64> = HashSet::with_capacity(judged.len());
    let mut entries: Vec<HostEntry> = Vec::with_capacity(judged.len());
    for result in judged {
        let id = result.number;
        settled_ids.insert(id);
        let files = if !result.files.is_empty() {
            let mut names = result.files.clone();
            names.sort();
            names
        } else {
            let dir = files_directory(&run, result.agent(), id);
            read_submission_files_list(&dir, &result.files)
        };
        let spend_dollars = spend_by_id.get(&id).copied().or(result.judge_spend_dollars);
        let standing = active_baton.contains(&id).then_some(baton_label);
        entries.push(HostEntry {
            id,
            kind: HostEntryKind::Settled(Box::new(result)),
            files,
            spend_dollars,
            standing,
        });
    }
    let mut seen_submissions: HashSet<u64> = HashSet::new();
    let judge_root = run.join(JUDGE_DIRECTORY_NAME);
    for record in &events {
        let RunEvent::Submission {
            number,
            agent,
            leg,
            leg_number,
            ..
        } = record.event
        else {
            continue;
        };
        validate_submission_event(
            &journal_path,
            &mut seen_submissions,
            number,
            agent,
            leg,
            leg_number,
        )?;
        if settled_ids.contains(&number) {
            continue;
        }
        let judging = is_live && judge_root.join(number.to_string()).exists();
        let dir = files_directory(&run, Some(agent), number);
        let files = read_submission_files_list(&dir, &[]);
        entries.push(HostEntry {
            id: number,
            kind: HostEntryKind::Pending {
                agent,
                leg,
                leg_number,
                at: record.at,
                judging,
            },
            files,
            spend_dollars: spend_by_id.get(&number).copied(),
            standing: None,
        });
    }
    entries.sort_by_key(|entry| entry.id);

    if let ResultsFilter::ById(target) = filter {
        let Some(entry) = entries.iter().find(|entry| entry.id == target) else {
            return Err(format!(
                "submission {target} does not exist in {}",
                run.display()
            ));
        };
        if json_mode {
            let Ok(rendered) = serde_json::to_string(&entry.to_json()) else {
                unreachable!("result JSON object serializes");
            };
            println!("{rendered}");
            return Ok(());
        }
        print_detail(entry);
        return Ok(());
    }

    let filtered: Vec<&HostEntry> = entries
        .iter()
        .filter(|entry| match filter {
            ResultsFilter::All => true,
            ResultsFilter::Valid => entry.is_valid_settled(),
            ResultsFilter::Invalid => entry.is_invalid_settled(),
            ResultsFilter::ById(_) => unreachable!("ById handled above"),
        })
        .collect();

    if json_mode {
        let array: Vec<Value> = filtered.iter().map(|entry| entry.to_json()).collect();
        let Ok(rendered) = serde_json::to_string(&Value::Array(array)) else {
            unreachable!("results JSON array serializes");
        };
        println!("{rendered}");
        return Ok(());
    }

    print_table(objective, &filtered);
    Ok(())
}

fn print_table(objective: &Objective, filtered: &[&HostEntry]) {
    match objective {
        Objective::SingleDirection { .. } => {
            println!("id\tauthor\tstatus\tmeasure\tstanding\tfeedback");
            for entry in filtered {
                let score = match entry.score() {
                    Some(Score::Measure { measure }) => format_measure(*measure),
                    Some(_) => unreachable!("single-direction entry has measure"),
                    None => "-".to_owned(),
                };
                println!(
                    "{}\t{}\t{}\t{score}\t{}\t{}",
                    entry.id,
                    entry.author(),
                    entry.status_label(),
                    entry.standing.unwrap_or("-"),
                    collapse_table_text(entry.table_text()),
                );
            }
        }
        Objective::ParetoFrontier { .. } => {
            println!("id\tauthor\tstatus\tmetrics\tstanding\tfeedback");
            for entry in filtered {
                let score = match entry.score() {
                    Some(Score::Metrics { metrics }) => metrics
                        .iter()
                        .map(|(name, value)| format!("{name}={}", format_measure(*value)))
                        .collect::<Vec<_>>()
                        .join(" "),
                    Some(_) => unreachable!("pareto-frontier entry has metrics"),
                    None => "-".to_owned(),
                };
                println!(
                    "{}\t{}\t{}\t{score}\t{}\t{}",
                    entry.id,
                    entry.author(),
                    entry.status_label(),
                    entry.standing.unwrap_or("-"),
                    collapse_table_text(entry.table_text()),
                );
            }
        }
        Objective::Catalog { rank: None } => {
            println!("id\tauthor\tstatus\tkey\tstanding\tfeedback");
            for entry in filtered {
                let key = match entry.score() {
                    Some(Score::Finding { key, .. }) => key.as_str(),
                    Some(_) => unreachable!("catalog entry has finding"),
                    None => "-",
                };
                println!(
                    "{}\t{}\t{}\t{key}\t{}\t{}",
                    entry.id,
                    entry.author(),
                    entry.status_label(),
                    entry.standing.unwrap_or("-"),
                    collapse_table_text(entry.table_text()),
                );
            }
        }
        Objective::Catalog { rank: Some(_) } => {
            println!("id\tauthor\tstatus\tkey\tscore\tstanding\tfeedback");
            for entry in filtered {
                let (key, score) = match entry.score() {
                    Some(Score::Finding { key, score }) => (
                        key.as_str(),
                        score.map_or_else(|| "-".to_owned(), format_measure),
                    ),
                    Some(_) => unreachable!("catalog entry has finding"),
                    None => ("-", "-".to_owned()),
                };
                println!(
                    "{}\t{}\t{}\t{key}\t{score}\t{}\t{}",
                    entry.id,
                    entry.author(),
                    entry.status_label(),
                    entry.standing.unwrap_or("-"),
                    collapse_table_text(entry.table_text()),
                );
            }
        }
    }
}

fn print_detail(entry: &HostEntry) {
    println!("id\t{}", entry.id);
    println!("author\t{}", entry.author());
    if let (Some(leg), Some(leg_number)) = (entry.leg(), entry.leg_number()) {
        println!("leg\t{leg} (submission {leg_number})");
    }
    println!("status\t{}", entry.status_label());
    println!("verdict\t{}", entry.verdict_label());
    if let Some(code) = entry.code() {
        println!("code\t{code}");
    }
    if let Some(fault) = entry.fault() {
        println!("fault\t{fault}");
    }
    if !entry.withdraws().is_empty() {
        let list = entry
            .withdraws()
            .iter()
            .map(u64::to_string)
            .collect::<Vec<_>>()
            .join(", ");
        println!("withdraws\t{list}");
    }
    if let Some(withdrawn_by) = entry.withdrawn_by() {
        println!("withdrawn_by\t{withdrawn_by}");
    }
    if let Some(replaced_by) = entry.replaced_by() {
        println!("replaced_by\t{replaced_by}");
    }
    match entry.score() {
        Some(Score::Measure { measure }) => {
            println!("measure\t{}", format_measure(*measure));
        }
        Some(Score::Metrics { metrics }) => {
            let formatted = metrics
                .iter()
                .map(|(name, value)| format!("{name}={}", format_measure(*value)))
                .collect::<Vec<_>>()
                .join(" ");
            println!("metrics\t{formatted}");
        }
        Some(Score::Finding { key, score }) => {
            println!("key\t{key}");
            if let Some(value) = score {
                println!("score\t{}", format_measure(*value));
            }
        }
        None => {}
    }
    println!("standing\t{}", entry.standing.unwrap_or("-"));
    if let Some(spend) = entry.spend_dollars {
        println!("spend_dollars\t{}", format_sub_cent_dollars(spend));
    }
    if entry.files.is_empty() {
        println!("files\t-");
    } else {
        println!("files\t{}", entry.files.join(", "));
    }
    if let Some(summary) = entry.summary()
        && !summary.is_empty()
    {
        println!("summary\t{}", collapse_single_line(summary));
    }
    let feedback = entry.feedback();
    if feedback.is_empty() {
        println!("feedback\t-");
    } else {
        println!("feedback:");
        println!("{feedback}");
    }
}

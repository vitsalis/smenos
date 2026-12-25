mod pareto;

use crate::cli::{RESULTS_USAGE, split_flag, take_flag_value};
use crate::config::{
    Config, JOURNAL_FILE_NAME, JUDGE_DIRECTORY_NAME, Objective, Package, RESULTS_DIRECTORY_NAME,
    directory_create, file_read, file_write_atomic,
};
use crate::events::{RunEvent, part_last, validate_submission_event};
use crate::fs_safe::{read_regular_nofollow_optional, remove_file_if_exists};
use crate::status::{self, collapse_single_line, format_measure, format_sub_cent_dollars};
use crate::supervise::canonicalize_run_cli;
use pareto::canonical_zero;
pub use pareto::{frontier, frontier_by_crowding, historical_milestones, record};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const PACKAGE_AUTHOR: &str = "package";
pub const DEFAULT_STATUS_FINDINGS: usize = 12;
const RESULT_EXTENSION: &str = "json";
const PENDING_SPEND_FILE_PREFIX: &str = ".commit-";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Score {
    Measure {
        measure: f64,
    },
    Metrics {
        metrics: BTreeMap<String, f64>,
    },
    Finding {
        dedup_key: String,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        tags: BTreeMap<String, String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    Rejected,
    JudgeError,
    JudgeTimeout,
    JudgeRefusal,
    InvalidSubmission,
    Preflight,
    DuplicateKey,
    InvalidWithdrawal,
}

impl FailureReason {
    pub fn as_str(self) -> &'static str {
        match self {
            FailureReason::Rejected => "rejected",
            FailureReason::JudgeError => "judge_error",
            FailureReason::JudgeTimeout => "judge_timeout",
            FailureReason::JudgeRefusal => "judge_refusal",
            FailureReason::InvalidSubmission => "invalid_submission",
            FailureReason::Preflight => "preflight",
            FailureReason::DuplicateKey => "duplicate_key",
            FailureReason::InvalidWithdrawal => "invalid_withdrawal",
        }
    }

    pub fn from_judge_output(raw: &str) -> Option<Self> {
        match raw {
            "rejected" => Some(FailureReason::Rejected),
            "invalid_submission" => Some(FailureReason::InvalidSubmission),
            "judge_refusal" => Some(FailureReason::JudgeRefusal),
            _ => None,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "lowercase")]
pub enum Verdict {
    Valid {
        #[serde(flatten)]
        score: Score,
        notes: String,
    },
    Invalid {
        failure_reason: FailureReason,
        notes: String,
    },
    Withdrawn {
        #[serde(flatten)]
        score: Score,
        notes: String,
        withdrawn_by: u64,
    },
    Retracted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        replaced_by: Option<u64>,
        notes: String,
    },
}

impl Verdict {
    pub fn label(&self) -> String {
        match self {
            Verdict::Valid { .. } => "valid".to_owned(),
            Verdict::Invalid { failure_reason, .. } => {
                format!("invalid ({})", failure_reason.as_str())
            }
            Verdict::Withdrawn { .. } => "withdrawn".to_owned(),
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

#[derive(Clone, Serialize, Deserialize)]
pub struct Judged {
    pub number: u64,
    #[serde(flatten, with = "author_serde")]
    pub author: Option<SubmissionAuthor>,
    pub at: u64,
    pub files: Vec<String>,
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

fn pending_result_spend_path(run: &Path, number: u64) -> PathBuf {
    run.join(JUDGE_DIRECTORY_NAME).join(format!(
        "{PENDING_SPEND_FILE_PREFIX}{number}.{RESULT_EXTENSION}"
    ))
}

pub(crate) fn write_pending_result_spend(
    run: &Path,
    number: u64,
    spend_dollars: Option<f64>,
) -> Result<(), String> {
    let Some(dollars) = spend_dollars else {
        return Ok(());
    };
    assert!(
        dollars.is_finite() && dollars >= 0.0,
        "pending result spend_dollars must be finite and non-negative"
    );
    directory_create(&run.join(JUDGE_DIRECTORY_NAME))?;
    let payload = json!({ "spend_dollars": dollars }).to_string();
    file_write_atomic(&pending_result_spend_path(run, number), payload.as_bytes())
}

pub(crate) fn clear_pending_result_spend(run: &Path, number: u64) {
    let _ = remove_file_if_exists(&pending_result_spend_path(run, number));
}

pub(crate) fn read_unlogged_result_spend(
    run: &Path,
    agent: Option<u32>,
    number: u64,
) -> Result<Option<f64>, String> {
    let pending_path = pending_result_spend_path(run, number);
    if let Some(bytes) = read_regular_nofollow_optional(&pending_path, 4096)?
        && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
        && let Some(d) = val.get("spend_dollars").and_then(Value::as_f64)
        && d.is_finite()
        && d >= 0.0
    {
        return Ok(Some(d));
    }
    let result_path = path(run, agent, number);
    if let Some(bytes) = read_regular_nofollow_optional(&result_path, 4 * 1024 * 1024)?
        && let Ok(val) = serde_json::from_slice::<Value>(&bytes)
    {
        for key in ["spend_dollars", "judge_spend_dollars"] {
            if let Some(raw_field) = val.get(key) {
                let Some(d) = raw_field.as_f64() else {
                    return Err(format!("{} has non-numeric {key}", result_path.display()));
                };
                if !d.is_finite() || d < 0.0 {
                    return Err(format!("{} has invalid {key} ({d})", result_path.display()));
                }
                return Ok(Some(d));
            }
        }
    }
    Ok(None)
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
                ..
            } => Some(measure),
            Verdict::Valid {
                score: Score::Metrics { .. } | Score::Finding { .. },
                ..
            }
            | Verdict::Invalid { .. }
            | Verdict::Withdrawn { .. }
            | Verdict::Retracted { .. } => None,
        }
    }

    pub fn metrics(&self) -> Option<&BTreeMap<String, f64>> {
        match &self.verdict {
            Verdict::Valid {
                score: Score::Metrics { metrics },
                ..
            } => Some(metrics),
            Verdict::Valid {
                score: Score::Measure { .. } | Score::Finding { .. },
                ..
            }
            | Verdict::Invalid { .. }
            | Verdict::Withdrawn { .. }
            | Verdict::Retracted { .. } => None,
        }
    }

    pub fn dedup_key(&self) -> Option<&str> {
        match &self.verdict {
            Verdict::Valid {
                score: Score::Finding { dedup_key, .. },
                ..
            } => Some(dedup_key.as_str()),
            Verdict::Valid {
                score: Score::Measure { .. } | Score::Metrics { .. },
                ..
            }
            | Verdict::Invalid { .. }
            | Verdict::Withdrawn { .. }
            | Verdict::Retracted { .. } => None,
        }
    }

    pub fn finding(&self) -> Option<(&str, &BTreeMap<String, String>)> {
        match &self.verdict {
            Verdict::Valid {
                score: Score::Finding { dedup_key, tags },
                ..
            } => Some((dedup_key.as_str(), tags)),
            Verdict::Valid {
                score: Score::Measure { .. } | Score::Metrics { .. },
                ..
            }
            | Verdict::Invalid { .. }
            | Verdict::Withdrawn { .. }
            | Verdict::Retracted { .. } => None,
        }
    }

    pub fn is_valid(&self) -> bool {
        matches!(self.verdict, Verdict::Valid { .. })
    }

    pub fn failure_reason(&self) -> Option<FailureReason> {
        match self.verdict {
            Verdict::Invalid { failure_reason, .. } => Some(failure_reason),
            Verdict::Valid { .. } | Verdict::Withdrawn { .. } | Verdict::Retracted { .. } => None,
        }
    }

    pub fn notes(&self) -> &str {
        match &self.verdict {
            Verdict::Valid { notes, .. }
            | Verdict::Invalid { notes, .. }
            | Verdict::Withdrawn { notes, .. }
            | Verdict::Retracted { notes, .. } => notes,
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
            Verdict::Invalid { failure_reason, .. } => {
                assert_eq!(
                    value
                        .get("failure_reason")
                        .and_then(serde_json::Value::as_str),
                    Some(failure_reason.as_str()),
                    "invalid result carries its typed failure_reason"
                );
            }
            Verdict::Valid { .. } | Verdict::Withdrawn { .. } => {
                assert!(
                    value.get("failure_reason").is_none(),
                    "non-invalid result never carries failure_reason"
                );
            }
            Verdict::Retracted { replaced_by, .. } => {
                assert!(
                    self.author.is_some(),
                    "retracted result always belongs to an agent"
                );
                assert!(
                    value.get("failure_reason").is_none()
                        && value.get("measure").is_none()
                        && value.get("metrics").is_none()
                        && value.get("dedup_key").is_none()
                        && value.get("tags").is_none()
                        && value.get("withdrawn_by").is_none(),
                    "retracted result never carries failure_reason, score or withdrawn_by"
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

    pub fn write_with_pending_withdraws(
        &self,
        run: &Path,
        withdraws: &[u64],
    ) -> Result<(), String> {
        if withdraws.is_empty() {
            return self.write(run);
        }
        assert!(
            matches!(self.verdict, Verdict::Valid { .. }),
            "only valid judgments carry pending withdraws"
        );
        let mut value = self.to_json_value();
        if let Some(obj) = value.as_object_mut() {
            obj.insert("withdraws".to_owned(), json!(withdraws));
        }
        let Ok(bytes) = serde_json::to_vec(&value) else {
            unreachable!("a result serializes");
        };
        file_write_atomic(&path(run, self.agent(), self.number), &bytes)
    }
}

pub fn withdrawable(
    results: &[Judged],
    number: u64,
    author: Option<u32>,
    isolated: bool,
    withdraws: &[u64],
) -> Result<(), String> {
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
        if isolated && (author.is_none() || result.agent() != author) {
            return Err(format!(
                "result {withdrawn} belongs to another author and cannot be withdrawn when isolated is true"
            ));
        }
        match result.verdict {
            Verdict::Valid { .. } => {}
            Verdict::Invalid { .. } => return Err(format!("result {withdrawn} is invalid")),
            Verdict::Withdrawn { withdrawn_by, .. } => {
                return Err(format!(
                    "result {withdrawn} was already withdrawn by submission {withdrawn_by}"
                ));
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
            Score::Finding { .. } => {}
        }
    }
}

pub fn duplicate_dedup_key<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    dedup_key: &str,
    withdraws: &[u64],
) -> Option<u64> {
    results
        .into_iter()
        .find(|result| !withdraws.contains(&result.number) && result.dedup_key() == Some(dedup_key))
        .map(|result| result.number)
}

pub fn check_objective(results: &[Judged], objective: &Objective) -> Result<(), String> {
    let expected = match objective {
        Objective::SingleDirection { .. } => "single-direction",
        Objective::ParetoFrontier { .. } => "pareto-frontier",
        Objective::Catalog => "catalog",
    };
    for result in results {
        let score = match &result.verdict {
            Verdict::Valid { score, .. } | Verdict::Withdrawn { score, .. } => score,
            Verdict::Invalid { .. } | Verdict::Retracted { .. } => continue,
        };
        let found = match (objective, score) {
            (Objective::SingleDirection { .. }, Score::Measure { .. })
            | (Objective::Catalog, Score::Finding { .. }) => continue,
            (Objective::ParetoFrontier { metrics: spec, .. }, Score::Metrics { metrics }) => {
                if spec.len() != metrics.len()
                    || spec.keys().any(|name| !metrics.contains_key(name))
                {
                    return Err(format!(
                        "result {} has metrics that do not match judge.json; restore judge.json or start a new run",
                        result.number
                    ));
                }
                continue;
            }
            (_, Score::Measure { .. }) => "a measure",
            (_, Score::Metrics { .. }) => "metrics",
            (_, Score::Finding { .. }) => "a catalog finding",
        };
        return Err(format!(
            "result {} has {found}, which does not match this package's {expected} objective in judge.json; restore judge.json or start a new run",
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

pub fn format_tags(tags: &BTreeMap<String, String>) -> String {
    tags.iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn format_tag_counts<'a>(findings: impl IntoIterator<Item = &'a Judged>) -> Option<String> {
    let mut counts: BTreeMap<&str, BTreeMap<&str, usize>> = BTreeMap::new();
    for result in findings {
        let Some((_, tags)) = result.finding() else {
            continue;
        };
        for (key, value) in tags {
            *counts
                .entry(key.as_str())
                .or_default()
                .entry(value.as_str())
                .or_insert(0) += 1;
        }
    }
    if counts.is_empty() {
        return None;
    }
    let parts: Vec<String> = counts
        .into_iter()
        .map(|(key, values)| {
            let mut entries: Vec<(&str, usize)> = values.into_iter().collect();
            entries.sort_by_key(|&(value, count)| (Reverse(count), value));
            let formatted: Vec<String> = entries
                .into_iter()
                .map(|(value, count)| format!("{value}={count}"))
                .collect();
            format!("{key}: {}", formatted.join(", "))
        })
        .collect();
    Some(parts.join("; "))
}

pub fn format_non_rejected_failures<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
) -> Option<String> {
    let mut counts: BTreeMap<FailureReason, usize> = BTreeMap::new();
    for result in results {
        if let Some(reason) = result.failure_reason()
            && reason != FailureReason::Rejected
        {
            *counts.entry(reason).or_insert(0) += 1;
        }
    }
    if counts.is_empty() {
        return None;
    }
    let mut entries: Vec<(&str, usize)> = counts
        .into_iter()
        .map(|(reason, count)| (reason.as_str(), count))
        .collect();
    entries.sort_by_key(|&(reason, count)| (Reverse(count), reason));
    let formatted: Vec<String> = entries
        .into_iter()
        .map(|(reason, count)| format!("{reason}={count}"))
        .collect();
    Some(formatted.join(", "))
}

struct PendingWithdrawal {
    withdrawing: u64,
    targets: Vec<u64>,
}

fn read_with_pending_withdrawals(
    directories: &[PathBuf],
) -> Result<(Vec<Judged>, Vec<PendingWithdrawal>), String> {
    let mut results = Vec::new();
    let mut pending_withdraws: Vec<PendingWithdrawal> = Vec::new();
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
            if !matches!(result.verdict, Verdict::Invalid { .. })
                && raw.get("failure_reason").is_some()
            {
                return Err(format!(
                    "{} is not a result: failure_reason is only allowed on invalid results",
                    path.display()
                ));
            }
            if let Some(raw_withdraws) = raw.get("withdraws") {
                if !matches!(result.verdict, Verdict::Valid { .. }) {
                    return Err(format!(
                        "{} is not a result: withdraws is only allowed on valid results",
                        path.display()
                    ));
                }
                let Some(items) = raw_withdraws.as_array() else {
                    return Err(format!(
                        "{} is not a result: withdraws must be an array of submission numbers",
                        path.display()
                    ));
                };
                let mut targets = Vec::with_capacity(items.len());
                for item in items {
                    let Some(target) = item.as_u64() else {
                        return Err(format!(
                            "{} is not a result: withdraws entries must be submission numbers",
                            path.display()
                        ));
                    };
                    targets.push(target);
                }
                if !targets.is_empty() {
                    pending_withdraws.push(PendingWithdrawal {
                        withdrawing: result.number,
                        targets,
                    });
                }
            }
            if let Verdict::Retracted { replaced_by, .. } = result.verdict {
                if result.author.is_none() {
                    return Err(format!(
                        "{} is not a result: retracted result must have an agent",
                        path.display()
                    ));
                }
                if let Some(replacement) = replaced_by
                    && (replacement == 0 || replacement == result.number)
                {
                    return Err(format!(
                        "{} is not a result: invalid replaced_by {replacement}",
                        path.display()
                    ));
                }
                for forbidden in ["measure", "metrics", "dedup_key", "tags", "withdrawn_by"] {
                    if raw.get(forbidden).is_some() {
                        return Err(format!(
                            "{} is not a result: {forbidden} is not allowed on retracted results",
                            path.display()
                        ));
                    }
                }
            }
            if !matches!(result.verdict, Verdict::Retracted { .. })
                && raw.get("replaced_by").is_some()
            {
                return Err(format!(
                    "{} is not a result: replaced_by is only allowed on retracted results",
                    path.display()
                ));
            }
            if let Some(previous) = seen_numbers.insert(result.number, path.clone()) {
                return Err(format!(
                    "duplicate result number {} in {} and {}",
                    result.number,
                    previous.display(),
                    path.display()
                ));
            }
            match &mut result.verdict {
                Verdict::Valid { score, .. } | Verdict::Withdrawn { score, .. } => {
                    score.canonicalize_zeros();
                }
                Verdict::Invalid { .. } | Verdict::Retracted { .. } => {}
            }
            results.push(result);
        }
    }
    results.sort_by_key(|result| result.number);
    pending_withdraws.sort_by_key(|entry| entry.withdrawing);
    for pending in &pending_withdraws {
        for &target in &pending.targets {
            if target == pending.withdrawing {
                continue;
            }
            if let Some(entry) = results.iter_mut().find(|entry| entry.number == target)
                && let Verdict::Valid { score, notes } = &entry.verdict
            {
                entry.verdict = Verdict::Withdrawn {
                    score: score.clone(),
                    notes: notes.clone(),
                    withdrawn_by: pending.withdrawing,
                };
            }
        }
    }
    Ok((results, pending_withdraws))
}

pub fn read(directories: &[PathBuf]) -> Result<Vec<Judged>, String> {
    read_with_pending_withdrawals(directories).map(|(results, _)| results)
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

pub fn read_all(run: &Path) -> Result<Vec<Judged>, String> {
    let directories = author_directories(run)?;
    read(&directories)
}

pub fn read_all_and_reconcile(
    run: &Path,
    journal_withdrawals: &[(u64, u64)],
) -> Result<(Vec<Judged>, BTreeMap<u64, f64>), String> {
    let directories = author_directories(run)?;
    let (mut results, pending_withdraws) = read_with_pending_withdrawals(&directories)?;
    let mut unlogged_spends = BTreeMap::new();
    for res in &results {
        if let Some(d) = read_unlogged_result_spend(run, res.agent(), res.number)? {
            unlogged_spends.insert(res.number, d);
        }
    }
    let mut dirty_numbers: HashSet<u64> = HashSet::new();
    for pending in &pending_withdraws {
        dirty_numbers.insert(pending.withdrawing);
        for &target in &pending.targets {
            if target != pending.withdrawing {
                dirty_numbers.insert(target);
            }
        }
    }
    for &(target, withdrawn_by) in journal_withdrawals {
        if target == withdrawn_by {
            continue;
        }
        if let Some(entry) = results.iter_mut().find(|entry| entry.number == target)
            && let Verdict::Valid { score, notes } = &entry.verdict
        {
            entry.verdict = Verdict::Withdrawn {
                score: score.clone(),
                notes: notes.clone(),
                withdrawn_by,
            };
            dirty_numbers.insert(target);
        }
    }
    let mut ordered_dirty: Vec<u64> = dirty_numbers.into_iter().collect();
    ordered_dirty.sort_unstable();
    for number in ordered_dirty {
        if let Some(entry) = results.iter().find(|entry| entry.number == number) {
            entry.write(run)?;
        }
    }
    Ok((results, unlogged_spends))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResultsFilter {
    All,
    Valid,
    Invalid,
    ById(u64),
}

enum HostEntryKind {
    Settled(Judged),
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

    fn status_label(&self) -> &'static str {
        match &self.kind {
            HostEntryKind::Settled(judged) => match &judged.verdict {
                Verdict::Valid { .. } => "valid",
                Verdict::Invalid { failure_reason, .. } => failure_reason.as_str(),
                Verdict::Withdrawn { .. } => "withdrawn",
                Verdict::Retracted { .. } => "retracted",
            },
            HostEntryKind::Pending { judging: true, .. } => "judging",
            HostEntryKind::Pending { judging: false, .. } => "pending",
        }
    }

    fn verdict_label(&self) -> &'static str {
        match &self.kind {
            HostEntryKind::Settled(judged) => match &judged.verdict {
                Verdict::Valid { .. } => "valid",
                Verdict::Invalid { .. } => "invalid",
                Verdict::Withdrawn { .. } => "withdrawn",
                Verdict::Retracted { .. } => "retracted",
            },
            HostEntryKind::Pending { judging: true, .. } => "judging",
            HostEntryKind::Pending { judging: false, .. } => "pending",
        }
    }

    fn failure_reason(&self) -> Option<&'static str> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.failure_reason().map(FailureReason::as_str),
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn withdrawn_by(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(Judged {
                verdict: Verdict::Withdrawn { withdrawn_by, .. },
                ..
            }) => Some(*withdrawn_by),
            _ => None,
        }
    }

    fn replaced_by(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(Judged {
                verdict: Verdict::Retracted { replaced_by, .. },
                ..
            }) => *replaced_by,
            _ => None,
        }
    }

    fn score(&self) -> Option<&Score> {
        match &self.kind {
            HostEntryKind::Settled(judged) => match &judged.verdict {
                Verdict::Valid { score, .. } | Verdict::Withdrawn { score, .. } => Some(score),
                Verdict::Invalid { .. } | Verdict::Retracted { .. } => None,
            },
            HostEntryKind::Pending { .. } => None,
        }
    }

    fn notes(&self) -> &str {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.notes(),
            HostEntryKind::Pending { .. } => "",
        }
    }

    fn is_valid_settled(&self) -> bool {
        matches!(
            &self.kind,
            HostEntryKind::Settled(Judged {
                verdict: Verdict::Valid { .. },
                ..
            })
        )
    }

    fn is_invalid_settled(&self) -> bool {
        matches!(
            &self.kind,
            HostEntryKind::Settled(Judged {
                verdict: Verdict::Invalid { .. },
                ..
            })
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
        obj.insert("failure_reason".to_owned(), json!(self.failure_reason()));
        obj.insert("withdrawn_by".to_owned(), json!(self.withdrawn_by()));
        obj.insert("replaced_by".to_owned(), json!(self.replaced_by()));
        match self.score() {
            Some(Score::Measure { measure }) => {
                obj.insert("measure".to_owned(), json!(measure));
            }
            Some(Score::Metrics { metrics }) => {
                obj.insert("metrics".to_owned(), json!(metrics));
            }
            Some(Score::Finding { dedup_key, tags }) => {
                obj.insert("dedup_key".to_owned(), json!(dedup_key));
                obj.insert("tags".to_owned(), json!(tags));
            }
            None => {}
        }
        obj.insert("standing".to_owned(), json!(self.standing));
        obj.insert("spend_dollars".to_owned(), json!(self.spend_dollars));
        obj.insert("files".to_owned(), json!(self.files));
        obj.insert("notes".to_owned(), json!(self.notes()));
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

fn collapse_table_notes(notes: &str) -> String {
    let single = collapse_single_line(notes).replace('\t', " ");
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
    let (events, supervisor_alive, judged) = status::read_results_snapshot(&run)?;
    check_objective(&judged, &package.judge.objective)?;
    let is_live = matches!(part_last(&events), Some((_, None))) && supervisor_alive;
    let journal_path = run.join(JOURNAL_FILE_NAME);
    let (_, spend_by_id) = status::fold_judge_spend(&run, &events, &judged)?;
    let active_baton: HashSet<u64> = frontier(&judged, &package.judge.objective)
        .into_iter()
        .map(|result| result.number)
        .collect();
    let baton_label = match &package.judge.objective {
        Objective::SingleDirection { .. } => "record",
        Objective::ParetoFrontier { .. } => "frontier",
        Objective::Catalog => "catalog",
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
        let spend_dollars = spend_by_id.get(&id).copied();
        let standing = active_baton.contains(&id).then_some(baton_label);
        entries.push(HostEntry {
            id,
            kind: HostEntryKind::Settled(result),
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
        let judging = is_live
            && (judge_root.join(number.to_string()).exists()
                || judge_root.join(format!("preflight-{number}")).exists());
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

    match &package.judge.objective {
        Objective::SingleDirection { .. } => {
            println!("id\tauthor\tstatus\tmeasure\tstanding\tnotes");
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
                    collapse_table_notes(entry.notes()),
                );
            }
        }
        Objective::ParetoFrontier { .. } => {
            println!("id\tauthor\tstatus\tmetrics\tstanding\tnotes");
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
                    collapse_table_notes(entry.notes()),
                );
            }
        }
        Objective::Catalog => {
            println!("id\tauthor\tstatus\tdedup_key\ttags\tstanding\tnotes");
            for entry in filtered {
                let (dedup_key, tags) = match entry.score() {
                    Some(Score::Finding { dedup_key, tags }) => (
                        dedup_key.as_str(),
                        if tags.is_empty() {
                            "-".to_owned()
                        } else {
                            format_tags(tags)
                        },
                    ),
                    Some(_) => unreachable!("catalog entry has finding"),
                    None => ("-", "-".to_owned()),
                };
                println!(
                    "{}\t{}\t{}\t{dedup_key}\t{tags}\t{}\t{}",
                    entry.id,
                    entry.author(),
                    entry.status_label(),
                    entry.standing.unwrap_or("-"),
                    collapse_table_notes(entry.notes()),
                );
            }
        }
    }
    Ok(())
}

fn print_detail(entry: &HostEntry) {
    println!("id\t{}", entry.id);
    println!("author\t{}", entry.author());
    if let (Some(leg), Some(leg_number)) = (entry.leg(), entry.leg_number()) {
        println!("leg\t{leg} (submission {leg_number})");
    }
    println!("status\t{}", entry.status_label());
    println!("verdict\t{}", entry.verdict_label());
    if let Some(reason) = entry.failure_reason() {
        println!("failure_reason\t{reason}");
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
        Some(Score::Finding { dedup_key, tags }) => {
            println!("dedup_key\t{dedup_key}");
            if !tags.is_empty() {
                println!("tags\t{}", format_tags(tags));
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
    let notes = entry.notes();
    if notes.is_empty() {
        println!("notes\t-");
    } else {
        println!("notes:");
        println!("{notes}");
    }
}

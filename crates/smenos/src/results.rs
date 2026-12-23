use crate::config::{
    Config, Direction, JOURNAL_FILE_NAME, JUDGE_DIRECTORY_NAME, Objective, Package,
    RESULTS_DIRECTORY_NAME, file_read, file_write_atomic, resolve_cli_path,
};
use crate::status::{self, collapse_single_line, format_measure, format_sub_cent_dollars};
use crate::supervise::{EVENT_RESULT, EVENT_SUBMISSION};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

pub const PACKAGE_AUTHOR: &str = "package";
pub const DEFAULT_STATUS_FINDINGS: usize = 12;
const RESULT_EXTENSION: &str = "json";
const RESULTS_USAGE: &str = "smenos results <run> [--valid | --invalid | --id <n> | --json]";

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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureReason {
    #[default]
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
        #[serde(default)]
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

#[derive(Clone, Serialize, Deserialize)]
pub struct Judged {
    pub number: u64,
    pub agent: Option<u32>,
    pub leg: Option<u64>,
    pub leg_number: Option<u64>,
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

impl Judged {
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
        assert_eq!(
            self.agent.is_some(),
            self.leg.is_some(),
            "result {} agent and leg presence must match",
            self.number
        );
        assert_eq!(
            self.agent.is_some(),
            self.leg_number.is_some(),
            "result {} agent and leg_number presence must match",
            self.number
        );
        if self.agent.is_some() {
            assert!(
                self.leg.is_some_and(|leg| leg >= 1)
                    && self.leg_number.is_some_and(|leg_number| leg_number >= 1),
                "agent result {} must have positive leg and leg_number",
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
                    self.agent.is_some(),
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
        file_write_atomic(&path(run, self.agent, self.number), &bytes)
    }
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

pub fn record<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    direction: Direction,
    min_delta: Option<f64>,
) -> Option<&'a Judged> {
    let threshold = min_delta.unwrap_or(0.0);
    assert!(
        threshold.is_finite() && threshold >= 0.0,
        "validated min_delta is finite and non-negative"
    );
    let mut valid: Vec<(&'a Judged, f64)> = results
        .into_iter()
        .filter_map(|result| result.measure().map(|measure| (result, measure)))
        .collect();
    valid.sort_by_key(|(result, _)| result.number);
    let mut best: Option<(&'a Judged, f64)> = None;
    for (result, measure) in valid {
        assert!(
            measure.is_finite(),
            "valid measure on result {} must be finite",
            result.number
        );
        let better = match (best, direction) {
            (None, _) => true,
            (Some((_, held)), Direction::Higher) => measure > held + threshold,
            (Some((_, held)), Direction::Lower) => measure < held - threshold,
        };
        if better {
            best = Some((result, measure));
        }
    }
    best.map(|(result, _)| result)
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

fn epsilon_covers(
    a: &BTreeMap<String, f64>,
    a_number: u64,
    b: &BTreeMap<String, f64>,
    b_number: u64,
    spec: &BTreeMap<String, Direction>,
    epsilon: &BTreeMap<String, f64>,
) -> bool {
    assert!(
        a_number < b_number,
        "epsilon coverage only compares an earlier frontier entry against a later candidate"
    );
    for (name, direction) in spec {
        let Some(&a_value) = a.get(name) else {
            unreachable!("valid frontier result {a_number} has metric {name}");
        };
        let Some(&b_value) = b.get(name) else {
            unreachable!("valid frontier result {b_number} has metric {name}");
        };
        let eps = epsilon.get(name).copied().unwrap_or(0.0);
        assert!(
            eps.is_finite() && eps >= 0.0,
            "validated epsilon for metric {name} is finite and non-negative"
        );
        let covered = match direction {
            Direction::Higher => a_value + eps >= b_value,
            Direction::Lower => a_value - eps <= b_value,
        };
        if !covered {
            return false;
        }
    }
    true
}

fn strictly_dominates(
    a: &BTreeMap<String, f64>,
    a_number: u64,
    b: &BTreeMap<String, f64>,
    b_number: u64,
    spec: &BTreeMap<String, Direction>,
) -> bool {
    let mut strictly_better = false;
    for (name, direction) in spec {
        let Some(&a_value) = a.get(name) else {
            unreachable!("valid frontier result {a_number} has metric {name}");
        };
        let Some(&b_value) = b.get(name) else {
            unreachable!("valid frontier result {b_number} has metric {name}");
        };
        let (at_least_as_good, better) = match direction {
            Direction::Higher => (a_value >= b_value, a_value > b_value),
            Direction::Lower => (a_value <= b_value, a_value < b_value),
        };
        if !at_least_as_good {
            return false;
        }
        if better {
            strictly_better = true;
        }
    }
    strictly_better
}

fn crowding_distances(
    entries: &[(&Judged, &BTreeMap<String, f64>)],
    spec: &BTreeMap<String, Direction>,
) -> (Vec<f64>, Vec<bool>) {
    let len = entries.len();
    let mut distance = vec![0.0_f64; len];
    let mut protected = vec![false; len];
    if len == 0 {
        return (distance, protected);
    }
    let mut sorted: Vec<usize> = (0..len).collect();
    for (name, direction) in spec {
        let val = |idx: usize| -> f64 {
            let Some(&value) = entries[idx].1.get(name) else {
                unreachable!(
                    "valid frontier result {} has metric {name}",
                    entries[idx].0.number
                );
            };
            value
        };
        sorted.clear();
        sorted.extend(0..len);
        sorted.sort_by(|&a, &b| {
            let primary = match direction {
                Direction::Higher => val(b).total_cmp(&val(a)),
                Direction::Lower => val(a).total_cmp(&val(b)),
            };
            primary.then_with(|| entries[a].0.number.cmp(&entries[b].0.number))
        });
        protected[sorted[0]] = true;
        let first_val = val(sorted[0]);
        let last_val = val(sorted[len - 1]);
        let span = (first_val - last_val).abs();
        if span > 0.0 {
            distance[sorted[0]] = f64::INFINITY;
            distance[sorted[len - 1]] = f64::INFINITY;
            for k in 1..(len - 1) {
                let idx = sorted[k];
                if !distance[idx].is_infinite() {
                    let ratio = if span.is_finite() {
                        (val(sorted[k + 1]) - val(sorted[k - 1])).abs() / span
                    } else {
                        let half_span = (first_val * 0.5 - last_val * 0.5).abs();
                        (val(sorted[k + 1]) * 0.5 - val(sorted[k - 1]) * 0.5).abs() / half_span
                    };
                    assert!(
                        !ratio.is_nan(),
                        "normalized crowding ratio for metric {name} must not be NaN"
                    );
                    distance[idx] += ratio;
                }
            }
        }
    }
    (distance, protected)
}

fn thin_crowding(
    entries: &mut Vec<(&Judged, &BTreeMap<String, f64>)>,
    spec: &BTreeMap<String, Direction>,
    cap: usize,
) {
    assert!(cap >= 1, "validated max_entries is at least 1");
    while entries.len() > cap {
        let len = entries.len();
        let (distance, protected) = crowding_distances(entries, spec);
        let any_unprotected = protected.iter().any(|&is_protected| !is_protected);
        let Some(remove_idx) = (0..len)
            .filter(|&idx| !any_unprotected || !protected[idx])
            .min_by(|&a, &b| {
                distance[a]
                    .total_cmp(&distance[b])
                    .then_with(|| entries[b].0.number.cmp(&entries[a].0.number))
            })
        else {
            unreachable!("non-empty frontier has at least one removal candidate");
        };
        entries.remove(remove_idx);
    }
}

pub fn frontier_by_crowding<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    objective: &Objective,
) -> Vec<&'a Judged> {
    let active = frontier(results, objective);
    let Objective::ParetoFrontier { metrics: spec, .. } = objective else {
        return active;
    };
    if active.len() <= 1 {
        return active;
    }
    let with_metrics: Vec<(&'a Judged, &BTreeMap<String, f64>)> = active
        .iter()
        .map(|&entry| {
            let Some(metrics) = entry.metrics() else {
                unreachable!("valid frontier result {} has metrics", entry.number);
            };
            (entry, metrics)
        })
        .collect();
    let (distance, _) = crowding_distances(&with_metrics, spec);
    let mut indices: Vec<usize> = (0..active.len()).collect();
    indices.sort_by(|&a, &b| {
        distance[b]
            .total_cmp(&distance[a])
            .then_with(|| active[a].number.cmp(&active[b].number))
    });
    indices.into_iter().map(|idx| active[idx]).collect()
}

pub fn frontier<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    objective: &Objective,
) -> Vec<&'a Judged> {
    match objective {
        Objective::SingleDirection {
            direction,
            min_delta,
        } => record(results, *direction, *min_delta)
            .into_iter()
            .collect(),
        Objective::ParetoFrontier {
            metrics: spec,
            epsilon,
            max_entries,
        } => {
            let mut valid: Vec<(&'a Judged, &BTreeMap<String, f64>)> = results
                .into_iter()
                .filter_map(|result| result.metrics().map(|metrics| (result, metrics)))
                .collect();
            valid.sort_by_key(|(result, _)| result.number);
            for (result, metrics) in &valid {
                for name in spec.keys() {
                    let Some(&value) = metrics.get(name) else {
                        unreachable!("valid frontier result {} has metric {name}", result.number);
                    };
                    assert!(
                        value.is_finite(),
                        "valid frontier result {} has non-finite metric {name}",
                        result.number
                    );
                }
            }
            let mut active: Vec<(&'a Judged, &BTreeMap<String, f64>)> = Vec::new();
            for (candidate, candidate_metrics) in valid {
                if active.iter().any(|(existing, existing_metrics)| {
                    epsilon_covers(
                        existing_metrics,
                        existing.number,
                        candidate_metrics,
                        candidate.number,
                        spec,
                        epsilon,
                    )
                }) {
                    continue;
                }
                active.retain(|(existing, existing_metrics)| {
                    !strictly_dominates(
                        candidate_metrics,
                        candidate.number,
                        existing_metrics,
                        existing.number,
                        spec,
                    )
                });
                active.push((candidate, candidate_metrics));
            }
            if let Some(cap) = *max_entries {
                thin_crowding(&mut active, spec, cap);
            }
            let best: Vec<&'a Judged> = active.into_iter().map(|(result, _)| result).collect();
            assert!(
                best.is_sorted_by_key(|result| result.number),
                "pareto frontier entries remain sorted by ascending global number"
            );
            best
        }
        Objective::Catalog => {
            let mut valid: Vec<&'a Judged> = results
                .into_iter()
                .filter(|result| result.is_valid())
                .collect();
            valid.sort_by_key(|result| result.number);
            let mut seen = HashSet::new();
            valid.retain(|result| {
                let Some((dedup_key, _)) = result.finding() else {
                    unreachable!("valid catalog result {} has a finding", result.number);
                };
                seen.insert(dedup_key)
            });
            valid
        }
    }
}

pub fn read(directories: &[PathBuf]) -> Result<Vec<Judged>, String> {
    let mut results = Vec::new();
    for directory in directories {
        let unreadable = |error| format!("cannot read {}: {error}", directory.display());
        for entry in std::fs::read_dir(directory).map_err(unreadable)? {
            let path = entry.map_err(unreadable)?.path();
            if path
                .extension()
                .is_none_or(|extension| extension != RESULT_EXTENSION)
            {
                continue;
            }
            let raw: serde_json::Value = serde_json::from_slice(&file_read(&path)?)
                .map_err(|error| format!("{} is not a result: {error}", path.display()))?;
            let result: Judged = serde_json::from_value(raw.clone())
                .map_err(|error| format!("{} is not a result: {error}", path.display()))?;
            if result.agent.is_some() != result.leg.is_some()
                || result.agent.is_some() != result.leg_number.is_some()
            {
                return Err(format!(
                    "{} is not a result: agent, leg and leg_number must either all be set or all be null",
                    path.display()
                ));
            }
            if result.agent.is_some() && (result.leg == Some(0) || result.leg_number == Some(0)) {
                return Err(format!(
                    "{} is not a result: leg and leg_number start at 1",
                    path.display()
                ));
            }
            if !matches!(result.verdict, Verdict::Invalid { .. })
                && raw.get("failure_reason").is_some()
            {
                return Err(format!(
                    "{} is not a result: failure_reason is only allowed on invalid results",
                    path.display()
                ));
            }
            if let Verdict::Retracted { replaced_by, .. } = result.verdict {
                if result.agent.is_none() {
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
            results.push(result);
        }
    }
    results.sort_by_key(|result| result.number);
    Ok(results)
}

pub fn read_all(run: &Path) -> Result<Vec<Judged>, String> {
    let root = run.join(RESULTS_DIRECTORY_NAME);
    let unreadable = |error| format!("cannot read {}: {error}", root.display());
    let mut directories = Vec::new();
    for entry in std::fs::read_dir(&root).map_err(unreadable)? {
        directories.push(entry.map_err(unreadable)?.path());
    }
    read(&directories)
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
            HostEntryKind::Settled(judged) => author(judged.agent),
            HostEntryKind::Pending { agent, .. } => agent.to_string(),
        }
    }

    fn agent(&self) -> Option<u32> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.agent,
            HostEntryKind::Pending { agent, .. } => Some(*agent),
        }
    }

    fn leg(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.leg,
            HostEntryKind::Pending { leg, .. } => Some(*leg),
        }
    }

    fn leg_number(&self) -> Option<u64> {
        match &self.kind {
            HostEntryKind::Settled(judged) => judged.leg_number,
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
    let run = resolve_cli_path(run_raw, "run directory")?;
    let mut valid_flag = false;
    let mut invalid_flag = false;
    let mut id_flag: Option<u64> = None;
    let mut json_mode = false;
    let mut index = 0;
    while index < arguments.len() {
        let arg = arguments[index].as_str();
        if arg == "--valid" {
            if valid_flag {
                return Err("--valid was given more than once".to_owned());
            }
            valid_flag = true;
            index += 1;
        } else if arg == "--invalid" {
            if invalid_flag {
                return Err("--invalid was given more than once".to_owned());
            }
            invalid_flag = true;
            index += 1;
        } else if arg == "--json" {
            if json_mode {
                return Err("--json was given more than once".to_owned());
            }
            json_mode = true;
            index += 1;
        } else if arg == "--id" {
            if id_flag.is_some() {
                return Err("--id was given more than once".to_owned());
            }
            let Some(value) = arguments.get(index + 1) else {
                return Err(format!(
                    "--id requires a submission number; use `{RESULTS_USAGE}`"
                ));
            };
            id_flag = Some(parse_submission_id(value)?);
            index += 2;
        } else if let Some(value) = arg.strip_prefix("--id=") {
            if id_flag.is_some() {
                return Err("--id was given more than once".to_owned());
            }
            id_flag = Some(parse_submission_id(value)?);
            index += 1;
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
    let is_live = matches!(status::part_last(&events), Some((_, None))) && supervisor_alive;
    let journal_path = run.join(JOURNAL_FILE_NAME);
    let mut spend_by_id: BTreeMap<u64, f64> = BTreeMap::new();
    for event in &events {
        if event.event == EVENT_RESULT
            && let Some(dollars) = event.judge_spend_dollars
        {
            if !dollars.is_finite() || dollars < 0.0 {
                return Err(format!(
                    "{} has a result event with invalid judge_spend_dollars {dollars}",
                    journal_path.display()
                ));
            }
            if let Some(number) = event.number {
                spend_by_id.insert(number, dollars);
            }
        }
    }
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
        let dir = files_directory(&run, result.agent, id);
        let files = read_submission_files_list(&dir, &result.files);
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
    for event in &events {
        if event.event != EVENT_SUBMISSION {
            continue;
        }
        let (Some(number), Some(agent)) = (event.number, event.agent) else {
            return Err(format!(
                "{} has a submission event without a number or an agent",
                journal_path.display()
            ));
        };
        if number == 0 {
            return Err(format!(
                "{} has a submission event with number 0; submission numbers start at 1",
                journal_path.display()
            ));
        }
        if !seen_submissions.insert(number) {
            return Err(format!(
                "{} has duplicate submission event for number {number}; remove the duplicate event",
                journal_path.display()
            ));
        }
        let (Some(leg), Some(leg_number)) = (event.leg, event.leg_number) else {
            return Err(format!(
                "{} has a submission event for number {number} without leg or leg_number",
                journal_path.display()
            ));
        };
        if leg == 0 || leg_number == 0 {
            return Err(format!(
                "{} has a submission event for number {number} with zero leg or leg_number; leg and leg_number start at 1",
                journal_path.display()
            ));
        }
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
                at: event.at,
                judging,
            },
            files,
            spend_dollars: None,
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

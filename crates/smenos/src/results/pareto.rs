use super::{Judged, Score, Verdict};
use crate::config::{Direction, Objective};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub(super) fn canonical_zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

fn improves_beyond(candidate: f64, held: f64, direction: Direction, threshold: f64) -> bool {
    let candidate = canonical_zero(candidate);
    let held = canonical_zero(held);
    match direction {
        Direction::Higher => {
            if candidate <= held {
                return false;
            }
            let delta = candidate - held;
            !delta.is_finite() || delta > threshold
        }
        Direction::Lower => {
            if candidate >= held {
                return false;
            }
            let delta = held - candidate;
            !delta.is_finite() || delta > threshold
        }
    }
}

struct TimedMeasure<'a> {
    result: &'a Judged,
    measure: f64,
    withdrawn_by: Option<u64>,
}

fn select_best_measure<'a>(
    alive: &[&TimedMeasure<'a>],
    direction: Direction,
) -> Option<(&'a Judged, f64)> {
    let mut chosen: Option<(&'a Judged, f64)> = None;
    for entry in alive {
        let better = match (chosen, direction) {
            (None, _) => true,
            (Some((_, held)), Direction::Higher) => entry.measure > held,
            (Some((_, held)), Direction::Lower) => entry.measure < held,
        };
        if better {
            chosen = Some((entry.result, entry.measure));
        }
    }
    chosen
}

fn replay_record<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    direction: Direction,
    min_delta: Option<f64>,
) -> (Option<&'a Judged>, Vec<u64>) {
    let threshold = min_delta.unwrap_or(0.0);
    assert!(
        threshold.is_finite() && threshold >= 0.0,
        "validated min_delta is finite and non-negative"
    );
    let mut items: Vec<TimedMeasure<'a>> = results
        .into_iter()
        .filter_map(|result| match &result.verdict {
            Verdict::Valid {
                score: Score::Measure { measure },
                ..
            } => Some(TimedMeasure {
                result,
                measure: canonical_zero(*measure),
                withdrawn_by: None,
            }),
            Verdict::Withdrawn {
                score: Score::Measure { measure },
                withdrawn_by,
                ..
            } => Some(TimedMeasure {
                result,
                measure: canonical_zero(*measure),
                withdrawn_by: Some(*withdrawn_by),
            }),
            Verdict::Valid {
                score: Score::Metrics { .. } | Score::Finding { .. },
                ..
            }
            | Verdict::Withdrawn {
                score: Score::Metrics { .. } | Score::Finding { .. },
                ..
            }
            | Verdict::Invalid { .. }
            | Verdict::Retracted { .. } => None,
        })
        .collect();
    for item in &items {
        assert!(
            item.measure.is_finite(),
            "valid measure on result {} must be finite",
            item.result.number
        );
    }
    items.retain(|item| !item.withdrawn_by.is_some_and(|by| by <= item.result.number));
    items.sort_by_key(|item| item.result.number);
    let mut timestamps = BTreeSet::new();
    for item in &items {
        timestamps.insert(item.result.number);
        if let Some(by) = item.withdrawn_by {
            timestamps.insert(by);
        }
    }
    let mut item_idx = 0;
    let mut alive: Vec<&TimedMeasure<'a>> = Vec::new();
    let mut best: Option<(&'a Judged, f64)> = None;
    let mut milestones: Vec<u64> = Vec::new();
    for t in timestamps {
        let mut removed_any = false;
        let mut held_removed = false;
        let held_number = best.map(|(res, _)| res.number);
        alive.retain(|entry| {
            let keep = entry.withdrawn_by != Some(t);
            if !keep {
                removed_any = true;
                if held_number == Some(entry.result.number) {
                    held_removed = true;
                }
            }
            keep
        });
        if removed_any && held_removed {
            best = select_best_measure(&alive, direction);
        }
        while item_idx < items.len() && items[item_idx].result.number == t {
            let item = &items[item_idx];
            item_idx += 1;
            alive.push(item);
            let better = match best {
                None => true,
                Some((_, held)) => improves_beyond(item.measure, held, direction, threshold),
            };
            if better {
                best = Some((item.result, item.measure));
                milestones.push(item.result.number);
            }
        }
    }
    if let Some((winner, _)) = best {
        assert!(
            winner.is_valid(),
            "selected record {} must be currently valid",
            winner.number
        );
    }
    (best.map(|(result, _)| result), milestones)
}

pub fn record<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    direction: Direction,
    min_delta: Option<f64>,
) -> Option<&'a Judged> {
    replay_record(results, direction, min_delta).0
}

fn covers_within_epsilon(
    a: &BTreeMap<String, f64>,
    a_number: u64,
    b: &BTreeMap<String, f64>,
    b_number: u64,
    spec: &BTreeMap<String, Direction>,
    epsilon: &BTreeMap<String, f64>,
) -> bool {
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
        if improves_beyond(b_value, a_value, *direction, eps) {
            return false;
        }
    }
    true
}

fn metrics_equal(
    a: &BTreeMap<String, f64>,
    a_number: u64,
    b: &BTreeMap<String, f64>,
    b_number: u64,
    spec: &BTreeMap<String, Direction>,
) -> bool {
    for name in spec.keys() {
        let Some(&a_value) = a.get(name) else {
            unreachable!("valid frontier result {a_number} has metric {name}");
        };
        let Some(&b_value) = b.get(name) else {
            unreachable!("valid frontier result {b_number} has metric {name}");
        };
        if canonical_zero(a_value) != canonical_zero(b_value) {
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
    let mut vals: Vec<f64> = Vec::with_capacity(len);
    for (name, direction) in spec {
        vals.clear();
        for &(res, metrics) in entries {
            let Some(&value) = metrics.get(name) else {
                unreachable!("valid frontier result {} has metric {name}", res.number);
            };
            vals.push(canonical_zero(value));
        }
        sorted.clear();
        sorted.extend(0..len);
        sorted.sort_by(|&a, &b| {
            let primary = match direction {
                Direction::Higher => vals[b].total_cmp(&vals[a]),
                Direction::Lower => vals[a].total_cmp(&vals[b]),
            };
            primary.then_with(|| entries[a].0.number.cmp(&entries[b].0.number))
        });
        protected[sorted[0]] = true;
        let first_val = vals[sorted[0]];
        let last_val = vals[sorted[len - 1]];
        let span = (first_val - last_val).abs();
        if span > 0.0 {
            assert!(len >= 2, "positive span requires at least two entries");
            distance[sorted[0]] = f64::INFINITY;
            for k in 1..(len - 1) {
                let idx = sorted[k];
                if !distance[idx].is_infinite() {
                    let ratio = if span.is_finite() {
                        (vals[sorted[k + 1]] - vals[sorted[k - 1]]).abs() / span
                    } else {
                        let half_span = (first_val * 0.5 - last_val * 0.5).abs();
                        (vals[sorted[k + 1]] * 0.5 - vals[sorted[k - 1]] * 0.5).abs() / half_span
                    };
                    assert!(
                        !ratio.is_nan(),
                        "normalized crowding ratio for metric {name} must not be NaN"
                    );
                    distance[idx] += ratio;
                }
            }
            let last_idx = sorted[len - 1];
            if !distance[last_idx].is_infinite() {
                let prev_val = vals[sorted[len - 2]];
                let ratio = if span.is_finite() {
                    (last_val - prev_val).abs() / span
                } else {
                    let half_span = (first_val * 0.5 - last_val * 0.5).abs();
                    (last_val * 0.5 - prev_val * 0.5).abs() / half_span
                };
                assert!(
                    !ratio.is_nan(),
                    "normalized nadir crowding ratio for metric {name} must not be NaN"
                );
                distance[last_idx] += ratio;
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

struct TimedMetrics<'a> {
    result: &'a Judged,
    metrics: &'a BTreeMap<String, f64>,
    withdrawn_by: Option<u64>,
}

fn is_dominated_or_tied_later(
    candidate: &Judged,
    candidate_metrics: &BTreeMap<String, f64>,
    undominated: &[(&Judged, &BTreeMap<String, f64>)],
    spec: &BTreeMap<String, Direction>,
) -> bool {
    undominated.iter().any(|(u, u_metrics)| {
        u.number != candidate.number
            && (strictly_dominates(
                u_metrics,
                u.number,
                candidate_metrics,
                candidate.number,
                spec,
            ) || (u.number < candidate.number
                && metrics_equal(
                    u_metrics,
                    u.number,
                    candidate_metrics,
                    candidate.number,
                    spec,
                )))
    })
}

fn insert_into_undominated<'a>(
    undominated: &mut Vec<(&'a Judged, &'a BTreeMap<String, f64>)>,
    candidate: &'a Judged,
    candidate_metrics: &'a BTreeMap<String, f64>,
    spec: &BTreeMap<String, Direction>,
) -> bool {
    if is_dominated_or_tied_later(candidate, candidate_metrics, undominated, spec) {
        return false;
    }
    undominated.retain(|(u, u_metrics)| {
        u.number == candidate.number
            || (!strictly_dominates(
                candidate_metrics,
                candidate.number,
                u_metrics,
                u.number,
                spec,
            ) && !(candidate.number < u.number
                && metrics_equal(
                    candidate_metrics,
                    candidate.number,
                    u_metrics,
                    u.number,
                    spec,
                )))
    });
    if let Err(pos) = undominated.binary_search_by_key(&candidate.number, |(u, _)| u.number) {
        undominated.insert(pos, (candidate, candidate_metrics));
    }
    true
}

fn try_insert_active<'a>(
    active: &mut Vec<(&'a Judged, &'a BTreeMap<String, f64>)>,
    candidate: &'a Judged,
    candidate_metrics: &'a BTreeMap<String, f64>,
    spec: &BTreeMap<String, Direction>,
    epsilon: &BTreeMap<String, f64>,
    max_entries: Option<usize>,
) -> (bool, bool) {
    if active.iter().any(|(existing, existing_metrics)| {
        existing.number == candidate.number
            || covers_within_epsilon(
                existing_metrics,
                existing.number,
                candidate_metrics,
                candidate.number,
                spec,
                epsilon,
            )
    }) {
        return (false, false);
    }
    let before = active.len();
    active.retain(|(existing, existing_metrics)| {
        !strictly_dominates(
            candidate_metrics,
            candidate.number,
            existing_metrics,
            existing.number,
            spec,
        )
    });
    let evicted_any = active.len() < before;
    let pos = active.partition_point(|(existing, _)| existing.number < candidate.number);
    active.insert(pos, (candidate, candidate_metrics));
    if let Some(cap) = max_entries {
        thin_crowding(active, spec, cap);
    }
    let survived = active
        .binary_search_by_key(&candidate.number, |(existing, _)| existing.number)
        .is_ok();
    (survived, evicted_any)
}

fn refill_active_from_undominated<'a>(
    active: &mut Vec<(&'a Judged, &'a BTreeMap<String, f64>)>,
    undominated: &[(&'a Judged, &'a BTreeMap<String, f64>)],
    spec: &BTreeMap<String, Direction>,
    epsilon: &BTreeMap<String, f64>,
    max_entries: Option<usize>,
) {
    for &(cand, cand_metrics) in undominated {
        let _ = try_insert_active(active, cand, cand_metrics, spec, epsilon, max_entries);
    }
}

fn replay_pareto<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    spec: &BTreeMap<String, Direction>,
    epsilon: &BTreeMap<String, f64>,
    max_entries: Option<usize>,
) -> (Vec<&'a Judged>, Vec<u64>) {
    let mut items: Vec<TimedMetrics<'a>> = results
        .into_iter()
        .filter_map(|result| match &result.verdict {
            Verdict::Valid {
                score: Score::Metrics { metrics },
                ..
            } => Some(TimedMetrics {
                result,
                metrics,
                withdrawn_by: None,
            }),
            Verdict::Withdrawn {
                score: Score::Metrics { metrics },
                withdrawn_by,
                ..
            } => Some(TimedMetrics {
                result,
                metrics,
                withdrawn_by: Some(*withdrawn_by),
            }),
            Verdict::Valid {
                score: Score::Measure { .. } | Score::Finding { .. },
                ..
            }
            | Verdict::Withdrawn {
                score: Score::Measure { .. } | Score::Finding { .. },
                ..
            }
            | Verdict::Invalid { .. }
            | Verdict::Retracted { .. } => None,
        })
        .collect();
    for item in &items {
        for name in spec.keys() {
            let Some(&value) = item.metrics.get(name) else {
                unreachable!(
                    "valid frontier result {} has metric {name}",
                    item.result.number
                );
            };
            assert!(
                value.is_finite(),
                "valid frontier result {} has non-finite metric {name}",
                item.result.number
            );
        }
    }
    items.retain(|item| !item.withdrawn_by.is_some_and(|by| by <= item.result.number));
    items.sort_by_key(|item| item.result.number);
    let mut timestamps = BTreeSet::new();
    for item in &items {
        timestamps.insert(item.result.number);
        if let Some(by) = item.withdrawn_by {
            timestamps.insert(by);
        }
    }
    let mut item_idx = 0;
    let mut alive: Vec<&TimedMetrics<'a>> = Vec::new();
    let mut undominated: Vec<(&'a Judged, &'a BTreeMap<String, f64>)> = Vec::new();
    let mut active: Vec<(&'a Judged, &'a BTreeMap<String, f64>)> = Vec::new();
    let mut milestones: Vec<u64> = Vec::new();
    for t in timestamps {
        let mut withdrawn_now: Vec<u64> = Vec::new();
        alive.retain(|entry| {
            let keep = entry.withdrawn_by != Some(t);
            if !keep {
                withdrawn_now.push(entry.result.number);
            }
            keep
        });
        if !withdrawn_now.is_empty() {
            let mut removed_undom: Vec<(&'a Judged, &'a BTreeMap<String, f64>)> = Vec::new();
            undominated.retain(|&(u, u_metrics)| {
                let keep = !withdrawn_now.contains(&u.number);
                if !keep {
                    removed_undom.push((u, u_metrics));
                }
                keep
            });
            if !removed_undom.is_empty() {
                for entry in &alive {
                    if undominated
                        .binary_search_by_key(&entry.result.number, |(u, _)| u.number)
                        .is_ok()
                    {
                        continue;
                    }
                    let shaded = removed_undom.iter().any(|(w, w_metrics)| {
                        strictly_dominates(
                            w_metrics,
                            w.number,
                            entry.metrics,
                            entry.result.number,
                            spec,
                        ) || (w.number < entry.result.number
                            && metrics_equal(
                                w_metrics,
                                w.number,
                                entry.metrics,
                                entry.result.number,
                                spec,
                            ))
                    });
                    if shaded {
                        let _ = insert_into_undominated(
                            &mut undominated,
                            entry.result,
                            entry.metrics,
                            spec,
                        );
                    }
                }
            }
            let before_active = active.len();
            active.retain(|(existing, _)| !withdrawn_now.contains(&existing.number));
            if active.len() < before_active {
                refill_active_from_undominated(
                    &mut active,
                    &undominated,
                    spec,
                    epsilon,
                    max_entries,
                );
            }
        }
        while item_idx < items.len() && items[item_idx].result.number == t {
            let item = &items[item_idx];
            item_idx += 1;
            alive.push(item);
            if !insert_into_undominated(&mut undominated, item.result, item.metrics, spec) {
                continue;
            }
            let (entered_active, evicted_any) = try_insert_active(
                &mut active,
                item.result,
                item.metrics,
                spec,
                epsilon,
                max_entries,
            );
            if entered_active {
                milestones.push(item.result.number);
            }
            if evicted_any && max_entries.is_some_and(|cap| active.len() < cap) {
                refill_active_from_undominated(
                    &mut active,
                    &undominated,
                    spec,
                    epsilon,
                    max_entries,
                );
            }
        }
    }
    let best: Vec<&'a Judged> = active.into_iter().map(|(result, _)| result).collect();
    assert!(
        best.iter().all(|result| result.is_valid()),
        "pareto frontier entries must all be currently valid"
    );
    assert!(
        best.is_sorted_by_key(|result| result.number),
        "pareto frontier entries remain sorted by ascending global number"
    );
    (best, milestones)
}

struct TimedFinding<'a> {
    result: &'a Judged,
    dedup_key: &'a str,
    withdrawn_by: Option<u64>,
}

fn replay_catalog_milestones<'a>(results: impl IntoIterator<Item = &'a Judged>) -> Vec<u64> {
    let mut items: Vec<TimedFinding<'a>> = results
        .into_iter()
        .filter_map(|result| match &result.verdict {
            Verdict::Valid {
                score: Score::Finding { dedup_key, .. },
                ..
            } => Some(TimedFinding {
                result,
                dedup_key: dedup_key.as_str(),
                withdrawn_by: None,
            }),
            Verdict::Withdrawn {
                score: Score::Finding { dedup_key, .. },
                withdrawn_by,
                ..
            } => Some(TimedFinding {
                result,
                dedup_key: dedup_key.as_str(),
                withdrawn_by: Some(*withdrawn_by),
            }),
            Verdict::Valid {
                score: Score::Measure { .. } | Score::Metrics { .. },
                ..
            }
            | Verdict::Withdrawn {
                score: Score::Measure { .. } | Score::Metrics { .. },
                ..
            }
            | Verdict::Invalid { .. }
            | Verdict::Retracted { .. } => None,
        })
        .collect();
    items.retain(|item| !item.withdrawn_by.is_some_and(|by| by <= item.result.number));
    items.sort_by_key(|item| item.result.number);
    let mut timestamps = BTreeSet::new();
    for item in &items {
        timestamps.insert(item.result.number);
        if let Some(by) = item.withdrawn_by {
            timestamps.insert(by);
        }
    }
    let mut item_idx = 0;
    let mut active_keys: HashMap<&'a str, Option<u64>> = HashMap::new();
    let mut milestones: Vec<u64> = Vec::new();
    for t in timestamps {
        active_keys.retain(|_, &mut w_by| w_by != Some(t));
        while item_idx < items.len() && items[item_idx].result.number == t {
            let item = &items[item_idx];
            item_idx += 1;
            if let std::collections::hash_map::Entry::Vacant(slot) =
                active_keys.entry(item.dedup_key)
            {
                slot.insert(item.withdrawn_by);
                milestones.push(item.result.number);
            }
        }
    }
    milestones
}

pub fn historical_milestones<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    objective: &Objective,
) -> HashMap<u64, &'static str> {
    let (ids, label) = match objective {
        Objective::SingleDirection {
            direction,
            min_delta,
        } => (
            replay_record(results, *direction, *min_delta).1,
            "[NEW BEST]",
        ),
        Objective::ParetoFrontier {
            metrics: spec,
            epsilon,
            max_entries,
        } => (
            replay_pareto(results, spec, epsilon, *max_entries).1,
            "[NEW FRONTIER]",
        ),
        Objective::Catalog => (replay_catalog_milestones(results), "[NEW FINDING]"),
    };
    ids.into_iter().map(|id| (id, label)).collect()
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
        } => replay_pareto(results, spec, epsilon, *max_entries).0,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::SubmissionAuthor;

    fn mk_measure(number: u64, measure: f64, withdrawn_by: Option<u64>) -> Judged {
        let score = Score::Measure { measure };
        let verdict = match withdrawn_by {
            None => Verdict::Valid {
                score,
                notes: String::new(),
            },
            Some(by) => Verdict::Withdrawn {
                score,
                notes: String::new(),
                withdrawn_by: by,
            },
        };
        Judged {
            number,
            author: Some(SubmissionAuthor {
                agent: 1,
                leg: 1,
                leg_number: number,
            }),
            at: number,
            files: vec!["a".to_owned()],
            verdict,
        }
    }

    fn mk_metrics(number: u64, pairs: &[(&str, f64)], withdrawn_by: Option<u64>) -> Judged {
        let metrics: BTreeMap<String, f64> =
            pairs.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
        let score = Score::Metrics { metrics };
        let verdict = match withdrawn_by {
            None => Verdict::Valid {
                score,
                notes: String::new(),
            },
            Some(by) => Verdict::Withdrawn {
                score,
                notes: String::new(),
                withdrawn_by: by,
            },
        };
        Judged {
            number,
            author: Some(SubmissionAuthor {
                agent: 1,
                leg: 1,
                leg_number: number,
            }),
            at: number,
            files: vec!["a".to_owned()],
            verdict,
        }
    }

    #[test]
    fn crowding_3d_assigns_finite_distance_to_non_extreme_nadir_and_handles_extreme_spans() {
        let items = [
            mk_metrics(1, &[("m1", 100.0), ("m2", 50.0), ("m3", 50.0)], None),
            mk_metrics(2, &[("m1", 50.0), ("m2", 100.0), ("m3", 50.0)], None),
            mk_metrics(3, &[("m1", 60.0), ("m2", 60.0), ("m3", 100.0)], None),
            mk_metrics(4, &[("m1", -0.0), ("m2", 99.0), ("m3", 51.0)], None),
            mk_metrics(5, &[("m1", 75.0), ("m2", 75.0), ("m3", 75.0)], None),
        ];
        let spec = BTreeMap::from([
            ("m1".to_owned(), Direction::Higher),
            ("m2".to_owned(), Direction::Higher),
            ("m3".to_owned(), Direction::Higher),
        ]);
        let obj = Objective::ParetoFrontier {
            metrics: spec.clone(),
            epsilon: BTreeMap::new(),
            max_entries: None,
        };
        let ranked: Vec<u64> = frontier_by_crowding(&items, &obj)
            .into_iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(ranked, vec![1, 2, 3, 5, 4]);

        let huge = [
            mk_metrics(1, &[("m1", 1e308), ("m2", 0.0), ("m3", 0.0)], None),
            mk_metrics(2, &[("m1", 0.0), ("m2", 1e308), ("m3", 0.0)], None),
            mk_metrics(3, &[("m1", 0.0), ("m2", 0.0), ("m3", 1e308)], None),
            mk_metrics(4, &[("m1", -1e308), ("m2", 0.9e308), ("m3", 0.1e308)], None),
            mk_metrics(
                5,
                &[("m1", 0.5e308), ("m2", 0.5e308), ("m3", 0.5e308)],
                None,
            ),
        ];
        let huge_capped = Objective::ParetoFrontier {
            metrics: spec,
            epsilon: BTreeMap::new(),
            max_entries: Some(4),
        };
        let kept: Vec<u64> = frontier(&huge, &huge_capped)
            .into_iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(kept, vec![1, 2, 3, 5]);
    }

    #[test]
    fn high_seed_in_memory_property_suite_covers_partial_views_and_multi_wing_withdrawals() {
        let two_wing = [
            mk_metrics(1, &[("a", 10.0), ("b", 0.0)], Some(4)),
            mk_metrics(2, &[("a", 10.8), ("b", 0.0)], None),
            mk_metrics(3, &[("a", 11.5), ("b", 0.0)], None),
            mk_metrics(4, &[("a", 0.0), ("b", 10.0)], Some(7)),
            mk_metrics(5, &[("a", 0.0), ("b", 10.8)], None),
            mk_metrics(6, &[("a", 0.0), ("b", 10.9)], None),
            mk_metrics(7, &[("a", 0.0), ("b", 5.0)], None),
        ];
        let obj = Objective::ParetoFrontier {
            metrics: BTreeMap::from([
                ("a".to_owned(), Direction::Higher),
                ("b".to_owned(), Direction::Higher),
            ]),
            epsilon: BTreeMap::from([("a".to_owned(), 1.0), ("b".to_owned(), 1.0)]),
            max_entries: None,
        };
        let active_ids: Vec<u64> = frontier(&two_wing, &obj)
            .into_iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(active_ids, vec![3, 6]);

        let isolated_own = [mk_measure(1, 10.0, Some(99))];
        assert!(record(&isolated_own, Direction::Higher, Some(1.0)).is_none());

        let mut state = 0xCAFE_BABE_1234_5678_u64;
        let mut next_u64 = || -> u64 {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        for seed in 0..200_u64 {
            let dir = if seed.is_multiple_of(2) {
                Direction::Higher
            } else {
                Direction::Lower
            };
            let delta = ((next_u64() % 5) as f64) * 1.25;
            let count = 24;
            let mut vals = Vec::with_capacity(count);
            let mut w_by: Vec<Option<u64>> = vec![None; count];
            let mut alive_pool = Vec::new();
            for i in 0..count {
                let id = (i + 1) as u64;
                let v = ((next_u64() % 2000) as f64) * 0.01 - 5.0;
                vals.push(v);
                if !alive_pool.is_empty() && next_u64().is_multiple_of(3) {
                    let pick = (next_u64() as usize) % alive_pool.len();
                    let victim = alive_pool.swap_remove(pick);
                    w_by[victim] = Some(id);
                }
                alive_pool.push(i);
            }
            let single: Vec<Judged> = (0..count)
                .map(|i| mk_measure((i + 1) as u64, vals[i], w_by[i]))
                .collect();
            let pareto: Vec<Judged> = (0..count)
                .map(|i| mk_metrics((i + 1) as u64, &[("m", vals[i])], w_by[i]))
                .collect();
            let rec_id = record(&single, dir, Some(delta)).map(|r| r.number);
            let par_obj = Objective::ParetoFrontier {
                metrics: BTreeMap::from([("m".to_owned(), dir)]),
                epsilon: BTreeMap::from([("m".to_owned(), delta)]),
                max_entries: None,
            };
            let par_ids: Vec<u64> = frontier(&pareto, &par_obj)
                .into_iter()
                .map(|r| r.number)
                .collect();
            assert_eq!(rec_id.into_iter().collect::<Vec<_>>(), par_ids);
        }

        let six_pt = [
            mk_metrics(1, &[("a", 10.0), ("b", 0.0)], None),
            mk_metrics(2, &[("a", 0.0), ("b", 10.0)], None),
            mk_metrics(3, &[("a", 5.0), ("b", 5.0)], None),
            mk_metrics(4, &[("a", 4.0), ("b", 5.5)], None),
            mk_metrics(5, &[("a", 11.0), ("b", 5.2)], None),
            mk_metrics(6, &[("a", 3.0), ("b", 5.4)], None),
        ];
        let cap3_obj = Objective::ParetoFrontier {
            metrics: BTreeMap::from([
                ("a".to_owned(), Direction::Higher),
                ("b".to_owned(), Direction::Higher),
            ]),
            epsilon: BTreeMap::new(),
            max_entries: Some(3),
        };
        let cap3_ids: Vec<u64> = frontier(&six_pt, &cap3_obj)
            .into_iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(cap3_ids, vec![2, 4, 5]);

        let spec_3d = BTreeMap::from([
            ("m1".to_owned(), Direction::Higher),
            ("m2".to_owned(), Direction::Higher),
            ("m3".to_owned(), Direction::Higher),
        ]);
        let mut big_pool: Vec<Judged> = Vec::with_capacity(1000);
        let mut big_w: Vec<Option<u64>> = vec![None; 1000];
        let mut big_alive: Vec<usize> = Vec::new();
        let mut big_coords: Vec<[f64; 3]> = Vec::with_capacity(1000);
        for i in 0..1000_usize {
            let id = (i + 1) as u64;
            let c1 = ((next_u64() % 10_000) as f64) * 0.01;
            let c2 = ((next_u64() % 10_000) as f64) * 0.01;
            let c3 = 200.0 - c1 - c2 + ((next_u64() % 50) as f64) * 0.01;
            big_coords.push([c1, c2, c3]);
            if !big_alive.is_empty() && next_u64().is_multiple_of(4) {
                let pick = (next_u64() as usize) % big_alive.len();
                let victim = big_alive.swap_remove(pick);
                big_w[victim] = Some(id);
            }
            big_alive.push(i);
        }
        for i in 0..1000_usize {
            let c = big_coords[i];
            big_pool.push(mk_metrics(
                (i + 1) as u64,
                &[("m1", c[0]), ("m2", c[1]), ("m3", c[2])],
                big_w[i],
            ));
        }
        let big_obj = Objective::ParetoFrontier {
            metrics: spec_3d.clone(),
            epsilon: BTreeMap::new(),
            max_entries: Some(16),
        };
        let big_front = frontier(&big_pool, &big_obj);
        assert!(big_front.len() <= 16);
        for entry in &big_front {
            let Some(em) = entry.metrics() else {
                panic!("expected metrics on active frontier entry");
            };
            for cand in &big_pool {
                if let Some(cm) = cand.metrics()
                    && cand.number != entry.number
                {
                    assert!(
                        !strictly_dominates(cm, cand.number, em, entry.number, &spec_3d),
                        "alive result {} strictly dominates capped frontier entry {}",
                        cand.number,
                        entry.number
                    );
                }
            }
        }
    }
}

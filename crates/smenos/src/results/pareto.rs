use super::{Judged, RejectedEntry, Score, Verdict};
use crate::config::{BatonMode, Direction, MetricSpec, Objective};
use crate::events::{JournalRecord, RunEvent};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

pub fn hydrate_from_events(results: &mut [Judged], events: &[JournalRecord]) {
    let mut baton_by_num: HashMap<u64, BatonMode> = HashMap::new();
    let mut seq_by_num: HashMap<u64, u64> = HashMap::new();
    let mut spend_by_num: HashMap<u64, f64> = HashMap::new();
    let mut next_seq: u64 = 1;
    for rec in events {
        match &rec.event {
            RunEvent::Submission {
                number,
                baton: Some(b),
                ..
            } => {
                baton_by_num.insert(*number, *b);
            }
            RunEvent::Result {
                number,
                judge_spend_dollars,
                ..
            } => {
                let assigned = if *number == 0 {
                    0
                } else {
                    let s = next_seq;
                    next_seq += 1;
                    s
                };
                seq_by_num.entry(*number).or_insert(assigned);
                if let Some(d) = judge_spend_dollars
                    && d.is_finite()
                    && *d >= 0.0
                {
                    spend_by_num.insert(*number, *d);
                }
            }
            _ => {}
        }
    }
    for res in results.iter_mut() {
        if res.settled_seq.is_none() {
            if res.number == 0 {
                res.settled_seq = Some(0);
            } else if let Some(&s) = seq_by_num.get(&res.number) {
                res.settled_seq = Some(s);
            }
        }
        if res.baton.is_none()
            && let Some(&b) = baton_by_num.get(&res.number)
        {
            res.baton = Some(b);
        }
        if res.judge_spend_dollars.is_none()
            && let Some(&d) = spend_by_num.get(&res.number)
        {
            res.judge_spend_dollars = Some(d);
        }
    }
    let mut max_seq = results
        .iter()
        .filter_map(|r| r.settled_seq)
        .max()
        .unwrap_or(0);
    let mut unlogged: Vec<usize> = results
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.settled_seq.is_none().then_some(i))
        .collect();
    unlogged.sort_by_key(|&i| (results[i].at, results[i].number));
    for i in unlogged {
        max_seq += 1;
        results[i].settled_seq = Some(max_seq);
    }
}

const REJECTED_FEEDBACK_BYTES_MAX: usize = 2048;
const REJECTED_ENTRIES_MAX: usize = 128;

pub fn canonical_zero(value: f64) -> f64 {
    if value == 0.0 { 0.0 } else { value }
}

fn effective_order(result: &Judged) -> u64 {
    result.settled_seq.unwrap_or(result.number)
}

fn resolve_withdrawn_at(
    result: &Judged,
    raw_withdrawn_by: Option<u64>,
    order_by_number: &HashMap<u64, u64>,
) -> Option<u64> {
    let by = raw_withdrawn_by?;
    let item_order = effective_order(result);
    let by_order = order_by_number.get(&by).copied().unwrap_or(by);
    Some(by_order.max(item_order.saturating_add(1)))
}

fn truncate_rejected_feedback(feedback: &str) -> String {
    if feedback.len() <= REJECTED_FEEDBACK_BYTES_MAX {
        return feedback.to_owned();
    }
    let suffix = "...";
    let mut end = REJECTED_FEEDBACK_BYTES_MAX - suffix.len();
    while !feedback.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &feedback[..end])
}

pub fn rejected_entries<'a>(results: impl IntoIterator<Item = &'a Judged>) -> Vec<RejectedEntry> {
    let mut ordered: Vec<(u64, RejectedEntry)> = Vec::new();
    for result in results {
        if let Verdict::Invalid { code, feedback, .. } = &result.verdict {
            ordered.push((
                effective_order(result),
                RejectedEntry {
                    id: result.number,
                    code: code.clone(),
                    feedback: truncate_rejected_feedback(feedback),
                },
            ));
        }
    }
    ordered.sort_by_key(|(seq, entry)| (*seq, entry.id));
    if ordered.len() > REJECTED_ENTRIES_MAX {
        ordered.drain(..(ordered.len() - REJECTED_ENTRIES_MAX));
    }
    let mut entries: Vec<RejectedEntry> = ordered.into_iter().map(|(_, entry)| entry).collect();
    entries.sort_by_key(|entry| entry.id);
    entries
}

pub fn blind_visible_results(results: &[Judged], agent: u32) -> Vec<Judged> {
    let own_numbers: HashSet<u64> = results
        .iter()
        .filter(|result| result.agent() == Some(agent))
        .map(|result| result.number)
        .collect();
    results
        .iter()
        .filter(|result| result.agent() == Some(agent))
        .map(|result| {
            let mut copy = result.clone();
            if let Verdict::Valid {
                withdraws,
                withdrawn_by,
                ..
            } = &mut copy.verdict
            {
                withdraws.retain(|id| own_numbers.contains(id));
                if withdrawn_by.is_some_and(|by| !own_numbers.contains(&by)) {
                    *withdrawn_by = None;
                }
            }
            copy
        })
        .collect()
}

fn improves_beyond(candidate: f64, held: f64, direction: Direction, threshold: f64) -> bool {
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

struct TimedItem<'a, T> {
    result: &'a Judged,
    order: u64,
    value: T,
    withdrawn_at: Option<u64>,
}

fn build_timeline<'a, T, F>(
    results: impl IntoIterator<Item = &'a Judged>,
    mut extract: F,
) -> (Vec<TimedItem<'a, T>>, BTreeSet<u64>)
where
    F: FnMut(&'a Judged) -> Option<(T, Option<u64>)>,
{
    let all_results: Vec<&'a Judged> = results.into_iter().collect();
    let order_by_number: HashMap<u64, u64> = all_results
        .iter()
        .map(|result| (result.number, effective_order(result)))
        .collect();
    let mut items: Vec<TimedItem<'a, T>> = all_results
        .into_iter()
        .filter_map(|result| {
            let (value, withdrawn_by) = extract(result)?;
            if let Some(by) = withdrawn_by {
                assert!(
                    by > result.number,
                    "withdrawn_by {by} must exceed result {}",
                    result.number
                );
            }
            Some(TimedItem {
                result,
                order: effective_order(result),
                value,
                withdrawn_at: resolve_withdrawn_at(result, withdrawn_by, &order_by_number),
            })
        })
        .collect();
    items.sort_by_key(|item| (item.order, item.result.number));
    let mut timestamps = BTreeSet::new();
    for item in &items {
        timestamps.insert(item.order);
        if let Some(by_at) = item.withdrawn_at {
            timestamps.insert(by_at);
        }
    }
    (items, timestamps)
}

fn select_best_by_score<'a, T>(
    alive: &[&TimedItem<'a, T>],
    direction: Direction,
    score_of: impl Fn(&T) -> f64,
) -> Option<(&'a Judged, f64)> {
    let mut chosen: Option<(&'a Judged, f64)> = None;
    for entry in alive {
        let score = score_of(&entry.value);
        let better = match (chosen, direction) {
            (None, _) => true,
            (Some((held_res, held)), Direction::Higher) => {
                score > held || (score == held && entry.result.number < held_res.number)
            }
            (Some((held_res, held)), Direction::Lower) => {
                score < held || (score == held && entry.result.number < held_res.number)
            }
        };
        if better {
            chosen = Some((entry.result, score));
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
    let (items, timestamps) = build_timeline(results, |result| match &result.verdict {
        Verdict::Valid {
            score: Score::Measure { measure },
            withdrawn_by,
            ..
        } => {
            assert!(
                measure.is_finite(),
                "valid measure on result {} must be finite",
                result.number
            );
            Some((*measure, *withdrawn_by))
        }
        Verdict::Valid {
            score: Score::Metrics { .. } | Score::Finding { .. },
            ..
        }
        | Verdict::Invalid { .. }
        | Verdict::JudgeFault { .. }
        | Verdict::Retracted { .. } => None,
    });
    let mut item_idx = 0;
    let mut alive: Vec<&TimedItem<'a, f64>> = Vec::new();
    let mut best: Option<(&'a Judged, f64)> = None;
    let mut milestones: Vec<u64> = Vec::new();
    for t in timestamps {
        let mut held_removed = false;
        let held_number = best.map(|(res, _)| res.number);
        alive.retain(|entry| {
            let keep = entry.withdrawn_at != Some(t);
            if !keep && held_number == Some(entry.result.number) {
                held_removed = true;
            }
            keep
        });
        if held_removed {
            best = select_best_by_score(&alive, direction, |&m| m);
        }
        while item_idx < items.len() && items[item_idx].order == t {
            let item = &items[item_idx];
            item_idx += 1;
            alive.push(item);
            let better = match best {
                None => true,
                Some((held_res, held)) => {
                    improves_beyond(item.value, held, direction, threshold)
                        || (item.value == held && item.result.number < held_res.number)
                }
            };
            if better {
                best = Some((item.result, item.value));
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
    spec: &BTreeMap<String, MetricSpec>,
) -> bool {
    for (name, metric_spec) in spec {
        let Some(&a_value) = a.get(name) else {
            unreachable!("valid frontier result {a_number} has metric {name}");
        };
        let Some(&b_value) = b.get(name) else {
            unreachable!("valid frontier result {b_number} has metric {name}");
        };
        let eps = metric_spec.min_delta.unwrap_or(0.0);
        assert!(
            eps.is_finite() && eps >= 0.0,
            "validated min_delta for metric {name} is finite and non-negative"
        );
        if improves_beyond(b_value, a_value, metric_spec.direction, eps) {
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
    spec: &BTreeMap<String, MetricSpec>,
) -> bool {
    for name in spec.keys() {
        let Some(&a_value) = a.get(name) else {
            unreachable!("valid frontier result {a_number} has metric {name}");
        };
        let Some(&b_value) = b.get(name) else {
            unreachable!("valid frontier result {b_number} has metric {name}");
        };
        if a_value != b_value {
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
    spec: &BTreeMap<String, MetricSpec>,
) -> bool {
    let mut strictly_better = false;
    for (name, metric_spec) in spec {
        let Some(&a_value) = a.get(name) else {
            unreachable!("valid frontier result {a_number} has metric {name}");
        };
        let Some(&b_value) = b.get(name) else {
            unreachable!("valid frontier result {b_number} has metric {name}");
        };
        let (at_least_as_good, better) = match metric_spec.direction {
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
    spec: &BTreeMap<String, MetricSpec>,
) -> Vec<f64> {
    let len = entries.len();
    assert!(len >= 2, "crowding distance requires at least two entries");
    let mut distance = vec![0.0_f64; len];
    let mut sorted: Vec<usize> = Vec::with_capacity(len);
    let mut vals: Vec<f64> = Vec::with_capacity(len);
    for (name, metric_spec) in spec {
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
            let primary = match metric_spec.direction {
                Direction::Higher => vals[b].total_cmp(&vals[a]),
                Direction::Lower => vals[a].total_cmp(&vals[b]),
            };
            primary.then_with(|| entries[a].0.number.cmp(&entries[b].0.number))
        });
        let first_val = vals[sorted[0]];
        let last_val = vals[sorted[len - 1]];
        let span = (first_val - last_val).abs();
        if span > 0.0 {
            distance[sorted[0]] = f64::INFINITY;
            for k in 1..len {
                let idx = sorted[k];
                if !distance[idx].is_infinite() {
                    let next_val = vals[sorted[(k + 1).min(len - 1)]];
                    let prev_val = vals[sorted[k - 1]];
                    let ratio = if span.is_finite() {
                        (next_val - prev_val).abs() / span
                    } else {
                        let half_span = (first_val * 0.5 - last_val * 0.5).abs();
                        (next_val * 0.5 - prev_val * 0.5).abs() / half_span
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
    distance
}

fn thin_crowding(
    entries: &mut Vec<(&Judged, &BTreeMap<String, f64>)>,
    spec: &BTreeMap<String, MetricSpec>,
    cap: usize,
) {
    assert!(cap >= 1, "validated max_entries is at least 1");
    while entries.len() > cap {
        let len = entries.len();
        let distance = crowding_distances(entries, spec);
        let Some(remove_idx) = (0..len).min_by(|&a, &b| {
            distance[a]
                .total_cmp(&distance[b])
                .then_with(|| entries[b].0.number.cmp(&entries[a].0.number))
        }) else {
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
    let distance = crowding_distances(&with_metrics, spec);
    let mut indices: Vec<usize> = (0..active.len()).collect();
    indices.sort_by(|&a, &b| {
        distance[b]
            .total_cmp(&distance[a])
            .then_with(|| active[a].number.cmp(&active[b].number))
    });
    indices.into_iter().map(|idx| active[idx]).collect()
}

fn beats_pareto(
    a: &Judged,
    a_metrics: &BTreeMap<String, f64>,
    b: &Judged,
    b_metrics: &BTreeMap<String, f64>,
    spec: &BTreeMap<String, MetricSpec>,
) -> bool {
    strictly_dominates(a_metrics, a.number, b_metrics, b.number, spec)
        || (a.number < b.number && metrics_equal(a_metrics, a.number, b_metrics, b.number, spec))
}

fn is_dominated_or_tied_later(
    candidate: &Judged,
    candidate_metrics: &BTreeMap<String, f64>,
    undominated: &[(&Judged, &BTreeMap<String, f64>)],
    spec: &BTreeMap<String, MetricSpec>,
) -> bool {
    undominated.iter().any(|(u, u_metrics)| {
        u.number != candidate.number
            && beats_pareto(u, u_metrics, candidate, candidate_metrics, spec)
    })
}

fn insert_into_undominated<'a>(
    undominated: &mut Vec<(&'a Judged, &'a BTreeMap<String, f64>)>,
    candidate: &'a Judged,
    candidate_metrics: &'a BTreeMap<String, f64>,
    spec: &BTreeMap<String, MetricSpec>,
) -> bool {
    if is_dominated_or_tied_later(candidate, candidate_metrics, undominated, spec) {
        return false;
    }
    undominated.retain(|(u, u_metrics)| {
        u.number == candidate.number
            || !beats_pareto(candidate, candidate_metrics, u, u_metrics, spec)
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
    spec: &BTreeMap<String, MetricSpec>,
    max_entries: Option<usize>,
) -> (bool, bool) {
    if active.iter().any(|(existing, existing_metrics)| {
        existing.number == candidate.number
            || (covers_within_epsilon(
                existing_metrics,
                existing.number,
                candidate_metrics,
                candidate.number,
                spec,
            ) && !(candidate.number < existing.number
                && metrics_equal(
                    existing_metrics,
                    existing.number,
                    candidate_metrics,
                    candidate.number,
                    spec,
                )))
    }) {
        return (false, false);
    }
    let before = active.len();
    active.retain(|(existing, existing_metrics)| {
        !beats_pareto(
            candidate,
            candidate_metrics,
            existing,
            existing_metrics,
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
    spec: &BTreeMap<String, MetricSpec>,
    max_entries: Option<usize>,
) {
    let mut ordered: Vec<(&'a Judged, &'a BTreeMap<String, f64>)> = undominated.to_vec();
    ordered.sort_by_key(|(cand, _)| (effective_order(cand), cand.number));
    for (cand, cand_metrics) in ordered {
        let _ = try_insert_active(active, cand, cand_metrics, spec, max_entries);
    }
}

fn replay_pareto<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    spec: &BTreeMap<String, MetricSpec>,
    max_entries: Option<usize>,
) -> (Vec<&'a Judged>, Vec<u64>) {
    let (items, timestamps) = build_timeline(results, |result| match &result.verdict {
        Verdict::Valid {
            score: Score::Metrics { metrics },
            withdrawn_by,
            ..
        } => {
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
            Some((metrics, *withdrawn_by))
        }
        Verdict::Valid {
            score: Score::Measure { .. } | Score::Finding { .. },
            ..
        }
        | Verdict::Invalid { .. }
        | Verdict::JudgeFault { .. }
        | Verdict::Retracted { .. } => None,
    });
    let mut item_idx = 0;
    let mut alive: Vec<&TimedItem<'a, &'a BTreeMap<String, f64>>> = Vec::new();
    let mut undominated: Vec<(&'a Judged, &'a BTreeMap<String, f64>)> = Vec::new();
    let mut active: Vec<(&'a Judged, &'a BTreeMap<String, f64>)> = Vec::new();
    let mut milestones: Vec<u64> = Vec::new();
    for t in timestamps {
        let mut withdrawn_now: Vec<u64> = Vec::new();
        alive.retain(|entry| {
            let keep = entry.withdrawn_at != Some(t);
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
                        beats_pareto(w, w_metrics, entry.result, entry.value, spec)
                    });
                    if shaded {
                        let _ = insert_into_undominated(
                            &mut undominated,
                            entry.result,
                            entry.value,
                            spec,
                        );
                    }
                }
            }
            let before_active = active.len();
            active.retain(|(existing, _)| !withdrawn_now.contains(&existing.number));
            if active.len() < before_active {
                refill_active_from_undominated(&mut active, &undominated, spec, max_entries);
            }
        }
        while item_idx < items.len() && items[item_idx].order == t {
            let item = &items[item_idx];
            item_idx += 1;
            alive.push(item);
            if !insert_into_undominated(&mut undominated, item.result, item.value, spec) {
                continue;
            }
            let (entered_active, evicted_any) =
                try_insert_active(&mut active, item.result, item.value, spec, max_entries);
            if entered_active {
                milestones.push(item.result.number);
            }
            if evicted_any && max_entries.is_some_and(|cap| active.len() < cap) {
                refill_active_from_undominated(&mut active, &undominated, spec, max_entries);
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

fn replay_catalog_iter<'a>(
    results: impl IntoIterator<Item = &'a Judged>,
    rank: Option<MetricSpec>,
) -> (Vec<&'a Judged>, HashSet<u64>) {
    let threshold = rank.and_then(|spec| spec.min_delta).unwrap_or(0.0);
    assert!(
        threshold.is_finite() && threshold >= 0.0,
        "validated catalog rank min_delta is finite and non-negative"
    );
    let (items, timestamps) = build_timeline(results, |result| match &result.verdict {
        Verdict::Valid {
            score: Score::Finding { key, score },
            withdrawn_by,
            ..
        } => {
            let numeric = match rank {
                Some(_) => {
                    let Some(value) = *score else {
                        unreachable!("ranked catalog finding {} has a score", result.number);
                    };
                    assert!(
                        value.is_finite(),
                        "valid ranked catalog score on result {} must be finite",
                        result.number
                    );
                    value
                }
                None => 0.0,
            };
            Some(((key.as_str(), numeric), *withdrawn_by))
        }
        Verdict::Valid {
            score: Score::Measure { .. } | Score::Metrics { .. },
            ..
        }
        | Verdict::Invalid { .. }
        | Verdict::JudgeFault { .. }
        | Verdict::Retracted { .. } => None,
    });
    let mut item_idx = 0;
    let mut alive_by_key: HashMap<&'a str, Vec<&TimedItem<'a, (&'a str, f64)>>> = HashMap::new();
    let mut incumbent_by_key: HashMap<&'a str, (&'a Judged, f64)> = HashMap::new();
    let mut milestones: HashSet<u64> = HashSet::new();
    for t in timestamps {
        let mut touched_keys: Vec<&'a str> = Vec::new();
        for (&key, alive) in &mut alive_by_key {
            let before = alive.len();
            alive.retain(|entry| entry.withdrawn_at != Some(t));
            if alive.len() < before {
                touched_keys.push(key);
            }
        }
        for key in touched_keys {
            let held_number = incumbent_by_key.get(key).map(|(res, _)| res.number);
            let Some(alive) = alive_by_key.get(key) else {
                unreachable!("touched key {key:?} exists in alive_by_key");
            };
            let held_still_alive =
                held_number.is_some_and(|num| alive.iter().any(|entry| entry.result.number == num));
            if !held_still_alive {
                let replacement = match rank {
                    None => alive.first().map(|entry| (entry.result, 0.0)),
                    Some(spec) => select_best_by_score(alive, spec.direction, |&(_, s)| s),
                };
                match replacement {
                    Some(next) => {
                        incumbent_by_key.insert(key, next);
                    }
                    None => {
                        incumbent_by_key.remove(key);
                        alive_by_key.remove(key);
                    }
                }
            }
        }
        while item_idx < items.len() && items[item_idx].order == t {
            let item = &items[item_idx];
            item_idx += 1;
            let (key, score) = item.value;
            alive_by_key.entry(key).or_default().push(item);
            let enters = match (incumbent_by_key.get(key), rank) {
                (None, _) => true,
                (Some(_), None) => false,
                (Some(&(held_res, held_score)), Some(spec)) => {
                    improves_beyond(score, held_score, spec.direction, threshold)
                        || (score == held_score && item.result.number < held_res.number)
                }
            };
            if enters {
                incumbent_by_key.insert(key, (item.result, score));
                milestones.insert(item.result.number);
            }
        }
    }
    let mut active: Vec<&'a Judged> = incumbent_by_key
        .into_values()
        .map(|(result, _)| result)
        .collect();
    active.sort_by_key(|result| result.number);
    assert!(
        active.iter().all(|result| result.is_valid()),
        "catalog entries must all be currently valid"
    );
    (active, milestones)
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
            max_entries,
        } => replay_pareto(results, spec, *max_entries).0,
        Objective::Catalog { rank } => replay_catalog_iter(results, *rank).0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::results::SubmissionAuthor;

    fn mk_spec(direction: Direction, min_delta: Option<f64>) -> MetricSpec {
        MetricSpec {
            direction,
            min_delta,
        }
    }

    fn mk_valid(number: u64, score: Score, withdrawn_by: Option<u64>) -> Judged {
        Judged {
            number,
            author: Some(SubmissionAuthor {
                agent: 1,
                leg: 1,
                leg_number: number,
            }),
            at: number,
            files: vec!["a".to_owned()],
            settled_seq: None,
            judge_spend_dollars: None,
            baton: None,
            verdict: Verdict::Valid {
                score,
                withdraws: Vec::new(),
                withdrawn_by,
                feedback: String::new(),
                summary: None,
            },
        }
    }

    fn mk_measure(number: u64, measure: f64, withdrawn_by: Option<u64>) -> Judged {
        mk_valid(number, Score::Measure { measure }, withdrawn_by)
    }

    fn mk_metrics(number: u64, pairs: &[(&str, f64)], withdrawn_by: Option<u64>) -> Judged {
        let metrics: BTreeMap<String, f64> =
            pairs.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect();
        mk_valid(number, Score::Metrics { metrics }, withdrawn_by)
    }

    fn mk_finding(number: u64, key: &str, score: Option<f64>, withdrawn_by: Option<u64>) -> Judged {
        mk_valid(
            number,
            Score::Finding {
                key: key.to_owned(),
                score,
            },
            withdrawn_by,
        )
    }

    #[test]
    fn crowding_3d_assigns_finite_distance_to_non_extreme_nadir_and_handles_extreme_spans() {
        let spec = BTreeMap::from([
            ("m1".to_owned(), mk_spec(Direction::Higher, None)),
            ("m2".to_owned(), mk_spec(Direction::Higher, None)),
            ("m3".to_owned(), mk_spec(Direction::Higher, None)),
        ]);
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
                ("a".to_owned(), mk_spec(Direction::Higher, Some(1.0))),
                ("b".to_owned(), mk_spec(Direction::Higher, Some(1.0))),
            ]),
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
            let ranked_cat: Vec<Judged> = (0..count)
                .map(|i| mk_finding((i + 1) as u64, "k", Some(vals[i]), w_by[i]))
                .collect();
            let rec_id = record(&single, dir, Some(delta)).map(|r| r.number);
            let par_obj = Objective::ParetoFrontier {
                metrics: BTreeMap::from([("m".to_owned(), mk_spec(dir, Some(delta)))]),
                max_entries: None,
            };
            let par_ids: Vec<u64> = frontier(&pareto, &par_obj)
                .into_iter()
                .map(|r| r.number)
                .collect();
            let cat_ids: Vec<u64> =
                replay_catalog_iter(&ranked_cat, Some(mk_spec(dir, Some(delta))))
                    .0
                    .into_iter()
                    .map(|r| r.number)
                    .collect();
            let expected_ids: Vec<u64> = rec_id.into_iter().collect();
            assert_eq!(expected_ids, par_ids);
            assert_eq!(expected_ids, cat_ids);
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
                ("a".to_owned(), mk_spec(Direction::Higher, None)),
                ("b".to_owned(), mk_spec(Direction::Higher, None)),
            ]),
            max_entries: Some(3),
        };
        let cap3_ids: Vec<u64> = frontier(&six_pt, &cap3_obj)
            .into_iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(cap3_ids, vec![2, 4, 5]);
    }

    #[test]
    fn blind_visible_results_scrubs_peer_withdraws_and_withdrawn_by() {
        let mut own = mk_measure(2, 12.0, Some(3));
        own.verdict = Verdict::Valid {
            score: Score::Measure { measure: 12.0 },
            withdraws: vec![1, 99],
            withdrawn_by: Some(3),
            feedback: String::new(),
            summary: None,
        };
        let own_old = mk_measure(1, 10.0, Some(2));
        let mut peer = mk_measure(3, 15.0, None);
        peer.author = Some(SubmissionAuthor {
            agent: 2,
            leg: 1,
            leg_number: 1,
        });
        let visible = blind_visible_results(&[own_old, own, peer], 1);
        assert_eq!(visible.len(), 2);
        match &visible[1].verdict {
            Verdict::Valid {
                withdraws,
                withdrawn_by,
                ..
            } => {
                assert_eq!(withdraws, &vec![1]);
                assert_eq!(*withdrawn_by, None);
            }
            other => panic!("expected valid verdict, got {other:?}"),
        }
    }

    #[test]
    fn build_rejected_entries_bounds_count_and_truncates_utf8_feedback() {
        let long_utf8 = format!("{}é{}", "x".repeat(2044), "y".repeat(40));
        let mut invalids = Vec::new();
        for id in 1..=140_u64 {
            invalids.push(Judged {
                number: id,
                author: Some(SubmissionAuthor {
                    agent: 1,
                    leg: 1,
                    leg_number: id,
                }),
                at: id,
                files: vec!["a".to_owned()],
                settled_seq: Some(id),
                judge_spend_dollars: None,
                baton: None,
                verdict: Verdict::Invalid {
                    code: Some("bad".to_owned()),
                    feedback: long_utf8.clone(),
                    summary: None,
                },
            });
        }
        let entries = rejected_entries(&invalids);
        assert_eq!(entries.len(), REJECTED_ENTRIES_MAX);
        assert_eq!(entries[0].id, 13);
        assert_eq!(entries[127].id, 140);
        assert!(entries[0].feedback.len() <= REJECTED_FEEDBACK_BYTES_MAX);
        assert!(entries[0].feedback.ends_with("..."));
    }

    #[test]
    fn thin_crowding_ignores_flat_axis_and_evicts_crowded_near_duplicate() {
        let spec = BTreeMap::from([
            ("m1".to_owned(), mk_spec(Direction::Higher, None)),
            ("m2".to_owned(), mk_spec(Direction::Higher, None)),
            ("m3".to_owned(), mk_spec(Direction::Higher, None)),
        ]);
        let entries = [
            mk_metrics(1, &[("m1", 0.0), ("m2", 99.0), ("m3", 1.0)], None),
            mk_metrics(2, &[("m1", 0.0), ("m2", 100.0), ("m3", 0.0)], None),
            mk_metrics(3, &[("m1", 0.0), ("m2", 0.0), ("m3", 100.0)], None),
            mk_metrics(4, &[("m1", 0.0), ("m2", 50.0), ("m3", 50.0)], None),
        ];
        let uncapped = Objective::ParetoFrontier {
            metrics: spec.clone(),
            max_entries: None,
        };
        let ranked: Vec<u64> = frontier_by_crowding(&entries, &uncapped)
            .into_iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(ranked, vec![2, 3, 4, 1]);

        let capped = Objective::ParetoFrontier {
            metrics: spec,
            max_entries: Some(3),
        };
        let kept: Vec<u64> = frontier(&entries, &capped)
            .into_iter()
            .map(|r| r.number)
            .collect();
        assert_eq!(kept, vec![2, 3, 4]);
    }

    #[test]
    fn ranked_catalog_breaks_score_ties_by_lower_number_under_out_of_order_settlement() {
        let with_seq = |mut j: Judged, seq: u64| -> Judged {
            j.settled_seq = Some(seq);
            j
        };
        for dir in [Direction::Higher, Direction::Lower] {
            for min_delta in [None, Some(1.0)] {
                let arrival = [
                    with_seq(mk_finding(2, "k", Some(10.0), None), 1),
                    with_seq(mk_finding(1, "k", Some(10.0), None), 2),
                ];
                let winners: Vec<u64> =
                    replay_catalog_iter(&arrival, Some(mk_spec(dir, min_delta)))
                        .0
                        .into_iter()
                        .map(|r| r.number)
                        .collect();
                assert_eq!(
                    winners,
                    vec![1],
                    "arrival tie failed for dir={dir:?} min_delta={min_delta:?}"
                );

                let better_score = match dir {
                    Direction::Higher => 20.0,
                    Direction::Lower => 2.0,
                };
                let worse_score = match dir {
                    Direction::Higher => 5.0,
                    Direction::Lower => 30.0,
                };
                let fallback = [
                    with_seq(mk_finding(2, "k", Some(10.0), None), 1),
                    with_seq(mk_finding(1, "k", Some(10.0), None), 2),
                    with_seq(mk_finding(3, "k", Some(better_score), Some(4)), 3),
                    with_seq(mk_finding(4, "k", Some(worse_score), None), 4),
                ];
                let fb_winners: Vec<u64> =
                    replay_catalog_iter(&fallback, Some(mk_spec(dir, min_delta)))
                        .0
                        .into_iter()
                        .map(|r| r.number)
                        .collect();
                assert_eq!(
                    fb_winners,
                    vec![1],
                    "fallback tie failed for dir={dir:?} min_delta={min_delta:?}"
                );
            }
        }
    }
}

use super::{JUDGE_BATON_DIRECTORY_NAME, Reason, Standing, Supervisor};
use crate::config::{BatonMode, Objective, SandboxMode, directory_create};
use crate::events::{RunEvent, since_epoch};
use crate::fs_safe::{copy_workspace_tree_nofollow, remove_dir_all_safe};
use crate::judge::{
    JudgeInput, Judging, Judgment, Outcome, duplicate_finding_for_mode, withdraws_wrong,
};
use crate::results::{self, FaultKind, Judged, Score, SubmissionAuthor, Verdict, files_directory};
use crate::spend::add_finite_dollars;
use crate::spool::{self, Accepted, SpoolReply, SpooledKind, StageError};
use std::path::PathBuf;

const MAX_PENDING_PER_AGENT: usize = 1;
pub(super) const MAX_JUDGE_ATTEMPTS: u8 = 3;

pub(super) enum DispatchBudget<'a> {
    Unlimited,
    Capped(&'a mut usize),
    Paused,
}

pub(super) struct QueuedSubmission {
    pub(super) accepted: Accepted,
    pub(super) attempts: u8,
    pub(super) started_judging: bool,
    pub(super) accumulated_spend: Option<f64>,
}

impl QueuedSubmission {
    fn is_retractable_unstarted(&self, agent: u32, leg: u64) -> bool {
        !self.started_judging
            && self.attempts == 0
            && self.accepted.agent == agent
            && self.accepted.leg == leg
    }
}

pub(super) struct InFlightJudging {
    pub(super) queued: QueuedSubmission,
    pub(super) judging: Judging,
    pub(super) snapshot_baton: PathBuf,
    pub(super) settled_watermark: usize,
}

struct FinishedJudge {
    queued: QueuedSubmission,
    settled_watermark: usize,
    judgment: Judgment,
}

fn merge_optional_spend(left: Option<f64>, right: Option<f64>) -> Result<Option<f64>, String> {
    match (left, right) {
        (Some(a), Some(b)) => add_finite_dollars(a, b, "judge spend").map(Some),
        (Some(a), None) => Ok(Some(a)),
        (None, Some(b)) => Ok(Some(b)),
        (None, None) => Ok(None),
    }
}

pub(super) fn select_usage_limit(
    current: &mut Option<(u64, Option<String>)>,
    number: u64,
    output_last_line: Option<String>,
) {
    if current.as_ref().is_none_or(|(held, _)| number < *held) {
        *current = Some((number, output_last_line));
    }
}

pub(super) fn settled(
    results: &[Judged],
    number: u64,
    author: Option<SubmissionAuthor>,
    baton_mode: BatonMode,
    objective: &Objective,
    judgment: Judgment,
) -> Judgment {
    let spend_dollars = judgment.spend_dollars();
    if let Judgment::Valid {
        score, withdraws, ..
    } = &judgment
    {
        if let Err(why) = results::withdrawable(results, number, withdraws) {
            return withdraws_wrong(&why, spend_dollars);
        }
        if matches!(objective, Objective::Catalog { rank: None })
            && let Score::Finding { key, .. } = score
        {
            let existing = if baton_mode == BatonMode::Blind {
                author.and_then(|own| {
                    let visible = results::blind_visible_results(results, own.agent);
                    results::duplicate_key(visible.iter(), key, withdraws)
                })
            } else {
                results::duplicate_key(results.iter(), key, withdraws)
            };
            if let Some(existing) = existing {
                return duplicate_finding_for_mode(key, existing, baton_mode, spend_dollars);
            }
        }
    }
    judgment
}

impl Supervisor {
    pub(super) fn enqueue_accepted(&mut self, accepted: Accepted) {
        let number = accepted.number;
        let replaced = self.pending.insert(
            number,
            QueuedSubmission {
                accepted,
                attempts: 0,
                started_judging: false,
                accumulated_spend: None,
            },
        );
        assert!(
            replaced.is_none(),
            "submission {number} queued more than once"
        );
    }

    pub(super) fn has_unsettled_submission(&self, agent: u32, leg: u64) -> bool {
        self.pending
            .values()
            .any(|item| item.accepted.agent == agent && item.accepted.leg == leg)
            || self
                .judging
                .iter()
                .any(|item| item.queued.accepted.agent == agent && item.queued.accepted.leg == leg)
            || self
                .usage_limited
                .iter()
                .any(|&(_, owner, sub_leg, _)| owner == agent && sub_leg == leg)
    }

    fn unstarted_queued_count(&self, agent: u32, leg: u64) -> usize {
        self.pending
            .values()
            .filter(|item| item.is_retractable_unstarted(agent, leg))
            .count()
    }

    fn oldest_unstarted_queued_leg_number(&self, agent: u32, leg: u64) -> Option<u64> {
        self.pending
            .values()
            .find(|item| item.is_retractable_unstarted(agent, leg))
            .map(|item| item.accepted.leg_number)
    }

    fn retract_unstarted_queued(
        &mut self,
        agent: u32,
        current_leg: u64,
        target_leg_number: u64,
        replacement_global: u64,
        replacement_leg: u64,
    ) -> Result<(), String> {
        assert!(target_leg_number >= 1, "leg submission numbers start at 1");
        assert_ne!(
            replacement_leg, target_leg_number,
            "a submission cannot replace itself"
        );
        let Some(&target_global) = self.pending.iter().find_map(|(key, item)| {
            (item.is_retractable_unstarted(agent, current_leg)
                && item.accepted.leg_number == target_leg_number)
                .then_some(key)
        }) else {
            unreachable!("oldest unstarted queued submission is retractable");
        };
        let Some(queued) = self.pending.remove(&target_global) else {
            unreachable!("queued submission exists at found key");
        };
        assert!(
            !queued.started_judging,
            "cannot retract submission that already started judging"
        );
        let accepted = queued.accepted;
        assert_eq!(accepted.number, target_global);
        assert_eq!(accepted.agent, agent);
        assert_eq!(accepted.leg, current_leg);
        assert_eq!(accepted.leg_number, target_leg_number);
        assert!(
            !results::path(&self.setup.run, Some(agent), target_global).exists(),
            "retracted submission {target_global} has no prior result file"
        );
        assert!(
            self.results
                .iter()
                .all(|result| result.number != target_global),
            "retracted submission {target_global} is not already in results"
        );
        assert!(
            !self.pending.contains_key(&target_global),
            "retracted submission {target_global} is not in pending"
        );
        assert!(
            self.judging
                .iter()
                .all(|item| item.queued.accepted.number != target_global),
            "retracted submission {target_global} is not in judging"
        );
        let feedback =
            format!("retracted by author before judging; replaced by submission {replacement_leg}");
        let at = since_epoch().as_secs();
        let author = SubmissionAuthor {
            agent,
            leg: current_leg,
            leg_number: target_leg_number,
        };
        let settled_seq = self.take_settled_seq(target_global)?;
        let judged = Judged {
            number: target_global,
            author: Some(author),
            at,
            files: accepted.files,
            settled_seq: Some(settled_seq),
            judge_spend_dollars: None,
            baton: Some(accepted.baton),
            verdict: Verdict::Retracted {
                replaced_by: Some(replacement_global),
                feedback,
            },
        };
        judged.write(&self.setup.run)?;
        self.journal.event_at(
            &RunEvent::Retracted {
                number: target_global,
                agent,
                leg: current_leg,
                leg_number: target_leg_number,
                replaced_by: Some(replacement_global),
            },
            at,
        )?;
        self.results.push(judged);
        self.deliver_to_agent_if_leg(
            agent,
            current_leg,
            &format!("retract-{target_leg_number}"),
            &format!(
                "Submission {target_leg_number} was retracted before judging (replaced by submission {replacement_leg}).\n"
            ),
        )
    }

    pub(super) fn spool_accept(&mut self) -> Result<(), String> {
        let forbid_record_json = matches!(
            self.setup.package.manifest.objective,
            Objective::SingleDirection { .. }
        );
        for spooled in spool::scan(&self.setup.run, self.setup.config.agents)? {
            let Some(staged_spool) = spool::stage_spooled(&self.setup.run, &spooled)? else {
                continue;
            };
            let agent_index = staged_spool.agent as usize - 1;
            let current_leg = self.agents[agent_index].leg.current;
            match staged_spool.kind {
                SpooledKind::Submit => {
                    let staged = match spool::read_submit(
                        &self.setup.run,
                        &staged_spool,
                        forbid_record_json,
                        self.setup.config.max_submission_bytes,
                        self.setup.config.max_submission_files,
                    ) {
                        Ok(staged) => staged,
                        Err(StageError::Rejected(error)) => {
                            spool::finish_staged(
                                &self.setup.run,
                                &staged_spool,
                                &SpoolReply::Error { error },
                            )?;
                            continue;
                        }
                        Err(StageError::Fatal(error)) => {
                            spool::cleanup_staged(&self.setup.run, &staged_spool);
                            return Err(error);
                        }
                    };
                    let (Some(number), Some(leg_number)) = (
                        self.submissions.checked_add(1),
                        self.agents[agent_index].leg.submissions.checked_add(1),
                    ) else {
                        drop(staged);
                        spool::finish_staged(
                            &self.setup.run,
                            &staged_spool,
                            &SpoolReply::Error {
                                error: "submission counter reached maximum value".to_owned(),
                            },
                        )?;
                        continue;
                    };
                    let (role_name, baton_mode, _) =
                        match self.setup.slot_role_baton_leg(staged_spool.agent) {
                            Ok(resolved) => resolved,
                            Err(error) => {
                                spool::cleanup_staged(&self.setup.run, &staged_spool);
                                return Err(error);
                            }
                        };
                    let role = role_name.to_owned();
                    let names = match staged.publish(&self.setup.run, staged_spool.agent, number) {
                        Ok(names) => names,
                        Err(error) => {
                            spool::cleanup_staged(&self.setup.run, &staged_spool);
                            return Err(error);
                        }
                    };
                    self.submissions = number;
                    self.agents[agent_index].leg.submissions = leg_number;
                    self.agents[agent_index].leg.quiesced_idle = false;
                    let sub_event = RunEvent::Submission {
                        number,
                        agent: staged_spool.agent,
                        leg: current_leg,
                        leg_number,
                        role: Some(role.clone()),
                        baton: Some(baton_mode),
                    };
                    if let Err(error) = self.journal.event(&sub_event) {
                        spool::cleanup_staged(&self.setup.run, &staged_spool);
                        return Err(error);
                    }
                    while self.unstarted_queued_count(staged_spool.agent, current_leg)
                        >= MAX_PENDING_PER_AGENT
                    {
                        let Some(oldest_leg_number) = self
                            .oldest_unstarted_queued_leg_number(staged_spool.agent, current_leg)
                        else {
                            unreachable!(
                                "unstarted queued count is at least MAX_PENDING_PER_AGENT >= 1"
                            );
                        };
                        if let Err(error) = self.retract_unstarted_queued(
                            staged_spool.agent,
                            current_leg,
                            oldest_leg_number,
                            number,
                            leg_number,
                        ) {
                            spool::cleanup_staged(&self.setup.run, &staged_spool);
                            return Err(error);
                        }
                    }
                    self.enqueue_accepted(Accepted {
                        number,
                        agent: staged_spool.agent,
                        leg: current_leg,
                        leg_number,
                        role,
                        baton: baton_mode,
                        files: names,
                    });
                    spool::finish_staged(
                        &self.setup.run,
                        &staged_spool,
                        &SpoolReply::Submitted { number: leg_number },
                    )?;
                }
                SpooledKind::Results => {
                    let reply = match spool::read_results(&staged_spool) {
                        Ok(()) => {
                            let baton_mode = self.slot_baton_mode(staged_spool.agent);
                            let output = spool::format_leg_results(
                                &self.results,
                                staged_spool.agent,
                                current_leg,
                                &self.setup.package.manifest.objective,
                                baton_mode,
                            );
                            SpoolReply::Results { output }
                        }
                        Err(error) => SpoolReply::Error { error },
                    };
                    spool::finish_staged(&self.setup.run, &staged_spool, &reply)?;
                }
            }
        }
        Ok(())
    }

    fn next_free_judge_slot(&self, concurrency: usize) -> Option<usize> {
        (0..concurrency).find(|&slot| {
            !self
                .judging
                .iter()
                .any(|active| active.judging.slot() == slot)
        })
    }

    fn attempt_judge_spend(&self, slot: usize, invocation_id: u64) -> Result<Option<f64>, String> {
        let (Some(proxy), Some(jmodel)) = (&self.setup.proxy, &self.setup.config.judge_model)
        else {
            return Ok(None);
        };
        let tokens = proxy.judge_invocation_tokens(slot, invocation_id);
        let dollars = tokens.dollars(&jmodel.prices)?;
        Ok(Some(if dollars == 0.0 { 0.0 } else { dollars }))
    }

    fn has_concurrent_duplicate_withdrawal(
        &self,
        number: u64,
        settled_watermark: usize,
        withdraws: &[u64],
    ) -> bool {
        let settled_since = self.results.get(settled_watermark..).unwrap_or(&[]);
        if settled_since.is_empty() {
            return false;
        }
        withdraws.iter().any(|&target| {
            target < number
                && self
                    .results
                    .iter()
                    .find(|result| result.number == target)
                    .and_then(Judged::withdrawn_by)
                    .is_some_and(|by| settled_since.iter().any(|recent| recent.number == by))
        })
    }

    pub(super) fn judge_step(
        &mut self,
        mut dispatch: DispatchBudget<'_>,
    ) -> Result<Option<Reason>, String> {
        let mut limit: Option<(u64, Option<String>)> = None;
        let judging = std::mem::take(&mut self.judging);
        let mut finished: Vec<FinishedJudge> = Vec::new();
        let mut requeued: Vec<QueuedSubmission> = Vec::new();
        for mut item in judging {
            let slot = item.judging.slot();
            let invocation_id = item.judging.invocation_id();
            let polled = {
                let runtime = self.setup.judge_runtime();
                item.judging.poll(&runtime)?
            };
            let Some(outcome) = polled else {
                self.judging.push(item);
                continue;
            };
            let _ = remove_dir_all_safe(&item.snapshot_baton);
            match outcome {
                Outcome::Settled(judgment) => {
                    let total_spend = merge_optional_spend(
                        item.queued.accumulated_spend,
                        judgment.spend_dollars(),
                    )?;
                    let judgment = judgment.with_spend_dollars(total_spend);
                    let budget_exceeded = self.is_judge_budget_exceeded()?;
                    if budget_exceeded
                        && matches!(
                            judgment,
                            Judgment::JudgeFault {
                                fault: FaultKind::JudgeError,
                                ..
                            }
                        )
                    {
                        let mut queued = item.queued;
                        queued.accumulated_spend = total_spend;
                        requeued.push(queued);
                    } else {
                        finished.push(FinishedJudge {
                            queued: item.queued,
                            settled_watermark: item.settled_watermark,
                            judgment,
                        });
                    }
                }
                Outcome::Retry { feedback } => {
                    let attempt_spend = self.attempt_judge_spend(slot, invocation_id)?;
                    let total_spend =
                        merge_optional_spend(item.queued.accumulated_spend, attempt_spend)?;
                    let next_attempts = item.queued.attempts.saturating_add(1);
                    if self.is_judge_budget_exceeded()? {
                        let mut queued = item.queued;
                        queued.accumulated_spend = total_spend;
                        requeued.push(queued);
                    } else if next_attempts < MAX_JUDGE_ATTEMPTS {
                        requeued.push(QueuedSubmission {
                            accepted: item.queued.accepted,
                            attempts: next_attempts,
                            started_judging: true,
                            accumulated_spend: total_spend,
                        });
                    } else {
                        finished.push(FinishedJudge {
                            queued: item.queued,
                            settled_watermark: item.settled_watermark,
                            judgment: Judgment::JudgeFault {
                                fault: FaultKind::JudgeError,
                                feedback: format!(
                                    "judge requested retry {MAX_JUDGE_ATTEMPTS} times: {feedback}"
                                ),
                                spend_dollars: total_spend,
                            },
                        });
                    }
                }
                Outcome::UsageLimit(detail) => {
                    let attempt_spend = self.attempt_judge_spend(slot, invocation_id)?;
                    let total_spend =
                        merge_optional_spend(item.queued.accumulated_spend, attempt_spend)?;
                    let accepted = &item.queued.accepted;
                    self.usage_limited.push((
                        accepted.number,
                        accepted.agent,
                        accepted.leg,
                        accepted.leg_number,
                    ));
                    select_usage_limit(&mut limit, accepted.number, Some(detail));
                    let mut queued = item.queued;
                    queued.accumulated_spend = total_spend;
                    requeued.push(queued);
                }
            }
        }
        for queued in requeued {
            let number = queued.accepted.number;
            let replaced = self.pending.insert(number, queued);
            assert!(
                replaced.is_none(),
                "re-queued submission {number} must not duplicate an existing pending entry"
            );
        }
        finished.sort_by_key(|item| item.queued.accepted.number);
        for item in finished {
            let next_attempts = item.queued.attempts.saturating_add(1);
            if next_attempts < MAX_JUDGE_ATTEMPTS
                && let Judgment::Valid { withdraws, .. } = &item.judgment
                && self.has_concurrent_duplicate_withdrawal(
                    item.queued.accepted.number,
                    item.settled_watermark,
                    withdraws,
                )
            {
                let number = item.queued.accepted.number;
                let replaced = self.pending.insert(
                    number,
                    QueuedSubmission {
                        accepted: item.queued.accepted,
                        attempts: next_attempts,
                        started_judging: true,
                        accumulated_spend: item.judgment.spend_dollars(),
                    },
                );
                assert!(
                    replaced.is_none(),
                    "re-queued concurrent withdrawal submission {number} must not duplicate pending"
                );
                continue;
            }
            let accepted = item.queued.accepted;
            let baton_mode = accepted.baton;
            let author = SubmissionAuthor {
                agent: accepted.agent,
                leg: accepted.leg,
                leg_number: accepted.leg_number,
            };
            let judgment = settled(
                &self.results,
                accepted.number,
                Some(author),
                baton_mode,
                &self.setup.package.manifest.objective,
                item.judgment,
            );
            self.result_add(
                accepted.number,
                Some(author),
                Some(baton_mode),
                accepted.files,
                judgment,
            )?;
        }
        if let Some((submission, output_last_line)) = limit {
            return Ok(Some(Reason::JudgeUsageLimit {
                submission,
                output_last_line,
            }));
        }
        if self.is_judge_budget_exceeded()? {
            return Ok(Some(Reason::JudgeBudget));
        }
        let concurrency = self.setup.package.manifest.judge.concurrency as usize;
        assert!(
            concurrency >= 1,
            "validated judge.concurrency is at least 1"
        );
        let baton_dir = self.setup.baton_directory();
        while self.judging.len() < concurrency {
            let next_key = match &dispatch {
                DispatchBudget::Paused => None,
                DispatchBudget::Unlimited => self.pending.first_key_value().map(|(&k, _)| k),
                DispatchBudget::Capped(remaining) => {
                    if **remaining > 0 {
                        self.pending.first_key_value().map(|(&k, _)| k)
                    } else {
                        self.pending
                            .iter()
                            .find_map(|(&k, item)| (item.attempts > 0).then_some(k))
                    }
                }
            };
            let Some(key) = next_key else {
                break;
            };
            let Some(mut queued) = self.pending.remove(&key) else {
                unreachable!("selected pending key exists");
            };
            if queued.attempts == 0
                && let DispatchBudget::Capped(remaining) = &mut dispatch
            {
                **remaining -= 1;
            }
            let Some(slot) = self.next_free_judge_slot(concurrency) else {
                unreachable!("judging.len() < concurrency guarantees a free slot");
            };
            let use_snapshot = self.setup.package.manifest.judge.sandbox == SandboxMode::Bwrap;
            let snapshot_baton = self
                .setup
                .run
                .join(JUDGE_BATON_DIRECTORY_NAME)
                .join(queued.accepted.number.to_string());
            if use_snapshot {
                remove_dir_all_safe(&snapshot_baton)?;
                if baton_dir.exists() {
                    copy_workspace_tree_nofollow(&baton_dir, &snapshot_baton)?;
                } else {
                    directory_create(&snapshot_baton)?;
                }
            }
            let effective_baton = if use_snapshot {
                snapshot_baton.as_path()
            } else {
                baton_dir.as_path()
            };
            let input = JudgeInput {
                submission_id: queued.accepted.number,
                agent: Some(queued.accepted.agent),
                role: Some(queued.accepted.role.as_str()),
                leg: Some(queued.accepted.leg),
            };
            let submission_dir = files_directory(
                &self.setup.run,
                Some(queued.accepted.agent),
                queued.accepted.number,
            );
            let runtime = self.setup.judge_runtime();
            let judging = match Judging::start(
                &self.setup.run,
                &self.setup.package,
                input,
                &submission_dir,
                effective_baton,
                slot,
                &runtime,
            ) {
                Ok(judging) => judging,
                Err(error) => {
                    let _ = remove_dir_all_safe(&snapshot_baton);
                    return Err(error);
                }
            };
            let settled_watermark = self.results.len();
            queued.started_judging = true;
            self.judging.push(InFlightJudging {
                queued,
                judging,
                snapshot_baton,
                settled_watermark,
            });
        }
        Ok(None)
    }

    pub(super) fn result_add(
        &mut self,
        number: u64,
        author: Option<SubmissionAuthor>,
        baton: Option<BatonMode>,
        files: Vec<String>,
        judgment: Judgment,
    ) -> Result<(), String> {
        let agent = author.map(|a| a.agent);
        let (verdict, withdraws, spend_dollars) = judgment.into_verdict();
        if let Some(judge_spend_dollars) = spend_dollars {
            assert!(
                judge_spend_dollars.is_finite() && judge_spend_dollars >= 0.0,
                "validated judgment spend_dollars must be finite and non-negative"
            );
        }
        let settled_seq = self.take_settled_seq(number)?;
        let is_invalid = matches!(verdict, Verdict::Invalid { .. });
        let judged = Judged {
            number,
            author,
            at: since_epoch().as_secs(),
            files,
            settled_seq: Some(settled_seq),
            judge_spend_dollars: spend_dollars,
            baton,
            verdict,
        };
        assert!(
            !results::path(&self.setup.run, agent, number).exists(),
            "result {number} is judged once"
        );
        assert!(
            withdraws.is_empty() || matches!(judged.verdict, Verdict::Valid { .. }),
            "only valid judgments may withdraw earlier results"
        );
        judged.write(&self.setup.run)?;
        let mut withdrawn_events = Vec::new();
        let mut withdrawn_owners = Vec::new();
        for withdrawn in withdraws {
            let Some(result) = self
                .results
                .iter_mut()
                .find(|result| result.number == withdrawn)
            else {
                unreachable!("a withdrawn result was checked to exist");
            };
            let Verdict::Valid { withdrawn_by, .. } = &mut result.verdict else {
                unreachable!("a withdrawn result was checked to be valid");
            };
            assert!(
                withdrawn_by.is_none(),
                "a withdrawn result was checked not to be withdrawn yet"
            );
            *withdrawn_by = Some(number);
            result.write(&self.setup.run)?;
            withdrawn_events.push((withdrawn, result.agent()));
            if let Some(owner_author) = result.author {
                withdrawn_owners.push((owner_author, result.baton));
            }
        }
        let event = RunEvent::from_judged(&judged, spend_dollars);
        self.journal.event(&event)?;
        let added = self.results.len();
        self.results.push(judged);
        for (withdrawn, withdrawn_agent) in withdrawn_events {
            self.journal.event(&RunEvent::Withdrawn {
                number: withdrawn,
                agent: withdrawn_agent,
                withdrawn_by: number,
            })?;
        }
        self.standing_refresh()?;
        if is_invalid {
            self.sync_rejected_json()?;
        }
        if let Some(sub_author) = author {
            let author_agent = sub_author.agent;
            let sub_leg = sub_author.leg;
            let sub_leg_number = sub_author.leg_number;
            let is_blind =
                baton.unwrap_or_else(|| self.slot_baton_mode(author_agent)) == BatonMode::Blind;
            let text = match &self.results[added].verdict {
                Verdict::Valid {
                    score, feedback, ..
                } => {
                    let Ok(feedback_json) = serde_json::to_string(feedback) else {
                        unreachable!("a string serializes");
                    };
                    let (label, detail) = match score {
                        Score::Measure { measure } => ("record", format!("measure {measure}")),
                        Score::Metrics { metrics } => {
                            ("frontier", results::format_metrics(metrics))
                        }
                        Score::Finding { key, score } => {
                            let detail = match score {
                                Some(val) => format!("key {key} (score {val})"),
                                None => format!("key {key}"),
                            };
                            ("catalog", detail)
                        }
                    };
                    if is_blind {
                        format!(
                            "Submission {sub_leg_number} is valid: {detail}. Feedback: {feedback_json}\n"
                        )
                    } else {
                        let is_top = match &self.standing {
                            Standing::SingleDirection(held) => *held == Some(number),
                            Standing::ParetoFrontier(numbers) | Standing::Catalog(numbers) => {
                                numbers.contains(&number)
                            }
                        };
                        if is_top {
                            format!(
                                "Submission {sub_leg_number} is valid ({label}): {detail}. Feedback: {feedback_json}\n"
                            )
                        } else {
                            format!(
                                "Submission {sub_leg_number} is valid: {detail}. Feedback: {feedback_json}\n"
                            )
                        }
                    }
                }
                Verdict::Invalid { code, feedback, .. } => {
                    let Ok(feedback_json) = serde_json::to_string(feedback) else {
                        unreachable!("a string serializes");
                    };
                    match code {
                        Some(code) => format!(
                            "Submission {sub_leg_number} is invalid ({code}). Feedback: {feedback_json}\n"
                        ),
                        None => format!(
                            "Submission {sub_leg_number} is invalid. Feedback: {feedback_json}\n"
                        ),
                    }
                }
                Verdict::JudgeFault { fault, feedback } => {
                    let Ok(feedback_json) = serde_json::to_string(feedback) else {
                        unreachable!("a string serializes");
                    };
                    format!(
                        "Submission {sub_leg_number} hit a judge fault ({}). Feedback: {feedback_json}\n",
                        fault.as_str()
                    )
                }
                Verdict::Retracted { .. } => {
                    unreachable!("a new judgment is valid, invalid or judge_fault");
                }
            };
            self.deliver_to_agent_if_leg(
                author_agent,
                sub_leg,
                &format!("result-{sub_leg_number}"),
                &text,
            )?;
        }
        for (owner, owner_baton) in withdrawn_owners {
            let owner_is_blind = owner_baton.unwrap_or_else(|| self.slot_baton_mode(owner.agent))
                == BatonMode::Blind;
            let same_author_leg = author.is_some_and(|sub_author| {
                sub_author.agent == owner.agent && sub_author.leg == owner.leg
            });
            if owner_is_blind && !same_author_leg {
                continue;
            }
            let text = match author {
                Some(sub_author)
                    if sub_author.agent == owner.agent && sub_author.leg == owner.leg =>
                {
                    format!(
                        "Submission {} was withdrawn by submission {}.\n",
                        owner.leg_number, sub_author.leg_number
                    )
                }
                _ => format!("Submission {} was withdrawn.\n", owner.leg_number),
            };
            self.deliver_to_agent_if_leg(
                owner.agent,
                owner.leg,
                &format!("withdrawn-{}", owner.leg_number),
                &text,
            )?;
        }
        Ok(())
    }

    pub(super) fn judging_end(&mut self) -> Result<(), String> {
        let runtime = self.setup.judge_runtime();
        let mut first_error: Option<String> = None;
        for mut item in std::mem::take(&mut self.judging) {
            if let Err(error) = item.judging.kill(&runtime)
                && first_error.is_none()
            {
                first_error = Some(error);
            }
            let _ = remove_dir_all_safe(&item.snapshot_baton);
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requeued_after_judging_started_is_never_retracted_as_unstarted() {
        let make_accepted = || Accepted {
            number: 1,
            agent: 1,
            leg: 1,
            leg_number: 1,
            role: "solver".to_owned(),
            baton: BatonMode::Seed,
            files: vec!["answer".to_owned()],
        };
        let unstarted = QueuedSubmission {
            accepted: make_accepted(),
            attempts: 0,
            started_judging: false,
            accumulated_spend: None,
        };
        assert!(unstarted.is_retractable_unstarted(1, 1));
        assert!(!unstarted.is_retractable_unstarted(2, 1));
        assert!(!unstarted.is_retractable_unstarted(1, 2));

        let requeued_after_usage_limit = QueuedSubmission {
            accepted: make_accepted(),
            attempts: 0,
            started_judging: true,
            accumulated_spend: Some(0.05),
        };
        assert!(!requeued_after_usage_limit.is_retractable_unstarted(1, 1));
    }
}

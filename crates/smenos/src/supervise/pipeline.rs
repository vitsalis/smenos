use super::{CommittedWithdrawal, Reason, Standing, Supervisor};
use crate::config::Objective;
use crate::events::{RunEvent, since_epoch};
use crate::judge::{
    CommitDelta, Judging, JudgingOutcome, Judgment, Outcome, PreflightOutcome, Preflighting,
    RecheckScratch, Rechecking, SubmissionFiles, WithdrawnDelta, combine_recheck_spend,
    duplicate_finding, withdraws_wrong,
};
use crate::results::{
    self, FailureReason, Judged, Score, SubmissionAuthor, Verdict, files_directory,
};
use crate::spool::{self, Accepted, SpoolReply, SpooledKind, StageError};
use serde_json::Value;
use std::num::NonZeroUsize;

const MAX_PENDING_PER_AGENT: usize = 1;

pub(super) enum DispatchBudget<'a> {
    Unlimited,
    Capped(&'a mut usize),
    Paused,
}

pub(super) enum ReadyVerdict {
    Recheckable {
        judgment: Judgment,
        scratch: RecheckScratch,
        snapshot_version: u64,
    },
    Final {
        judgment: Judgment,
    },
}

pub(super) enum SubmissionStage {
    PreflightQueued,
    Preflighting(Preflighting),
    JudgeQueued,
    Judging {
        process: Judging,
        snapshot_version: u64,
    },
    Ready(ReadyVerdict),
    Rechecking {
        process: Rechecking,
        current_version: u64,
        command_spend_dollars: Option<f64>,
    },
}

pub(super) struct Submission {
    pub(super) author: SubmissionAuthor,
    pub(super) files: Vec<String>,
    pub(super) stage: SubmissionStage,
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
    isolated: bool,
    judgment: Judgment,
) -> Judgment {
    assert!(
        judgment.withdraws.is_empty() || matches!(judgment.verdict, Verdict::Valid { .. }),
        "only valid judgments may carry withdrawals"
    );
    let spend_dollars = judgment.spend_dollars;
    if let Err(why) = results::withdrawable(
        results,
        number,
        author.map(|a| a.agent),
        isolated,
        &judgment.withdraws,
    ) {
        return withdraws_wrong(&why, spend_dollars);
    }
    if let Verdict::Valid {
        score: Score::Finding { dedup_key, .. },
        ..
    } = &judgment.verdict
    {
        let existing = if isolated {
            results::duplicate_dedup_key(
                results.iter().filter(|result| {
                    result.author.is_none()
                        || author.is_some_and(|own| {
                            result.agent() == Some(own.agent) && result.leg() == Some(own.leg)
                        })
                }),
                dedup_key,
                &judgment.withdraws,
            )
        } else {
            results::duplicate_dedup_key(results.iter(), dedup_key, &judgment.withdraws)
        };
        if let Some(existing) = existing {
            return duplicate_finding(dedup_key, existing, spend_dollars);
        }
    }
    judgment
}

impl Supervisor {
    fn preflight_concurrency(&self) -> usize {
        let cpus = std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(1);
        cpus.max(self.judge_concurrency as usize)
    }

    pub(super) fn enqueue_accepted(&mut self, accepted: Accepted) {
        let stage = if self.setup.package.judge.preflight.is_some() {
            SubmissionStage::PreflightQueued
        } else {
            SubmissionStage::JudgeQueued
        };
        let author = SubmissionAuthor {
            agent: accepted.agent,
            leg: accepted.leg,
            leg_number: accepted.leg_number,
        };
        let replaced = self.pipeline.insert(
            accepted.number,
            Submission {
                author,
                files: accepted.files,
                stage,
            },
        );
        assert!(
            replaced.is_none(),
            "submission {} queued more than once",
            accepted.number
        );
    }

    pub(super) fn has_unsettled_submission(&self, agent: u32, leg: u64) -> bool {
        self.pipeline
            .values()
            .any(|sub| sub.author.agent == agent && sub.author.leg == leg)
    }

    pub(super) fn has_in_flight_pipeline(&self) -> bool {
        self.pipeline.values().any(|sub| {
            matches!(
                sub.stage,
                SubmissionStage::Preflighting(_)
                    | SubmissionStage::Judging { .. }
                    | SubmissionStage::Ready(_)
                    | SubmissionStage::Rechecking { .. }
            )
        })
    }

    pub(super) fn has_queued_pipeline(&self) -> bool {
        self.pipeline.values().any(|sub| {
            matches!(
                sub.stage,
                SubmissionStage::PreflightQueued | SubmissionStage::JudgeQueued
            )
        })
    }

    pub(super) fn can_dispatch_pipeline(&self, paused: bool, remaining: Option<usize>) -> bool {
        let has_preflight_queued = self
            .pipeline
            .values()
            .any(|sub| matches!(sub.stage, SubmissionStage::PreflightQueued));
        let has_judge_queued = self
            .pipeline
            .values()
            .any(|sub| matches!(sub.stage, SubmissionStage::JudgeQueued));
        if self.setup.package.judge.preflight.is_some() {
            (!paused && has_preflight_queued && remaining != Some(0))
                || (has_judge_queued && (!paused || self.pending_blocks_in_flight()))
        } else {
            !paused && has_judge_queued && remaining != Some(0)
        }
    }

    fn has_earlier_unsettled(&self, number: u64) -> bool {
        self.pipeline.range(..number).any(|(_, sub)| {
            matches!(
                sub.stage,
                SubmissionStage::PreflightQueued
                    | SubmissionStage::Preflighting(_)
                    | SubmissionStage::JudgeQueued
                    | SubmissionStage::Judging { .. }
            )
        })
    }

    pub(super) fn pending_blocks_in_flight(&self) -> bool {
        if self.setup.package.judge.recheck.is_none() {
            return false;
        }
        let earliest_pending = self.pipeline.iter().find_map(|(&num, sub)| {
            matches!(sub.stage, SubmissionStage::JudgeQueued).then_some(num)
        });
        let Some(earliest_pending) = earliest_pending else {
            return false;
        };
        let latest_in_flight = self.pipeline.iter().rev().find_map(|(&num, sub)| {
            matches!(
                sub.stage,
                SubmissionStage::Judging { .. }
                    | SubmissionStage::Ready(_)
                    | SubmissionStage::Rechecking { .. }
            )
            .then_some(num)
        });
        latest_in_flight.is_some_and(|latest| earliest_pending < latest)
    }

    fn unstarted_queued_count(&self, agent: u32, leg: u64) -> usize {
        self.pipeline
            .values()
            .filter(|sub| {
                sub.author.agent == agent
                    && sub.author.leg == leg
                    && matches!(
                        sub.stage,
                        SubmissionStage::PreflightQueued | SubmissionStage::JudgeQueued
                    )
            })
            .count()
    }

    fn oldest_unstarted_queued_leg_number(&self, agent: u32, leg: u64) -> Option<u64> {
        self.pipeline
            .values()
            .find(|sub| {
                sub.author.agent == agent
                    && sub.author.leg == leg
                    && matches!(
                        sub.stage,
                        SubmissionStage::PreflightQueued | SubmissionStage::JudgeQueued
                    )
            })
            .map(|sub| sub.author.leg_number)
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
        let target_global = self.pipeline.iter().find_map(|(&num, sub)| {
            (sub.author.agent == agent
                && sub.author.leg == current_leg
                && sub.author.leg_number == target_leg_number
                && matches!(
                    sub.stage,
                    SubmissionStage::PreflightQueued | SubmissionStage::JudgeQueued
                ))
            .then_some(num)
        });
        let Some(target_global) = target_global else {
            unreachable!("oldest unstarted queued submission is retractable");
        };
        let Some(removed) = self.pipeline.remove(&target_global) else {
            unreachable!("queued submission exists at found key");
        };
        assert_eq!(
            removed.author,
            SubmissionAuthor {
                agent,
                leg: current_leg,
                leg_number: target_leg_number,
            }
        );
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
            !self.pipeline.contains_key(&target_global),
            "retracted submission {target_global} is removed from pipeline"
        );
        let notes =
            format!("retracted by author before judging; replaced by submission {replacement_leg}");
        let at = since_epoch().as_secs();
        let judged = Judged {
            number: target_global,
            author: Some(removed.author),
            at,
            files: removed.files,
            verdict: Verdict::Retracted {
                replaced_by: Some(replacement_global),
                notes,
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
            self.setup.package.judge.objective,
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
                    let names = match staged.publish(&self.setup.run, staged_spool.agent, number) {
                        Ok(names) => names,
                        Err(error) => {
                            spool::cleanup_staged(&self.setup.run, &staged_spool);
                            return Err(error);
                        }
                    };
                    self.submissions = number;
                    self.agents[agent_index].leg.submissions = leg_number;
                    let sub_event = RunEvent::Submission {
                        number,
                        agent: staged_spool.agent,
                        leg: current_leg,
                        leg_number,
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
                            let output = spool::format_leg_results(
                                &self.results,
                                staged_spool.agent,
                                current_leg,
                                &self.setup.package.judge.objective,
                                self.setup.config.isolated,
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

    fn commit_delta(&self, snapshot_version: u64, current_version: u64) -> CommitDelta {
        assert!(
            current_version > snapshot_version && current_version == self.commit_version,
            "commit delta requires a strictly newer current_version"
        );
        let committed: Vec<Value> = self
            .results
            .iter()
            .filter(|result| {
                self.result_commit_versions
                    .get(&result.number)
                    .is_some_and(|&version| version > snapshot_version)
            })
            .map(Judged::to_json_value)
            .collect();
        assert!(
            !committed.is_empty(),
            "dirty snapshot delta has at least one committed result"
        );
        let withdrawn: Vec<WithdrawnDelta> = self
            .withdrawal_commit_versions
            .iter()
            .filter(|entry| entry.commit_version > snapshot_version)
            .map(|entry| WithdrawnDelta {
                number: entry.number,
                withdrawn_by: entry.withdrawn_by,
            })
            .collect();
        CommitDelta {
            snapshot_version,
            current_version,
            committed,
            withdrawn,
        }
    }

    fn drain_ready(&mut self) -> Result<(), String> {
        assert!(
            self.setup.package.judge.recheck.is_some(),
            "drain_ready only runs when recheck is configured"
        );
        while !self
            .pipeline
            .values()
            .any(|sub| matches!(sub.stage, SubmissionStage::Rechecking { .. }))
        {
            let head_number = self.pipeline.iter().find_map(|(&num, sub)| {
                matches!(sub.stage, SubmissionStage::Ready(_)).then_some(num)
            });
            let Some(head_number) = head_number else {
                break;
            };
            if self.has_earlier_unsettled(head_number) {
                break;
            }
            let Some(entry) = self.pipeline.remove(&head_number) else {
                unreachable!("head entry exists in pipeline");
            };
            let SubmissionStage::Ready(verdict) = entry.stage else {
                unreachable!("head entry was matched as Ready");
            };
            match verdict {
                ReadyVerdict::Final { judgment } => {
                    assert!(
                        !judgment.allows_recheck(),
                        "final ready verdict cannot require recheck"
                    );
                    let judgment = settled(
                        &self.results,
                        head_number,
                        Some(entry.author),
                        self.setup.config.isolated,
                        judgment,
                    );
                    self.result_add(head_number, Some(entry.author), entry.files, judgment)?;
                }
                ReadyVerdict::Recheckable {
                    judgment,
                    scratch,
                    snapshot_version,
                } => {
                    assert!(
                        self.commit_version >= snapshot_version,
                        "commit_version is monotonic"
                    );
                    if self.commit_version == snapshot_version {
                        scratch.cleanup()?;
                        let judgment = settled(
                            &self.results,
                            head_number,
                            Some(entry.author),
                            self.setup.config.isolated,
                            judgment,
                        );
                        self.result_add(head_number, Some(entry.author), entry.files, judgment)?;
                    } else {
                        let current_version = self.commit_version;
                        let delta = self.commit_delta(snapshot_version, current_version);
                        let runtime = self.setup.judge_runtime();
                        let files_dir =
                            files_directory(&self.setup.run, Some(entry.author.agent), head_number);
                        let mut rechecking = Rechecking::start(
                            &self.setup.run,
                            &self.setup.package,
                            SubmissionFiles {
                                number: head_number,
                                directory: &files_dir,
                                names: &entry.files,
                            },
                            scratch,
                            (&judgment, &delta),
                            &runtime,
                        )?;
                        let recheck_event = RunEvent::Recheck {
                            number: head_number,
                            snapshot_version,
                            current_version,
                            command_spend_dollars: judgment.spend_dollars,
                        };
                        if let Err(error) = self.journal.event(&recheck_event) {
                            let _ = rechecking.kill(&runtime);
                            return Err(error);
                        }
                        let replaced = self.pipeline.insert(
                            head_number,
                            Submission {
                                author: entry.author,
                                files: entry.files,
                                stage: SubmissionStage::Rechecking {
                                    process: rechecking,
                                    current_version,
                                    command_spend_dollars: judgment.spend_dollars,
                                },
                            },
                        );
                        assert!(
                            replaced.is_none(),
                            "rechecking submission {head_number} inserted uniquely"
                        );
                        break;
                    }
                }
            }
        }
        Ok(())
    }

    fn settle_preflight_failure(
        &mut self,
        number: u64,
        author: SubmissionAuthor,
        files: Vec<String>,
        judgment: Judgment,
    ) -> Result<(), String> {
        assert!(
            judgment.withdraws.is_empty() && judgment.spend_dollars.is_none(),
            "preflight failure never carries withdrawals or judge spend"
        );
        assert!(
            matches!(
                judgment.verdict,
                Verdict::Invalid {
                    failure_reason: FailureReason::Preflight | FailureReason::JudgeTimeout,
                    ..
                }
            ),
            "preflight failure verdict must be preflight or judge_timeout"
        );
        assert!(
            !results::path(&self.setup.run, Some(author.agent), number).exists(),
            "result {number} is settled once"
        );
        assert!(
            self.results.iter().all(|result| result.number != number),
            "result {number} is not already in results"
        );
        assert!(
            self.pipeline.iter().all(|(&other_num, sub)| {
                !matches!(sub.stage, SubmissionStage::Rechecking { .. }) || other_num < number
            }),
            "preflight failure during active recheck must belong to a later submission"
        );
        let at = since_epoch().as_secs();
        let judged = Judged {
            number,
            author: Some(author),
            at,
            files,
            verdict: judgment.verdict,
        };
        let text = match &judged.verdict {
            Verdict::Invalid {
                failure_reason,
                notes,
            } => {
                let Ok(notes_json) = serde_json::to_string(notes) else {
                    unreachable!("a string serializes");
                };
                format!(
                    "Submission {} is invalid ({}). Notes: {notes_json}\n",
                    author.leg_number,
                    failure_reason.as_str()
                )
            }
            Verdict::Valid { .. } | Verdict::Withdrawn { .. } | Verdict::Retracted { .. } => {
                unreachable!("validated preflight failure is invalid");
            }
        };
        self.deliver_to_agent_if_leg(
            author.agent,
            author.leg,
            &format!("result-{}", author.leg_number),
            &text,
        )?;
        judged.write(&self.setup.run)?;
        let event = RunEvent::from_judged(&judged, None);
        self.journal.event_at(&event, at)?;
        self.results.push(judged);
        Ok(())
    }

    pub(super) fn judge_step(
        &mut self,
        mut dispatch: DispatchBudget<'_>,
    ) -> Result<Option<Reason>, String> {
        let preflight_enabled = self.setup.package.judge.preflight.is_some();
        let recheck_enabled = self.setup.package.judge.recheck.is_some();
        let mut limit: Option<(u64, Option<String>)> = None;

        let active_recheck_num = self.pipeline.iter().find_map(|(&num, sub)| {
            matches!(sub.stage, SubmissionStage::Rechecking { .. }).then_some(num)
        });
        if let Some(recheck_num) = active_recheck_num {
            assert!(
                recheck_enabled,
                "rechecking only runs when recheck is configured"
            );
            assert_eq!(
                self.pipeline.keys().next(),
                Some(&recheck_num),
                "active recheck is strictly earlier than all other pipeline submissions"
            );
            let Some(sub) = self.pipeline.remove(&recheck_num) else {
                unreachable!("active recheck entry exists");
            };
            let SubmissionStage::Rechecking {
                mut process,
                current_version,
                command_spend_dollars,
            } = sub.stage
            else {
                unreachable!("matched Rechecking stage");
            };
            let poll_res = {
                let runtime = self.setup.judge_runtime();
                process.poll(&runtime)?
            };
            match poll_res {
                Some(Outcome::Judged(final_judgment)) => {
                    assert_eq!(
                        self.commit_version, current_version,
                        "no commit occurred during serial recheck"
                    );
                    let final_judgment =
                        combine_recheck_spend(command_spend_dollars, final_judgment);
                    let final_judgment = settled(
                        &self.results,
                        recheck_num,
                        Some(sub.author),
                        self.setup.config.isolated,
                        final_judgment,
                    );
                    self.result_add(recheck_num, Some(sub.author), sub.files, final_judgment)?;
                }
                Some(Outcome::UsageLimit(output_last_line)) => {
                    select_usage_limit(&mut limit, recheck_num, output_last_line);
                }
                None => {
                    self.pipeline.insert(
                        recheck_num,
                        Submission {
                            author: sub.author,
                            files: sub.files,
                            stage: SubmissionStage::Rechecking {
                                process,
                                current_version,
                                command_spend_dollars,
                            },
                        },
                    );
                }
            }
        }

        let judging_nums: Vec<u64> = self
            .pipeline
            .iter()
            .filter_map(|(&num, sub)| {
                matches!(sub.stage, SubmissionStage::Judging { .. }).then_some(num)
            })
            .collect();
        let mut finished = Vec::new();
        {
            let runtime = self.setup.judge_runtime();
            for num in judging_nums {
                let Some(sub) = self.pipeline.remove(&num) else {
                    unreachable!("judging entry exists");
                };
                let SubmissionStage::Judging {
                    mut process,
                    snapshot_version,
                } = sub.stage
                else {
                    unreachable!("matched Judging stage");
                };
                match process.poll(&runtime)? {
                    Some(JudgingOutcome::Judged {
                        judgment,
                        recheck_scratch,
                    }) => finished.push((
                        num,
                        sub.author,
                        sub.files,
                        snapshot_version,
                        judgment,
                        recheck_scratch,
                    )),
                    Some(JudgingOutcome::UsageLimit(output_last_line)) => {
                        select_usage_limit(&mut limit, num, output_last_line);
                    }
                    None => {
                        self.pipeline.insert(
                            num,
                            Submission {
                                author: sub.author,
                                files: sub.files,
                                stage: SubmissionStage::Judging {
                                    process,
                                    snapshot_version,
                                },
                            },
                        );
                    }
                }
            }
        }

        if recheck_enabled {
            for (number, author, files, snapshot_version, judgment, recheck_scratch) in finished {
                if let Some(command_spend) = judgment.spend_dollars {
                    self.journal.event(&RunEvent::JudgeCommand {
                        number,
                        judge_spend_dollars: command_spend,
                    })?;
                }
                let verdict = match recheck_scratch {
                    Some(scratch) => {
                        assert!(
                            judgment.allows_recheck(),
                            "recheck scratch is kept only for recheckable judgments"
                        );
                        ReadyVerdict::Recheckable {
                            judgment,
                            scratch,
                            snapshot_version,
                        }
                    }
                    None => {
                        assert!(
                            !judgment.allows_recheck(),
                            "recheckable judgment with recheck configured keeps its scratch"
                        );
                        ReadyVerdict::Final { judgment }
                    }
                };
                let replaced = self.pipeline.insert(
                    number,
                    Submission {
                        author,
                        files,
                        stage: SubmissionStage::Ready(verdict),
                    },
                );
                assert!(
                    replaced.is_none(),
                    "submission {number} entered ready stage more than once"
                );
            }
            if let Some((submission, output_last_line)) = limit {
                return Ok(Some(Reason::JudgeUsageLimit {
                    submission,
                    output_last_line,
                }));
            }
        } else {
            assert!(
                !self.pipeline.values().any(|sub| matches!(
                    sub.stage,
                    SubmissionStage::Ready(_) | SubmissionStage::Rechecking { .. }
                )),
                "ready and rechecking stages unused without recheck"
            );
            for (number, author, files, _, judgment, recheck_scratch) in finished {
                assert!(
                    recheck_scratch.is_none(),
                    "recheck scratch is never kept without recheck"
                );
                let judgment = settled(
                    &self.results,
                    number,
                    Some(author),
                    self.setup.config.isolated,
                    judgment,
                );
                self.result_add(number, Some(author), files, judgment)?;
            }
            if let Some((submission, output_last_line)) = limit {
                return Ok(Some(Reason::JudgeUsageLimit {
                    submission,
                    output_last_line,
                }));
            }
        }

        if preflight_enabled {
            let preflighting_nums: Vec<u64> = self
                .pipeline
                .iter()
                .filter_map(|(&num, sub)| {
                    matches!(sub.stage, SubmissionStage::Preflighting(_)).then_some(num)
                })
                .collect();
            let mut rejected = Vec::new();
            let mut in_flight_preflights = 0_usize;
            {
                let runtime = self.setup.judge_runtime();
                for num in preflighting_nums {
                    let Some(sub) = self.pipeline.remove(&num) else {
                        unreachable!("preflighting entry exists");
                    };
                    let SubmissionStage::Preflighting(mut process) = sub.stage else {
                        unreachable!("matched Preflighting stage");
                    };
                    match process.poll(&runtime)? {
                        Some(PreflightOutcome::Passed) => {
                            let replaced = self.pipeline.insert(
                                num,
                                Submission {
                                    author: sub.author,
                                    files: sub.files,
                                    stage: SubmissionStage::JudgeQueued,
                                },
                            );
                            assert!(
                                replaced.is_none(),
                                "submission {num} entered judge queue more than once"
                            );
                        }
                        Some(PreflightOutcome::Rejected(judgment)) => {
                            rejected.push((num, sub.author, sub.files, judgment));
                        }
                        None => {
                            in_flight_preflights += 1;
                            self.pipeline.insert(
                                num,
                                Submission {
                                    author: sub.author,
                                    files: sub.files,
                                    stage: SubmissionStage::Preflighting(process),
                                },
                            );
                        }
                    }
                }
            }
            for (number, author, files, judgment) in rejected {
                self.settle_preflight_failure(number, author, files, judgment)?;
            }
            let preflight_limit = self.preflight_concurrency();
            while in_flight_preflights < preflight_limit {
                match &mut dispatch {
                    DispatchBudget::Unlimited => {}
                    DispatchBudget::Capped(remaining) => {
                        if **remaining == 0 {
                            break;
                        }
                    }
                    DispatchBudget::Paused => break,
                }
                let next_queued = self.pipeline.iter().find_map(|(&num, sub)| {
                    matches!(sub.stage, SubmissionStage::PreflightQueued).then_some(num)
                });
                let Some(number) = next_queued else {
                    break;
                };
                if let DispatchBudget::Capped(remaining) = &mut dispatch {
                    **remaining -= 1;
                }
                let (agent, files) = {
                    let Some(sub) = self.pipeline.get(&number) else {
                        unreachable!("queued preflight submission exists");
                    };
                    (sub.author.agent, sub.files.clone())
                };
                let runtime = self.setup.judge_runtime();
                let files_dir = files_directory(&self.setup.run, Some(agent), number);
                let preflighting = Preflighting::start(
                    &self.setup.run,
                    &self.setup.package,
                    SubmissionFiles {
                        number,
                        directory: &files_dir,
                        names: &files,
                    },
                    &runtime,
                )?;
                let Some(sub) = self.pipeline.get_mut(&number) else {
                    unreachable!("queued preflight submission exists");
                };
                sub.stage = SubmissionStage::Preflighting(preflighting);
                in_flight_preflights += 1;
            }
        } else {
            assert!(
                !self.pipeline.values().any(|sub| matches!(
                    sub.stage,
                    SubmissionStage::PreflightQueued | SubmissionStage::Preflighting(_)
                )),
                "preflight stages unused without preflight"
            );
        }

        if recheck_enabled {
            self.drain_ready()?;
        }

        assert!(
            self.judge_concurrency > 0,
            "supervisor judge_concurrency is at least one"
        );
        let mut in_flight_judging = self
            .pipeline
            .values()
            .filter(|sub| matches!(sub.stage, SubmissionStage::Judging { .. }))
            .count();
        while in_flight_judging < self.judge_concurrency as usize {
            if preflight_enabled {
                if matches!(dispatch, DispatchBudget::Paused) && !self.pending_blocks_in_flight() {
                    break;
                }
            } else {
                match &mut dispatch {
                    DispatchBudget::Unlimited => {}
                    DispatchBudget::Capped(remaining) => {
                        if **remaining == 0 {
                            break;
                        }
                    }
                    DispatchBudget::Paused => break,
                }
            }
            let next_queued = self.pipeline.iter().find_map(|(&num, sub)| {
                matches!(sub.stage, SubmissionStage::JudgeQueued).then_some(num)
            });
            let Some(number) = next_queued else {
                break;
            };
            if !preflight_enabled && let DispatchBudget::Capped(remaining) = &mut dispatch {
                **remaining -= 1;
            }
            let (agent, files) = {
                let Some(sub) = self.pipeline.get(&number) else {
                    unreachable!("queued judge submission exists");
                };
                (sub.author.agent, sub.files.clone())
            };
            let runtime = self.setup.judge_runtime();
            let snapshot_version = self.commit_version;
            let files_dir = files_directory(&self.setup.run, Some(agent), number);
            let judging = Judging::start(
                &self.setup.run,
                &self.setup.package,
                SubmissionFiles {
                    number,
                    directory: &files_dir,
                    names: &files,
                },
                recheck_enabled,
                &runtime,
            )?;
            let Some(sub) = self.pipeline.get_mut(&number) else {
                unreachable!("queued judge submission exists");
            };
            sub.stage = SubmissionStage::Judging {
                process: judging,
                snapshot_version,
            };
            in_flight_judging += 1;
        }
        Ok(None)
    }

    pub(super) fn result_add(
        &mut self,
        number: u64,
        author: Option<SubmissionAuthor>,
        files: Vec<String>,
        judgment: Judgment,
    ) -> Result<(), String> {
        let agent = author.map(|a| a.agent);
        let judged = Judged {
            number,
            author,
            at: since_epoch().as_secs(),
            files,
            verdict: judgment.verdict,
        };
        assert!(
            !self
                .pipeline
                .values()
                .any(|sub| matches!(sub.stage, SubmissionStage::Rechecking { .. })),
            "no result commits while a serial recheck is running"
        );
        assert!(
            !results::path(&self.setup.run, agent, number).exists(),
            "result {number} is judged once"
        );
        assert!(
            judgment.withdraws.is_empty() || matches!(judged.verdict, Verdict::Valid { .. }),
            "only valid judgments may withdraw earlier results"
        );
        let has_withdrawals = !judgment.withdraws.is_empty();
        results::write_pending_result_spend(&self.setup.run, number, judgment.spend_dollars)?;
        judged.write_with_pending_withdraws(&self.setup.run, &judgment.withdraws)?;
        let mut withdrawn_events = Vec::new();
        let mut withdrawn_owners = Vec::new();
        for withdrawn in judgment.withdraws {
            let Some(result) = self
                .results
                .iter_mut()
                .find(|result| result.number == withdrawn)
            else {
                unreachable!("a withdrawn result was checked to exist");
            };
            let Verdict::Valid { score, notes } = &result.verdict else {
                unreachable!("a withdrawn result was checked to be valid");
            };
            result.verdict = Verdict::Withdrawn {
                score: score.clone(),
                notes: notes.clone(),
                withdrawn_by: number,
            };
            result.write(&self.setup.run)?;
            withdrawn_events.push((withdrawn, result.agent()));
            if let Some(owner_author) = result.author {
                withdrawn_owners.push(owner_author);
            }
        }
        if has_withdrawals {
            judged.write(&self.setup.run)?;
        }
        if let Some(judge_spend_dollars) = judgment.spend_dollars {
            assert!(
                judge_spend_dollars.is_finite() && judge_spend_dollars >= 0.0,
                "validated judgment spend_dollars must be finite and non-negative"
            );
        }
        let event = RunEvent::from_judged(&judged, judgment.spend_dollars);
        self.journal.event(&event)?;
        let added = self.results.len();
        self.results.push(judged);
        if matches!(self.results[added].verdict, Verdict::Valid { .. }) {
            let Some(next_version) = self.commit_version.checked_add(1) else {
                unreachable!("commit version counter does not overflow");
            };
            self.commit_version = next_version;
            let previous_version = self.result_commit_versions.insert(number, next_version);
            assert!(
                previous_version.is_none(),
                "result {number} is recorded in commit_versions once"
            );
            for &(withdrawn, _) in &withdrawn_events {
                self.withdrawal_commit_versions.push(CommittedWithdrawal {
                    commit_version: next_version,
                    number: withdrawn,
                    withdrawn_by: number,
                });
            }
        }
        for (withdrawn, withdrawn_agent) in withdrawn_events {
            self.journal.event(&RunEvent::Withdrawn {
                number: withdrawn,
                agent: withdrawn_agent,
                withdrawn_by: number,
            })?;
        }
        results::clear_pending_result_spend(&self.setup.run, number);
        self.standing_refresh()?;
        if let Some(sub_author) = author {
            let author_agent = sub_author.agent;
            let sub_leg = sub_author.leg;
            let sub_leg_number = sub_author.leg_number;
            let text = match &self.results[added].verdict {
                Verdict::Valid { score, notes } => {
                    let Ok(notes_json) = serde_json::to_string(notes) else {
                        unreachable!("a string serializes");
                    };
                    let is_top = if self.setup.config.isolated {
                        results::frontier(
                            self.results.iter().filter(|result| {
                                result.author.is_none()
                                    || (result.agent() == Some(author_agent)
                                        && result.leg() == Some(sub_leg))
                            }),
                            &self.setup.package.judge.objective,
                        )
                        .iter()
                        .any(|result| result.number == number)
                    } else {
                        match &self.standing {
                            Standing::SingleDirection(held) => *held == Some(number),
                            Standing::ParetoFrontier(numbers) | Standing::Catalog(numbers) => {
                                numbers.contains(&number)
                            }
                        }
                    };
                    let (label, detail) = match score {
                        Score::Measure { measure } => ("record", format!("measure {measure}")),
                        Score::Metrics { metrics } => {
                            ("frontier", results::format_metrics(metrics))
                        }
                        Score::Finding { dedup_key, tags } => {
                            let detail = if tags.is_empty() {
                                format!("dedup_key {dedup_key}")
                            } else {
                                format!("dedup_key {dedup_key}, {}", results::format_tags(tags))
                            };
                            ("finding", detail)
                        }
                    };
                    if is_top {
                        format!(
                            "Submission {sub_leg_number} is valid ({label}): {detail}. Notes: {notes_json}\n"
                        )
                    } else {
                        format!(
                            "Submission {sub_leg_number} is valid: {detail}. Notes: {notes_json}\n"
                        )
                    }
                }
                Verdict::Invalid {
                    failure_reason,
                    notes,
                } => {
                    let Ok(notes_json) = serde_json::to_string(notes) else {
                        unreachable!("a string serializes");
                    };
                    format!(
                        "Submission {sub_leg_number} is invalid ({}). Notes: {notes_json}\n",
                        failure_reason.as_str()
                    )
                }
                Verdict::Withdrawn { .. } | Verdict::Retracted { .. } => {
                    unreachable!("a new judgment is valid or invalid");
                }
            };
            self.deliver_to_agent_if_leg(
                author_agent,
                sub_leg,
                &format!("result-{sub_leg_number}"),
                &text,
            )?;
        }
        for owner in withdrawn_owners {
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
        for (_, sub) in std::mem::take(&mut self.pipeline) {
            match sub.stage {
                SubmissionStage::Rechecking { mut process, .. } => {
                    if let Err(error) = process.kill(&runtime)
                        && first_error.is_none()
                    {
                        first_error = Some(error);
                    }
                }
                SubmissionStage::Preflighting(mut process) => {
                    if let Err(error) = process.kill(&runtime)
                        && first_error.is_none()
                    {
                        first_error = Some(error);
                    }
                }
                SubmissionStage::Judging { mut process, .. } => {
                    if let Err(error) = process.kill(&runtime)
                        && first_error.is_none()
                    {
                        first_error = Some(error);
                    }
                }
                SubmissionStage::Ready(ReadyVerdict::Recheckable { scratch, .. }) => {
                    if let Err(error) = scratch.cleanup()
                        && first_error.is_none()
                    {
                        first_error = Some(error);
                    }
                }
                SubmissionStage::PreflightQueued
                | SubmissionStage::JudgeQueued
                | SubmissionStage::Ready(ReadyVerdict::Final { .. }) => {}
            }
        }
        match first_error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }
}

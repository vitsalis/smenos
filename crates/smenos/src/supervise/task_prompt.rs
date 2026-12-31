use super::{EMPTY_PUBLIC_DIRECTORY_NAME, Setup};
use crate::config::{
    BATON_VARIABLE, BatonMode, CATALOG_FILE_NAME, DEFAULT_CONTINUE_MINUTES_MIN, Direction,
    FRONTIER_FILE_NAME, LEG_SUMMARY_FILE_NAME, Objective, PRIOR_LEGS_FILE_NAME, RECORD_FILE_NAME,
    REJECTED_FILE_NAME, RESULTS_COMMAND, SELF_SETTLED_FILE_NAME, SUBMIT_COMMAND, SandboxMode,
};
use crate::sandbox::{BATON_INSIDE, PACKAGE_INSIDE, SANDBOX_TMP};
use crate::session_dir::{WORK_DIRECTORY_NAME, session_directory};
use std::num::NonZeroUsize;
use std::path::PathBuf;

const BYTES_PER_MIB: u64 = 1024 * 1024;

impl Setup {
    pub(super) fn package_seen(&self) -> PathBuf {
        match self.config.sandbox {
            SandboxMode::Bwrap => PathBuf::from(PACKAGE_INSIDE),
            SandboxMode::Seatbelt => self
                .package
                .public_dir
                .clone()
                .unwrap_or_else(|| self.run.join(EMPTY_PUBLIC_DIRECTORY_NAME)),
            SandboxMode::None => self
                .package
                .public_dir
                .clone()
                .unwrap_or_else(|| self.package.directory.clone()),
        }
    }

    pub(super) fn baton_seen(&self, agent: u32, baton_mode: BatonMode) -> PathBuf {
        match self.config.sandbox {
            SandboxMode::Bwrap => PathBuf::from(BATON_INSIDE),
            SandboxMode::Seatbelt => match baton_mode {
                BatonMode::Observe => self.baton_directory(),
                BatonMode::Seed | BatonMode::Blind => self.leg_baton_directory(agent),
            },
            SandboxMode::None => self.baton_directory(),
        }
    }

    pub(super) fn has_blind_self_settled(&self, baton_mode: BatonMode, current_leg: u64) -> bool {
        baton_mode == BatonMode::Blind
            && matches!(self.package.manifest.objective, Objective::Catalog { .. })
            && current_leg >= 2
    }

    pub(super) fn task(
        &self,
        agent: u32,
        current_leg: u64,
        seeded_line: Option<&str>,
        brief: Option<&str>,
    ) -> Result<String, String> {
        let config = &self.config;
        let run = &self.run;
        let (role_name, baton_mode, _) = self.slot_role_baton_leg(agent)?;
        let submit_fact = format!(
            "- `{SUBMIT_COMMAND} <file>...` sends files to the judge as one submission, prints its number and returns at once (if you already have an unstarted queued submission, it is automatically retracted and replaced); the verdict arrives in your inbox and is listed by `{RESULTS_COMMAND}`."
        );
        let results_fact = format!(
            "- `{RESULTS_COMMAND}` lists your settled submissions from this leg, newest first."
        );
        let end_fact = format!(
            "- Every agent is stopped when the run ends. Every submission whose files `{SUBMIT_COMMAND}` has copied by then and that was not retracted is still judged."
        );
        let work = session_directory(run, agent).join(WORK_DIRECTORY_NAME);
        let work_fact = match config.sandbox {
            SandboxMode::Bwrap => format!(
                "- Commands start in {}. Keep your files there or in {SANDBOX_TMP}.",
                work.display()
            ),
            SandboxMode::Seatbelt => format!(
                "- Commands start in {}. Keep your files there or in $TMPDIR.",
                work.display()
            ),
            SandboxMode::None => format!(
                "- Commands start in {}. Keep your files there.",
                work.display()
            ),
        };
        let package_fact = format!(
            "- The problem package is in {}.",
            self.package_seen().display()
        );
        let min_leg_fraction = config.min_leg_fraction_for_agent(agent);
        let mut facts = vec![package_fact, work_fact, submit_fact, results_fact, end_fact];
        if min_leg_fraction.is_some() {
            facts.push(format!(
                "- Record negative results, counterexamples, and dead-end obstructions in `{LEG_SUMMARY_FILE_NAME}` (up to 32 KiB) inside your working directory; when a leg rotates, `{LEG_SUMMARY_FILE_NAME}` is carried into the next leg of this slot alongside `{PRIOR_LEGS_FILE_NAME}` (your own prior-leg settled verdicts on this slot)."
            ));
        }
        facts.push(if DEFAULT_CONTINUE_MINUTES_MIN >= config.minutes {
            "- A reply without a tool call ends your work: no message tells you to continue."
                .to_owned()
        } else if let Some(floor) = min_leg_fraction {
            let pct = (floor * 100.0).round() as u64;
            format!(
                "- A reply without a tool call pauses your turn: below {pct}% of this leg's context or budget cap your `work/` directory stays intact so you can keep iterating on the same leg; once at or above {pct}% it prompts wrap-up and rotates to a fresh leg, until the last {} min of the run.",
                DEFAULT_CONTINUE_MINUTES_MIN
            )
        } else {
            format!(
                "- A reply without a tool call pauses your turn: after tool calls it prompts wrap-up and rotates to a fresh leg, and repeated idle replies pause this slot, until the last {} min of the run.",
                DEFAULT_CONTINUE_MINUTES_MIN
            )
        });
        if config.sandbox.is_isolated() {
            facts.push(
                "- A job you leave running in the background is stopped when you reply without a tool call."
                    .to_owned(),
            );
        }
        facts.push(
            "- Do not wait for anything: no sleeping, no polling for a judgment or for a file to appear. Work on something else and look again when you need it."
                .to_owned(),
        );
        if baton_mode != BatonMode::Blind {
            let baton_path = self.baton_seen(agent, baton_mode);
            let baton_label = if baton_mode == BatonMode::Seed && config.sandbox.is_isolated() {
                "The leg-start snapshot of the"
            } else {
                "The current"
            };
            let baton_fact = match &self.package.manifest.objective {
                Objective::SingleDirection { .. } => format!(
                    "- {baton_label} record metadata ({RECORD_FILE_NAME}), rejection log ({REJECTED_FILE_NAME}), and winning files are read-only in {} (${BATON_VARIABLE}).",
                    baton_path.display()
                ),
                Objective::ParetoFrontier { .. } => format!(
                    "- {baton_label} non-dominated frontier metadata ({FRONTIER_FILE_NAME}), rejection log ({REJECTED_FILE_NAME}), and entry directories (<id>/) are read-only in {} (${BATON_VARIABLE}).",
                    baton_path.display()
                ),
                Objective::Catalog { .. } => format!(
                    "- {baton_label} catalog of accepted findings ({CATALOG_FILE_NAME}), rejection log ({REJECTED_FILE_NAME}), and entry directories (<id>/) are read-only in {} (${BATON_VARIABLE}). Check key entries in {CATALOG_FILE_NAME} and {{id, code, feedback}} entries in {REJECTED_FILE_NAME} first to avoid duplicate work; inspect an entry directory only when challenging or extending it.",
                    baton_path.display()
                ),
            };
            facts.push(baton_fact);
            if baton_mode == BatonMode::Seed
                && let Some(seeded) = seeded_line
            {
                facts.push(seeded.to_owned());
            }
        } else {
            assert!(
                seeded_line.is_none(),
                "blind slots never carry seeded baton hints"
            );
            if self.has_blind_self_settled(baton_mode, current_leg) {
                let self_baton_path = match config.sandbox {
                    SandboxMode::Bwrap => PathBuf::from(BATON_INSIDE),
                    SandboxMode::Seatbelt | SandboxMode::None => self.leg_baton_directory(agent),
                };
                let hint = match &self.package.manifest.objective {
                    Objective::Catalog { rank: Some(spec) } => {
                        let dir_word = match spec.direction {
                            Direction::Higher => "higher",
                            Direction::Lower => "lower",
                        };
                        format!(
                            "- Your own accepted findings and best scores from earlier legs of this slot ({SELF_SETTLED_FILE_NAME}) are read-only in {} (${BATON_VARIABLE}); avoid resubmitting a key unless your new candidate achieves a {dir_word} score.",
                            self_baton_path.display()
                        )
                    }
                    _ => format!(
                        "- Your own accepted finding keys from earlier legs of this slot ({SELF_SETTLED_FILE_NAME}) are read-only in {} (${BATON_VARIABLE}); avoid resubmitting keys you already settled.",
                        self_baton_path.display()
                    ),
                };
                facts.push(hint);
            }
        }
        let host_cpus = std::thread::available_parallelism()
            .map(NonZeroUsize::get)
            .unwrap_or(1);
        match config.agent_cpus {
            Some(cpus) => {
                facts.push(format!(
                    "- Each agent is allocated {cpus} CPU(s) (machine has {host_cpus} CPUs)."
                ));
            }
            None => {
                facts.push(format!("- The machine has {host_cpus} CPUs."));
            }
        }
        if let Some(bytes) = config.agent_memory_bytes {
            let limit = if bytes >= BYTES_PER_MIB {
                format!("{} MiB of memory ({bytes} bytes)", bytes / BYTES_PER_MIB)
            } else {
                format!("{bytes} bytes of memory")
            };
            facts.push(format!(
                "- Each agent is limited to {limit}; a process that exceeds it is killed."
            ));
        }
        let mut task = self.package.brief.trim_end().to_owned();
        if let Some(role_brief) = self.package.role_briefs.get(role_name) {
            let trimmed_role = role_brief.trim();
            if !trimmed_role.is_empty() {
                task.push_str(&format!("\n\n## Role: {role_name}\n\n{trimmed_role}"));
            }
        }
        task.push_str(&format!("\n\n## Facts\n\n{}\n", facts.join("\n")));
        if let Some(brief) = brief {
            task.push_str("\n## Brief\n\n");
            task.push_str(brief.trim());
            task.push('\n');
        }
        Ok(task)
    }
}

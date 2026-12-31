use super::{Life, STARTING_RECORD_NUMBER, Standing, Supervisor};
use crate::config::{
    BatonMode, CATALOG_DIRECTORY_NAME, CATALOG_FILE_NAME, Direction, FRONTIER_DIRECTORY_NAME,
    FRONTIER_FILE_NAME, Objective, RECORD_FILE_NAME, REJECTED_FILE_NAME, SELF_SETTLED_FILE_NAME,
    directory_create, files_copy,
};
use crate::events::{RunEvent, since_epoch};
use crate::fs_safe::{copy_workspace_tree_nofollow, file_write_atomic, remove_dir_all_safe};
use crate::results::{self, Judged, files_directory};
use crate::session_dir::{
    WORK_DIRECTORY_NAME, session_directory, sync_entry_dir_baton_fs, sync_record_baton_fs,
};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

#[derive(Serialize)]
struct RecordBatonMeta {
    id: u64,
    measure: f64,
}

#[derive(Serialize)]
struct FrontierBatonEntry<'a> {
    id: u64,
    metrics: &'a BTreeMap<String, f64>,
}

#[derive(Serialize)]
struct CatalogBatonEntry<'a> {
    id: u64,
    key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<f64>,
}

#[derive(Serialize)]
struct SelfSettledCatalogEntry<'a> {
    key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    score: Option<f64>,
}

fn sync_record_baton(run: &Path, best: Option<&Judged>) -> Result<(), String> {
    let Some(best) = best else {
        return sync_record_baton_fs(run, None);
    };
    assert!(
        !best.files.iter().any(|name| {
            name.eq_ignore_ascii_case(RECORD_FILE_NAME)
                || name.eq_ignore_ascii_case(REJECTED_FILE_NAME)
        }),
        "single-direction winning files cannot collide with {RECORD_FILE_NAME} or {REJECTED_FILE_NAME}"
    );
    let Some(measure) = best.measure() else {
        unreachable!("the record is valid");
    };
    let kept = files_directory(run, best.agent(), best.number);
    let meta = RecordBatonMeta {
        id: best.number,
        measure,
    };
    let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
        unreachable!("record baton metadata serializes");
    };
    meta_bytes.push(b'\n');
    sync_record_baton_fs(run, Some((&kept, &best.files, &meta_bytes)))
}

fn sync_entry_dir_baton<T: Serialize>(
    run: &Path,
    dir_name: &str,
    file_name: &str,
    meta: &[T],
    entries: &[&Judged],
) -> Result<(), String> {
    let Ok(mut meta_bytes) = serde_json::to_vec_pretty(meta) else {
        unreachable!("{file_name} baton metadata serializes");
    };
    meta_bytes.push(b'\n');
    let disk_entries: Vec<(u64, PathBuf, &[String])> = entries
        .iter()
        .map(|entry| {
            (
                entry.number,
                files_directory(run, entry.agent(), entry.number),
                entry.files.as_slice(),
            )
        })
        .collect();
    sync_entry_dir_baton_fs(run, dir_name, file_name, &meta_bytes, &disk_entries)
}

fn sync_frontier_baton(run: &Path, entries: &[&Judged]) -> Result<(), String> {
    let meta: Vec<FrontierBatonEntry<'_>> = entries
        .iter()
        .map(|entry| {
            let Some(metrics) = entry.metrics() else {
                unreachable!("frontier entry {} has metrics", entry.number);
            };
            FrontierBatonEntry {
                id: entry.number,
                metrics,
            }
        })
        .collect();
    sync_entry_dir_baton(
        run,
        FRONTIER_DIRECTORY_NAME,
        FRONTIER_FILE_NAME,
        &meta,
        entries,
    )
}

fn sync_catalog_baton(run: &Path, entries: &[&Judged]) -> Result<(), String> {
    let meta: Vec<CatalogBatonEntry<'_>> = entries
        .iter()
        .map(|entry| {
            let Some((key, score)) = entry.finding() else {
                unreachable!("catalog entry {} has finding", entry.number);
            };
            CatalogBatonEntry {
                id: entry.number,
                key,
                score,
            }
        })
        .collect();
    sync_entry_dir_baton(
        run,
        CATALOG_DIRECTORY_NAME,
        CATALOG_FILE_NAME,
        &meta,
        entries,
    )
}

impl Supervisor {
    pub(super) fn sync_rejected_json(&self) -> Result<(), String> {
        let baton_dir = self.setup.baton_directory();
        directory_create(&baton_dir)?;
        let entries =
            results::rejected_entries(self.results.iter().filter(|result| match result.baton {
                Some(mode) => mode != BatonMode::Blind,
                None => match result.agent() {
                    None => true,
                    Some(agent) => self.slot_baton_mode(agent) != BatonMode::Blind,
                },
            }));
        let Ok(mut bytes) = serde_json::to_vec_pretty(&entries) else {
            unreachable!("rejected entries serialize to JSON");
        };
        bytes.push(b'\n');
        file_write_atomic(&baton_dir.join(REJECTED_FILE_NAME), &bytes)
    }

    fn on_baton_moved(&mut self, at: u64, spend_at_move: f64) {
        self.baton_move_generation = self.baton_move_generation.saturating_add(1);
        self.last_move_active_secs = Some(
            self.prior_active_seconds
                .saturating_add(at.saturating_sub(self.part_start_at)),
        );
        self.spend_at_last_move = spend_at_move;
        for idx in 0..self.agents.len() {
            let number = self.agents[idx].number;
            if self.slot_baton_mode(number) != BatonMode::Blind {
                self.agents[idx].leg.quiesced_idle = false;
                self.agents[idx].zero_sub_completed_streak = 0;
                if let Life::WaitingContinue { after } = &mut self.agents[idx].life {
                    *after = Instant::now();
                }
            }
        }
    }

    pub(super) fn sync_baton_disk(&self) -> Result<(), String> {
        match &self.setup.package.manifest.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => {
                let best = results::record(&self.results, *direction, *min_delta);
                sync_record_baton(&self.setup.run, best)?;
            }
            Objective::ParetoFrontier { .. } => {
                let entries =
                    results::frontier(&self.results, &self.setup.package.manifest.objective);
                sync_frontier_baton(&self.setup.run, &entries)?;
            }
            Objective::Catalog { .. } => {
                let entries =
                    results::frontier(&self.results, &self.setup.package.manifest.objective);
                sync_catalog_baton(&self.setup.run, &entries)?;
            }
        }
        self.sync_rejected_json()
    }

    pub(super) fn standing_refresh(&mut self) -> Result<(), String> {
        match &self.setup.package.manifest.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => self.record_refresh(*direction, *min_delta),
            Objective::ParetoFrontier { .. } => self.entry_list_refresh(false),
            Objective::Catalog { .. } => self.entry_list_refresh(true),
        }
    }

    fn entry_list_refresh(&mut self, is_catalog: bool) -> Result<(), String> {
        let entries = results::frontier(&self.results, &self.setup.package.manifest.objective);
        let next_numbers: Vec<u64> = entries.iter().map(|result| result.number).collect();
        let previous = match (is_catalog, &mut self.standing) {
            (true, Standing::Catalog(previous)) | (false, Standing::ParetoFrontier(previous)) => {
                previous
            }
            _ => unreachable!("objective matches standing"),
        };
        if *previous == next_numbers {
            return Ok(());
        }
        let is_initial_baseline =
            previous.is_empty() && next_numbers.as_slice() == [STARTING_RECORD_NUMBER];
        *previous = next_numbers.clone();
        if is_catalog {
            sync_catalog_baton(&self.setup.run, &entries)?;
        } else {
            sync_frontier_baton(&self.setup.run, &entries)?;
        }
        self.sync_rejected_json()?;
        let spend = self.spend()?;
        let at = since_epoch().as_secs();
        let event = if is_catalog {
            RunEvent::Catalog {
                numbers: next_numbers,
                spend_dollars: Some(spend),
            }
        } else {
            RunEvent::Frontier {
                numbers: next_numbers,
                spend_dollars: Some(spend),
            }
        };
        self.journal.event_at(&event, at)?;
        if !is_initial_baseline {
            self.on_baton_moved(at, spend);
        }
        Ok(())
    }

    fn record_refresh(
        &mut self,
        direction: Direction,
        min_delta: Option<f64>,
    ) -> Result<(), String> {
        let best = results::record(&self.results, direction, min_delta);
        let Standing::SingleDirection(current) = self.standing else {
            unreachable!("objective matches standing");
        };
        let best_info = best.map(|best| {
            let Some(measure) = best.measure() else {
                unreachable!("the record is valid");
            };
            (best.number, best.agent(), measure)
        });
        if current == best_info.map(|(number, _, _)| number) {
            return Ok(());
        }
        sync_record_baton(&self.setup.run, best)?;
        self.sync_rejected_json()?;
        let spend = self.spend()?;
        let at = since_epoch().as_secs();
        let Some((best_number, best_agent, measure)) = best_info else {
            self.standing = Standing::SingleDirection(None);
            self.journal.event_at(
                &RunEvent::RecordNone {
                    spend_dollars: Some(spend),
                },
                at,
            )?;
            self.on_baton_moved(at, spend);
            return Ok(());
        };
        let is_initial_baseline =
            current.is_none() && best_number == STARTING_RECORD_NUMBER && best_agent.is_none();
        self.standing = Standing::SingleDirection(Some(best_number));
        self.journal.event_at(
            &RunEvent::Record {
                number: best_number,
                agent: best_agent,
                measure,
                spend_dollars: Some(spend),
            },
            at,
        )?;
        if !is_initial_baseline {
            self.on_baton_moved(at, spend);
        }
        Ok(())
    }

    pub(super) fn sync_slot_leg_baton(
        &mut self,
        index: usize,
        preserve_existing_seed: bool,
    ) -> Result<(), String> {
        let agent = self.agents[index].number;
        let current_leg = self.agents[index].leg.current;
        let (_, baton_mode, _) = self.setup.slot_role_baton_leg(agent)?;
        let slot_dir = self.setup.leg_baton_directory(agent);
        match (
            self.setup.config.sandbox.is_isolated(),
            baton_mode,
            &self.setup.package.manifest.objective,
            current_leg,
        ) {
            (true, BatonMode::Seed, _, _) => {
                if preserve_existing_seed && slot_dir.is_dir() {
                    return Ok(());
                }
                remove_dir_all_safe(&slot_dir)?;
                let host_baton = self.setup.baton_directory();
                if host_baton.exists() {
                    copy_workspace_tree_nofollow(&host_baton, &slot_dir)?;
                } else {
                    directory_create(&slot_dir)?;
                }
            }
            (_, BatonMode::Blind, Objective::Catalog { .. }, leg) if leg >= 2 => {
                remove_dir_all_safe(&slot_dir)?;
                directory_create(&slot_dir)?;
                let own_prior: Vec<Judged> = results::blind_visible_results(&self.results, agent)
                    .into_iter()
                    .filter(|r| r.leg().is_some_and(|l| l < leg))
                    .collect();
                let accepted =
                    results::frontier(&own_prior, &self.setup.package.manifest.objective);
                let entries: Vec<SelfSettledCatalogEntry<'_>> = accepted
                    .iter()
                    .map(|entry| {
                        let Some((key, score)) = entry.finding() else {
                            unreachable!("accepted catalog entry {} has finding", entry.number);
                        };
                        SelfSettledCatalogEntry { key, score }
                    })
                    .collect();
                let Ok(mut bytes) = serde_json::to_vec_pretty(&entries) else {
                    unreachable!("self_settled entries serialize");
                };
                bytes.push(b'\n');
                file_write_atomic(&slot_dir.join(SELF_SETTLED_FILE_NAME), &bytes)?;
            }
            _ => {
                remove_dir_all_safe(&slot_dir)?;
            }
        }
        Ok(())
    }

    pub(super) fn preview_seeded_line(&self, agent: u32, new_leg: u64) -> Option<String> {
        let Ok((_, baton_mode, _)) = self.setup.slot_role_baton_leg(agent) else {
            return None;
        };
        if baton_mode != BatonMode::Seed {
            return None;
        }
        match &self.setup.package.manifest.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => {
                let best = results::record(&self.results, *direction, *min_delta)?;
                if best.files.is_empty() {
                    return None;
                }
                let Some(measure) = best.measure() else {
                    unreachable!(
                        "valid single-direction record {} has a measure",
                        best.number
                    );
                };
                Some(format!(
                    "- Your working directory was seeded with the current record files (measure: {measure})."
                ))
            }
            Objective::ParetoFrontier { .. } => {
                let ordered = results::frontier_by_crowding(
                    &self.results,
                    &self.setup.package.manifest.objective,
                );
                if ordered.is_empty() {
                    return None;
                }
                let pick = ((agent as usize - 1) + (new_leg as usize - 1)) % ordered.len();
                let chosen = ordered[pick];
                if chosen.files.is_empty() {
                    return None;
                }
                let Some(metrics) = chosen.metrics() else {
                    unreachable!("valid frontier result {} has metrics", chosen.number);
                };
                let formatted = results::format_metrics(metrics);
                Some(format!(
                    "- Your working directory was seeded with the files of frontier entry {} ({formatted}).",
                    chosen.number
                ))
            }
            Objective::Catalog { .. } => {
                unreachable!("catalog objective rejects baton mode \"seed\"")
            }
        }
    }

    pub(super) fn seed_leg_workspace(&mut self, index: usize) -> Result<(), String> {
        self.sync_slot_leg_baton(index, false)?;
        let agent = self.agents[index].number;
        let new_leg = self.agents[index].leg.current;
        let (_, baton_mode, _) = self.setup.slot_role_baton_leg(agent)?;
        let work_dir = session_directory(&self.setup.run, agent).join(WORK_DIRECTORY_NAME);
        if !self.setup.use_workspace_overlay
            && let Some(ws) = &self.setup.package.workspace_dir
        {
            copy_workspace_tree_nofollow(ws, &work_dir)?;
        }
        self.agents[index].leg.seeded_line = None;
        if baton_mode != BatonMode::Seed {
            return Ok(());
        }
        match &self.setup.package.manifest.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => {
                if let Some(best) = results::record(&self.results, *direction, *min_delta) {
                    let Some(measure) = best.measure() else {
                        unreachable!(
                            "valid single-direction record {} has a measure",
                            best.number
                        );
                    };
                    if !best.files.is_empty() {
                        files_copy(
                            &files_directory(&self.setup.run, best.agent(), best.number),
                            &best.files,
                            &work_dir,
                        )?;
                        self.agents[index].leg.seeded_line = Some(format!(
                            "- Your working directory was seeded with the current record files (measure: {measure})."
                        ));
                    }
                }
            }
            Objective::ParetoFrontier { .. } => {
                let ordered = results::frontier_by_crowding(
                    &self.results,
                    &self.setup.package.manifest.objective,
                );
                if !ordered.is_empty() {
                    let pick = ((agent as usize - 1) + (new_leg as usize - 1)) % ordered.len();
                    let chosen = ordered[pick];
                    let Some(metrics) = chosen.metrics() else {
                        unreachable!("valid frontier result {} has metrics", chosen.number);
                    };
                    let formatted = results::format_metrics(metrics);
                    if !chosen.files.is_empty() {
                        files_copy(
                            &files_directory(&self.setup.run, chosen.agent(), chosen.number),
                            &chosen.files,
                            &work_dir,
                        )?;
                        self.agents[index].leg.seeded_line = Some(format!(
                            "- Your working directory was seeded with the files of frontier entry {} ({formatted}).",
                            chosen.number
                        ));
                    }
                }
            }
            Objective::Catalog { .. } => {
                unreachable!("catalog objective rejects baton mode \"seed\"")
            }
        }
        Ok(())
    }
}

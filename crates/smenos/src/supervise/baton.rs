use super::{Standing, Supervisor, WORK_DIRECTORY_NAME};
use crate::config::{
    BatonMode, CATALOG_DIRECTORY_NAME, CATALOG_FILE_NAME, Direction, FRONTIER_DIRECTORY_NAME,
    FRONTIER_FILE_NAME, Objective, RECORD_FILE_NAME, REJECTED_FILE_NAME, directory_create,
    file_write_atomic, files_copy,
};
use crate::events::{RunEvent, since_epoch};
use crate::fs_safe::copy_workspace_tree_nofollow;
use crate::results::{self, Judged, files_directory};
use crate::session_dir::{session_directory, sync_entry_dir_baton_fs, sync_record_baton_fs};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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

fn sync_record_baton(run: &Path, best: Option<&Judged>) -> Result<(), String> {
    let Some(best) = best else {
        return sync_record_baton_fs(run, None);
    };
    assert!(
        !best
            .files
            .iter()
            .any(|name| name == RECORD_FILE_NAME || name == REJECTED_FILE_NAME),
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

fn collect_baton_entries<'a>(
    run: &Path,
    entries: &[&'a Judged],
) -> Vec<(u64, PathBuf, &'a [String])> {
    entries
        .iter()
        .map(|entry| {
            (
                entry.number,
                files_directory(run, entry.agent(), entry.number),
                entry.files.as_slice(),
            )
        })
        .collect()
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
    let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
        unreachable!("frontier baton metadata serializes");
    };
    meta_bytes.push(b'\n');
    let disk_entries = collect_baton_entries(run, entries);
    sync_entry_dir_baton_fs(
        run,
        FRONTIER_DIRECTORY_NAME,
        FRONTIER_FILE_NAME,
        &meta_bytes,
        &disk_entries,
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
    let Ok(mut meta_bytes) = serde_json::to_vec_pretty(&meta) else {
        unreachable!("catalog baton metadata serializes");
    };
    meta_bytes.push(b'\n');
    let disk_entries = collect_baton_entries(run, entries);
    sync_entry_dir_baton_fs(
        run,
        CATALOG_DIRECTORY_NAME,
        CATALOG_FILE_NAME,
        &meta_bytes,
        &disk_entries,
    )
}

impl Supervisor {
    pub(super) fn sync_rejected_json(&self) -> Result<(), String> {
        let baton_dir = self.setup.baton_directory();
        directory_create(&baton_dir)?;
        let non_blind: Vec<Judged> = self
            .results
            .iter()
            .filter(|result| match result.baton {
                Some(mode) => mode != BatonMode::Blind,
                None => match result.agent() {
                    None => true,
                    Some(agent) => self.slot_baton_mode(agent) != BatonMode::Blind,
                },
            })
            .cloned()
            .collect();
        let entries = results::rejected_entries(&non_blind);
        let Ok(mut bytes) = serde_json::to_vec_pretty(&entries) else {
            unreachable!("rejected entries serialize to JSON");
        };
        bytes.push(b'\n');
        file_write_atomic(&baton_dir.join(REJECTED_FILE_NAME), &bytes)
    }

    fn on_baton_moved(&mut self, at: u64, spend_at_move: f64) {
        self.last_move_active_secs = Some(
            self.prior_active_seconds
                .saturating_add(at.saturating_sub(self.part_start_at)),
        );
        self.spend_at_last_move = spend_at_move;
        for idx in 0..self.agents.len() {
            let number = self.agents[idx].number;
            if self.slot_baton_mode(number) != BatonMode::Blind {
                self.agents[idx].leg.quiesced_idle = false;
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
            Objective::ParetoFrontier { .. } => self.frontier_refresh(),
            Objective::Catalog { .. } => self.catalog_refresh(),
        }
    }

    fn catalog_refresh(&mut self) -> Result<(), String> {
        let entries = results::frontier(&self.results, &self.setup.package.manifest.objective);
        let next_catalog: Vec<u64> = entries.iter().map(|result| result.number).collect();
        let has_agent_move = entries.is_empty() || entries.iter().any(|r| r.agent().is_some());
        let Standing::Catalog(previous) = &mut self.standing else {
            unreachable!("objective matches standing");
        };
        if *previous == next_catalog {
            return Ok(());
        }
        *previous = next_catalog.clone();
        sync_catalog_baton(&self.setup.run, &entries)?;
        self.sync_rejected_json()?;
        let spend = self.spend()?;
        let at = since_epoch().as_secs();
        self.journal.event_at(
            &RunEvent::Catalog {
                numbers: next_catalog,
                spend_dollars: Some(spend),
            },
            at,
        )?;
        if has_agent_move {
            self.on_baton_moved(at, spend);
        }
        Ok(())
    }

    fn frontier_refresh(&mut self) -> Result<(), String> {
        let entries = results::frontier(&self.results, &self.setup.package.manifest.objective);
        let next_frontier: Vec<u64> = entries.iter().map(|result| result.number).collect();
        let has_agent_move = entries.is_empty() || entries.iter().any(|r| r.agent().is_some());
        let Standing::ParetoFrontier(previous) = &mut self.standing else {
            unreachable!("objective matches standing");
        };
        if *previous == next_frontier {
            return Ok(());
        }
        *previous = next_frontier.clone();
        sync_frontier_baton(&self.setup.run, &entries)?;
        self.sync_rejected_json()?;
        let spend = self.spend()?;
        let at = since_epoch().as_secs();
        self.journal.event_at(
            &RunEvent::Frontier {
                numbers: next_frontier,
                spend_dollars: Some(spend),
            },
            at,
        )?;
        if has_agent_move {
            self.on_baton_moved(at, spend);
        }
        Ok(())
    }

    fn record_refresh(
        &mut self,
        direction: Direction,
        min_delta: Option<f64>,
    ) -> Result<(), String> {
        let best = results::record(&self.results, direction, min_delta).cloned();
        let Standing::SingleDirection(current) = self.standing else {
            unreachable!("objective matches standing");
        };
        if current == best.as_ref().map(|best| best.number) {
            return Ok(());
        }
        sync_record_baton(&self.setup.run, best.as_ref())?;
        self.sync_rejected_json()?;
        let spend = self.spend()?;
        let at = since_epoch().as_secs();
        let Some(best) = best else {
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
        let Some(measure) = best.measure() else {
            unreachable!("the record is valid");
        };
        self.standing = Standing::SingleDirection(Some(best.number));
        self.journal.event_at(
            &RunEvent::Record {
                number: best.number,
                agent: best.agent(),
                measure,
                spend_dollars: Some(spend),
            },
            at,
        )?;
        if best.agent().is_some() {
            self.on_baton_moved(at, spend);
        }
        Ok(())
    }

    pub(super) fn seed_leg_workspace(&mut self, index: usize) -> Result<(), String> {
        let agent = self.agents[index].number;
        let new_leg = self.agents[index].leg.current;
        let (_, baton_mode, _) = self.setup.slot_role_baton_leg(agent)?;
        let work_dir = session_directory(&self.setup.run, agent).join(WORK_DIRECTORY_NAME);
        if !self.setup.use_workspace_overlay
            && let Some(ws) = &self.setup.package.workspace_dir
        {
            copy_workspace_tree_nofollow(ws, &work_dir)?;
        }
        self.agents[index].leg.task_hints.seeded_line = None;
        if baton_mode == BatonMode::Blind {
            if matches!(
                self.setup.package.manifest.objective,
                Objective::Catalog { .. }
            ) && new_leg >= 2
            {
                let mut prior_keys: Vec<String> = Vec::new();
                for res in &self.results {
                    if res.agent() == Some(agent)
                        && res.leg().is_some_and(|l| l < new_leg)
                        && let Some((key, _)) = res.finding()
                        && !prior_keys.iter().any(|existing| existing == key)
                    {
                        prior_keys.push(key.to_owned());
                    }
                }
                if !prior_keys.is_empty() {
                    self.agents[index].leg.task_hints.seeded_line = Some(format!(
                        "- Earlier legs of your slot already settled valid findings for key(s): {}; focus on distinct findings.",
                        prior_keys.join(", ")
                    ));
                }
            }
            return Ok(());
        }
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
                    let names: Vec<String> = best
                        .files
                        .iter()
                        .filter(|name| {
                            name.as_str() != RECORD_FILE_NAME && name.as_str() != REJECTED_FILE_NAME
                        })
                        .cloned()
                        .collect();
                    if !names.is_empty() {
                        files_copy(
                            &files_directory(&self.setup.run, best.agent(), best.number),
                            &names,
                            &work_dir,
                        )?;
                        self.agents[index].leg.task_hints.seeded_line = Some(format!(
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
                    let names: Vec<String> = chosen
                        .files
                        .iter()
                        .filter(|name| {
                            name.as_str() != FRONTIER_FILE_NAME
                                && name.as_str() != REJECTED_FILE_NAME
                        })
                        .cloned()
                        .collect();
                    if !names.is_empty() {
                        files_copy(
                            &files_directory(&self.setup.run, chosen.agent(), chosen.number),
                            &names,
                            &work_dir,
                        )?;
                        self.agents[index].leg.task_hints.seeded_line = Some(format!(
                            "- Your working directory was seeded with the files of frontier entry {} ({formatted}).",
                            chosen.number
                        ));
                    }
                }
            }
            Objective::Catalog { .. } => {}
        }
        Ok(())
    }
}

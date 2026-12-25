use super::{STARTING_RECORD_NUMBER, Standing, Supervisor, WORK_DIRECTORY_NAME};
use crate::config::{
    CATALOG_DIRECTORY_NAME, CATALOG_FILE_NAME, Direction, FRONTIER_DIRECTORY_NAME,
    FRONTIER_FILE_NAME, Objective, RECORD_FILE_NAME, files_copy,
};
use crate::events::{RunEvent, since_epoch};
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
    dedup_key: &'a str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    tags: &'a BTreeMap<String, String>,
}

fn sync_record_baton(run: &Path, best: Option<&Judged>) -> Result<(), String> {
    let Some(best) = best else {
        return sync_record_baton_fs(run, None);
    };
    assert!(
        !best.files.iter().any(|name| name == RECORD_FILE_NAME),
        "single-direction winning files cannot collide with {RECORD_FILE_NAME}"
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
            let Some((dedup_key, tags)) = entry.finding() else {
                unreachable!("catalog entry {} has finding", entry.number);
            };
            CatalogBatonEntry {
                id: entry.number,
                dedup_key,
                tags,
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
    pub(super) fn sync_baton_disk(&self) -> Result<(), String> {
        match &self.setup.package.judge.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => {
                let best = results::record(&self.results, *direction, *min_delta);
                sync_record_baton(&self.setup.run, best)
            }
            Objective::ParetoFrontier { .. } => {
                let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
                sync_frontier_baton(&self.setup.run, &entries)
            }
            Objective::Catalog => {
                let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
                sync_catalog_baton(&self.setup.run, &entries)
            }
        }
    }

    pub(super) fn standing_refresh(&mut self) -> Result<(), String> {
        match &self.setup.package.judge.objective {
            Objective::SingleDirection {
                direction,
                min_delta,
            } => self.record_refresh(*direction, *min_delta),
            Objective::ParetoFrontier { .. } => self.frontier_refresh(),
            Objective::Catalog => self.catalog_refresh(),
        }
    }

    fn catalog_refresh(&mut self) -> Result<(), String> {
        let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
        let next_catalog: Vec<u64> = entries.iter().map(|result| result.number).collect();
        let Standing::Catalog(previous) = &mut self.standing else {
            unreachable!("objective matches standing");
        };
        if *previous == next_catalog {
            return Ok(());
        }
        *previous = next_catalog.clone();
        sync_catalog_baton(&self.setup.run, &entries)?;
        let at = since_epoch().as_secs();
        self.journal.event_at(
            &RunEvent::Catalog {
                numbers: next_catalog,
            },
            at,
        )
    }

    fn frontier_refresh(&mut self) -> Result<(), String> {
        let entries = results::frontier(&self.results, &self.setup.package.judge.objective);
        let next_frontier: Vec<u64> = entries.iter().map(|result| result.number).collect();
        let Standing::ParetoFrontier(previous) = &mut self.standing else {
            unreachable!("objective matches standing");
        };
        if *previous == next_frontier {
            return Ok(());
        }
        *previous = next_frontier.clone();
        sync_frontier_baton(&self.setup.run, &entries)?;
        let at = since_epoch().as_secs();
        self.journal.event_at(
            &RunEvent::Frontier {
                numbers: next_frontier,
            },
            at,
        )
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
        let Some(best) = best else {
            self.standing = Standing::SingleDirection(None);
            let at = since_epoch().as_secs();
            return self.journal.event_at(&RunEvent::RecordNone, at);
        };
        let Some(measure) = best.measure() else {
            unreachable!("the record is valid");
        };
        self.standing = Standing::SingleDirection(Some(best.number));
        let at = since_epoch().as_secs();
        self.journal.event_at(
            &RunEvent::Record {
                number: best.number,
                agent: best.agent(),
                measure,
            },
            at,
        )
    }

    pub(super) fn seed_leg_workspace(&mut self, index: usize) -> Result<(), String> {
        let agent = self.agents[index].number;
        let new_leg = self.agents[index].leg.current;
        let work_dir = session_directory(&self.setup.run, agent).join(WORK_DIRECTORY_NAME);
        if self.setup.config.isolated {
            if let Some(seed) = self.results.iter().find(|result| {
                result.number == STARTING_RECORD_NUMBER
                    && result.author.is_none()
                    && result.is_valid()
            }) {
                let names: Vec<String> = seed
                    .files
                    .iter()
                    .filter(|name| {
                        !matches!(
                            self.setup.package.judge.objective,
                            Objective::SingleDirection { .. }
                        ) || name.as_str() != RECORD_FILE_NAME
                    })
                    .cloned()
                    .collect();
                if !names.is_empty() {
                    files_copy(
                        &files_directory(&self.setup.run, None, STARTING_RECORD_NUMBER),
                        &names,
                        &work_dir,
                    )?;
                    match &self.setup.package.judge.objective {
                        Objective::SingleDirection { .. } => {
                            let Some(measure) = seed.measure() else {
                                unreachable!(
                                    "valid single-direction starting record has a measure"
                                );
                            };
                            self.agents[index].leg.task_hints.seeded_line = Some(format!(
                                "- Your working directory was seeded with the starting record files (measure: {measure})."
                            ));
                        }
                        Objective::ParetoFrontier { .. } => {
                            let Some(metrics) = seed.metrics() else {
                                unreachable!("valid pareto-frontier starting record has metrics");
                            };
                            let formatted = results::format_metrics(metrics);
                            self.agents[index].leg.task_hints.seeded_line = Some(format!(
                                "- Your working directory was seeded with the starting record files ({formatted})."
                            ));
                        }
                        Objective::Catalog => {}
                    }
                }
            }
            return Ok(());
        }
        match &self.setup.package.judge.objective {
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
                        .filter(|name| name.as_str() != RECORD_FILE_NAME)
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
                    &self.setup.package.judge.objective,
                );
                if !ordered.is_empty() {
                    let pick = ((agent as usize - 1) + (new_leg as usize - 1)) % ordered.len();
                    let chosen = ordered[pick];
                    let Some(metrics) = chosen.metrics() else {
                        unreachable!("valid frontier result {} has metrics", chosen.number);
                    };
                    let formatted = results::format_metrics(metrics);
                    files_copy(
                        &files_directory(&self.setup.run, chosen.agent(), chosen.number),
                        &chosen.files,
                        &work_dir,
                    )?;
                    self.agents[index].leg.task_hints.seeded_line = Some(format!(
                        "- Your working directory was seeded with the files of frontier entry {} ({formatted}).",
                        chosen.number
                    ));
                }
            }
            Objective::Catalog => {}
        }
        Ok(())
    }
}

use std::fs::OpenOptions;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use rustc_hash::FxHashMap;
use serde::Serialize;

use crate::error::{PrevisError, Result};
use crate::generation::write_json;
use crate::jobs::{LocalJobs, StageJobs};
use crate::metadata::{CellMetadata, CellStamps, Xcri, stamped_cells, write_patched_plugin};
use crate::plugin::Plugin;
use crate::precombine_stage::{self, CellResources, ExteriorRows, IndexReport, IndexResources, PrecombineReport, PrecombineRequest};

#[derive(Default, Serialize)]
pub struct Summary {
    pub cells: usize,
    pub groups: usize,
    pub excluded_references: usize,
    pub patched_cells: usize,
    pub cleared_cells: usize,
    pub skipped_unsupported: usize,
    pub skipped_invalid: Vec<String>,
    pub report_path: PathBuf,
    pub timing_path: PathBuf,
    pub index: Option<IndexReport>,
}

#[derive(Default, Serialize)]
struct Timing {
    generate_seconds: f64,
    generation: precombine_stage::GenerationTiming,
    report_seconds: f64,
    collect_metadata_seconds: f64,
    stamp_seconds: f64,
    index_seconds: f64,
    total_seconds: f64,
}

pub struct PreparedPrecombines {
    plugin: PathBuf,
    /// The target the stage read; opened again from `plugin` when absent.
    source: Option<Plugin>,
    data_dir: PathBuf,
    exteriors: ExteriorRows,
    cells: FxHashMap<u32, CellMetadata>,
    summary: Summary,
    timing: Timing,
    started: Instant,
    resources: IndexResources,
}

/// Where a stage writes its stamped copy of `plugin` (`<plugin>.<stage>.tmp`, beside it): file-backed,
/// so the next reader maps it instead of holding the plugin in memory.
pub fn stamped_copy(plugin: &Path, stage: &str) -> PathBuf {
    let mut name = plugin.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{stage}.tmp"));
    plugin.with_file_name(name)
}

pub struct PrecombinePatch {
    pub summary: Summary,
    pub resources: IndexResources,
    pub stamps: CellStamps,
    pub source: Plugin,
    /// `source` with the stamps (what previs reads); `None` when nothing was stamped.
    pub stamped: Option<PathBuf>,
}

/// `progress(done, total)` counts target CELLs (see `precombine_stage::generate_with_progress`).
pub fn prepare(
    request: &PrecombineRequest,
    report_path: &Path,
    timing_path: &Path,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<PreparedPrecombines> {
    prepare_with(request, &LocalJobs::new(&request.output_dir).jobs(), report_path, timing_path, progress)
}

pub fn prepare_with(
    request: &PrecombineRequest,
    jobs: &StageJobs,
    report_path: &Path,
    timing_path: &Path,
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<PreparedPrecombines> {
    let started = Instant::now();
    let (report, source) = precombine_stage::generate_with(request, jobs, progress)?;
    let generate_seconds = started.elapsed().as_secs_f64();
    let mut prepared = prepare_report(
        &request.plugin,
        Some(source),
        &request.output_dir,
        report,
        report_path,
        timing_path,
        request.cells.is_none(),
    )?;
    prepared.exteriors = ExteriorRows::from_flags(request.interior_cdx_only, request.single_cdx);
    prepared.started = started;
    prepared.timing.generate_seconds = generate_seconds;
    Ok(prepared)
}

fn prepare_report(
    plugin: &Path,
    source: Option<Plugin>,
    data_dir: &Path,
    report: PrecombineReport,
    report_path: &Path,
    timing_path: &Path,
    clear_stale: bool,
) -> Result<PreparedPrecombines> {
    let started = Instant::now();
    write_json(report_path, &report)?;
    let mut timing = Timing {
        report_seconds: started.elapsed().as_secs_f64(),
        generation: report.timing,
        ..Timing::default()
    };
    let collect_started = Instant::now();
    let mut summary = Summary {
        cells: report.cells.len(),
        report_path: report_path.into(),
        timing_path: timing_path.into(),
        ..Summary::default()
    };
    for skip in report.skipped {
        if skip.unsupported {
            summary.skipped_unsupported += 1;
        } else {
            summary.skipped_invalid.push(skip.reason);
        }
    }
    let mut cells = FxHashMap::default();
    let mut resources = IndexResources { plugin: plugin.into(), data_dir: data_dir.into(), cells: FxHashMap::default() };
    for cell in report.cells {
        summary.groups += cell.groups.len();
        summary.excluded_references += cell.excluded_references.len();
        if let Ok(rows) = cell.resource_rows {
            resources.cells.insert(cell.cell_form_id, CellResources { mesh_ids: cell.xcri.mesh_ids.clone(), rows });
        }
        let metadata = CellMetadata {
            precombine: true,
            xcri: Some(Xcri {
                mesh_ids: cell.xcri.mesh_ids,
                reference_mesh_pairs: cell.xcri.reference_mesh_pairs,
            }),
            ..CellMetadata::default()
        };
        if cells.insert(cell.cell_form_id, metadata).is_some() {
            return Err(PrevisError::invalid(format!(
                "CELL {:08X} is listed twice",
                cell.cell_form_id
            )));
        }
    }
    let source = match source {
        Some(source) => Some(source),
        None if clear_stale => Some(Plugin::open(plugin)?),
        None => None,
    };
    let stale = match (&source, clear_stale) {
        (Some(source), true) => stamped_cells(source)?,
        _ => Vec::new(),
    };
    for id in stale {
        if let std::collections::hash_map::Entry::Vacant(entry) = cells.entry(id) {
            entry.insert(CellMetadata::default());
            summary.cleared_cells += 1;
        }
    }
    timing.collect_metadata_seconds = collect_started.elapsed().as_secs_f64();
    Ok(PreparedPrecombines {
        plugin: plugin.into(),
        source,
        data_dir: data_dir.into(),
        exteriors: ExteriorRows::default(),
        cells,
        summary,
        timing,
        started,
        resources,
    })
}

fn append_index(path: &Path, index: &Option<IndexReport>) -> Result<()> {
    let io = |e| PrevisError::io(path.display().to_string(), e);
    let mut file = OpenOptions::new().write(true).open(path).map_err(io)?;
    // The diagnostic body is already on disk and may be hundreds of MB.
    // Replace only its final object delimiter instead of loading or rewriting it.
    file.seek(SeekFrom::End(-1)).map_err(io)?;
    let mut writer = BufWriter::new(file);
    writer.write_all(b",\n  \"index\": ").map_err(io)?;
    serde_json::to_writer_pretty(&mut writer, index).map_err(|e| io(std::io::Error::other(e)))?;
    writer.write_all(b"\n}").map_err(io)?;
    writer.flush().map_err(io)
}

impl PreparedPrecombines {
    pub fn finalize(self, date: u16) -> Result<Summary> {
        self.finalize_with_resources(date).map(|(summary, _)| summary)
    }

    /// Stamps the plugin file in place and writes the index (standalone tools).
    pub fn finalize_with_resources(mut self, date: u16) -> Result<(Summary, IndexResources)> {
        if !self.cells.is_empty() {
            let started = Instant::now();
            let mut filename = self.plugin.file_name().unwrap().to_os_string();
            filename.push(".precombine.tmp");
            let output = self.plugin.with_file_name(filename);
            {
                let source = match self.source.take() {
                    Some(source) => source,
                    None => Plugin::open(&self.plugin)?,
                };
                self.summary.patched_cells = write_patched_plugin(&source, &output, &self.cells, date)?;
            }
            std::fs::rename(&output, &self.plugin)
                .map_err(|e| PrevisError::io(self.plugin.display().to_string(), e))?;
            self.timing.stamp_seconds = started.elapsed().as_secs_f64();
            self.cells.clear();
            self.cells.shrink_to_fit();
            let started = Instant::now();
            self.summary.index = precombine_stage::write_index_with_resources(&self.plugin, &self.data_dir, self.exteriors, Some(&self.resources))?;
            self.timing.index_seconds = started.elapsed().as_secs_f64();
            self.append_index()?;
        }
        self.write_timing()?;
        Ok((self.summary, self.resources))
    }

    /// The stamps as a patch for the ESM writer; the plugin file is not touched. The stamped
    /// plugin goes to a copy beside it ([`stamped_copy`]), which the index and previs read.
    pub fn finalize_patch(mut self, date: u16) -> Result<PrecombinePatch> {
        let source = match self.source.take() {
            Some(source) => source,
            None => Plugin::open(&self.plugin)?,
        };
        let stamps = CellStamps { cells: std::mem::take(&mut self.cells), date };
        let mut stamped = None;
        if !stamps.cells.is_empty() {
            let started = Instant::now();
            let copy = stamped_copy(&self.plugin, "precombine");
            self.summary.patched_cells = write_patched_plugin(&source, &copy, &stamps.cells, date)?;
            self.timing.stamp_seconds = started.elapsed().as_secs_f64();
            let started = Instant::now();
            let reader = Plugin::open_at(&self.plugin, &copy)?;
            self.summary.index = precombine_stage::write_index_of(&reader, &self.data_dir, self.exteriors, Some(&self.resources))?;
            self.timing.index_seconds = started.elapsed().as_secs_f64();
            self.append_index()?;
            stamped = Some(copy);
        }
        self.write_timing()?;
        Ok(PrecombinePatch { summary: self.summary, resources: self.resources, stamps, source, stamped })
    }

    fn append_index(&mut self) -> Result<()> {
        let started = Instant::now();
        append_index(&self.summary.report_path, &self.summary.index)?;
        self.timing.report_seconds += started.elapsed().as_secs_f64();
        Ok(())
    }

    fn write_timing(&mut self) -> Result<()> {
        self.timing.total_seconds = self.started.elapsed().as_secs_f64();
        write_json(&self.summary.timing_path, &self.timing)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::precombine_stage::{CellSkip, CombinedCell, XcriEntry};

    fn plugin(dir: &Path) -> PathBuf {
        let record = |signature: &[u8; 4], id: u32, payload: &[u8]| {
            let mut data = signature.to_vec();
            data.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            data.extend_from_slice(&0u32.to_le_bytes());
            data.extend_from_slice(&id.to_le_bytes());
            data.extend_from_slice(&[0; 8]);
            data.extend_from_slice(payload);
            data
        };
        let mut data = record(
            b"TES4",
            0,
            b"HEDR\x0c\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        );
        let cells: Vec<_> = (1..=3)
            .flat_map(|id| record(b"CELL", id, b"DATA\x02\x00\x01\x00"))
            .collect();
        data.extend_from_slice(b"GRUP");
        data.extend_from_slice(&((24 + cells.len()) as u32).to_le_bytes());
        data.extend_from_slice(b"CELL");
        data.extend_from_slice(&[0; 12]);
        data.extend(cells);
        let path = dir.join("Test.esp");
        std::fs::write(&path, data).unwrap();
        path
    }

    fn cell(id: u32) -> CombinedCell {
        CombinedCell {
            cell_form_id: id,
            xcri: XcriEntry {
                mesh_ids: vec![],
                reference_mesh_pairs: vec![],
            },
            groups: vec![],
            physics: None,
            excluded_references: vec![],
            resource_rows: Ok(Vec::new()),
        }
    }

    fn report() -> PrecombineReport {
        PrecombineReport {
            plugin_name: "Test.esp".into(),
            csg_relative_path: None,
            csg_sha256: None,
            psg_sha256: None,
            cells: vec![],
            skipped: vec![CellSkip {
                cell_form_id: 3,
                unsupported: false,
                reason: "bad geometry".into(),
            }],
            timing: precombine_stage::GenerationTiming::default(),
        }
    }

    #[test]
    fn duplicates_fail_before_opening_or_modifying_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let mut report = report();
        for _ in 0..2 {
            report.cells.push(CombinedCell {
                cell_form_id: 1,
                xcri: XcriEntry {
                    mesh_ids: vec![],
                    reference_mesh_pairs: vec![],
                },
                groups: vec![],
                physics: None,
                excluded_references: vec![],
                resource_rows: Ok(Vec::new()),
            });
        }
        let error = prepare_report(
            &dir.path().join("missing.esp"),
            None,
            dir.path(),
            report,
            &dir.path().join("report.json"),
            &dir.path().join("timing.json"),
            true,
        )
        .err()
        .unwrap();
        assert!(error.to_string().contains("CELL 00000001 is listed twice"));
    }

    #[test]
    fn stale_cells_clear_and_regenerated_metadata_matches_previous_path() {
        let dir = tempfile::tempdir().unwrap();
        let original = plugin(dir.path());
        let stamped = dir.path().join("Stamped.esp");
        let stale = CellMetadata {
            previs: true,
            precombine: true,
            root_visibility_cell: Some(1),
            previs_reference_ids: vec![4, 5],
            xcri: Some(Xcri {
                mesh_ids: vec![9],
                reference_mesh_pairs: vec![(5, 9)],
            }),
        };
        write_patched_plugin(
            &Plugin::open(&original).unwrap(),
            &stamped,
            &FxHashMap::from_iter([(1, stale.clone()), (2, stale)]),
            1,
        )
        .unwrap();
        let mut report = report();
        report.cells.push(cell(1));
        let prepared = prepare_report(
            &stamped,
            None,
            dir.path(),
            report,
            &dir.path().join("report.json"),
            &dir.path().join("timing.json"),
            true,
        )
        .unwrap();
        let expected = dir.path().join("Expected.esp");
        let metadata = CellMetadata {
            precombine: true,
            xcri: Some(Xcri {
                mesh_ids: vec![],
                reference_mesh_pairs: vec![],
            }),
            ..Default::default()
        };
        write_patched_plugin(
            &Plugin::open(&stamped).unwrap(),
            &expected,
            &FxHashMap::from_iter([(1, metadata), (2, CellMetadata::default())]),
            2,
        )
        .unwrap();
        let result = prepared.finalize(2).unwrap();
        assert_eq!(result.cleared_cells, 1);
        assert_eq!(result.patched_cells, 2);
        assert_eq!(result.skipped_invalid, vec!["bad geometry"]);
        assert_eq!(
            source_vfs::read(stamped).unwrap(),
            source_vfs::read(expected).unwrap()
        );
        let diagnostic: serde_json::Value =
            serde_json::from_reader(source_vfs::open(result.report_path).unwrap()).unwrap();
        assert!(diagnostic.get("index").unwrap().is_null());
    }

    #[test]
    fn empty_generation_and_failed_stamp_preserve_plugin() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = plugin(dir.path());
        let before = source_vfs::read(&plugin).unwrap();
        let path = dir.path().join("report.json");
        let timing = dir.path().join("timing.json");
        let result = prepare_report(&plugin, None, dir.path(), report(), &path, &timing, true)
            .unwrap()
            .finalize(1)
            .unwrap();
        assert_eq!(result.patched_cells, 0);
        assert_eq!(source_vfs::read(&plugin).unwrap(), before);
        let diagnostic: serde_json::Value =
            serde_json::from_reader(source_vfs::open(&path).unwrap()).unwrap();
        assert!(diagnostic.get("index").is_none());
        let mut missing = report();
        missing.cells.push(cell(99));
        assert!(
            prepare_report(&plugin, None, dir.path(), missing, &path, &timing, true)
                .unwrap()
                .finalize(1)
                .is_err()
        );
        assert_eq!(source_vfs::read(&plugin).unwrap(), before);
        assert!(prepare_report(&plugin, None, dir.path(), report(), dir.path(), &timing, true).is_err());
        assert_eq!(source_vfs::read(&plugin).unwrap(), before);
    }

    #[test]
    fn unsupported_resource_metadata_fails_after_the_plugin_is_stamped() {
        let dir = tempfile::tempdir().unwrap();
        let plugin = plugin(dir.path());
        let before = source_vfs::read(&plugin).unwrap();
        let mut report = report();
        let mut generated = cell(1);
        generated.xcri.mesh_ids = vec![7];
        generated.resource_rows = Err(PrevisError::unsupported("texture slot 10 has no verified CDX kind"));
        let mut nif = nif_core_native::model::NifFile::new("fo4");
        use nif_core_native::model::NifValue;
        let shader = nif.add_block("BSLightingShaderProperty", None);
        let textures = nif.add_block("BSShaderTextureSet", None);
        nif.blocks[shader].fields.insert("Texture Set".into(), NifValue::Ref(textures as i32));
        nif.blocks[textures].fields.insert("Num Textures".into(), NifValue::UInt(11));
        nif.blocks[textures].fields.insert("Textures".into(), NifValue::Array((0..11).map(|_| NifValue::String("Texture.dds".into())).collect()));
        let mesh_dir = dir.path().join("Meshes/PreCombined/Test.esp");
        std::fs::create_dir_all(&mesh_dir).unwrap();
        std::fs::write(mesh_dir.join("00000001_00000007_OC.NIF"), nif.to_bytes().unwrap()).unwrap();
        report.cells.push(generated);
        let prepared = prepare_report(&plugin, None, dir.path(), report, &dir.path().join("report.json"), &dir.path().join("timing.json"), true).unwrap();
        let error = prepared.finalize(1).err().unwrap();
        assert!(error.is_unsupported());
        assert_ne!(source_vfs::read(&plugin).unwrap(), before);
        assert!(!dir.path().join("Test.cdx").exists());
    }
}

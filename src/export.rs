use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::ffmpeg::Toolchain;
use crate::model::resolve_media_path;
use crate::presets::ExportPreset;
use crate::render::{RenderOptions, render_project};
use crate::runner::RenderControl;

#[derive(Debug, Clone)]
pub struct ExportReport {
    pub output: PathBuf,
    pub preset: ExportPreset,
    pub duration: f64,
    pub command: String,
    pub graph_bytes: usize,
}

/// GUI and CLI share this function so both produce identical encodes and both
/// enforce the same missing-media and source-protection rules.
pub fn export_project(
    project: &crate::model::Project,
    project_dir: &Path,
    tools: &Toolchain,
    preset: ExportPreset,
    output: &Path,
) -> Result<ExportReport> {
    export_project_with(
        project,
        project_dir,
        tools,
        preset,
        output,
        &RenderControl::new(),
    )
}

/// Like `export_project`, but `control` can cancel the encode (the temporary
/// file is removed and the error downcasts to `runner::Cancelled`) and reports
/// encoded seconds while it runs.
pub fn export_project_with(
    project: &crate::model::Project,
    project_dir: &Path,
    tools: &Toolchain,
    preset: ExportPreset,
    output: &Path,
    control: &RenderControl,
) -> Result<ExportReport> {
    tools.require_encoders()?;

    if project.timeline_duration() <= 0.01 {
        bail!("the timeline is empty; there is nothing to export");
    }

    let missing = project.missing_assets(project_dir);
    if !missing.is_empty() {
        let list = missing
            .iter()
            .map(|asset| {
                format!(
                    "  - {}: {}",
                    asset.name,
                    resolve_media_path(project_dir, asset).display()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        bail!(
            "export blocked: project has missing media. Relink every offline asset and retry.\n{list}"
        );
    }

    if !output
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.eq_ignore_ascii_case("mp4"))
        .unwrap_or(false)
    {
        bail!("export output must be an .mp4 file: {}", output.display());
    }

    let output = if output.is_absolute() {
        output.to_path_buf()
    } else {
        std::env::current_dir()?.join(output)
    };
    guard_source_overwrite(project, project_dir, &output)?;

    let directory = output
        .parent()
        .ok_or_else(|| anyhow::anyhow!("output path has no parent directory"))?;
    std::fs::create_dir_all(directory)
        .with_context(|| format!("could not create output directory {}", directory.display()))?;
    // Re-check after directory creation so symlinks or newly created parent
    // paths containing `..` can never resolve onto a source media file.
    guard_source_overwrite(project, project_dir, &output)?;

    let temp = directory.join(format!(
        ".splice-export-{}-{}.mp4",
        std::process::id(),
        crate::model::new_id("tmp")
    ));

    let options = RenderOptions {
        width: preset.width(),
        height: preset.height(),
        preview: false,
        allow_offline: false,
        level: preset.level().to_string(),
        output: temp.clone(),
        control: control.clone(),
        min_duration: 0.0,
    };

    let result = render_project(project, project_dir, tools, &options);
    let report = match result {
        Ok(report) => report,
        Err(error) => {
            let _ = std::fs::remove_file(&temp);
            return Err(error);
        }
    };

    let size = std::fs::metadata(&temp)
        .with_context(|| format!("export produced no readable file at {}", temp.display()))?
        .len();
    if size == 0 {
        let _ = std::fs::remove_file(&temp);
        bail!("export produced an empty file");
    }

    if let Ok(file) = std::fs::File::open(&temp) {
        let _ = file.sync_all();
    }
    std::fs::rename(&temp, &output).with_context(|| {
        let _ = std::fs::remove_file(&temp);
        format!(
            "could not move completed export into place at {}",
            output.display()
        )
    })?;
    if let Ok(dir) = std::fs::File::open(directory) {
        let _ = dir.sync_all();
    }

    Ok(ExportReport {
        output,
        preset,
        duration: report.duration,
        command: report.command,
        graph_bytes: report.graph_bytes,
    })
}

fn guard_source_overwrite(
    project: &crate::model::Project,
    project_dir: &Path,
    output: &Path,
) -> Result<()> {
    let output_normalized = normalize_existing(output);
    for asset in &project.media {
        let source = resolve_media_path(project_dir, asset);
        let source_normalized = normalize_existing(&source);
        if source_normalized == output_normalized {
            bail!(
                "refusing to export over source media {}; source files are never rewritten",
                source.display()
            );
        }
    }
    Ok(())
}

fn normalize_existing(path: &Path) -> PathBuf {
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return canonical;
    }
    // Collapse `.` and `..` lexically first (so `/proj/new_dir/../clip.mp4`
    // resolves to `/proj/clip.mp4` even before `new_dir` exists), then
    // canonicalize the deepest existing ancestor so symlinks are resolved too.
    let mut lexical = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                lexical.pop();
            }
            other => lexical.push(other.as_os_str()),
        }
    }
    if let Ok(canonical) = std::fs::canonicalize(&lexical) {
        return canonical;
    }
    let mut ancestor = lexical.as_path();
    let mut tail = Vec::new();
    while let Some(name) = ancestor.file_name() {
        tail.push(name.to_os_string());
        let Some(parent) = ancestor.parent() else {
            break;
        };
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            let mut result = canon_parent;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        ancestor = parent;
    }
    lexical
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MediaAsset, MediaKind, Project};

    #[test]
    fn guard_blocks_source_overwrite_through_nonexistent_parent_dotdot() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("clip.mp4");
        std::fs::write(&source, b"original-video").unwrap();
        let mut project = Project::new("p");
        project.media.push(MediaAsset {
            id: "m1".into(),
            name: "clip".into(),
            path: "clip.mp4".into(),
            kind: MediaKind::Video,
            duration: 2.0,
            width: Some(640),
            height: Some(360),
            has_audio: false,
            sample_rate: None,
            channels: None,
        });
        let tricky_output = dir
            .path()
            .join("does-not-exist-yet")
            .join("..")
            .join("clip.mp4");
        assert!(
            guard_source_overwrite(&project, dir.path(), &tricky_output).is_err(),
            "non-existent subdir + .. pointing to source media must be blocked"
        );
    }
}

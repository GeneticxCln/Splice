use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use thiserror::Error;

use crate::model::{
    MediaKind, PROJECT_EXTENSION, PROJECT_FORMAT, PROJECT_VERSION, Project, TrackKind,
    resolve_media_path, stored_media_path,
};

/// Upper bound on a `.splice` file read into memory to guard against OOM on
/// malformed or hostile inputs.
const MAX_PROJECT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum ProjectError {
    #[error(
        "unsupported project version {found}: this build supports version {supported}. The project was written by a newer Splice; refusing to guess its schema."
    )]
    NewerVersion { found: u64, supported: u32 },
    #[error("unsupported project version {found}: no migration from this version is available")]
    UnsupportedVersion { found: u64 },
    #[error("not a Splice project: expected top-level format \"splice-project\", found {found}")]
    WrongFormat { found: String },
    #[error("invalid project: {0}")]
    Invalid(String),
}

#[derive(Debug, Clone)]
pub struct LoadedProject {
    pub project: Project,
    pub path: PathBuf,
}

pub fn load_project(path: &Path) -> Result<LoadedProject> {
    ensure_extension(path)?;
    let absolute = absolute_path(path)?;
    let meta = fs::metadata(&absolute)
        .with_context(|| format!("could not inspect project {}", absolute.display()))?;
    if meta.len() > MAX_PROJECT_BYTES {
        bail!(
            "project {} is too large ({} bytes, limit {} bytes)",
            absolute.display(),
            meta.len(),
            MAX_PROJECT_BYTES
        );
    }
    let bytes = fs::read(&absolute)
        .with_context(|| format!("could not read project {}", absolute.display()))?;
    let text = String::from_utf8(bytes)
        .with_context(|| format!("project {} is not valid UTF-8", absolute.display()))?;
    let value: Value = serde_json::from_str(&text)
        .with_context(|| format!("project {} is not valid JSON", absolute.display()))?;

    let object = value
        .as_object()
        .ok_or_else(|| ProjectError::Invalid("top-level JSON value must be an object".into()))?;

    let format = object
        .get("format")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if format != PROJECT_FORMAT {
        return Err(ProjectError::WrongFormat { found: format }.into());
    }

    let version_value = object
        .get("version")
        .ok_or_else(|| ProjectError::Invalid("missing integer version".into()))?;
    let version = version_value
        .as_u64()
        .ok_or_else(|| ProjectError::Invalid("version must be a non-negative integer".into()))?;

    if version > PROJECT_VERSION as u64 {
        return Err(ProjectError::NewerVersion {
            found: version,
            supported: PROJECT_VERSION,
        }
        .into());
    }
    if version < 1 {
        return Err(ProjectError::UnsupportedVersion { found: version }.into());
    }

    let value = migrate(value, version)?;
    let mut project: Project = serde_json::from_value(value)
        .with_context(|| format!("invalid project schema in {}", absolute.display()))?;

    if project.format != PROJECT_FORMAT {
        return Err(ProjectError::WrongFormat {
            found: project.format,
        }
        .into());
    }
    if project.version != PROJECT_VERSION {
        project.version = PROJECT_VERSION;
    }
    if project.name.trim().is_empty() {
        project.name = absolute
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("Untitled")
            .to_string();
    }
    validate_project(&project)?;

    Ok(LoadedProject {
        project,
        path: absolute,
    })
}

pub fn save_project(
    path: &Path,
    project: &mut Project,
    current_project_dir: Option<&Path>,
) -> Result<()> {
    ensure_extension(path)?;
    let raw_destination = absolute_path(path)?;
    // If saving over an existing symlink, write through to its target so the
    // symlink itself is preserved instead of being replaced with a regular file.
    let destination = if raw_destination
        .symlink_metadata()
        .map(|meta| meta.file_type().is_symlink())
        .unwrap_or(false)
    {
        fs::canonicalize(&raw_destination).unwrap_or(raw_destination)
    } else {
        raw_destination
    };
    let directory = destination
        .parent()
        .ok_or_else(|| anyhow::anyhow!("project path has no parent directory"))?;
    fs::create_dir_all(directory)
        .with_context(|| format!("could not create {}", directory.display()))?;

    let mut staged = project.clone();
    staged.format = PROJECT_FORMAT.to_string();
    staged.version = PROJECT_VERSION;
    validate_project(&staged)?;
    normalize_paths(&mut staged, current_project_dir, directory);

    let serialized = serde_json::to_string_pretty(&staged).context("serialize project")?;

    // Preserve existing permissions on overwrite rather than narrowing to 0600.
    let existing_perms = fs::metadata(&destination)
        .ok()
        .map(|meta| meta.permissions());

    // Same-directory temp file + fsync + atomic rename. A crash can leave the
    // previous project intact, but never a truncated project.
    let mut temp = tempfile::NamedTempFile::new_in(directory)
        .with_context(|| format!("could not create temp file in {}", directory.display()))?;
    if let Some(perms) = existing_perms {
        let _ = fs::set_permissions(temp.path(), perms);
    }
    temp.write_all(serialized.as_bytes())
        .context("write temporary project")?;
    temp.write_all(b"\n").context("write project newline")?;
    temp.as_file_mut().sync_all().context("fsync project")?;
    temp.persist(&destination)
        .map_err(|error| error.error)
        .with_context(|| format!("atomically replace {}", destination.display()))?;
    if let Ok(dir) = fs::File::open(directory) {
        let _ = dir.sync_all();
    }
    *project = staged;
    Ok(())
}

pub fn normalize_paths(
    project: &mut Project,
    current_project_dir: Option<&Path>,
    destination_dir: &Path,
) {
    for asset in &mut project.media {
        let stored = Path::new(&asset.path);
        let absolute = if stored.is_absolute() {
            stored.to_path_buf()
        } else if let Some(current) = current_project_dir {
            current.join(stored)
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(stored)
        };
        asset.path = stored_media_path(destination_dir, &absolute);
    }
}

fn validate_project(project: &Project) -> Result<()> {
    if project.settings.fps == 0 {
        return Err(ProjectError::Invalid("fps must be greater than 0".into()).into());
    }
    if project.settings.width == 0 || project.settings.height == 0 {
        return Err(ProjectError::Invalid("project resolution must be non-zero".into()).into());
    }
    let mut media_kinds: HashMap<&str, MediaKind> = HashMap::new();
    for asset in &project.media {
        if media_kinds.insert(asset.id.as_str(), asset.kind).is_some() {
            return Err(ProjectError::Invalid(format!("duplicate media id {}", asset.id)).into());
        }
        if asset.path.trim().is_empty() {
            return Err(
                ProjectError::Invalid(format!("media {} has an empty path", asset.id)).into(),
            );
        }
        if !asset.duration.is_finite() || asset.duration < 0.0 {
            return Err(ProjectError::Invalid(format!(
                "media {} has an invalid duration",
                asset.id
            ))
            .into());
        }
    }
    let mut track_ids: HashSet<&str> = HashSet::new();
    let mut clip_ids: HashSet<&str> = HashSet::new();
    let mut video_tracks = 0usize;
    for track in &project.tracks {
        if !track_ids.insert(track.id.as_str()) {
            return Err(ProjectError::Invalid(format!("duplicate track id {}", track.id)).into());
        }
        if track.kind == TrackKind::Video {
            video_tracks += 1;
            if video_tracks > 1 {
                return Err(ProjectError::Invalid(
                    "project may contain at most one primary video track".into(),
                )
                .into());
            }
        }
        for clip in &track.clips {
            if !clip_ids.insert(clip.id.as_str()) {
                return Err(ProjectError::Invalid(format!("duplicate clip id {}", clip.id)).into());
            }
            if !clip.in_point.is_finite()
                || clip.in_point < 0.0
                || !clip.out_point.is_finite()
                || clip.out_point <= clip.in_point
                || !clip.duration().is_finite()
                || clip.duration() <= 0.0
            {
                return Err(ProjectError::Invalid(format!(
                    "clip {} has invalid in/out bounds",
                    clip.id
                ))
                .into());
            }
            if !clip.start.is_finite()
                || clip.start < 0.0
                || !(clip.start + clip.duration()).is_finite()
            {
                return Err(ProjectError::Invalid(format!(
                    "clip {} has an invalid timeline start",
                    clip.id
                ))
                .into());
            }
            if clip.title.is_some() && track.kind != TrackKind::Overlay {
                return Err(ProjectError::Invalid(format!(
                    "clip {} is a title on a {:?} track; titles belong on the Overlay track",
                    clip.id, track.kind
                ))
                .into());
            }
            if clip.media_id.is_none() && clip.title.is_none() {
                return Err(ProjectError::Invalid(format!(
                    "clip {} is neither a media clip nor a title",
                    clip.id
                ))
                .into());
            }
            if clip.media_id.is_some() && clip.title.is_some() {
                return Err(ProjectError::Invalid(format!(
                    "clip {} cannot be both a media clip and a title",
                    clip.id
                ))
                .into());
            }
            if let Some(media_id) = clip.media_id.as_deref() {
                let Some(kind) = media_kinds.get(media_id).copied() else {
                    return Err(ProjectError::Invalid(format!(
                        "clip {} references unknown media id {}",
                        clip.id, media_id
                    ))
                    .into());
                };
                let is_audio = kind == MediaKind::Audio;
                if is_audio == track.kind.is_visual() {
                    return Err(ProjectError::Invalid(format!(
                        "clip {} has {:?} media on a {:?} track",
                        clip.id, kind, track.kind
                    ))
                    .into());
                }
            }
            if !clip.audio.volume.is_finite()
                || clip.audio.volume < 0.0
                || !clip.audio.fade_in.is_finite()
                || clip.audio.fade_in < 0.0
                || !clip.audio.fade_out.is_finite()
                || clip.audio.fade_out < 0.0
            {
                return Err(ProjectError::Invalid(format!(
                    "clip {} has invalid audio parameters",
                    clip.id
                ))
                .into());
            }
            if let Some(transition) = &clip.transition
                && (!transition.duration.is_finite() || transition.duration < 0.0)
            {
                return Err(ProjectError::Invalid(format!(
                    "clip {} has an invalid transition duration",
                    clip.id
                ))
                .into());
            }
            for effect in &clip.effects {
                for (key, value) in &effect.params {
                    if !value.is_finite() {
                        return Err(ProjectError::Invalid(format!(
                            "clip {} effect {} parameter {} is not finite",
                            clip.id, effect.id, key
                        ))
                        .into());
                    }
                }
            }
            if let Some(title) = &clip.title {
                if !title.size.is_finite()
                    || title.size <= 0.0
                    || !title.background_opacity.is_finite()
                    || !title.position_x.is_finite()
                    || !title.position_y.is_finite()
                {
                    return Err(ProjectError::Invalid(format!(
                        "clip {} has invalid title properties",
                        clip.id
                    ))
                    .into());
                }
                if let Some(motion) = &title.motion
                    && (!motion.in_duration.is_finite()
                        || motion.in_duration < 0.0
                        || !motion.out_duration.is_finite()
                        || motion.out_duration < 0.0
                        || !motion.distance.is_finite()
                        || motion.distance < 0.0)
                {
                    return Err(ProjectError::Invalid(format!(
                        "clip {} has invalid title motion parameters",
                        clip.id
                    ))
                    .into());
                }
            }
            if let Some(placement) = &clip.placement
                && !placement.is_valid()
            {
                return Err(ProjectError::Invalid(format!(
                    "clip {} has an invalid overlay placement",
                    clip.id
                ))
                .into());
            }
            if !clip.motion.origin.is_finite() || clip.motion.origin < 0.0 {
                return Err(ProjectError::Invalid(format!(
                    "clip {} has an invalid motion origin",
                    clip.id
                ))
                .into());
            }
            if clip.motion.keyframes.len() > 512 {
                return Err(ProjectError::Invalid(format!(
                    "clip {} has too many motion keyframes",
                    clip.id
                ))
                .into());
            }
            for keyframe in &clip.motion.keyframes {
                if !keyframe.time.is_finite() || keyframe.time < 0.0 {
                    return Err(ProjectError::Invalid(format!(
                        "clip {} has an invalid motion keyframe timestamp",
                        clip.id
                    ))
                    .into());
                }
                if !keyframe.scale.is_finite()
                    || !(1.0..=2.0).contains(&keyframe.scale)
                    || !keyframe.pan_x.is_finite()
                    || !keyframe.pan_y.is_finite()
                    || !(-1.0..=1.0).contains(&keyframe.pan_x)
                    || !(-1.0..=1.0).contains(&keyframe.pan_y)
                    || !keyframe.rotation.is_finite()
                    || !(-180.0..=180.0).contains(&keyframe.rotation)
                    || !keyframe.opacity.is_finite()
                    || !(0.0..=1.0).contains(&keyframe.opacity)
                {
                    return Err(ProjectError::Invalid(format!(
                        "clip {} has an invalid motion keyframe value",
                        clip.id
                    ))
                    .into());
                }
            }
        }
    }
    Ok(())
}

fn ensure_extension(path: &Path) -> Result<()> {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if extension.eq_ignore_ascii_case(PROJECT_EXTENSION) => Ok(()),
        _ => bail!(
            "project files must use the .{PROJECT_EXTENSION} extension: {}",
            path.display()
        ),
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Ok(std::env::current_dir()
            .context("current directory is unavailable")?
            .join(path))
    }
}

fn migrate(value: Value, from_version: u64) -> Result<Value> {
    // Version 1 is the locked initial schema. When a schema change lands, add
    // an explicit step here (and document it in docs/PROJECT_FORMAT.md).
    match from_version {
        v if v == PROJECT_VERSION as u64 => Ok(value),
        other => Err(ProjectError::UnsupportedVersion { found: other }.into()),
    }
}

pub fn missing_media_paths(project: &Project, project_dir: &Path) -> Vec<PathBuf> {
    project
        .media
        .iter()
        .filter_map(|asset| {
            let path = resolve_media_path(project_dir, asset);
            if path.is_file() { None } else { Some(path) }
        })
        .collect()
}

/// Used by tests and the demo generator to confirm that the on-disk project is
/// exactly the versioned envelope this build promises.
pub fn project_envelope(project: &Project) -> Value {
    json!({
        "format": project.format,
        "version": project.version,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        AudioParams, Clip, ClipMotion, MediaAsset, MediaKind, Title, Track, default_clip_for,
    };

    #[test]
    fn validate_rejects_non_finite_floats_duplicate_ids_and_dangling_media() {
        let mut project = Project::new("test");
        let asset = MediaAsset {
            id: "m1".into(),
            name: "a".into(),
            path: "a.mp4".into(),
            kind: MediaKind::Video,
            duration: f64::NAN,
            width: Some(640),
            height: Some(360),
            has_audio: false,
            sample_rate: None,
            channels: None,
        };
        project.media.push(asset);
        assert!(
            validate_project(&project).is_err(),
            "NaN media duration must be rejected"
        );

        project.media[0].duration = 5.0;
        let mut c1 = default_clip_for(&project.media[0], 0.0);
        c1.id = "dup".into();
        let mut c2 = default_clip_for(&project.media[0], 5.0);
        c2.id = "dup".into();
        project.primary_video_track_mut().unwrap().clips = vec![c1, c2];
        assert!(
            validate_project(&project).is_err(),
            "duplicate clip id must be rejected"
        );

        project.primary_video_track_mut().unwrap().clips.pop();
        project.primary_video_track_mut().unwrap().clips[0].media_id = Some("missing".into());
        assert!(
            validate_project(&project).is_err(),
            "dangling media_id must be rejected"
        );

        project.primary_video_track_mut().unwrap().clips[0].media_id = Some("m1".into());
        project.primary_video_track_mut().unwrap().clips[0].in_point = -2.0;
        assert!(
            validate_project(&project).is_err(),
            "negative in_point must be rejected"
        );

        project.primary_video_track_mut().unwrap().clips[0].in_point = 0.0;
        project.primary_video_track_mut().unwrap().clips[0].title = Some(Title::opening("Both"));
        assert!(
            validate_project(&project).is_err(),
            "clip with both media_id and title must be rejected"
        );

        // Multiple primary video tracks must be rejected.
        let mut multi = Project::new("multi");
        multi.tracks.push(Track {
            id: "track-video-2".into(),
            name: "Video 2".into(),
            kind: TrackKind::Video,
            muted: false,
            clips: Vec::new(),
        });
        assert!(validate_project(&multi).is_err());

        // Audio clip on video track must be rejected.
        let mut mismatch = Project::new("mismatch");
        let audio = MediaAsset {
            id: "a1".into(),
            name: "a".into(),
            path: "a.wav".into(),
            kind: MediaKind::Audio,
            duration: 3.0,
            width: None,
            height: None,
            has_audio: true,
            sample_rate: Some(48_000),
            channels: Some(2),
        };
        mismatch.media.push(audio.clone());
        mismatch
            .primary_video_track_mut()
            .unwrap()
            .clips
            .push(Clip {
                id: "c-aud".into(),
                name: "a".into(),
                media_id: Some("a1".into()),
                start: 0.0,
                in_point: 0.0,
                out_point: 2.0,
                effects: Vec::new(),
                transition: None,
                audio: AudioParams::default(),
                title: None,
                motion: ClipMotion::default(),
                placement: None,
            });
        assert!(validate_project(&mismatch).is_err());
    }

    #[test]
    fn failed_save_as_does_not_corrupt_in_memory_media_paths() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().expect("dir");
        let sub = dir.path().join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let mut project = Project::new("safe");
        project.media.push(MediaAsset {
            id: "m1".into(),
            name: "a".into(),
            path: "sub/a.mp4".into(),
            kind: MediaKind::Video,
            duration: 2.0,
            width: Some(640),
            height: Some(360),
            has_audio: false,
            sample_rate: None,
            channels: None,
        });
        // Make `sub` read-only so NamedTempFile::new_in fails.
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o555)).unwrap();
        let res = save_project(&sub.join("copy.splice"), &mut project, Some(dir.path()));
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(res.is_err());
        assert_eq!(
            project.media[0].path, "sub/a.mp4",
            "failed save_project must not mutate in-memory media paths"
        );
    }

    #[test]
    fn stored_media_path_preserves_backslashes_and_resolves_symlinked_project_dir() {
        let dir = tempfile::tempdir().expect("dir");
        let real = dir.path().join("real");
        let link = dir.path().join("link");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let media = real.join(r"clip\1.mp4");
        std::fs::write(&media, b"x").unwrap();
        let stored = stored_media_path(&link, &std::fs::canonicalize(&media).unwrap());
        assert_eq!(stored, r"clip\1.mp4");
    }
}

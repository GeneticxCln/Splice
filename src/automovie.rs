use anyhow::{Result, bail};

use crate::edit::reflow_primary_ordered;
use crate::model::{
    AudioParams, Project, Title, Transition, TransitionKind, default_clip_for, new_id,
};

/// Clip names that mark titles AutoMovie generated, so a re-run replaces only
/// those and never a title the user wrote with the same text.
pub const OPENING_CLIP_NAME: &str = "Opening title (AutoMovie)";
pub const CREDITS_CLIP_NAME: &str = "Credits (AutoMovie)";

#[derive(Debug, Clone)]
pub struct AutoMovieOptions {
    pub opening_title: bool,
    pub opening_text: String,
    pub opening_duration: f64,
    pub closing_credits: bool,
    pub closing_text: String,
    pub closing_subtitle: String,
    pub closing_duration: f64,
    pub transition: TransitionKind,
    pub transition_duration: f64,
    pub fit_to_music: bool,
    pub music_media_id: Option<String>,
}

impl Default for AutoMovieOptions {
    fn default() -> Self {
        Self {
            opening_title: true,
            opening_text: String::new(),
            opening_duration: 3.0,
            closing_credits: true,
            closing_text: "THE END".to_string(),
            closing_subtitle: "Edited with Splice".to_string(),
            closing_duration: 3.0,
            transition: TransitionKind::Fade,
            transition_duration: 0.7,
            fit_to_music: true,
            music_media_id: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AutoMovieReport {
    pub clips: usize,
    pub primary_duration: f64,
    pub total_duration: f64,
    pub music: Option<String>,
}

fn name_clip(project: &mut Project, id: &str, name: &str) {
    if let Some((_, clip)) = project.clip_by_id_mut(id) {
        clip.name = name.to_string();
    }
}

/// Turns the current primary sequence into a Movie Maker style auto-movie:
/// opening title, crossfaded scene changes, a closing credit roll and, when a
/// music asset is chosen, a sequence fitted to that track.
pub fn build(project: &mut Project, options: &AutoMovieOptions) -> Result<AutoMovieReport> {
    let clip_count = project
        .primary_video_track()
        .map(|track| track.clips.len())
        .unwrap_or(0);
    if clip_count == 0 {
        bail!("add video or image clips to the timeline before running AutoMovie");
    }

    let music_asset = match options.music_media_id.as_deref() {
        Some(id) => {
            let asset = project
                .media_by_id(id)
                .ok_or_else(|| anyhow::anyhow!("selected music asset no longer exists"))?;
            if asset.kind != crate::model::MediaKind::Audio {
                bail!("AutoMovie music must be an audio asset");
            }
            Some(asset.clone())
        }
        None => None,
    };

    let transition = options.transition;
    let requested_duration = finite_or(options.transition_duration, 0.7).clamp(0.15, 2.0);
    let target_duration = if options.fit_to_music {
        music_asset.as_ref().map(|asset| asset.duration.max(1.0))
    } else {
        None
    };

    // Establish transitions first so the fit calculation knows their overlap.
    {
        let track = project
            .primary_video_track_mut()
            .ok_or_else(|| anyhow::anyhow!("project has no primary video track"))?;
        track.clips.sort_by(|a, b| a.start.total_cmp(&b.start));
        for (index, clip) in track.clips.iter_mut().enumerate() {
            if index == 0 {
                clip.transition = None;
            } else {
                clip.transition = Some(Transition {
                    kind: transition,
                    duration: requested_duration.min(clip.duration() * 0.45).max(0.05),
                });
            }
        }
    }

    if let Some(target) = target_duration {
        let max_durations: Vec<Option<f64>>;
        let base_durations: Vec<f64>;
        {
            let track = project.primary_video_track().expect("track checked");
            max_durations = track
                .clips
                .iter()
                .map(|clip| {
                    let asset = clip
                        .media_id
                        .as_deref()
                        .and_then(|id| project.media_by_id(id));
                    match asset {
                        Some(asset)
                            if asset.kind != crate::model::MediaKind::Image
                                && asset.duration > 0.0 =>
                        {
                            Some((asset.duration - clip.in_point).max(0.35))
                        }
                        _ => None, // Images can stretch to any length.
                    }
                })
                .collect();
            base_durations = track
                .clips
                .iter()
                .map(|clip| clip.duration().max(0.1))
                .collect();
        }
        // Two passes converge when scaling changes clip durations across the
        // transition clamp threshold (`requested_duration` vs `0.45 * duration`).
        if let Some(track) = project.primary_video_track_mut() {
            for _ in 0..2 {
                let total_transition: f64 = track
                    .clips
                    .iter()
                    .skip(1)
                    .map(|clip| {
                        clip.transition
                            .as_ref()
                            .map(|transition| transition.duration)
                            .unwrap_or(0.0)
                    })
                    .sum();
                let resolved =
                    fit_clip_durations(&base_durations, &max_durations, target + total_transition);
                for (clip, scaled) in track.clips.iter_mut().zip(resolved) {
                    clip.out_point = clip.in_point + scaled;
                }
                let mut new_total_transition = 0.0_f64;
                for i in 1..track.clips.len() {
                    let previous = track.clips[i - 1].duration();
                    let current = track.clips[i].duration();
                    if let Some(transition) = &mut track.clips[i].transition {
                        transition.duration = requested_duration
                            .min(previous * 0.45)
                            .min(current * 0.45)
                            .max(0.05);
                        new_total_transition += transition.duration;
                    }
                }
                if (new_total_transition - total_transition).abs() < 1e-4 {
                    break;
                }
            }
        }
    }
    reflow_primary_ordered(project);

    // Remove previous auto-generated titles so repeated runs do not stack.
    let opening_name = if options.opening_text.trim().is_empty() {
        project.name.clone()
    } else {
        options.opening_text.trim().to_string()
    };
    let closing_text = options.closing_text.trim().to_string();
    for track in &mut project.tracks {
        track.clips.retain(|clip| {
            !(clip.title.is_some()
                && (clip.name == OPENING_CLIP_NAME || clip.name == CREDITS_CLIP_NAME))
        });
    }

    if options.opening_title {
        let mut title = Title::opening_for(&project.name, &project.settings);
        title.text = opening_name.clone();
        let duration = finite_or(options.opening_duration, 3.0).clamp(0.5, 15.0);
        let id = project.add_title(title, 0.0, duration);
        name_clip(project, &id, OPENING_CLIP_NAME);
    }

    let primary_duration = project.primary_end();
    if options.closing_credits {
        let mut credits = Title::credits();
        credits.text = closing_text;
        credits.subtitle = options.closing_subtitle.clone();
        let duration = finite_or(options.closing_duration, 3.0).clamp(0.5, 20.0);
        let id = project.add_title(credits, primary_duration, duration);
        name_clip(project, &id, CREDITS_CLIP_NAME);
    }

    let movie_duration = project
        .tracks
        .iter()
        .filter(|track| track.kind.is_visual())
        .flat_map(|track| track.clips.iter())
        .map(|clip| clip.start + clip.duration())
        .fold(primary_duration, f64::max);

    let music_name = if let Some(asset) = &music_asset {
        // Replace the music track with the chosen track, trimmed to the movie.
        // Never silently hijack and wipe the Voiceover track.
        let index = project
            .tracks
            .iter()
            .position(|track| track.id == "track-audio-music")
            .or_else(|| {
                project.tracks.iter().position(|track| {
                    track.kind == crate::model::TrackKind::Audio && track.id != "track-audio-voice"
                })
            })
            .unwrap_or_else(|| {
                project.tracks.push(crate::model::Track {
                    id: "track-audio-music".to_string(),
                    name: "Music".to_string(),
                    kind: crate::model::TrackKind::Audio,
                    muted: false,
                    clips: Vec::new(),
                });
                project.tracks.len() - 1
            });
        let track = &mut project.tracks[index];
        track.clips.clear();
        track.muted = false;
        let mut clip = default_clip_for(asset, 0.0);
        clip.id = new_id("clip");
        clip.out_point = movie_duration.min(asset.duration);
        if clip.out_point <= 0.05 {
            clip.out_point = asset.duration.max(0.1);
        }
        clip.audio = AudioParams {
            volume: 0.8,
            fade_in: 0.8_f64.min(clip.out_point * 0.2),
            fade_out: 1.6_f64.min(clip.out_point * 0.25),
            muted: false,
        };
        track.clips.push(clip);
        Some(asset.name.clone())
    } else {
        None
    };

    let total_duration = project.timeline_duration();

    Ok(AutoMovieReport {
        clips: clip_count,
        primary_duration,
        total_duration,
        music: music_name,
    })
}

fn finite_or(value: f64, fallback: f64) -> f64 {
    if value.is_finite() { value } else { fallback }
}

/// Water-fill proportional scaling: when any clip hits its physical source cap
/// or minimum length (`0.35s`), lock it and redistribute the remaining duration
/// across all still-free clips until every free clip fits within bounds.
fn fit_clip_durations(
    base_durations: &[f64],
    max_durations: &[Option<f64>],
    desired_sum: f64,
) -> Vec<f64> {
    let mut resolved: Vec<Option<f64>> = vec![None; base_durations.len()];
    let mut fixed_total = 0.0_f64;

    loop {
        let free_base: f64 = base_durations
            .iter()
            .enumerate()
            .filter(|(index, _)| resolved[*index].is_none())
            .map(|(_, base)| *base)
            .sum();
        if free_base <= 0.01 {
            break;
        }
        let remaining = (desired_sum - fixed_total).max(0.0);
        let scale = remaining / free_base;
        let mut newly_fixed = false;
        for (index, (base, max_dur)) in base_durations.iter().zip(max_durations.iter()).enumerate()
        {
            if resolved[index].is_some() {
                continue;
            }
            let candidate = base * scale;
            if let Some(limit) = *max_dur
                && candidate >= limit
            {
                resolved[index] = Some(limit);
                fixed_total += limit;
                newly_fixed = true;
            } else if candidate <= 0.35 {
                resolved[index] = Some(0.35);
                fixed_total += 0.35;
                newly_fixed = true;
            }
        }
        if !newly_fixed {
            for (index, base) in base_durations.iter().enumerate() {
                if resolved[index].is_none() {
                    resolved[index] = Some((base * scale).max(0.35));
                }
            }
            break;
        }
    }

    resolved
        .into_iter()
        .zip(base_durations.iter())
        .map(|(value, base)| value.unwrap_or_else(|| base.max(0.35)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{MediaAsset, MediaKind, Title, TitleStyle};

    fn project_with_one_clip() -> Project {
        let mut project = Project::new("My Movie");
        project.media.push(MediaAsset {
            id: "media-a".into(),
            name: "a".into(),
            path: "a.mp4".into(),
            kind: MediaKind::Video,
            duration: 5.0,
            width: Some(640),
            height: Some(360),
            has_audio: false,
            sample_rate: None,
            channels: None,
        });
        let asset = project.media[0].clone();
        project
            .primary_video_track_mut()
            .unwrap()
            .clips
            .push(default_clip_for(&asset, 0.0));
        project
    }

    #[test]
    fn rerun_keeps_user_titles_that_share_generated_text() {
        let mut project = project_with_one_clip();
        // A title the user wrote by hand, with text AutoMovie also uses.
        let mut mine = Title::opening("THE END");
        mine.style = TitleStyle::Fade;
        let mine_id = project.add_title(mine, 1.0, 2.0);
        let mut same_as_project = Title::opening("My Movie");
        same_as_project.style = TitleStyle::Pop;
        let same_id = project.add_title(same_as_project, 2.0, 2.0);

        let options = AutoMovieOptions::default();
        build(&mut project, &options).expect("first run");
        build(&mut project, &options).expect("second run");

        assert!(project.clip_by_id(&mine_id).is_some(), "user title removed");
        assert!(project.clip_by_id(&same_id).is_some(), "user title removed");
        let generated = project
            .title_clips()
            .iter()
            .filter(|clip| clip.name == OPENING_CLIP_NAME || clip.name == CREDITS_CLIP_NAME)
            .count();
        assert_eq!(generated, 2, "re-run must replace, not stack");
        assert_eq!(project.title_clips().len(), 4);
    }

    #[test]
    fn fit_to_music_never_stretches_video_past_source_duration_and_trims_unfitted_music() {
        let mut project = project_with_one_clip(); // 5s video
        let music = MediaAsset {
            id: "media-music".into(),
            name: "song".into(),
            path: "song.wav".into(),
            kind: MediaKind::Audio,
            duration: 60.0,
            width: None,
            height: None,
            has_audio: true,
            sample_rate: Some(48_000),
            channels: Some(2),
        };
        project.media.push(music.clone());

        let fit_opts = AutoMovieOptions {
            music_media_id: Some(music.id.clone()),
            fit_to_music: true,
            ..AutoMovieOptions::default()
        };
        let report = build(&mut project, &fit_opts).expect("fit run");
        let clip = &project.primary_video_track().unwrap().clips[0];
        assert!(
            clip.out_point <= 5.0 + 1e-6,
            "video out_point {} stretched past 5s source",
            clip.out_point
        );
        assert!(
            (report.total_duration - project.timeline_duration()).abs() < 1e-6,
            "stale total_duration {} vs actual {}",
            report.total_duration,
            project.timeline_duration()
        );

        let unfit_opts = AutoMovieOptions {
            music_media_id: Some(music.id.clone()),
            fit_to_music: false,
            ..AutoMovieOptions::default()
        };
        let report2 = build(&mut project, &unfit_opts).expect("unfit run");
        assert!(
            project.timeline_duration() <= 10.0,
            "unfitted music must be trimmed to the movie, got {}",
            project.timeline_duration()
        );
        assert!(
            (report2.total_duration - project.timeline_duration()).abs() < 1e-6,
            "unfitted total_duration must match actual timeline"
        );
    }

    #[test]
    fn missing_music_track_does_not_wipe_voiceover_and_nan_options_do_not_corrupt() {
        let mut project = project_with_one_clip();
        let music = MediaAsset {
            id: "media-music".into(),
            name: "song".into(),
            path: "song.wav".into(),
            kind: MediaKind::Audio,
            duration: 10.0,
            width: None,
            height: None,
            has_audio: true,
            sample_rate: Some(48_000),
            channels: Some(2),
        };
        project.media.push(music.clone());
        // Put a clip on Voiceover and remove the Music track.
        let voice_id = crate::edit::add_asset_to_voiceover(&mut project, &music, 0.0).unwrap();
        project.tracks.retain(|t| t.id != "track-audio-music");

        let opts = AutoMovieOptions {
            music_media_id: Some(music.id.clone()),
            opening_duration: f64::NAN,
            closing_duration: f64::NAN,
            transition_duration: f64::NAN,
            ..AutoMovieOptions::default()
        };
        build(&mut project, &opts).expect("build");
        assert!(
            project.clip_by_id(&voice_id).is_some(),
            "voiceover track must not be wiped when music track is absent"
        );
        for title in project.title_clips() {
            assert!(title.duration().is_finite() && title.duration() > 0.0);
        }
    }

    #[test]
    fn fit_to_music_fills_target_with_capped_video_uncapped_video_and_image() {
        let mut project = Project::new("Mixed Fit");
        let short_video = MediaAsset {
            id: "media-short".into(),
            name: "short".into(),
            path: "short.mp4".into(),
            kind: MediaKind::Video,
            duration: 5.0,
            width: Some(640),
            height: Some(360),
            has_audio: false,
            sample_rate: None,
            channels: None,
        };
        let long_video = MediaAsset {
            id: "media-long".into(),
            name: "long".into(),
            path: "long.mp4".into(),
            kind: MediaKind::Video,
            duration: 200.0,
            width: Some(640),
            height: Some(360),
            has_audio: false,
            sample_rate: None,
            channels: None,
        };
        let photo = MediaAsset {
            id: "media-img".into(),
            name: "photo".into(),
            path: "photo.png".into(),
            kind: MediaKind::Image,
            duration: 5.0,
            width: Some(640),
            height: Some(360),
            has_audio: false,
            sample_rate: None,
            channels: None,
        };
        let music = MediaAsset {
            id: "media-music".into(),
            name: "song".into(),
            path: "song.wav".into(),
            kind: MediaKind::Audio,
            duration: 200.0,
            width: None,
            height: None,
            has_audio: true,
            sample_rate: Some(48_000),
            channels: Some(2),
        };
        project.media = vec![
            short_video.clone(),
            long_video.clone(),
            photo.clone(),
            music.clone(),
        ];

        let clip_a = default_clip_for(&short_video, 0.0);
        let mut clip_b = default_clip_for(&long_video, 0.0);
        clip_b.out_point = 100.0; // Uncapped during scaling (source is 200s).
        let clip_img = default_clip_for(&photo, 0.0);
        project.primary_video_track_mut().unwrap().clips = vec![clip_a, clip_b, clip_img];

        let opts = AutoMovieOptions {
            music_media_id: Some(music.id.clone()),
            fit_to_music: true,
            opening_title: false,
            closing_credits: false,
            ..AutoMovieOptions::default()
        };
        build(&mut project, &opts).expect("fit build");

        let clips = &project.primary_video_track().unwrap().clips;
        assert!(clips[0].duration() <= 5.0 + 1e-6);
        assert!(clips[1].duration() <= 200.0 + 1e-6);
        assert!(
            (project.primary_end() - 200.0).abs() < 0.1,
            "primary sequence ({:.2}s) must fill 200s music target",
            project.primary_end()
        );
    }
}

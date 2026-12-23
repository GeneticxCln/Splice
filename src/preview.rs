use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use crossbeam_channel::{Receiver, bounded};
use eframe::egui::{self, ColorImage, TextureHandle, TextureOptions};

use crate::audio::AudioMonitor;
use crate::ffmpeg::Toolchain;
use crate::model::{FPS, Project};
use crate::render::{RenderOptions, render_project};
use crate::runner::{Cancelled, RenderControl};
use crate::window::{choose_window, project_window, window_contains};

pub const PREVIEW_WIDTH: u32 = 960;
pub const PREVIEW_HEIGHT: u32 = 540;

/// Proxy dimensions that preserve the project canvas aspect ratio. The long
/// side stays near 960 px, so 16:9 is 960x540 and 9:16 is 540x960.
pub fn preview_dimensions(width: u32, height: u32) -> (u32, u32) {
    let width = width.max(1);
    let height = height.max(1);
    if width >= height {
        let output_height = (PREVIEW_WIDTH as f64 * height as f64 / width as f64).round() as u32;
        (PREVIEW_WIDTH, even_dimension(output_height))
    } else {
        let output_width = (PREVIEW_WIDTH as f64 * width as f64 / height as f64).round() as u32;
        (even_dimension(output_width), PREVIEW_WIDTH)
    }
}

fn even_dimension(value: u32) -> u32 {
    (value.max(16) / 2) * 2
}

/// What the playback thread does with a decoded frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FramePacing {
    /// The frame is early; hold it for this long.
    Wait(Duration),
    Show,
    /// The frame is more than two frame-times late; skip it to catch up.
    Drop,
}

fn pace_frame(elapsed: Duration, index: u64) -> FramePacing {
    let frame_time = 1.0 / FPS as f64;
    let due = Duration::from_secs_f64(index as f64 * frame_time);
    if elapsed < due {
        FramePacing::Wait(due - elapsed)
    } else if elapsed > due + Duration::from_secs_f64(frame_time * 2.0) {
        FramePacing::Drop
    } else {
        FramePacing::Show
    }
}

/// Reads raw RGBA frames and publishes each one when its presentation time
/// arrives. ffmpeg decodes far faster than real time, so without this the
/// video would run to the end while the audio and playhead keep wall time.
fn playback_loop(
    source: &mut impl Read,
    frame_len: usize,
    clock: Instant,
    stop: &AtomicBool,
    shared: &Mutex<PlaybackShared>,
) {
    let mut index = 0u64;
    let mut sequence = 0u64;
    'frames: loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let mut pixels = vec![0u8; frame_len];
        if source.read_exact(&mut pixels).is_err() {
            break;
        }
        loop {
            match pace_frame(clock.elapsed(), index) {
                FramePacing::Wait(wait) => {
                    if stop.load(Ordering::Relaxed) {
                        break 'frames;
                    }
                    std::thread::sleep(wait.min(Duration::from_millis(10)));
                }
                FramePacing::Show => {
                    sequence += 1;
                    let mut shared = shared.lock().expect("playback shared");
                    shared.frame = Some(pixels);
                    shared.sequence = sequence;
                    break;
                }
                FramePacing::Drop => break,
            }
        }
        index += 1;
    }
}

enum RenderMessage {
    Ready {
        generation: u64,
        path: PathBuf,
        duration: f64,
        width: u32,
        height: u32,
        /// Timeline time of the proxy's first frame.
        offset: f64,
        /// The slice of the timeline the proxy holds, or `None` for all of it.
        window: Option<(f64, f64)>,
    },
    Failed {
        generation: u64,
        error: String,
    },
    Cancelled,
}

struct FrameMessage {
    generation: u64,
    time: f64,
    width: u32,
    height: u32,
    pixels: Vec<u8>,
    error: Option<String>,
}

struct PlaybackShared {
    frame: Option<Vec<u8>>,
    sequence: u64,
}

pub struct Preview {
    proxy: Option<PathBuf>,
    proxy_duration: f64,
    /// Timeline time of the proxy's first frame (0 unless windowed).
    proxy_offset: f64,
    proxy_window: Option<(f64, f64)>,
    /// Start playing as soon as the window around the playhead is ready.
    resume_after_render: bool,
    timeline_total: f64,
    temp_dir: tempfile::TempDir,
    generation: u64,
    rendering: bool,
    render_rx: Option<Receiver<RenderMessage>>,
    render_handle: Option<std::thread::JoinHandle<()>>,
    render_control: RenderControl,
    dirty_since: Option<Instant>,
    last_render_started: Option<Instant>,

    texture: Option<TextureHandle>,
    frame_rx: Option<Receiver<FrameMessage>>,
    frame_generation: u64,
    desired_frame: Option<f64>,
    loaded_frame: Option<f64>,
    failed_frame: Option<f64>,
    pub frame_size: (u32, u32),
    pub error: Option<String>,
    pub frame_error: Option<String>,

    pub playhead: f64,
    pub playing: bool,
    play_started: Instant,
    play_start_time: f64,
    stop_flag: Arc<AtomicBool>,
    playback_shared: Arc<Mutex<PlaybackShared>>,
    playback_child: Arc<Mutex<Option<Child>>>,
    audio: Option<AudioMonitor>,
    audio_error: Option<String>,
    ffmpeg_path: PathBuf,
    last_sequence: u64,
}

impl Preview {
    pub fn new() -> Result<Self> {
        let temp_dir = tempfile::Builder::new()
            .prefix("splice-preview-")
            .tempdir()
            .context("create preview scratch directory")?;
        Ok(Self {
            proxy: None,
            proxy_duration: 0.0,
            proxy_offset: 0.0,
            proxy_window: None,
            resume_after_render: false,
            timeline_total: 0.0,
            temp_dir,
            generation: 0,
            rendering: false,
            render_rx: None,
            render_handle: None,
            render_control: RenderControl::new(),
            dirty_since: None,
            last_render_started: None,
            texture: None,
            frame_rx: None,
            frame_generation: 0,
            desired_frame: None,
            loaded_frame: None,
            failed_frame: None,
            frame_size: (PREVIEW_WIDTH, PREVIEW_HEIGHT),
            error: None,
            frame_error: None,
            playhead: 0.0,
            playing: false,
            play_started: Instant::now(),
            play_start_time: 0.0,
            stop_flag: Arc::new(AtomicBool::new(true)),
            playback_shared: Arc::new(Mutex::new(PlaybackShared {
                frame: None,
                sequence: 0,
            })),
            playback_child: Arc::new(Mutex::new(None)),
            audio: None,
            audio_error: None,
            ffmpeg_path: PathBuf::from("ffmpeg"),
            last_sequence: 0,
        })
    }

    pub fn texture(&self) -> Option<&TextureHandle> {
        self.texture.as_ref()
    }

    pub fn is_rendering(&self) -> bool {
        self.rendering
    }

    pub fn has_proxy(&self) -> bool {
        self.proxy.is_some()
    }

    pub fn proxy_duration(&self) -> f64 {
        self.proxy_duration
    }

    /// The slice of a long timeline the current proxy covers, if windowed.
    pub fn window(&self) -> Option<(f64, f64)> {
        self.proxy_window
    }

    /// Position in the proxy file of a timeline time.
    fn local(&self, time: f64) -> f64 {
        (time - self.proxy_offset).max(0.0)
    }

    fn has_frame_for(&self, time: f64) -> bool {
        window_contains(self.proxy_window, time, self.timeline_total)
    }

    pub fn is_ready(&self) -> bool {
        self.texture.is_some() && !self.rendering
    }

    pub fn invalidate(&mut self) {
        self.stop_playback();
        self.dirty_since = Some(Instant::now());
        // A render of the old project is stale; stop it so the new one can
        // start without waiting for it to finish.
        if self.rendering {
            self.render_control.cancel();
        }
    }

    pub fn set_playhead(&mut self, time: f64, timeline_duration: f64) {
        let time = time.clamp(0.0, timeline_duration.max(0.0));
        if (self.playhead - time).abs() > 0.0001 {
            self.playhead = time;
            if self.playing {
                self.stop_playback();
            }
            self.desired_frame = Some(time);
            self.failed_frame = None;
        }
    }

    pub fn toggle_playback(&mut self, timeline_duration: f64) {
        if self.playing {
            let elapsed = self.play_started.elapsed().as_secs_f64();
            self.playhead = (self.play_start_time + elapsed).min(timeline_duration);
            self.stop_playback();
            self.desired_frame = Some(self.playhead);
        } else {
            if timeline_duration <= 0.05 || self.proxy.is_none() {
                return;
            }
            if self.playhead >= timeline_duration - 0.03 {
                self.playhead = 0.0;
            }
            if !self.has_frame_for(self.playhead) {
                // The proxy holds a different slice; render the right one and
                // start playing when it arrives.
                self.resume_after_render = true;
                self.dirty_since = Some(Instant::now() - Duration::from_secs(1));
                return;
            }
            self.start_playback(timeline_duration);
        }
    }

    pub fn pause(&mut self, timeline_duration: f64) {
        if self.playing {
            let elapsed = self.play_started.elapsed().as_secs_f64();
            self.playhead = (self.play_start_time + elapsed).min(timeline_duration);
            self.stop_playback();
            self.desired_frame = Some(self.playhead);
        }
    }

    fn start_playback(&mut self, timeline_duration: f64) {
        let Some(proxy) = self.proxy.clone() else {
            return;
        };
        self.stop_playback();
        self.play_start_time = self.playhead;
        self.play_started = Instant::now();
        self.playing = true;
        self.playback_shared.lock().expect("playback shared").frame = None;
        self.last_sequence = 0;
        self.stop_flag = Arc::new(AtomicBool::new(false));
        self.playback_child = Arc::new(Mutex::new(None));

        match AudioMonitor::start(&self.ffmpeg_path, &proxy, self.local(self.playhead)) {
            Ok(monitor) => {
                self.audio = Some(monitor);
                self.audio_error = None;
            }
            Err(error) => {
                self.audio = None;
                self.audio_error = Some(format!("audio monitoring unavailable: {error:#}"));
            }
        }

        let stop = Arc::clone(&self.stop_flag);
        let shared = Arc::clone(&self.playback_shared);
        let child_slot = Arc::clone(&self.playback_child);
        let start = self.local(self.playhead);
        let width = self.frame_size.0;
        let height = self.frame_size.1;
        let ffmpeg = self.ffmpeg_path.clone();
        // The same instant drives the playhead, so frame N is shown at
        // `clock + N / FPS` and video cannot run ahead of the audio.
        let clock = self.play_started;

        std::thread::spawn(move || {
            let mut command = Command::new(&ffmpeg);
            command.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-ss",
                &format!("{start:.4}"),
                "-i",
            ]);
            command.arg(&proxy);
            command.args([
                "-an", "-vf", "fps=30", "-f", "rawvideo", "-pix_fmt", "rgba", "-",
            ]);
            command.stdout(Stdio::piped()).stderr(Stdio::null());
            let mut child = match command.spawn() {
                Ok(child) => child,
                Err(_) => return,
            };
            let mut stdout = match child.stdout.take() {
                Some(stdout) => stdout,
                None => return,
            };
            *child_slot.lock().expect("child slot") = Some(child);
            let frame_len = width as usize * height as usize * 4;
            playback_loop(&mut stdout, frame_len, clock, &stop, &shared);
            if let Some(mut child) = child_slot.lock().expect("child slot").take() {
                let _ = child.kill();
                let _ = child.wait();
            }
        });
        let _ = timeline_duration;
    }

    fn stop_playback(&mut self) {
        self.playing = false;
        self.stop_flag.store(true, Ordering::Relaxed);
        if let Some(mut child) = self.playback_child.lock().expect("child slot").take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        if let Some(audio) = self.audio.take() {
            audio.stop();
        }
    }

    pub fn tick(
        &mut self,
        ctx: &egui::Context,
        project: &Project,
        project_dir: &Path,
        tools: Option<&Toolchain>,
        timeline_duration: f64,
    ) {
        self.poll_render(ctx);
        self.poll_frame(ctx);

        if timeline_duration <= 0.05 {
            self.stop_playback();
            self.playhead = 0.0;
            self.texture = None;
            self.failed_frame = None;
            return;
        }
        self.timeline_total = timeline_duration;
        if self.playhead > timeline_duration {
            self.playhead = timeline_duration;
            self.desired_frame = Some(self.playhead);
            self.failed_frame = None;
        }

        // A long timeline previews one slice at a time; render the next slice
        // as soon as the playhead leaves the current one.
        if self.proxy.is_some() && !self.rendering && self.dirty_since.is_none() {
            let wanted = choose_window(self.playhead, timeline_duration);
            let wrong_kind = wanted.is_some() != self.proxy_window.is_some();
            if wrong_kind || !self.has_frame_for(self.playhead) {
                self.dirty_since = Some(Instant::now() - Duration::from_secs(1));
            }
        }

        if let Some(dirty) = self.dirty_since {
            if !self.rendering
                && dirty.elapsed() >= Duration::from_millis(420)
                && self
                    .last_render_started
                    .map(|started| started.elapsed() >= Duration::from_millis(250))
                    .unwrap_or(true)
            {
                self.dirty_since = None;
                if let Some(tools) = tools {
                    self.start_render(project.clone(), project_dir.to_path_buf(), tools.clone());
                }
            } else if !self.rendering {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }

        if self.playing {
            let elapsed = self.play_started.elapsed().as_secs_f64();
            // Playback cannot run past the end of the current slice.
            let limit = self
                .proxy_window
                .map(|(_, end)| end)
                .unwrap_or(timeline_duration)
                .min(timeline_duration);
            self.playhead = (self.play_start_time + elapsed).min(limit);
            let resume_at = self.local(self.playhead);
            if let Some(audio) = self.audio.as_mut() {
                let rebuilt = audio.supervise(resume_at);
                if rebuilt {
                    self.audio_error = None;
                }
                if let Some(error) = audio.diagnostic() {
                    self.audio_error = Some(format!("audio monitoring: {error}"));
                }
            }
            self.pull_playback_frame(ctx);
            if self.playhead >= limit - 0.001 {
                self.playhead = limit;
                self.stop_playback();
                self.desired_frame = Some(self.playhead);
                if limit < timeline_duration - 0.05 {
                    // Reached the end of a slice, not of the movie: carry on
                    // with the next one.
                    self.resume_after_render = true;
                    self.dirty_since = Some(Instant::now() - Duration::from_secs(1));
                }
            } else {
                ctx.request_repaint_after(Duration::from_millis(16));
            }
        } else if self.texture.is_some()
            && let Some(desired) = self.desired_frame
            && self
                .loaded_frame
                .map(|loaded| (loaded - desired).abs() > 0.002)
                .unwrap_or(true)
            && !self
                .failed_frame
                .map(|failed| (failed - desired).abs() < 0.002)
                .unwrap_or(false)
            && self.frame_rx.is_none()
            && self.has_frame_for(desired)
        {
            self.start_frame_load(desired);
        }

        if self.proxy.is_some()
            && !self.playing
            && self.texture.is_none()
            && self.frame_rx.is_none()
            && self.has_frame_for(self.playhead)
        {
            let target = self.playhead.min(timeline_duration - 0.02).max(0.0);
            let already_failed = self
                .failed_frame
                .map(|failed| (failed - target).abs() < 0.002)
                .unwrap_or(false);
            if !already_failed {
                self.start_frame_load(target);
            }
        }
        if self.frame_rx.is_some() || self.rendering {
            ctx.request_repaint_after(Duration::from_millis(33));
        }
    }

    fn start_render(&mut self, project: Project, project_dir: PathBuf, tools: Toolchain) {
        self.generation += 1;
        let generation = self.generation;
        let path = self
            .temp_dir
            .path()
            .join(format!("preview-{generation}.mp4"));
        let (tx, rx) = bounded(1);
        self.render_rx = Some(rx);
        let control = RenderControl::new();
        self.render_control = control.clone();
        self.rendering = true;
        self.last_render_started = Some(Instant::now());
        self.error = None;
        self.ffmpeg_path = tools.ffmpeg.clone();
        self.stop_playback();

        let (width, height) = preview_dimensions(project.settings.width, project.settings.height);
        // Long timelines render only the slice around the playhead.
        let mut offset = 0.0;
        let mut min_duration = 0.0;
        let mut window = choose_window(self.playhead, project.timeline_duration());
        let project = match window {
            Some((start, end)) => {
                let sliced = project_window(&project, start, end);
                if sliced.timeline_duration() > 0.05 {
                    offset = start;
                    min_duration = end - start;
                    sliced
                } else {
                    window = None;
                    project
                }
            }
            None => project,
        };
        let handle = std::thread::spawn(move || {
            let options = RenderOptions {
                width,
                height,
                preview: true,
                allow_offline: true,
                level: "3.1".to_string(),
                output: path.clone(),
                control,
                min_duration,
            };
            let message = match render_project(&project, &project_dir, &tools, &options) {
                Ok(report) => RenderMessage::Ready {
                    generation,
                    path: report.output,
                    duration: report.duration,
                    width,
                    height,
                    offset,
                    window,
                },
                Err(error) if error.downcast_ref::<Cancelled>().is_some() => {
                    RenderMessage::Cancelled
                }
                Err(error) => RenderMessage::Failed {
                    generation,
                    error: format!("{error:#}"),
                },
            };
            let _ = tx.send(message);
        });
        self.render_handle = Some(handle);
    }

    fn poll_render(&mut self, _ctx: &egui::Context) {
        let Some(rx) = &self.render_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(RenderMessage::Ready {
                generation,
                path,
                duration,
                width,
                height,
                offset,
                window,
            }) => {
                self.render_rx = None;
                self.rendering = false;
                if generation != self.generation {
                    let _ = std::fs::remove_file(path);
                    return;
                }
                if let Some(old) = self.proxy.replace(path.clone())
                    && old != path
                {
                    let _ = std::fs::remove_file(old);
                }
                self.proxy_duration = duration;
                self.proxy_offset = offset;
                self.proxy_window = window;
                self.frame_size = (width, height);
                self.texture = None;
                self.loaded_frame = None;
                self.failed_frame = None;
                let last_frame = offset + duration.max(0.01) - 0.01;
                self.desired_frame = Some(self.playhead.min(last_frame));
                self.frame_rx = None;
                self.start_frame_load(self.desired_frame.unwrap_or(0.0));
                if self.resume_after_render {
                    self.resume_after_render = false;
                    if self.has_frame_for(self.playhead) {
                        let total = self.timeline_total;
                        self.start_playback(total);
                    }
                }
            }
            Ok(RenderMessage::Cancelled) => {
                self.render_rx = None;
                self.rendering = false;
                if let Some(handle) = self.render_handle.take() {
                    let _ = handle.join();
                }
            }
            Ok(RenderMessage::Failed { generation, error }) => {
                self.render_rx = None;
                self.rendering = false;
                if generation == self.generation {
                    self.error = Some(error);
                }
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.render_rx = None;
                self.rendering = false;
                self.error = Some("preview renderer stopped unexpectedly".to_string());
            }
        }
    }

    fn start_frame_load(&mut self, time: f64) {
        let Some(proxy) = self.proxy.clone() else {
            return;
        };
        self.frame_generation += 1;
        let generation = self.frame_generation;
        let (tx, rx) = bounded(1);
        self.frame_rx = Some(rx);
        let width = self.frame_size.0;
        let height = self.frame_size.1;
        let ffmpeg = self.ffmpeg_path.clone();
        let seek = self.local(time);
        std::thread::spawn(move || {
            let mut command = Command::new(&ffmpeg);
            command.args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-nostdin",
                "-ss",
                &format!("{seek:.4}"),
                "-i",
            ]);
            command.arg(&proxy);
            command.args(["-frames:v", "1", "-f", "rawvideo", "-pix_fmt", "rgba", "-"]);
            let output = command.output();
            let message = match output {
                Ok(output) if output.status.success() => {
                    let expected = width as usize * height as usize * 4;
                    if output.stdout.len() >= expected {
                        FrameMessage {
                            generation,
                            time,
                            width,
                            height,
                            pixels: output.stdout[..expected].to_vec(),
                            error: None,
                        }
                    } else {
                        FrameMessage {
                            generation,
                            time,
                            width,
                            height,
                            pixels: Vec::new(),
                            error: Some(format!(
                                "preview frame decoder returned {} bytes, expected {}",
                                output.stdout.len(),
                                expected
                            )),
                        }
                    }
                }
                Ok(output) => FrameMessage {
                    generation,
                    time,
                    width,
                    height,
                    pixels: Vec::new(),
                    error: Some(String::from_utf8_lossy(&output.stderr).trim().to_string()),
                },
                Err(error) => FrameMessage {
                    generation,
                    time,
                    width,
                    height,
                    pixels: Vec::new(),
                    error: Some(error.to_string()),
                },
            };
            let _ = tx.send(message);
        });
    }

    fn poll_frame(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.frame_rx else {
            return;
        };
        match rx.try_recv() {
            Ok(message) => {
                self.frame_rx = None;
                if message.generation != self.frame_generation {
                    return;
                }
                if let Some(error) = message.error {
                    self.frame_error = Some(error);
                    self.failed_frame = Some(message.time);
                    return;
                }
                let image = ColorImage::from_rgba_unmultiplied(
                    [message.width as usize, message.height as usize],
                    &message.pixels,
                );
                self.texture = Some(ctx.load_texture(
                    format!("preview-frame-{}", message.generation),
                    image,
                    TextureOptions::LINEAR,
                ));
                self.loaded_frame = Some(message.time);
                self.failed_frame = None;
                self.frame_error = None;
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                self.frame_rx = None;
            }
        }
    }

    fn pull_playback_frame(&mut self, ctx: &egui::Context) {
        let (frame, sequence) = {
            let shared = self.playback_shared.lock().expect("playback shared");
            (shared.frame.clone(), shared.sequence)
        };
        if let Some(pixels) = frame
            && sequence != self.last_sequence
        {
            self.last_sequence = sequence;
            let image = ColorImage::from_rgba_unmultiplied(
                [self.frame_size.0 as usize, self.frame_size.1 as usize],
                &pixels,
            );
            self.texture = Some(ctx.load_texture(
                format!("preview-play-{sequence}"),
                image,
                TextureOptions::LINEAR,
            ));
            self.loaded_frame = Some(self.playhead);
        }
    }

    pub fn diagnostic(&self) -> Option<String> {
        self.error
            .clone()
            .or_else(|| self.frame_error.clone())
            .or_else(|| self.audio_error.clone())
    }

    pub fn finish_render_hint(&self) -> bool {
        self.rendering
            || self.proxy.is_none()
            || self.dirty_since.is_some()
            || self.frame_rx.is_some()
    }
}

impl Drop for Preview {
    fn drop(&mut self) {
        // Stop and join any in-flight proxy render before `temp_dir` drops so
        // ffmpeg is never left racing directory cleanup.
        self.render_control.cancel();
        self.stop_playback();
        if let Some(handle) = self.render_handle.take() {
            let _ = handle.join();
        }
    }
}

#[allow(dead_code)]
fn ffmpeg_available(tools: Option<&Toolchain>) -> Result<()> {
    match tools {
        Some(_) => Ok(()),
        None => bail!("ffmpeg unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cpal::traits::HostTrait;

    #[test]
    fn frames_are_held_until_due_and_late_frames_are_dropped() {
        let ms = Duration::from_millis;
        assert_eq!(pace_frame(ms(0), 0), FramePacing::Show);
        assert!(matches!(pace_frame(ms(0), 3), FramePacing::Wait(w) if w >= ms(99)));
        assert_eq!(pace_frame(ms(100), 3), FramePacing::Show);
        assert_eq!(pace_frame(ms(150), 3), FramePacing::Show);
        assert_eq!(pace_frame(ms(200), 3), FramePacing::Drop);
    }

    /// Regression for unpaced playback: a pipe that can deliver every frame
    /// instantly must still take roughly real time to play out.
    #[test]
    fn playback_loop_runs_at_real_time_not_decode_speed() {
        let frame_len = 4 * 4 * 4;
        let frames = 16usize;
        let mut source = std::io::Cursor::new(vec![7u8; frame_len * frames]);
        let stop = AtomicBool::new(false);
        let shared = Mutex::new(PlaybackShared {
            frame: None,
            sequence: 0,
        });
        let started = Instant::now();
        playback_loop(&mut source, frame_len, started, &stop, &shared);
        let elapsed = started.elapsed();
        assert!(
            elapsed >= Duration::from_millis(450),
            "16 frames at 30 fps finished in {elapsed:?}"
        );
        let shared = shared.lock().expect("shared");
        assert_eq!(shared.sequence, frames as u64);
        assert!(shared.frame.is_some());
    }

    #[test]
    fn stop_flag_ends_playback_promptly() {
        let frame_len = 16;
        let mut source = std::io::Cursor::new(vec![0u8; frame_len * 900]);
        let stop = AtomicBool::new(true);
        let shared = Mutex::new(PlaybackShared {
            frame: None,
            sequence: 0,
        });
        let started = Instant::now();
        playback_loop(&mut source, frame_len, started, &stop, &shared);
        assert!(started.elapsed() < Duration::from_millis(100));
        assert_eq!(shared.lock().expect("shared").sequence, 0);
    }

    #[test]
    fn proxy_dimensions_preserve_canvas_aspect() {
        assert_eq!(preview_dimensions(1920, 1080), (960, 540));
        assert_eq!(preview_dimensions(1080, 1920), (540, 960));
        assert_eq!(preview_dimensions(854, 480), (960, 540));
    }

    #[test]
    fn finish_render_hint_covers_debounce_and_in_flight_frame_loads() {
        let mut preview = Preview::new().expect("preview");
        preview.proxy = Some(PathBuf::from("/tmp/fake.mp4"));
        preview.dirty_since = Some(Instant::now());
        assert!(
            preview.finish_render_hint(),
            "pending debounce must request repaints"
        );
        preview.dirty_since = None;
        let (_tx, rx) = bounded(1);
        preview.frame_rx = Some(rx);
        assert!(
            preview.finish_render_hint(),
            "in-flight frame load must request repaints even with an existing texture"
        );
    }

    #[test]
    fn failed_frame_is_not_retried_when_texture_is_already_loaded() {
        let ctx = egui::Context::default();
        let texture = ctx.load_texture(
            "existing-preview",
            ColorImage::new([2, 2], vec![egui::Color32::BLACK; 4]),
            TextureOptions::LINEAR,
        );
        let mut preview = Preview::new().expect("preview");
        preview.proxy = Some(PathBuf::from("/nonexistent/proxy.mp4"));
        preview.proxy_duration = 10.0;
        preview.timeline_total = 10.0;
        preview.texture = Some(texture);
        preview.loaded_frame = Some(0.0);
        preview.playhead = 5.0;
        preview.desired_frame = Some(5.0);
        preview.failed_frame = Some(5.0);

        let project = Project::new("Retry test");
        preview.tick(&ctx, &project, Path::new("."), None, 10.0);
        assert!(
            preview.frame_rx.is_none(),
            "tick must not restart frame decode for a timestamp that already failed"
        );
    }

    /// Hardware gate for the Play button path: the preview must open the real
    /// default output and consume decoded proxy audio.
    #[test]
    #[ignore = "requires a default audio output device and system ffmpeg"]
    fn playback_starts_audio_monitor() {
        if cpal::default_host().default_output_device().is_none() {
            eprintln!("no default output device; skipping");
            return;
        }
        let dir = tempfile::tempdir().expect("temp dir");
        let proxy = dir.path().join("proxy.mp4");
        let status = Command::new("ffmpeg")
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=320x180:rate=30:duration=2",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000:duration=2",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-shortest",
            ])
            .arg(&proxy)
            .status()
            .expect("run ffmpeg");
        assert!(status.success(), "could not generate the proxy fixture");

        let mut preview = Preview::new().expect("preview");
        preview.proxy = Some(proxy);
        preview.proxy_duration = 2.0;
        preview.toggle_playback(2.0);
        assert!(preview.playing, "preview should be playing");
        let monitor = preview.audio.as_ref().expect("audio monitor should start");
        std::thread::sleep(Duration::from_millis(600));
        let frames = monitor.played_frames();
        preview.stop_playback();
        assert!(frames > 0, "playback fed no audio to the output device");
    }
}

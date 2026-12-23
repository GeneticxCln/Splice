# Changelog

## 1.4.2

### Fixed
- **Rendering & FFmpeg pipeline**:
  - Fixed two-level filter path escaping for subtitles and media paths containing quotes, colons, brackets, commas, semicolons, or `%d` sequences.
  - Still images now decode via single-frame loop instead of `image2`, supporting transparent PNGs, AVIF, and filenames containing `%` or `:`.
  - Fixed `xfade` video/audio transition offset drift when a video stream is shorter than its audio stream, and preserved alpha on transparent PNG overlays.
  - Fixed `Invert` effect alpha handling (`rgba`), clamped `eq` filter parameters, and hardened color/hex parsing so non-ASCII title colors never panic.
  - Fixed `ffprobe` misclassifying audio files with embedded cover art (attached pictures) as video.
- **Titles & motion**:
  - Fixed custom `Rise` and `Slide` title motion emitting both `\pos` and `\move` (which prevented `libass` from moving the title).
  - Fixed portrait lower-third alignment (`\an4`), 8-digit ASS hex colors, short typewriter transform ordering, and `in_duration = 0.0` across all title motion presets (including `Pop` inverted transforms and ASS `(0,0)` full-line duration).
  - Generic font aliases (`sans-serif`, `Sans`, `Monospace`) no longer trigger false missing-font warnings.
- **Preview & audio monitoring**:
  - Fixed a deadlock in `AudioMonitor::shutdown` when racing decoder startup and NaN handling in RMS dBFS metering.
  - Fixed preview frame decode retrying in an endless loop when a timestamp fails while an older texture is displayed, and fixed preview repaint hints during debounce and in-flight frame loads.
- **Editing, AutoMovie & project I/O**:
  - Fixed `reflow_primary_ordered` to clamp transitions against each adjacent clip's remaining span, clear dormant transitions on the first clip, and save clamped transition durations back to the clip so the UI matches the renderer.
  - Fixed rapid split + delete coalescing into one undo step, left-trim wiggling drifting motion keyframe origin, and overlay duplicate stacking.
  - Fixed AutoMovie fit-to-music scaling with mixed capped videos, uncapped videos, and images via water-filling, prevented stretching video past source duration, trimmed unfitted music to the movie, and stopped wiping the Voiceover track when the Music track is absent.
  - Fixed Save As leaving the previous project's autosave behind, Escape silently dismissing crash recovery, recovery failing to refresh `export_preset` and `title_draft`, and stale Open/Import dialog paths and error banners.
  - Hardened project validation (bounds, finite checks, duplicate IDs, media/track kind matching), atomic project saves, case-insensitive autosave collision avoidance, export overwrite guards through nonexistent parent `..` segments, and relative leading-dash paths in `kdialog`.

### Packaging & CI
- Fixed the release workflow's CI check-run gate to slurp all paginated pages (`jq -rs`) instead of timing out when a commit has more than 30 check runs.
- Fixed packaging script robustness, `PKGBUILD` dependencies, and `release-notes.sh` error handling.
- Updated `serde`, `serde_json`, `url`, `pin-project-lite`, and `form_urlencoded` so `cargo audit` reports zero vulnerabilities.

## 1.4.1

The `v1.4.0` tag was pushed but its release build failed while attaching the
files, so 1.4.0 was never published. 1.4.1 is the same code with the release
workflow fixed, and contains everything below.

### Fixed
- Preview playback is paced to the playhead clock. Video previously decoded at
  full speed and ran ahead of the audio.
- Clips with about 90 or more motion keyframes failed to render because ffmpeg
  rejects expressions nested around 100 levels deep. Keyframe curves are now a
  balanced expression tree, so the documented 512-keyframe limit works.
- Keyframes that land on the same output frame no longer drop later keyframes.
- Large projects no longer fail at launch: the filter graph is passed to ffmpeg
  by file instead of as one command-line argument (128 KiB kernel limit).
- Failed split, duplicate, delete and add operations no longer create undo
  entries or mark the project as edited.
- AutoMovie replaces only the titles it generated; titles you wrote with the
  same text are kept.
- Voiceover recordings are written atomically.
- Titles on the primary video track (reachable only by hand-editing a project)
  are rejected on save instead of failing at export.
- Font names can no longer inject extra lines into the generated ASS file.

### Added
- Picture-in-picture: overlay clips have an optional `placement` (size and
  position) with inspector sliders. Clips can be moved between the primary
  video and overlay tracks, and between audio tracks.
- Long timelines (over 60 s) preview one 30 s slice around the playhead, render
  the next slice when the playhead leaves it, and carry playback across the
  boundary. A 30 s slice of a ten minute, 120 clip project renders in under a
  second; its 480p export takes about a minute (`tests/scale.rs`).
- Native file choosers through `zenity` or `kdialog`, with Browse buttons in
  the Open, Save, Import, Export and Relink dialogs.
- Headless GUI tests that drive the unsaved-changes prompt, window close,
  shortcuts, undo, autosave and recovery, threaded import, the file-chooser
  wiring, every dialog and slice playback through a plain egui context.
- Weekly `cargo audit`, Dependabot, workflow actions pinned to commit hashes,
  and a release job that waits for CI to pass on the tagged commit.
- Export progress bar and a Cancel button. Cancelling, or quitting during an
  export, stops ffmpeg and removes the temporary file.
- Unsaved-changes prompt for New, Open, dropping a project, Quit and closing
  the window.
- Autosave next to the project every 30 seconds while it has unsaved edits, and
  an offer to recover it after an unclean exit.
- Media probing runs off the UI thread.
- A change to the project cancels a stale in-flight preview render.
- Each clip's source is opened at its in-point (`-ss`/`-t`) instead of being
  decoded from the start of the file.
- Media is opened with a file-only protocol whitelist.
- `packaging/`: desktop entry, icon, MIME type and `install.sh`.
- Unit tests for the edit operations, autosave, the runner, preview pacing and
  motion expressions; integration tests for seek accuracy, oversized graphs and
  export cancellation.

### Packaging
- Releases publish a `.deb`, an `.rpm`, an AppImage, a binary tarball, a source
  tarball, an Arch `PKGBUILD` with `.SRCINFO` and `SHA256SUMS`. The workflow
  installs and runs each one before publishing, and can be started by hand to
  build everything without publishing.
- Release builds are stripped.

### Changed
- egui/eframe 0.33 and cpal 0.18; the 1.88 MSRV is unchanged. `cargo audit`
  reports no vulnerabilities (one unmaintained transitive crate, ttf-parser).
- `app.rs` is split into `app/{mod,panels,dialogs,editors}.rs`.
- `render_project` is split: effect filters live in `filters.rs`, the audio mix
  is its own function, and ffmpeg is driven through `runner.rs`.
- The UI shows the 30 fps / 48 kHz the renderer actually uses.
- ffmpeg 7 and later are supported for graph files (`-/filter_complex`);
  older versions use `-filter_complex_script`.

## 1.3.1 and earlier

See the GitHub releases page.

//! Blender DCC bridge.
//!
//! Two modes are planned (`memory/architecture.md` §6): **headless** — spawn
//! `Blender -b --python`, used to check an export against the strictest,
//! independent FBX/glTF reader available — and **live** — attach to a running
//! Blender for artist round-tripping. This is the headless half.
//!
//! Blender is the only *independent* reader in the project: our own reader and
//! three.js share a design (`end_offset` authoritative, footer detected
//! heuristically, an uncompressed array's declared length ignored), so neither
//! can check the conformance details the other gets wrong. Blender can, which
//! is why every export this project ships has been checked through it.
//!
//! # Why the report is read from a file, never stdout
//!
//! Blender writes its own progress to stdout without always terminating the
//! line, so a caller scraping stdout can get the JSON concatenated to
//! something else — a real failure seen during development was a gate reporting
//! `SyntaxError: Unexpected non-whitespace character after JSON` instead of the
//! assertion it was testing. [`inspect`] tells the script to write its JSON to
//! a temp file and reads that.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod live;
pub mod maya;

use std::path::{Path, PathBuf};

/// The inspection script, embedded so the crate is self-contained and cannot
/// drift from a copy: it is the same file the dev tooling runs.
const INSPECT_SCRIPT: &str = include_str!("../../../tools/blender-fbx-import-check.py");

/// The turntable-render script, embedded for the same reason.
const RENDER_SCRIPT: &str = include_str!("../../../tools/blender-render-views.py");

const ANIM_SCRIPT: &str = include_str!("../../../tools/blender-render-animation.py");

/// What Blender found when it imported a file.
///
/// Every field past `imported` is optional because a failed import emits only
/// `file`, `imported: false` and `error`. On success the counts are present.
/// These mirror the keys `tools/blender-fbx-import-check.py` writes.
#[derive(Debug, Clone, PartialEq, serde::Deserialize, serde::Serialize)]
pub struct BlenderReport {
    /// The file's base name, as Blender saw it.
    pub file: String,
    /// Whether the import succeeded at all.
    pub imported: bool,
    /// The importer's error, when `imported` is false.
    #[serde(default)]
    pub error: Option<String>,
    /// Bones across all armatures.
    #[serde(default)]
    pub bones: Option<u32>,
    /// Mesh objects.
    #[serde(default)]
    pub meshes: Option<u32>,
    /// Armature objects.
    #[serde(default)]
    pub armatures: Option<u32>,
    /// Animation actions, by name.
    #[serde(default)]
    pub actions: Vec<String>,
    /// Vertices per mesh, in object order.
    #[serde(default)]
    pub mesh_vertices: Vec<u32>,
    /// Vertices carrying any vertex-group weight.
    #[serde(default)]
    pub weighted_vertices: Option<u32>,
    /// Sum of every vertex's total weight; equals the weighted-vertex count
    /// when every vertex is normalised to one.
    #[serde(default)]
    pub weight_total: Option<f64>,
    /// `action|stack|layer:curves=..,keys=..,range=lo-hi` per action — the
    /// FRAME RANGE is what proves a clip's time axis survived, not its keys.
    #[serde(default)]
    pub action_detail: Vec<String>,
}

/// Why an inspection could not be carried out.
#[derive(Debug, thiserror::Error)]
pub enum BridgeError {
    /// Blender itself could not be located to run.
    #[error("Blender not found: set M2M_BLENDER, or install it at the default path")]
    BlenderNotFound,
    /// Maya (`mayapy`) could not be located to run.
    #[error("mayapy not found: set M2M_MAYAPY, or install Maya at the default path")]
    MayaNotFound,
    /// ffmpeg could not be located to encode a video.
    #[error("ffmpeg not found: set M2M_FFMPEG, or install it (e.g. `brew install ffmpeg`)")]
    FfmpegNotFound,
    /// The subprocess or a temp-file operation failed.
    #[error("running the DCC subprocess: {0}")]
    Spawn(String),
    /// The DCC ran but exited non-zero (an import that failed hard).
    #[error("the DCC exited with {code}: {stderr}")]
    Failed {
        /// Exit code, or -1 when killed by a signal.
        code: i32,
        /// The tail of the DCC's stderr, for the reason.
        stderr: String,
    },
    /// A running Blender's add-on turned the request down.
    #[error("Blender refused the request: {0}")]
    Refused(String),
    /// The report the DCC wrote was not the JSON this expects.
    #[error("the DCC report did not parse: {0}")]
    BadReport(String),
}

/// Resolves the Blender executable.
///
/// `M2M_BLENDER` wins when set, so CI or another machine can point at its own
/// install; otherwise the macOS default is tried. The path is never assumed to
/// exist without a check — `/Applications/Blender.app` is where it happens to
/// sit on the reference machine, not a guarantee.
pub fn blender_path() -> Result<PathBuf, BridgeError> {
    if let Ok(explicit) = std::env::var("M2M_BLENDER") {
        let path = PathBuf::from(explicit);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(BridgeError::BlenderNotFound)
        };
    }
    let default = PathBuf::from("/Applications/Blender.app/Contents/MacOS/Blender");
    if default.is_file() {
        Ok(default)
    } else {
        Err(BridgeError::BlenderNotFound)
    }
}

/// Parses the JSON report the inspection script writes.
///
/// Separated from [`inspect`] so the parsing is testable without Blender: the
/// runners have no Blender, so this is the part CI can cover.
pub fn parse_report(json: &str) -> Result<BlenderReport, BridgeError> {
    serde_json::from_str(json).map_err(|e| BridgeError::BadReport(e.to_string()))
}

/// A private temp folder, removed with everything in it when dropped.
///
/// The render functions hand it back with the images: hold it while reading them.
pub struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Result<Self, BridgeError> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let next = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("m2m-{}-{stamp}-{next}", std::process::id()));
        std::fs::create_dir(&path).map_err(spawn_error)?;
        Ok(Self(path))
    }

    /// Where it is.
    pub fn path(&self) -> &Path {
        &self.0
    }

    fn write(&self, name: &str, bytes: impl AsRef<[u8]>) -> Result<PathBuf, BridgeError> {
        let path = self.0.join(name);
        std::fs::write(&path, bytes).map_err(spawn_error)?;
        Ok(path)
    }

    /// The PNGs in it, in name order; `nothing` is the error when there are none.
    fn pngs(&self, nothing: &str) -> Result<Vec<PathBuf>, BridgeError> {
        let mut pngs: Vec<PathBuf> = std::fs::read_dir(&self.0)
            .map_err(spawn_error)?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "png"))
            .collect();
        pngs.sort();
        if pngs.is_empty() {
            return Err(BridgeError::Spawn(nothing.to_owned()));
        }
        Ok(pngs)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn spawn_error(error: std::io::Error) -> BridgeError {
    BridgeError::Spawn(error.to_string())
}

/// Runs a command to completion; a non-zero exit is an error carrying the last
/// few lines of stderr, where the reason is (the rest is the tool's banner).
fn run(command: &mut std::process::Command) -> Result<std::process::Output, BridgeError> {
    let output = command.output().map_err(spawn_error)?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BridgeError::Failed {
            code: output.status.code().unwrap_or(-1),
            stderr: stderr.lines().rev().take(5).collect::<Vec<_>>().join(" | "),
        });
    }
    Ok(output)
}

/// Runs a DCC on an embedded inspection script and returns the JSON report it
/// wrote to a file — the mechanism the Blender and Maya bridges share.
///
/// Spawns `exe` with the arguments `build_args` derives from the (script, model,
/// report) temp paths and reads the report FILE — never stdout, since a DCC's own
/// progress/licensing chatter would otherwise corrupt the JSON.
///
/// # Errors
///
/// [`BridgeError`] when the subprocess fails to spawn, exits non-zero, or writes
/// no report file.
pub(crate) fn run_report(
    exe: &Path,
    model_extension: &str,
    model_bytes: &[u8],
    script_source: &str,
    build_args: impl Fn(&Path, &Path, &Path) -> Vec<std::ffi::OsString>,
) -> Result<String, BridgeError> {
    let dir = TempDir::new()?;
    let model = dir.write(&format!("model.{model_extension}"), model_bytes)?;
    let script = dir.write("script.py", script_source)?;
    let report = dir.path().join("report.json");
    run(std::process::Command::new(exe).args(build_args(&script, &model, &report)))?;

    std::fs::read_to_string(&report)
        .map_err(|e| BridgeError::Spawn(format!("the DCC wrote no report file: {e}")))
}

/// Renders a `.glb` from `num_views` angles (a turntable) in headless Blender,
/// returning the written PNG paths. An optional `frame` renders that frame of an
/// imported clip, for inspecting a pose mid-animation.
///
/// The first view is the model's front. The PNGs last as long as the [`TempDir`].
///
/// # Errors
///
/// [`BridgeError`] when the subprocess fails or writes no images.
pub fn render_views(
    glb: &[u8],
    num_views: u32,
    frame: Option<i32>,
    mode: &str,
    blender: &Path,
) -> Result<(TempDir, Vec<PathBuf>), BridgeError> {
    let dir = TempDir::new()?;
    let model = dir.write("model.glb", glb)?;
    let script = dir.write("script.py", RENDER_SCRIPT)?;

    let mut command = std::process::Command::new(blender);
    command
        .args(["-b", "--factory-startup", "--python"])
        .arg(&script)
        .arg("--")
        .arg(&model)
        .arg(dir.path())
        .arg(num_views.max(1).to_string())
        .arg(if mode.is_empty() { "solid" } else { mode });
    if let Some(frame) = frame {
        command.arg(frame.to_string());
    }
    run(&mut command)?;
    let pngs = dir.pngs("Blender rendered no images")?;
    Ok((dir, pngs))
}

/// Resolves the ffmpeg executable (to encode rendered frames into a video, and
/// to sample frames from a reference video). `M2M_FFMPEG` wins; otherwise the
/// common install locations and `PATH` are searched. Never assumed present.
pub fn ffmpeg_path() -> Result<PathBuf, BridgeError> {
    if let Ok(explicit) = std::env::var("M2M_FFMPEG") {
        let path = PathBuf::from(explicit);
        return if path.is_file() {
            Ok(path)
        } else {
            Err(BridgeError::FfmpegNotFound)
        };
    }
    let mut candidates: Vec<PathBuf> = [
        "/opt/homebrew/bin/ffmpeg",
        "/usr/local/bin/ffmpeg",
        "/usr/bin/ffmpeg",
        "/opt/local/bin/ffmpeg",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    if let Ok(path_var) = std::env::var("PATH") {
        candidates.extend(std::env::split_paths(&path_var).map(|d| d.join("ffmpeg")));
    }
    candidates
        .into_iter()
        .find(|p| p.is_file())
        .ok_or(BridgeError::FfmpegNotFound)
}

/// Renders every frame of a clip baked into `glb` from one fixed camera, headless.
///
/// Returns the frame PNGs (sorted) and the rate to play them at, for
/// [`encode_video`]. A long clip is thinned to `max_frames`, and its rate drops to
/// match so that it still lasts as long. They are named `frame_%04d.png`.
pub fn render_animation(
    glb: &[u8],
    max_frames: u32,
    blender: &Path,
) -> Result<(TempDir, Vec<PathBuf>, f32), BridgeError> {
    let dir = TempDir::new()?;
    let model = dir.write("model.glb", glb)?;
    let script = dir.write("script.py", ANIM_SCRIPT)?;
    let output = run(std::process::Command::new(blender)
        .args(["-b", "--factory-startup", "--python"])
        .arg(&script)
        .arg("--")
        .arg(&model)
        .arg(dir.path())
        .arg(max_frames.max(1).to_string()))?;
    let fps = String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("FPS "))
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(24.0);
    let pngs = dir.pngs("Blender rendered no frames")?;
    Ok((dir, pngs, fps))
}

/// Encodes `frames_dir`'s `frame_%04d.png` sequence into an mp4 at `out`, `fps`.
pub fn encode_video(
    frames_dir: &Path,
    fps: f32,
    out: &Path,
    ffmpeg: &Path,
) -> Result<(), BridgeError> {
    let pattern = frames_dir.join("frame_%04d.png");
    run(std::process::Command::new(ffmpeg)
        .args(["-y", "-framerate", &fps.max(0.1).to_string(), "-i"])
        .arg(&pattern)
        .args([
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-movflags",
            "+faststart",
        ])
        .arg(out))?;
    Ok(())
}

/// The last timestamp ffmpeg reached, in seconds, from its progress output.
fn last_time_in(progress: &str) -> Option<f32> {
    let clock = progress.rsplit("time=").next()?.split_whitespace().next()?;
    clock.split(':').try_fold(0.0, |total, part| {
        Some(total * 60.0 + part.parse::<f32>().ok()?)
    })
}

/// Samples `count` frames spread evenly over the whole of `video`, for a
/// side-by-side comparison against a rendered clip.
pub fn sample_video_frames(
    video: &Path,
    count: u32,
    ffmpeg: &Path,
) -> Result<(TempDir, Vec<PathBuf>), BridgeError> {
    let dir = TempDir::new()?;
    // Played through once to learn where the picture ends. The duration in the
    // header is missing from browser recordings, and counts audio that runs on.
    let played = run(std::process::Command::new(ffmpeg)
        .arg("-i")
        .arg(video)
        .args(["-map", "0:v:0", "-f", "null", "-"]))?;
    let duration = last_time_in(&String::from_utf8_lossy(&played.stderr))
        .filter(|seconds| *seconds > 0.0)
        .ok_or_else(|| BridgeError::Spawn("ffmpeg could not read the reference video".into()))?;
    let count = count.clamp(1, 64);
    let rate = count as f32 / duration;
    run(std::process::Command::new(ffmpeg)
        .arg("-i")
        .arg(video)
        .args(["-map", "0:v:0", "-vf", &format!("fps={rate},scale=512:-1")])
        .args(["-frames:v", &count.to_string()])
        .arg(dir.path().join("ref_%04d.png")))?;
    let pngs = dir.pngs("ffmpeg sampled no frames from the reference")?;
    Ok((dir, pngs))
}

/// Imports `bytes` in headless Blender and returns what it found.
///
/// `extension` is `"glb"` or `"fbx"` — Blender chooses its importer from the
/// file name, so the temp file is named accordingly.
///
/// # Errors
///
/// [`BridgeError`] when Blender cannot be found, the subprocess fails, or the
/// report does not parse.
pub fn inspect(
    bytes: &[u8],
    extension: &str,
    blender: &Path,
) -> Result<BlenderReport, BridgeError> {
    let json = run_report(
        blender,
        extension,
        bytes,
        INSPECT_SCRIPT,
        |script, model, report| {
            vec![
                std::ffi::OsString::from("--background"),
                std::ffi::OsString::from("--factory-startup"),
                std::ffi::OsString::from("--python"),
                script.as_os_str().to_owned(),
                std::ffi::OsString::from("--"),
                model.as_os_str().to_owned(),
                report.as_os_str().to_owned(),
            ]
        },
    )?;
    parse_report(&json)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_temp_folder_goes_when_its_guard_does() {
        let dir = TempDir::new().expect("creates");
        dir.write("a.png", b"x").expect("writes");
        assert_eq!(dir.pngs("none").expect("lists").len(), 1);
        let path = dir.path().to_owned();
        drop(dir);
        assert!(!path.exists());
    }

    /// The samples span the video: the first is its start, the last its end.
    #[test]
    fn reference_frames_span_the_whole_video() {
        let progress = "time=00:00:01.00 speed=1x\rframe=9 time=00:01:02.50 speed=1x";
        assert_eq!(last_time_in(progress), Some(62.5));
        let Ok(ffmpeg) = ffmpeg_path() else {
            return; // CI has no ffmpeg
        };
        let dir = TempDir::new().unwrap();
        let video = dir.path().join("ref.mp4");
        // Two seconds of black, then two of white.
        run(std::process::Command::new(&ffmpeg)
            .args(["-f", "lavfi", "-i", "color=black:s=64x64:d=2"])
            .args(["-f", "lavfi", "-i", "color=white:s=64x64:d=2"])
            .args(["-filter_complex", "[0][1]concat=n=2"])
            .arg(&video))
        .expect("makes a video");
        // As a browser records it: no duration in the header, few frames a second.
        let recording = dir.path().join("ref.webm");
        run(std::process::Command::new(&ffmpeg)
            .arg("-i")
            .arg(&video)
            .args(["-r", "5", "-c:v", "libvpx", "-live", "1", "-f", "webm"])
            .arg(&recording))
        .expect("makes a recording");
        let (_live, live) = sample_video_frames(&recording, 4, &ffmpeg).expect("samples");
        assert_eq!(live.len(), 4);

        let (_frames, pngs) = sample_video_frames(&video, 4, &ffmpeg).expect("samples");
        assert_eq!(pngs.len(), 4);
        let bytes: Vec<_> = pngs.iter().map(|p| std::fs::read(p).unwrap()).collect();
        assert_eq!(bytes[0], bytes[1], "both black");
        assert_eq!(bytes[2], bytes[3], "both white");
        assert_ne!(bytes[1], bytes[2]);
    }
}

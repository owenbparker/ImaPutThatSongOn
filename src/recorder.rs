//! One recorder per camera: ffmpeg encodes the feed into 1-second MPEG-TS segments plus a small
//! JPEG preview, and this module keeps the wall-clock index of those segments.
//!
//! NDI feeds are received here (see ndi.rs) and piped into ffmpeg as raw video; capture cards,
//! SRT/UDP streams and test patterns are opened by ffmpeg directly.

use crate::config::{now_ms, CameraCfg, Config, SourceCfg};
use crate::index::{CamIndex, Segment};
use crate::ndi;
use parking_lot::Mutex;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

#[derive(Default, Clone, serde::Serialize)]
pub struct CamStatus {
    pub recording: bool,
    pub message: String,
    /// Encoder frames per second (from ffmpeg's progress report).
    pub fps: f64,
    /// Encoding speed vs real time (1.0 = keeping up).
    pub speed: f64,
    /// Frames ffmpeg dropped / duplicated to hold the frame rate (input jitter shows up here).
    pub drop_frames: u64,
    pub dup_frames: u64,
}

pub struct CamRuntime {
    pub index: Mutex<CamIndex>,
    pub preview: Mutex<Option<Arc<Vec<u8>>>>,
    /// Bumped on every new preview picture.
    pub preview_seq: std::sync::atomic::AtomicU64,
    pub status: Mutex<CamStatus>,
    pub cfg: Mutex<CameraCfg>,
    stop: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl CamRuntime {
    pub fn new(cfg: CameraCfg) -> Arc<Self> {
        Arc::new(CamRuntime {
            index: Mutex::new(CamIndex::default()),
            preview: Mutex::new(None),
            preview_seq: std::sync::atomic::AtomicU64::new(0),
            status: Mutex::new(CamStatus::default()),
            cfg: Mutex::new(cfg),
            stop: AtomicBool::new(false),
            child: Mutex::new(None),
        })
    }
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(mut c) = self.child.lock().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
    fn set(&self, recording: bool, msg: impl Into<String>) {
        let mut s = self.status.lock();
        s.recording = recording;
        s.message = msg.into();
    }
}

#[derive(Clone)]
pub struct RecSettings {
    pub ffmpeg: PathBuf,
    pub encoder: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_mbps: u32,
    pub buffer_minutes: u32,
}

impl RecSettings {
    pub fn from(cfg: &Config, ffmpeg: &Path, encoder: &str) -> Self {
        RecSettings {
            ffmpeg: ffmpeg.to_path_buf(),
            encoder: encoder.to_string(),
            width: cfg.width,
            height: cfg.height,
            fps: cfg.fps,
            bitrate_mbps: cfg.bitrate_mbps,
            buffer_minutes: cfg.buffer_minutes,
        }
    }
}

/// Pick the first encoder that actually works on this PC.
pub fn pick_encoder(ffmpeg: &Path, wanted: &str) -> String {
    if wanted != "auto" {
        return wanted.to_string();
    }
    for enc in ["hevc_nvenc", "h264_nvenc"] {
        let ok = Command::new(ffmpeg)
            .args(["-hide_banner", "-loglevel", "error", "-f", "lavfi", "-i", "color=c=black:s=640x360:r=30", "-frames:v", "5", "-c:v", enc, "-f", "null", "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if ok {
            return enc.to_string();
        }
    }
    "libx264".to_string()
}

/// Hardware decoder for playback: NVIDIA (cuda) when the recording encoder is NVIDIA, else
/// D3D11 on Windows. Checked with a real decode of a few frames; "" = software.
pub fn pick_hwaccel(ffmpeg: &Path, encoder: &str, tmp: &Path) -> String {
    let _ = std::fs::create_dir_all(tmp);
    let test = tmp.join("hwtest.ts");
    let quiet = |c: &mut Command| -> bool {
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000);
        }
        c.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status().map(|s| s.success()).unwrap_or(false)
    };
    let made = quiet(Command::new(ffmpeg).args(["-y", "-hide_banner", "-f", "lavfi", "-i", "testsrc2=s=640x360:r=30", "-frames:v", "15", "-c:v", encoder, "-g", "15", "-f", "mpegts"]).arg(&test));
    if !made {
        return String::new();
    }
    let mut cands: Vec<(&str, &str)> = Vec::new();
    if encoder.contains("nvenc") {
        cands.push(("cuda", "cuda"));
    }
    if cfg!(windows) {
        cands.push(("d3d11va", "d3d11"));
    }
    for (h, fmt) in cands {
        if quiet(Command::new(ffmpeg).args(["-hide_banner", "-hwaccel", h, "-hwaccel_output_format", fmt, "-i"]).arg(&test).args(["-f", "null", "-"])) {
            let _ = std::fs::remove_file(&test);
            return h.to_string();
        }
    }
    let _ = std::fs::remove_file(&test);
    String::new()
}

fn encoder_args(s: &RecSettings) -> Vec<String> {
    let g = (s.fps / 2).max(1).to_string();
    let b = format!("{}M", s.bitrate_mbps);
    let b2 = format!("{}M", s.bitrate_mbps * 2);
    let v: Vec<&str> = match s.encoder.as_str() {
        "hevc_nvenc" | "h264_nvenc" => vec![
            "-c:v", &s.encoder, "-preset", "p3", "-tune", "ll", "-rc", "cbr", "-b:v", &b, "-maxrate", &b, "-bufsize", &b, "-g", &g, "-bf", "0", "-forced-idr", "1",
        ],
        _ => vec![
            "-c:v", "libx264", "-preset", "veryfast", "-tune", "zerolatency", "-b:v", &b, "-maxrate", &b, "-bufsize", &b2, "-g", &g, "-keyint_min", &g, "-sc_threshold", "0", "-bf", "0",
        ],
    };
    v.into_iter().map(String::from).collect()
}

/// Splits a user-typed ffmpeg argument string, keeping "quoted parts" together.
pub fn split_args(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q = false;
    for c in s.chars() {
        match c {
            '"' => q = !q,
            c if c.is_whitespace() && !q => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Byte range of the first complete JPEG (FFD8 .. FFD9) in `b`.
fn next_jpeg(b: &[u8]) -> Option<(usize, usize)> {
    let a = b.windows(2).position(|w| w == [0xFF, 0xD8])?;
    let e = b[a + 2..].windows(2).position(|w| w == [0xFF, 0xD9])?;
    Some((a, a + 2 + e + 2))
}

/// ffmpeg input options for a capture device plugged into this PC.
pub fn device_input_args(name: &str, options: &str) -> Vec<String> {
    let mut v: Vec<String> = Vec::new();
    if cfg!(windows) {
        v.extend(["-f", "dshow", "-rtbufsize", "1024M"].map(String::from));
        v.extend(split_args(options));
        v.push("-i".into());
        v.push(format!("video={name}"));
    } else if cfg!(target_os = "macos") {
        v.extend(["-f", "avfoundation"].map(String::from));
        v.extend(split_args(options));
        v.push("-i".into());
        v.push(format!("{name}:none"));
    } else {
        v.extend(["-f", "v4l2"].map(String::from));
        v.extend(split_args(options));
        v.push("-i".into());
        v.push(name.to_string());
    }
    v
}

/// Capture devices (video) on this PC, for the Source dropdown.
pub fn list_devices(ffmpeg: &Path) -> Vec<String> {
    if cfg!(windows) {
        let out = Command::new(ffmpeg)
            .args(["-hide_banner", "-list_devices", "true", "-f", "dshow", "-i", "dummy"])
            .stdin(Stdio::null())
            .output();
        let Ok(out) = out else { return vec![] };
        return parse_dshow_devices(&String::from_utf8_lossy(&out.stderr));
    }
    let mut v: Vec<String> = std::fs::read_dir("/dev")
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path().display().to_string()).filter(|p| p.starts_with("/dev/video")).collect())
        .unwrap_or_default();
    v.sort();
    v
}

/// Reads ffmpeg's dshow device list. Handles both the new `"Name" (video)` lines and the old
/// "DirectShow video devices" section layout.
pub fn parse_dshow_devices(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_video = false;
    for line in text.lines() {
        if line.contains("DirectShow video devices") {
            in_video = true;
            continue;
        }
        if line.contains("DirectShow audio devices") {
            in_video = false;
            continue;
        }
        if line.contains("Alternative name") {
            continue;
        }
        let Some(a) = line.find('"') else { continue };
        let Some(b) = line[a + 1..].find('"') else { continue };
        let name = &line[a + 1..a + 1 + b];
        let rest = &line[a + 1 + b + 1..];
        let video = rest.contains("(video)") || (in_video && !rest.contains("(audio)"));
        if video && !name.is_empty() && !out.iter().any(|n: &String| n == name) {
            out.push(name.to_string());
        }
    }
    out
}

struct RawInput {
    pix_fmt: &'static str,
    width: usize,
    height: usize,
    bpp: usize,
}

fn build_cmd(s: &RecSettings, cam_no: usize, src: &SourceCfg, raw: Option<&RawInput>, run_dir: &Path) -> Command {
    let mut c = Command::new(&s.ffmpeg);
    c.args(["-hide_banner", "-loglevel", "warning", "-nostats", "-progress", "pipe:2"]);
    match (src, raw) {
        (_, Some(r)) => {
            c.args(["-use_wallclock_as_timestamps", "1", "-f", "rawvideo", "-pix_fmt", r.pix_fmt, "-s", &format!("{}x{}", r.width, r.height), "-i", "-"]);
        }
        (SourceCfg::Test, None) => {
            c.args(["-re", "-use_wallclock_as_timestamps", "1", "-f", "lavfi", "-i"]);
            c.arg(format!("testsrc2=size={}x{}:rate={},hue=h={}", s.width, s.height, s.fps, (cam_no * 47) % 360));
        }
        (SourceCfg::Device { name, options }, None) => {
            c.args(["-use_wallclock_as_timestamps", "1"]);
            c.args(device_input_args(name, options));
        }
        (SourceCfg::Stream { url }, None) => {
            c.args(["-use_wallclock_as_timestamps", "1", "-fflags", "nobuffer", "-i", url]);
        }
        (SourceCfg::Ffmpeg { args }, None) => {
            c.args(["-use_wallclock_as_timestamps", "1"]);
            c.args(split_args(args));
        }
        _ => {}
    }
    let fc = format!(
        "[0:v]scale={w}:{h}:flags=bicubic,fps={f},format=yuv420p,split=2[rec][pv];[pv]scale=640:-2:flags=fast_bilinear[pvo]",
        w = s.width,
        h = s.height,
        f = s.fps
    );
    c.args(["-filter_complex", &fc, "-map", "[rec]"]);
    c.args(encoder_args(s));
    c.args(["-an", "-f", "segment", "-segment_time", "1", "-segment_format", "mpegts", "-segment_list"]);
    c.arg(run_dir.join("seg.csv"));
    c.args(["-segment_list_type", "csv", "-reset_timestamps", "0"]);
    c.arg(run_dir.join("%06d.ts"));
    // Live preview for the operator screen: a full-frame-rate MJPEG stream on stdout.
    c.args(["-map", "[pvo]", "-c:v", "mjpeg", "-q:v", "5", "-f", "mjpeg", "pipe:1"]);
    c.stdin(if raw.is_some() { Stdio::piped() } else { Stdio::null() });
    c.stdout(Stdio::piped());
    c.stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    c
}

fn next_run_no(cam_dir: &Path) -> u32 {
    std::fs::read_dir(cam_dir)
        .map(|d| d.filter_map(|e| e.ok()).filter_map(|e| e.file_name().to_str()?.strip_prefix("run")?.parse::<u32>().ok()).max().unwrap_or(0))
        .unwrap_or(0)
        + 1
}

/// Rebuild the index from footage recorded earlier (each run folder keeps start.txt + seg.csv),
/// so clips from before a restart still play. Returns how many segments were found.
pub fn load_history(rt: &CamRuntime, cam_dir: &Path, buffer_minutes: u32) -> usize {
    let Ok(dirs) = std::fs::read_dir(cam_dir) else { return 0 };
    let mut runs: Vec<(u32, PathBuf)> = dirs
        .filter_map(|e| e.ok())
        .filter_map(|e| Some((e.file_name().to_str()?.strip_prefix("run")?.parse::<u32>().ok()?, e.path())))
        .collect();
    runs.sort();
    let keep = if buffer_minutes > 0 { now_ms() as f64 - buffer_minutes as f64 * 60_000.0 } else { f64::MIN };
    let off = rt.cfg.lock().offset_ms as f64;
    let mut idx = rt.index.lock();
    let mut n = 0;
    for (_, dir) in runs {
        let Some(s0) = std::fs::read_to_string(dir.join("start.txt")).ok().and_then(|t| t.trim().parse::<f64>().ok()) else { continue };
        let Ok(csv) = std::fs::read_to_string(dir.join("seg.csv")) else { continue };
        for line in csv.lines() {
            if let Some(seg) = parse_seg_line(line, &dir, s0, off) {
                if seg.end_ms >= keep && seg.file.exists() {
                    idx.push(seg);
                    n += 1;
                }
            }
        }
    }
    n
}

fn parse_seg_line(line: &str, dir: &Path, s0: f64, off: f64) -> Option<Segment> {
    let parts: Vec<&str> = line.trim().split(',').collect();
    if parts.len() < 3 {
        return None;
    }
    let (a, b) = (parts[1].parse::<f64>().ok()?, parts[2].parse::<f64>().ok()?);
    Some(Segment { file: dir.join(parts[0]), start_ms: s0 + a * 1000.0 - off, end_ms: s0 + b * 1000.0 - off })
}

/// Start the recorder thread for one camera. Footage goes to `cam_dir/runN/`.
pub fn start(rt: Arc<CamRuntime>, cam_no: usize, s: RecSettings, cam_dir: PathBuf) {
    std::thread::Builder::new()
        .name(format!("rec{cam_no}"))
        .spawn(move || {
            // Never reuse a run folder: footage from earlier sessions stays playable.
            let mut run = next_run_no(&cam_dir) - 1;
            while !rt.stop.load(Ordering::SeqCst) {
                run += 1;
                let run_dir = cam_dir.join(format!("run{run}"));
                let _ = std::fs::create_dir_all(&run_dir);
                let src = rt.cfg.lock().source.clone();
                let res = match src.ndi_name() {
                    Some(name) => run_ndi(&rt, cam_no, &s, &name, &run_dir),
                    None => run_ffmpeg(&rt, cam_no, &s, &src, None, &run_dir, None),
                };
                if let Err(e) = res {
                    rt.set(false, e.to_string());
                }
                if rt.stop.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            rt.set(false, "stopped");
        })
        .expect("spawn recorder");
}

fn run_ndi(rt: &Arc<CamRuntime>, cam_no: usize, s: &RecSettings, wanted: &str, run_dir: &Path) -> anyhow::Result<()> {
    ndi::available().map_err(anyhow::Error::msg)?;
    rt.set(false, format!("Looking for NDI source \"{wanted}\""));
    let sources = ndi::list_sources(1500)?;
    let Some(full) = ndi::match_source(&sources, wanted) else {
        anyhow::bail!("NDI source \"{wanted}\" not found on the network");
    };
    let recv = ndi::Receiver::connect(&full, &format!("SCC Replay rec {cam_no}"))?;
    // Wait for the first frame to learn size and pixel format.
    let mut first: Option<(usize, usize, u32)> = None;
    for _ in 0..50 {
        recv.capture(200, |f| first = Some((f.width, f.height, f.fourcc)))?;
        if first.is_some() || rt.stop.load(Ordering::SeqCst) {
            break;
        }
    }
    let Some((w, h, fcc)) = first else { anyhow::bail!("No video from NDI source \"{full}\"") };
    let (pix_fmt, bpp) = match fcc {
        ndi::FOURCC_UYVY => ("uyvy422", 2),
        ndi::FOURCC_BGRA | ndi::FOURCC_BGRX => ("bgra", 4),
        ndi::FOURCC_RGBA | ndi::FOURCC_RGBX => ("rgba", 4),
        other => anyhow::bail!("NDI pixel format {other:#x} is not supported yet"),
    };
    let raw = RawInput { pix_fmt, width: w, height: h, bpp };
    run_ffmpeg(rt, cam_no, s, &SourceCfg::Test, Some(&raw), run_dir, Some((recv, fcc, full)))
}

fn run_ffmpeg(
    rt: &Arc<CamRuntime>,
    cam_no: usize,
    s: &RecSettings,
    src: &SourceCfg,
    raw: Option<&RawInput>,
    run_dir: &Path,
    ndi_in: Option<(ndi::Receiver, u32, String)>,
) -> anyhow::Result<()> {
    let mut child = build_cmd(s, cam_no, src, raw, run_dir).spawn().map_err(|e| anyhow::anyhow!("ffmpeg could not start: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let stdin = child.stdin.take();
    *rt.child.lock() = Some(child);
    rt.set(true, "Recording");

    // Start time estimate: wall clock minus ffmpeg's output time; the smallest value seen is the
    // closest (encoder lag only ever adds).
    let start_ms = Arc::new(Mutex::new(f64::INFINITY));
    let last_err = Arc::new(Mutex::new(String::new()));
    {
        // stderr carries ffmpeg's progress report (key=value lines) and its warnings.
        let (start_ms, last_err, rt) = (start_ms.clone(), last_err.clone(), rt.clone());
        std::thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let Some((k, v)) = line.split_once('=').filter(|(k, _)| !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')) else {
                    if !line.trim().is_empty() {
                        *last_err.lock() = line;
                    }
                    continue;
                };
                let v = v.trim();
                match k {
                    "out_time_us" => {
                        if let Ok(us) = v.parse::<f64>() {
                            if us > 0.0 {
                                let est = now_ms() as f64 - us / 1000.0;
                                let mut s = start_ms.lock();
                                if est < *s {
                                    *s = est;
                                }
                            }
                        }
                    }
                    "fps" => rt.status.lock().fps = v.parse().unwrap_or(0.0),
                    "speed" => rt.status.lock().speed = v.trim_end_matches('x').parse().unwrap_or(0.0),
                    "drop_frames" => rt.status.lock().drop_frames = v.parse().unwrap_or(0),
                    "dup_frames" => rt.status.lock().dup_frames = v.parse().unwrap_or(0),
                    _ => {}
                }
            }
        });
    }
    {
        // stdout carries the MJPEG preview: whole JPEGs back to back.
        let rt = rt.clone();
        std::thread::spawn(move || {
            let mut r = stdout;
            let mut buf: Vec<u8> = Vec::with_capacity(1 << 20);
            let mut chunk = vec![0u8; 64 * 1024];
            loop {
                let n = match std::io::Read::read(&mut r, &mut chunk) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => n,
                };
                buf.extend_from_slice(&chunk[..n]);
                let mut last = None;
                let mut start = 0;
                while let Some((a, b)) = next_jpeg(&buf[start..]) {
                    last = Some((start + a, start + b));
                    start += b;
                }
                if let Some((a, b)) = last {
                    *rt.preview.lock() = Some(Arc::new(buf[a..b].to_vec()));
                    rt.preview_seq.fetch_add(1, Ordering::Relaxed);
                }
                buf.drain(..start);
                if buf.len() > 8 << 20 {
                    buf.clear(); // lost sync; start over
                }
            }
        });
    }
    // Segment list + preview follower.
    let done = Arc::new(AtomicBool::new(false));
    {
        let (rt, run_dir, start_ms, done, buffer_minutes) = (rt.clone(), run_dir.to_path_buf(), start_ms.clone(), done.clone(), s.buffer_minutes);
        std::thread::spawn(move || follow(rt, run_dir, start_ms, done, buffer_minutes));
    }

    if let (Some(mut stdin), Some((recv, fcc, full)), Some(r)) = (stdin, ndi_in, raw) {
        let row = r.width * r.bpp;
        let mut buf = vec![0u8; row * r.height];
        let mut silent = 0;
        while !rt.stop.load(Ordering::SeqCst) {
            let mut changed = false;
            let got = recv.capture(500, |f| {
                if f.width != r.width || f.height != r.height || f.fourcc != fcc {
                    changed = true;
                    return;
                }
                for y in 0..r.height {
                    let src = &f.data[y * f.stride..y * f.stride + row];
                    buf[y * row..(y + 1) * row].copy_from_slice(src);
                }
            })?;
            if changed {
                rt.set(false, "NDI format changed, restarting");
                break;
            }
            if !got {
                silent += 1;
                if silent > 10 {
                    rt.set(false, format!("No video from \"{full}\" for 5 s, reconnecting"));
                    break;
                }
                continue;
            }
            silent = 0;
            if stdin.write_all(&buf).is_err() {
                break;
            }
        }
        drop(stdin);
        if let Some(mut c) = rt.child.lock().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    } else {
        loop {
            let exited = {
                let mut g = rt.child.lock();
                match g.as_mut() {
                    Some(c) => c.try_wait().ok().flatten().is_some(),
                    None => true,
                }
            };
            if exited || rt.stop.load(Ordering::SeqCst) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        rt.child.lock().take();
    }
    std::thread::sleep(Duration::from_millis(600));
    done.store(true, Ordering::SeqCst);
    let e = last_err.lock().clone();
    if !rt.stop.load(Ordering::SeqCst) {
        anyhow::bail!(if e.is_empty() { "ffmpeg stopped".to_string() } else { format!("ffmpeg stopped: {e}") });
    }
    Ok(())
}

fn follow(rt: Arc<CamRuntime>, run_dir: PathBuf, start_ms: Arc<Mutex<f64>>, done: Arc<AtomicBool>, buffer_minutes: u32) {
    let csv = run_dir.join("seg.csv");
    let mut consumed = 0usize;
    let mut pending = String::new();
    let mut wrote_start = f64::NAN;
    loop {
        let finished = done.load(Ordering::SeqCst);
        let s0 = *start_ms.lock();
        if s0.is_finite() {
            if let Ok(text) = std::fs::read_to_string(&csv) {
                if text.len() > consumed {
                    pending.push_str(&text[consumed..]);
                    consumed = text.len();
                }
                if !((wrote_start - s0).abs() <= 0.5) {
                    let _ = std::fs::write(run_dir.join("start.txt"), format!("{s0:.1}"));
                    wrote_start = s0;
                }
                while let Some(nl) = pending.find('\n') {
                    let line: String = pending.drain(..=nl).collect();
                    let off = rt.cfg.lock().offset_ms as f64;
                    if let Some(seg) = parse_seg_line(&line, &run_dir, s0, off) {
                        let mut idx = rt.index.lock();
                        idx.push(seg);
                        if buffer_minutes > 0 {
                            let keep = now_ms() as f64 - buffer_minutes as f64 * 60_000.0;
                            for f in idx.prune_before(keep) {
                                let _ = std::fs::remove_file(f);
                            }
                        }
                    }
                }
            }
        }
        if finished {
            break;
        }
        std::thread::sleep(Duration::from_millis(150));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dshow_list() {
        let new = r#"[dshow @ 0x1] "Cam Link 4K" (video)
[dshow @ 0x1]   Alternative name "@device_pnp_\\?\usb"
[dshow @ 0x1] "Microphone (Cam Link 4K)" (audio)
[dshow @ 0x1] "Decklink Video Capture" (video)"#;
        assert_eq!(parse_dshow_devices(new), vec!["Cam Link 4K", "Decklink Video Capture"]);
        let old = "[dshow @ 0x1] DirectShow video devices\n[dshow @ 0x1]  \"USB Cam\"\n[dshow @ 0x1] DirectShow audio devices\n[dshow @ 0x1]  \"Mic\"";
        assert_eq!(parse_dshow_devices(old), vec!["USB Cam"]);
    }
    #[test]
    fn jpeg_split() {
        let b = [0u8, 0xFF, 0xD8, 1, 2, 0xFF, 0xD9, 0xFF, 0xD8, 3];
        assert_eq!(next_jpeg(&b), Some((1, 7)));
        assert_eq!(next_jpeg(&b[7..]), None);
    }
    #[test]
    fn splits_quoted_args() {
        assert_eq!(split_args(r#"-f dshow -i video="Cam Link 4K""#), vec!["-f", "dshow", "-i", "video=Cam Link 4K"]);
    }
}

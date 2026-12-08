//! SCC Replay: multi-camera instant replay for OBS productions, run on its own replay PC.
//!
//! Each camera is recorded into a rolling buffer (recorder.rs), replay channels A/B play clips
//! back out over NDI (channel.rs), and the operator screen is served on http://<pc>:8790.

mod api;
mod channel;
mod config;
mod events;
mod index;
mod ndi;
mod obs;
mod out;
mod recorder;

use channel::{Cams, Channel, PlaySettings};
use config::Config;
use parking_lot::{Mutex, RwLock};
use recorder::{CamRuntime, RecSettings};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct App {
    pub cfg: RwLock<Config>,
    pub cfg_path: PathBuf,
    pub data_dir: PathBuf,
    pub ffmpeg: PathBuf,
    pub encoder: String,
    pub cams: Cams,
    pub channels: Vec<Arc<Channel>>,
    pub store: Mutex<events::Store>,
    pub obs: Arc<obs::Obs>,
    pub marks: Mutex<Marks>,
    /// Settings that only apply after a restart were changed.
    pub restart_needed: Mutex<bool>,
    pub hwaccel: String,
    pub sys: Arc<Mutex<SysStats>>,
    /// Live HEVC feeds to OBS sources, per channel (only while someone watches).
    pub streams: Mutex<std::collections::HashMap<usize, tokio::sync::broadcast::Sender<axum::body::Bytes>>>,
}

/// PC load for the performance readout.
#[derive(Default, Clone, serde::Serialize)]
pub struct SysStats {
    pub cpu: f32,
    pub gpu: Option<f32>,
    pub gpu_enc: Option<f32>,
    pub gpu_dec: Option<f32>,
    pub gpu_name: String,
}

fn watch_system(stats: Arc<Mutex<SysStats>>) {
    std::thread::spawn(move || {
        let mut sys = sysinfo::System::new();
        let mut smi = true;
        loop {
            sys.refresh_cpu_usage();
            stats.lock().cpu = (sys.global_cpu_usage() * 10.0).round() / 10.0;
            if smi {
                let mut c = std::process::Command::new("nvidia-smi");
                c.args(["--query-gpu=name,utilization.gpu,utilization.encoder,utilization.decoder", "--format=csv,noheader,nounits"]);
                #[cfg(windows)]
                {
                    use std::os::windows::process::CommandExt;
                    c.creation_flags(0x0800_0000);
                }
                match c.output() {
                    Ok(o) if o.status.success() => {
                        let t = String::from_utf8_lossy(&o.stdout);
                        let p: Vec<&str> = t.lines().next().unwrap_or("").split(',').map(str::trim).collect();
                        if p.len() >= 4 {
                            let mut s = stats.lock();
                            s.gpu_name = p[0].to_string();
                            s.gpu = p[1].parse().ok();
                            s.gpu_enc = p[2].parse().ok();
                            s.gpu_dec = p[3].parse().ok();
                        }
                    }
                    _ => smi = false, // no NVIDIA driver tools: stop asking
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(1500));
        }
    });
}

#[derive(Default, Clone, serde::Serialize)]
pub struct Marks {
    pub in_ms: Option<f64>,
    pub out_ms: Option<f64>,
}

impl App {
    pub fn cam_dir(&self, i: usize) -> PathBuf {
        let id = self.cams.read()[i].cfg.lock().id.clone();
        self.data_dir.join("footage").join(id)
    }
    pub fn rec_settings(&self) -> RecSettings {
        RecSettings::from(&self.cfg.read(), &self.ffmpeg, &self.encoder)
    }
    pub fn start_camera(&self, i: usize) {
        let rt = self.cams.read()[i].clone();
        let dir = self.cam_dir(i);
        let n = recorder::load_history(&rt, &dir, self.cfg.read().buffer_minutes);
        if n > 0 {
            println!("camera {}: {n} earlier segments still playable", i + 1);
        }
        recorder::start(rt, i, self.rec_settings(), dir);
    }
    pub fn save_cfg(&self) -> std::io::Result<()> {
        self.cfg.read().save(&self.cfg_path)
    }
}

/// Windows: put SCC Replay in a job object that kills every ffmpeg it started when the app
/// closes or crashes, so encoders/decoders never pile up across restarts.
#[cfg(windows)]
fn kill_children_on_exit() {
    use windows_sys::Win32::System::JobObjects::*;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    unsafe {
        let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
        if job.is_null() {
            return;
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        SetInformationJobObject(job, JobObjectExtendedLimitInformation, &info as *const _ as *const _, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
        AssignProcessToJobObject(job, GetCurrentProcess());
        // The handle is kept open on purpose: Windows closes it when this process ends.
    }
}
#[cfg(not(windows))]
fn kill_children_on_exit() {}

/// Earlier SCC Replay runs that crashed may have left ffmpeg recorders running (before the job
/// object existed); stop those that write into this data folder.
#[cfg(windows)]
fn stop_leftover_ffmpeg(data_dir: &Path) {
    let filter = data_dir.display().to_string().replace('\'', "''");
    let ps = format!("Get-CimInstance Win32_Process -Filter \"Name='ffmpeg.exe'\" | Where-Object {{ $_.CommandLine -like '*{filter}*' }} | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &ps]).creation_flags(0x0800_0000).status();
}
#[cfg(not(windows))]
fn stop_leftover_ffmpeg(_: &Path) {}

fn find_ffmpeg(exe_dir: &Path) -> PathBuf {
    let name = if cfg!(windows) { "ffmpeg.exe" } else { "ffmpeg" };
    for p in [exe_dir.join(name), exe_dir.join("ffmpeg").join(name), exe_dir.join("ffmpeg").join("bin").join(name)] {
        if p.exists() {
            return p;
        }
    }
    PathBuf::from(name)
}

fn open_window(url: &str) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Edge app window (no tabs/address bar) if Edge is there, else the default browser.
        let ok = std::process::Command::new("cmd").args(["/C", "start", "", "msedge", &format!("--app={url}")]).creation_flags(0x0800_0000).status().map(|s| s.success()).unwrap_or(false);
        if !ok {
            let _ = std::process::Command::new("cmd").args(["/C", "start", "", url]).creation_flags(0x0800_0000).status();
        }
    }
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).status();
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).spawn();
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let arg = |k: &str| args.iter().position(|a| a == k).and_then(|i| args.get(i + 1)).cloned();
    let exe_dir = std::env::current_exe()?.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("."));
    let data_dir = arg("--data").map(PathBuf::from).or_else(|| std::env::var_os("SCC_REPLAY_DATA").map(PathBuf::from)).unwrap_or_else(|| exe_dir.join("data"));
    std::fs::create_dir_all(&data_dir)?;
    kill_children_on_exit();
    stop_leftover_ffmpeg(&data_dir);
    let cfg_path = data_dir.join("config.json");
    let mut cfg = Config::load(&cfg_path);
    if let Some(p) = arg("--port").and_then(|p| p.parse().ok()) {
        cfg.port = p;
    }
    // Saves the camera ids on first start (and writes a fresh file); the old one stays as .bak.
    cfg.save(&cfg_path)?;
    let ffmpeg = arg("--ffmpeg").map(PathBuf::from).unwrap_or_else(|| find_ffmpeg(&exe_dir));
    let encoder = recorder::pick_encoder(&ffmpeg, &cfg.encoder);
    let hwaccel = if std::env::var_os("SCC_REPLAY_SW_DECODE").is_some() { String::new() } else { recorder::pick_hwaccel(&ffmpeg, &encoder, &data_dir.join("tmp")) };
    println!(
        "SCC Replay {} · data {} · ffmpeg {} · encoder {encoder} · playback decode {}",
        env!("CARGO_PKG_VERSION"),
        data_dir.display(),
        ffmpeg.display(),
        if hwaccel.is_empty() { "CPU" } else { &hwaccel }
    );
    if let Err(e) = ndi::available() {
        println!("NDI: {e} (NDI inputs and the NDI outputs are off; local devices still record)");
    }

    let cams: Cams = Arc::new(RwLock::new(cfg.cameras.iter().cloned().map(CamRuntime::new).collect()));
    let channels: Vec<Arc<Channel>> = cfg.channels.iter().enumerate().map(|(i, n)| Channel::new(n, i.min(cfg.cameras.len().saturating_sub(1)))).collect();
    let store = events::Store::open(&data_dir.join("events.json"));
    let obs = obs::Obs::new(cfg.obs.clone());
    let port = cfg.port;
    let app = Arc::new(App {
        cfg: RwLock::new(cfg),
        cfg_path,
        data_dir: data_dir.clone(),
        ffmpeg: ffmpeg.clone(),
        encoder,
        cams: cams.clone(),
        channels: channels.clone(),
        store: Mutex::new(store),
        obs: obs.clone(),
        marks: Mutex::new(Marks::default()),
        restart_needed: Mutex::new(false),
        hwaccel: hwaccel.clone(),
        sys: Arc::new(Mutex::new(SysStats::default())),
        streams: Mutex::new(Default::default()),
    });
    out::start_raw_server(app.clone(), out::raw_port(port));
    watch_system(app.sys.clone());
    for i in 0..cams.read().len() {
        app.start_camera(i);
    }
    let (w, h, fps, cache) = {
        let c = app.cfg.read();
        (c.width as usize, c.height as usize, c.fps, c.cache_frames)
    };
    for ch in &channels {
        ch.start(
            cams.clone(),
            PlaySettings { ffmpeg: ffmpeg.clone(), width: w, height: h, fps, cache_frames: cache.max(fps as usize * 4), hwaccel: hwaccel.clone(), preview_width: (w / 2).max(320), preview_fps: fps },
        );
    }
    obs.start();

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await.map_err(|e| anyhow::anyhow!("port {port} is busy ({e}); is SCC Replay already open?"))?;
    let url = format!("http://127.0.0.1:{port}/");
    println!("Operator screen: {url}");
    if !args.iter().any(|a| a == "--no-window") {
        open_window(&url);
    }
    let shutdown_app = app.clone();
    axum::serve(listener, api::router(app))
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            for c in shutdown_app.cams.read().iter() {
                c.stop();
            }
            for ch in &shutdown_app.channels {
                ch.stop();
            }
        })
        .await?;
    Ok(())
}

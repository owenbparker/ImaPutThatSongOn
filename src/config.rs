//! Settings saved in <data>/config.json. Every save is atomic and keeps a .bak copy, so a crash
//! mid-write never loses the camera list.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SourceCfg {
    /// "OBS Scene (NDI)": a prebuilt OBS scene or source, sent out of OBS over NDI by DistroAV's
    /// "NDI Dedicated Output" filter, which SCC Replay adds through obs-websocket. Only for
    /// scenes; camera feeds should use `Device` so they are recorded at full quality.
    #[serde(alias = "obs")]
    ObsScene { obs_name: String },
    /// "Local device": a capture card or camera plugged into the replay PC, opened directly
    /// (DirectShow on Windows, V4L2 on Linux). No NDI hop, full quality.
    /// `options` are extra ffmpeg input options, e.g. `-video_size 1920x1080 -framerate 60`.
    Device {
        name: String,
        #[serde(default)]
        options: String,
    },
    /// "NDI source": a camera or PC that is already on the network as NDI.
    Ndi { name: String },
    /// "Stream": an SRT / UDP / RTMP / RTSP stream from an encoder, e.g. `srt://0.0.0.0:9000?mode=listener`.
    Stream { url: String },
    /// "Custom (ffmpeg)": anything ffmpeg can open, e.g. `-f dshow -i video="Cam Link 4K"`.
    Ffmpeg { args: String },
    /// "Test pattern" (for trying the app without cameras).
    Test,
}

impl SourceCfg {
    pub fn ndi_name(&self) -> Option<String> {
        match self {
            SourceCfg::Ndi { name } => Some(name.clone()),
            SourceCfg::ObsScene { obs_name } => Some(obs_ndi_name(obs_name)),
            _ => None,
        }
    }
    pub fn describe(&self) -> String {
        match self {
            SourceCfg::ObsScene { obs_name } => format!("OBS Scene (NDI) · {obs_name}"),
            SourceCfg::Device { name, .. } => format!("Local device · {name}"),
            SourceCfg::Ndi { name } => format!("NDI · {name}"),
            SourceCfg::Stream { url } => format!("Stream · {url}"),
            SourceCfg::Ffmpeg { args } => format!("Custom · {args}"),
            SourceCfg::Test => "Test pattern".into(),
        }
    }
}

/// NDI stream name used for an OBS scene/source sent to the replay PC.
pub fn obs_ndi_name(obs_name: &str) -> String {
    format!("SCC Replay - {obs_name}")
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CameraCfg {
    /// Stable id; footage lives in <data>/footage/<id>, so reordering or removing cameras never
    /// mixes up recordings.
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub short: String,
    /// "", "blue" or "orange" (team colour dot in the UI).
    #[serde(default)]
    pub team: String,
    pub source: SourceCfg,
    /// Added to this camera's times so late feeds line up (ms, + = feed arrives late).
    #[serde(default)]
    pub offset_ms: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ObsCfg {
    /// obs-websocket address of the OBS PC, e.g. ws://10.230.5.20:4455
    pub url: String,
    #[serde(default)]
    pub password: String,
    /// Scene that holds the replay NDI sources and graphics.
    pub replay_scene: String,
    /// Transition used for Take replay / Back to live ("" = OBS's current one).
    #[serde(default)]
    pub transition: String,
}

impl Default for ObsCfg {
    fn default() -> Self {
        ObsCfg { url: "ws://127.0.0.1:4455".into(), password: String::new(), replay_scene: "Replay".into(), transition: String::new() }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Config {
    pub port: u16,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// "auto" picks hevc_nvenc, then h264_nvenc, then libx264.
    pub encoder: String,
    pub bitrate_mbps: u32,
    /// Minutes of footage kept per camera; 0 keeps the whole session.
    pub buffer_minutes: u32,
    /// Decoded frames each replay channel keeps for reverse and frame stepping.
    pub cache_frames: usize,
    /// Bitrate of the HEVC feed to the OBS source (Mbps).
    #[serde(default = "stream_mbps")]
    pub stream_mbps: u32,
    pub cameras: Vec<CameraCfg>,
    pub channels: Vec<String>,
    pub obs: ObsCfg,
}

impl Default for Config {
    fn default() -> Self {
        let cams = [
            ("Observer", "OBS", ""),
            ("Ball cam", "BALL", ""),
            ("Blue 1 POV", "B1", "blue"),
            ("Blue 2 POV", "B2", "blue"),
        ];
        Config {
            port: 8790,
            width: 1920,
            height: 1080,
            fps: 60,
            encoder: "auto".into(),
            bitrate_mbps: 40,
            buffer_minutes: 0,
            cache_frames: 150,
            stream_mbps: 150,
            cameras: cams
                .iter()
                .enumerate()
                .map(|(i, (n, s, t))| CameraCfg { id: format!("cam{:02}", i + 1), name: n.to_string(), short: s.to_string(), team: t.to_string(), source: SourceCfg::Test, offset_ms: 0 })
                .collect(),
            channels: vec!["A".into(), "B".into()],
            obs: ObsCfg::default(),
        }
    }
}

fn stream_mbps() -> u32 {
    150
}

impl Config {
    pub fn load(path: &Path) -> Config {
        for p in [path.to_path_buf(), bak(path)] {
            if let Ok(s) = std::fs::read_to_string(&p) {
                if let Ok(mut c) = serde_json::from_str::<Config>(&s) {
                    c.fill_ids();
                    return c;
                }
                eprintln!("config: {} could not be read, trying the backup", p.display());
            }
        }
        Config::default()
    }
    /// Gives every camera without an id a free "camNN" id.
    pub fn fill_ids(&mut self) {
        for i in 0..self.cameras.len() {
            if self.cameras[i].id.is_empty() {
                self.cameras[i].id = self.free_id();
            }
        }
    }
    pub fn free_id(&self) -> String {
        (1..).map(|n| format!("cam{n:02}")).find(|id| !self.cameras.iter().any(|c| &c.id == id)).unwrap()
    }
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        write_atomic(path, serde_json::to_string_pretty(self).unwrap().as_bytes())
    }
}

pub fn bak(path: &Path) -> PathBuf {
    let mut s = path.as_os_str().to_owned();
    s.push(".bak");
    PathBuf::from(s)
}

/// Write via a temp file + rename, keeping the previous version as <file>.bak.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, data)?;
    if path.exists() {
        let _ = std::fs::copy(path, bak(path));
    }
    std::fs::rename(&tmp, path)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roundtrip_and_backup() {
        let dir = std::env::temp_dir().join(format!("sccr-cfg-{}", now_ms()));
        let p = dir.join("config.json");
        let mut c = Config::default();
        c.save(&p).unwrap();
        c.port = 9999;
        c.save(&p).unwrap();
        assert_eq!(Config::load(&p).port, 9999);
        std::fs::write(&p, "{broken").unwrap();
        assert_eq!(Config::load(&p).port, 8790, "falls back to the .bak copy");
        let _ = std::fs::remove_dir_all(dir);
    }
    #[test]
    fn source_json_shape() {
        let s: SourceCfg = serde_json::from_str(r#"{"kind":"obs","obs_name":"Observer"}"#).unwrap();
        assert_eq!(s.ndi_name().unwrap(), "SCC Replay - Observer");
        let d: SourceCfg = serde_json::from_str(r#"{"kind":"device","name":"Cam Link 4K"}"#).unwrap();
        assert_eq!(d, SourceCfg::Device { name: "Cam Link 4K".into(), options: String::new() });
        assert!(d.ndi_name().is_none(), "local devices never go over NDI");
        assert_eq!(serde_json::to_value(SourceCfg::ObsScene { obs_name: "x".into() }).unwrap()["kind"], "obs_scene");
    }
}

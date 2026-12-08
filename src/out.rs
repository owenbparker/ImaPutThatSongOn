//! Replay channel outputs for the "SCC Replay Channel" OBS source (obs-plugin/).
//!
//! Two transports, picked per source in OBS:
//! - HEVC: `GET http://<replay-pc>:8790/stream/<ch>.ts` is a live MPEG-TS stream, encoded on the
//!   GPU (hevc_nvenc, ultra-low-latency, high bitrate) only while someone is watching. OBS decodes
//!   it with its own media source (hardware decode).
//! - Uncompressed: TCP port 8797 (app port + 7). The client sends `SCCR RAW <ch>\n` and receives
//!   NV12 frames, each after a 32-byte header (see `RAW_MAGIC`). Exact pixels; about 1.5 Gbit/s at
//!   1080p60, so it needs 10 GbE between PCs, or runs on the same PC over loopback.

use crate::App;
use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::sync::mpsc::sync_channel;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::broadcast;

pub const RAW_MAGIC: &[u8; 4] = b"SCRF";
pub const FORMAT_NV12: u32 = 1;

pub fn raw_port(app_port: u16) -> u16 {
    app_port.wrapping_add(7)
}

/// 32-byte little-endian frame header: magic, width, height, fps_num, fps_den, format, length, reserved.
pub fn raw_header(w: u32, h: u32, fps: u32, len: u32) -> [u8; 32] {
    let mut b = [0u8; 32];
    b[..4].copy_from_slice(RAW_MAGIC);
    for (i, v) in [w, h, fps, 1, FORMAT_NV12, len, 0].iter().enumerate() {
        b[4 + i * 4..8 + i * 4].copy_from_slice(&v.to_le_bytes());
    }
    b
}

fn channel_from(app: &App, s: &str) -> Option<usize> {
    let s = s.trim().trim_end_matches(".ts");
    if let Ok(i) = s.parse::<usize>() {
        return (i < app.channels.len()).then_some(i);
    }
    app.channels.iter().position(|c| c.state.lock().name.eq_ignore_ascii_case(s))
}

// ---------------- uncompressed (TCP) ----------------

pub fn start_raw_server(app: Arc<App>, port: u16) {
    std::thread::Builder::new()
        .name("raw-out".into())
        .spawn(move || {
            let l = match TcpListener::bind(("0.0.0.0", port)) {
                Ok(l) => l,
                Err(e) => {
                    eprintln!("uncompressed output: port {port} is busy ({e})");
                    return;
                }
            };
            for s in l.incoming().flatten() {
                let app = app.clone();
                std::thread::spawn(move || {
                    let peer = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                    if let Err(e) = serve_raw(app, s) {
                        eprintln!("uncompressed output to {peer} ended: {e}");
                    }
                });
            }
        })
        .expect("spawn raw server");
}

fn serve_raw(app: Arc<App>, s: TcpStream) -> std::io::Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut line = String::new();
    BufReader::new(s.try_clone()?).take(128).read_line(&mut line)?;
    let parts: Vec<&str> = line.split_whitespace().collect();
    let ch = match parts.as_slice() {
        ["SCCR", "RAW", c] => channel_from(&app, c),
        _ => None,
    };
    let mut s = s;
    let Some(ch) = ch else {
        let _ = s.write_all(b"ERR unknown channel\n");
        return Ok(());
    };
    s.set_nodelay(true)?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    let _ = s.set_read_timeout(None);
    let (w, h, fps) = {
        let c = app.cfg.read();
        (c.width, c.height, c.fps)
    };
    let (tx, rx) = sync_channel::<Arc<Vec<u8>>>(3);
    app.channels[ch].taps.lock().push(tx);
    for f in rx {
        s.write_all(&raw_header(w, h, fps, f.len() as u32))?;
        s.write_all(&f)?;
    }
    Ok(())
}

// ---------------- HEVC (HTTP MPEG-TS) ----------------

fn spawn_encoder(app: &Arc<App>, ch: usize) -> broadcast::Sender<Bytes> {
    let (btx, _) = broadcast::channel::<Bytes>(1024);
    let tx = btx.clone();
    let app = app.clone();
    std::thread::spawn(move || {
        let (w, h, fps, mbps) = {
            let c = app.cfg.read();
            (c.width, c.height, c.fps, c.stream_mbps.max(10))
        };
        let g = fps.to_string();
        let b = format!("{mbps}M");
        let mut c = Command::new(&app.ffmpeg);
        c.args(["-hide_banner", "-loglevel", "error", "-f", "rawvideo", "-pix_fmt", "nv12", "-s", &format!("{w}x{h}"), "-r", &g, "-i", "pipe:0"]);
        if app.encoder.contains("nvenc") {
            c.args(["-c:v", "hevc_nvenc", "-preset", "p2", "-tune", "ull", "-rc", "cbr", "-b:v", &b, "-maxrate", &b, "-bufsize", &b, "-g", &g, "-bf", "0", "-forced-idr", "1"]);
        } else {
            c.args(["-c:v", "libx264", "-preset", "ultrafast", "-tune", "zerolatency", "-b:v", &b, "-maxrate", &b, "-bufsize", &b, "-g", &g, "-bf", "0"]);
        }
        c.args(["-an", "-f", "mpegts", "-flush_packets", "1", "-muxdelay", "0", "-muxpreload", "0", "pipe:1"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            c.creation_flags(0x0800_0000);
        }
        let Ok(mut child) = c.spawn() else {
            app.streams.lock().remove(&ch);
            return;
        };
        let mut stdin = child.stdin.take().unwrap();
        let mut out = child.stdout.take().unwrap();
        let (ftx, frx) = sync_channel::<Arc<Vec<u8>>>(4);
        app.channels[ch].taps.lock().push(ftx);
        std::thread::spawn(move || {
            for f in frx {
                if stdin.write_all(&f).is_err() {
                    break;
                }
            }
        });
        let mut buf = vec![0u8; 188 * 700];
        let mut idle_since: Option<Instant> = None;
        loop {
            let n = match out.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            if tx.receiver_count() == 0 {
                // Nobody watching: stop the encoder after a few seconds (frees an NVENC session).
                let t = *idle_since.get_or_insert_with(Instant::now);
                if t.elapsed() > Duration::from_secs(5) {
                    break;
                }
                continue;
            }
            idle_since = None;
            let _ = tx.send(Bytes::copy_from_slice(&buf[..n]));
        }
        let mut m = app.streams.lock();
        if m.get(&ch).is_some_and(|t| t.same_channel(&tx)) {
            m.remove(&ch);
        }
        drop(m);
        let _ = child.kill();
        let _ = child.wait(); // dropping the stdin writer's channel ends its thread
    });
    btx
}

pub async fn hevc_stream(a: State<Arc<App>>, Path(file): Path<String>) -> Response {
    let app = a.0.clone();
    let Some(ch) = channel_from(&app, &file) else { return (StatusCode::NOT_FOUND, "unknown channel").into_response() };
    let rx = {
        let mut m = app.streams.lock();
        let tx = m.entry(ch).or_insert_with(|| spawn_encoder(&app, ch));
        tx.subscribe()
    };
    let body = futures_util::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(b) => return Some((Ok::<Bytes, std::io::Error>(b), rx)),
                Err(broadcast::error::RecvError::Lagged(_)) => continue,
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    ([(header::CONTENT_TYPE, "video/mp2t"), (header::CACHE_CONTROL, "no-store")], Body::from_stream(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn header_layout() {
        let h = raw_header(1920, 1080, 60, 3_110_400);
        assert_eq!(&h[..4], b"SCRF");
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 1920);
        assert_eq!(u32::from_le_bytes(h[8..12].try_into().unwrap()), 1080);
        assert_eq!(u32::from_le_bytes(h[24..28].try_into().unwrap()), 3_110_400);
    }
}

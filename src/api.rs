//! HTTP + WebSocket API for the operator screen (and for Companion / Stream Deck later).
//!
//! GET  /api/state            everything the screen shows
//! GET  /ws                   the same state, pushed ~7 times a second
//! POST /api/do {"do": ...}   every operator action (see `act`)
//! GET  /api/preview/cam/:i   camera thumbnail (JPEG)   GET /api/preview/ch/:c  channel output (JPEG)
//! GET  /api/sources          capture devices, NDI sources, OBS scenes/inputs for the Source dropdown

use crate::channel::{live_now, QueueItem};
use crate::config::{CameraCfg, SourceCfg};
use crate::events::PlaylistItem;
use crate::recorder::{self, CamRuntime};
use crate::App;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

type S = State<Arc<App>>;

const INDEX: &str = include_str!("../ui/index.html");
const CSS: &str = include_str!("../ui/app.css");
const JS: &str = include_str!("../ui/app.js");

pub fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/", get(|| async { ([(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], INDEX) }))
        .route("/app.css", get(|| async { ([(header::CONTENT_TYPE, "text/css; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], CSS) }))
        .route("/app.js", get(|| async { ([(header::CONTENT_TYPE, "text/javascript; charset=utf-8"), (header::CACHE_CONTROL, "no-store")], JS) }))
        .route("/api/state", get(|a: S| async move { Json(full_state(&a)) }))
        .route("/api/do", post(do_action))
        .route("/api/sources", get(sources))
        .route("/api/preview/cam/:i", get(cam_preview))
        .route("/api/preview/ch/:c", get(ch_preview))
        .route("/ws", get(ws))
        .route("/ws/video", get(video_ws))
        .route("/stream/:file", get(crate::out::hevc_stream))
        .route("/api/channels", get(channels))
        .with_state(app)
}

fn jpeg(data: Option<Arc<Vec<u8>>>) -> Response {
    match data {
        Some(d) => ([(header::CONTENT_TYPE, "image/jpeg"), (header::CACHE_CONTROL, "no-store")], d.as_ref().clone()).into_response(),
        None => StatusCode::NO_CONTENT.into_response(),
    }
}
async fn cam_preview(a: S, Path(i): Path<usize>) -> Response {
    let rt = a.cams.read().get(i).cloned();
    jpeg(rt.and_then(|r| r.preview.lock().clone()))
}
async fn ch_preview(a: S, Path(c): Path<usize>) -> Response {
    jpeg(a.channels.get(c).and_then(|ch| ch.preview.lock().clone()))
}

fn live_state(a: &App) -> Value {
    let cams: Vec<Value> = a
        .cams
        .read()
        .iter()
        .enumerate()
        .map(|(i, rt)| {
            let c = rt.cfg.lock().clone();
            let st = rt.status.lock().clone();
            let idx = rt.index.lock();
            json!({
                "i": i, "id": c.id, "name": c.name, "short": c.short, "team": c.team, "offset_ms": c.offset_ms,
                "source": c.source, "desc": c.source.describe(),
                "recording": st.recording, "message": st.message,
                "fps": st.fps, "speed": st.speed, "drop_frames": st.drop_frames, "dup_frames": st.dup_frames,
                "earliest": idx.earliest(), "latest": idx.latest(),
            })
        })
        .collect();
    let channels: Vec<Value> = a.channels.iter().map(|c| serde_json::to_value(c.state.lock().clone()).unwrap()).collect();
    json!({
        "now": live_now(),
        "cams": cams,
        "channels": channels,
        "marks": *a.marks.lock(),
        "obs": {
            "connected": *a.obs.connected.lock(), "status": a.obs.status.lock().clone(), "program": a.obs.program.lock().clone(),
            "replay_scene": a.obs.cfg.lock().replay_scene.clone(),
        },
        "restart_needed": *a.restart_needed.lock(),
        "sys": a.sys.lock().clone(),
        "hwaccel": a.hwaccel,
    })
}

fn store_state(a: &App) -> Value {
    let s = a.store.lock();
    json!({"events": s.events, "playlists": s.playlists, "pages": s.pages})
}

fn settings_state(a: &App) -> Value {
    let c = a.cfg.read();
    json!({
        "version": env!("CARGO_PKG_VERSION"), "encoder_in_use": a.encoder, "data_dir": a.data_dir.display().to_string(),
        "port": c.port, "width": c.width, "height": c.height, "fps": c.fps, "encoder": c.encoder, "bitrate_mbps": c.bitrate_mbps,
        "buffer_minutes": c.buffer_minutes, "cache_frames": c.cache_frames, "channels": c.channels,
        "obs": {"url": c.obs.url, "has_password": !c.obs.password.is_empty(), "replay_scene": c.obs.replay_scene, "transition": c.obs.transition},
    })
}

fn full_state(a: &App) -> Value {
    json!({"live": live_state(a), "store": store_state(a), "settings": settings_state(a)})
}

async fn ws(a: S, up: WebSocketUpgrade) -> Response {
    let a = a.0.clone();
    up.on_upgrade(move |sock| push(sock, a))
}

async fn push(mut sock: WebSocket, a: Arc<App>) {
    let (mut last_store, mut last_set) = (String::new(), String::new());
    loop {
        let mut msg = json!({"live": live_state(&a)});
        let st = store_state(&a).to_string();
        if st != last_store {
            msg["store"] = serde_json::from_str(&st).unwrap();
            last_store = st;
        }
        let se = settings_state(&a).to_string();
        if se != last_set {
            msg["settings"] = serde_json::from_str(&se).unwrap();
            last_set = se;
        }
        if sock.send(Message::Text(msg.to_string())).await.is_err() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(140)).await;
    }
}

/// For the OBS plugin: the channels and how to reach them.
async fn channels(a: S) -> Json<Value> {
    let c = a.cfg.read();
    let list: Vec<Value> = a.channels.iter().enumerate().map(|(i, ch)| json!({"index": i, "name": ch.state.lock().name})).collect();
    Json(json!({"app": "SCC Replay", "version": env!("CARGO_PKG_VERSION"), "channels": list, "raw_port": crate::out::raw_port(c.port), "width": c.width, "height": c.height, "fps": c.fps}))
}

async fn video_ws(a: S, up: WebSocketUpgrade) -> Response {
    let a = a.0.clone();
    up.on_upgrade(move |sock| push_video(sock, a))
}

/// Pushes every new preview picture as a binary message: [kind (0 = input, 1 = channel), index, JPEG...].
/// Only the newest picture is sent, so a slow screen just gets fewer frames, never a backlog.
async fn push_video(mut sock: WebSocket, a: Arc<App>) {
    use std::collections::HashMap;
    use std::sync::atomic::Ordering;
    let mut seen: HashMap<(u8, usize), (usize, u64)> = HashMap::new();
    loop {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut take = |kind: u8, i: usize, key: usize, seq: u64, pic: Option<Arc<Vec<u8>>>| {
            if seen.get(&(kind, i)) == Some(&(key, seq)) {
                return;
            }
            seen.insert((kind, i), (key, seq));
            if let Some(j) = pic {
                let mut m = Vec::with_capacity(j.len() + 2);
                m.push(kind);
                m.push(i as u8);
                m.extend_from_slice(&j);
                out.push(m);
            }
        };
        for (i, rt) in a.cams.read().iter().enumerate() {
            take(0, i, Arc::as_ptr(rt) as usize, rt.preview_seq.load(Ordering::Relaxed), rt.preview.lock().clone());
        }
        for (i, ch) in a.channels.iter().enumerate() {
            take(1, i, 0, ch.preview_seq.load(Ordering::Relaxed), ch.preview.lock().clone());
        }
        for m in out {
            if sock.send(Message::Binary(m)).await.is_err() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(8)).await;
    }
}

async fn sources(a: S) -> Json<Value> {
    let ff = a.ffmpeg.clone();
    let devices = tokio::task::spawn_blocking(move || recorder::list_devices(&ff)).await.unwrap_or_default();
    let ndi = tokio::task::spawn_blocking(|| crate::ndi::list_sources(1200)).await.ok().and_then(|r| r.ok()).unwrap_or_default();
    let (obs_scenes, obs_inputs, obs_error) = match a.obs.list().await {
        Ok((s, i)) => (s, i, Value::Null),
        Err(e) => (vec![], vec![], json!(e.to_string())),
    };
    Json(json!({"devices": devices, "ndi": ndi, "obs_scenes": obs_scenes, "obs_inputs": obs_inputs, "obs_error": obs_error, "ndi_error": crate::ndi::available().err()}))
}

async fn do_action(a: S, Json(b): Json<Value>) -> Json<Value> {
    match act(&a, &b).await {
        Ok(v) => Json(json!({"ok": true, "result": v})),
        Err(e) => Json(json!({"ok": false, "error": e})),
    }
}

fn num(b: &Value, k: &str) -> Option<f64> {
    b[k].as_f64()
}
fn idx(b: &Value, k: &str) -> Option<usize> {
    b[k].as_u64().map(|v| v as usize)
}
fn id(b: &Value) -> Result<u32, String> {
    b["id"].as_u64().map(|v| v as u32).ok_or_else(|| "missing id".to_string())
}

/// Wall-clock time the operator is looking at on channel `ch`: live (now) or the play head.
fn here(a: &App, ch: usize) -> f64 {
    match a.channels.get(ch) {
        Some(c) => {
            let s = c.state.lock();
            if s.follow_live {
                live_now()
            } else {
                s.pos_ms.unwrap_or_else(live_now)
            }
        }
        None => live_now(),
    }
}

fn cue_event(a: &App, ev_id: u32, only: Option<usize>) -> Result<(), String> {
    let ev = a.store.lock().get(ev_id).cloned().ok_or("That clip no longer exists")?;
    let ncams = a.cams.read().len();
    for (i, ch) in a.channels.iter().enumerate() {
        if only.is_some_and(|o| o != i) {
            continue;
        }
        let angles: Vec<usize> = ev.angles.iter().copied().filter(|c| *c < ncams).collect();
        let cam = angles.get(i).or(angles.first()).copied().unwrap_or(i.min(ncams.saturating_sub(1)));
        ch.cue(cam, ev.in_ms, ev.out_ms, ev.speed, Some(ev.id));
    }
    Ok(())
}

fn fps(a: &App) -> f64 {
    a.cfg.read().fps.max(1) as f64
}

async fn act(a: &Arc<App>, b: &Value) -> Result<Value, String> {
    let what = b["do"].as_str().unwrap_or("");
    let chi = idx(b, "ch").unwrap_or(0);
    let ch = || a.channels.get(chi).cloned().ok_or_else(|| "No such channel".to_string());
    match what {
        // ---- marking and clips ----
        "mark_in" => {
            let t = num(b, "at").unwrap_or_else(|| here(a, chi));
            let mut m = a.marks.lock();
            m.in_ms = Some(t);
            if m.out_ms.is_some_and(|o| o <= t) {
                m.out_ms = None;
            }
        }
        "mark_out" => {
            let t = num(b, "at").unwrap_or_else(|| here(a, chi));
            a.marks.lock().out_ms = Some(t);
        }
        "clear_marks" => *a.marks.lock() = Default::default(),
        "save_clip" | "quick" => {
            let (in_ms, out_ms) = if what == "quick" {
                // "Last N seconds" always counts back from live, whatever the channel shows.
                let secs = num(b, "secs").unwrap_or(10.0);
                let end = live_now();
                (end - secs * 1000.0, end)
            } else {
                let m = a.marks.lock().clone();
                let i = m.in_ms.ok_or("Mark In first")?;
                (i, m.out_ms.unwrap_or_else(|| here(a, chi)))
            };
            let ncams = a.cams.read().len();
            let angles: Vec<usize> = match b["angles"].as_array() {
                Some(v) => v.iter().filter_map(|x| x.as_u64().map(|x| x as usize)).filter(|c| *c < ncams).collect(),
                None => (0..ncams).collect(),
            };
            let page = b["page"].as_u64().unwrap_or(0) as u32;
            let name = b["name"].as_str().unwrap_or("").to_string();
            let tags = b["tags"].as_array().map(|v| v.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
            let new_id = a.store.lock().add(name, in_ms, out_ms, angles, page, tags);
            *a.marks.lock() = Default::default();
            if b["cue"].as_bool().unwrap_or(true) {
                cue_event(a, new_id, None)?;
            }
            return Ok(json!({"id": new_id}));
        }
        "cue" => cue_event(a, id(b)?, idx(b, "ch"))?,
        "update_clip" => {
            let mut s = a.store.lock();
            let e = s.get_mut(id(b)?).ok_or("That clip no longer exists")?;
            if let Some(v) = b["name"].as_str() {
                e.name = v.to_string();
            }
            if let Some(v) = num(b, "speed") {
                e.speed = v.clamp(-400.0, 400.0);
            }
            if let Some(v) = num(b, "in_ms") {
                e.in_ms = v;
            }
            if let Some(v) = num(b, "out_ms") {
                e.out_ms = v;
            }
            if let Some(v) = b["page"].as_u64() {
                e.page = v as u32;
            }
            if let Some(v) = b["angles"].as_array() {
                e.angles = v.iter().filter_map(|x| x.as_u64().map(|x| x as usize)).collect();
            }
            if let Some(v) = b["tags"].as_array() {
                e.tags = v.iter().filter_map(|x| x.as_str().map(String::from)).collect();
            }
            s.save();
        }
        "delete_clip" => a.store.lock().delete(id(b)?),
        "rename_page" => {
            let mut s = a.store.lock();
            let p = idx(b, "page").ok_or("missing page")?;
            while s.pages.len() <= p {
                s.pages.push(String::new());
            }
            s.pages[p] = b["name"].as_str().unwrap_or("").to_string();
            s.save();
        }

        // ---- transport ----
        "play" => {
            let c = ch()?;
            let mut s = c.state.lock();
            if let Some(v) = num(b, "speed") {
                s.speed = v.clamp(-400.0, 400.0);
            }
            if s.follow_live {
                return Err("Cue a clip or mark first (the channel is showing live)".into());
            }
            // Pressing play at the end of a clip plays it again from In.
            if let (Some(p), Some(o), Some(i)) = (s.pos_ms, s.out_ms, s.in_ms) {
                if s.speed > 0.0 && p >= o - 1.0 {
                    s.pos_ms = Some(i);
                }
            }
            s.playing = true;
        }
        "pause" => ch()?.state.lock().playing = false,
        "toggle" => {
            let c = ch()?;
            let playing = c.state.lock().playing;
            return Box::pin(act(a, &json!({"do": if playing { "pause" } else { "play" }, "ch": chi}))).await;
        }
        "speed" => {
            let c = ch()?;
            c.state.lock().speed = num(b, "speed").unwrap_or(100.0).clamp(-400.0, 400.0);
        }
        "step" => {
            let f = fps(a);
            let c = ch()?;
            let mut s = c.state.lock();
            if s.follow_live {
                s.follow_live = false;
                s.pos_ms = Some(live_now() - 300.0);
            }
            s.playing = false;
            let n = num(b, "frames").unwrap_or(1.0);
            s.pos_ms = s.pos_ms.map(|p| p + n * 1000.0 / f);
        }
        "seek" => {
            let c = ch()?;
            let mut s = c.state.lock();
            if s.follow_live {
                s.follow_live = false;
                s.pos_ms = Some(live_now() - 300.0);
                s.playing = false;
            }
            if let Some(t) = num(b, "at") {
                s.pos_ms = Some(t);
            } else {
                let d = num(b, "delta_ms").unwrap_or(0.0);
                s.pos_ms = s.pos_ms.map(|p| p + d);
            }
        }
        "to_in" => {
            let c = ch()?;
            let mut s = c.state.lock();
            s.playing = false;
            s.pos_ms = s.in_ms.or(s.pos_ms);
        }
        "to_out" => {
            let c = ch()?;
            let mut s = c.state.lock();
            s.playing = false;
            s.pos_ms = s.out_ms.or(s.pos_ms);
        }
        "angle" => {
            let cam = idx(b, "cam").ok_or("missing cam")?;
            if cam >= a.cams.read().len() {
                return Err("No such camera".into());
            }
            ch()?.state.lock().cam = cam;
        }
        "live" => ch()?.go_live(),
        "freeze" => {
            // Stop following live and hold the current frame (start of a "Recorded" replay).
            let c = ch()?;
            let mut s = c.state.lock();
            if s.follow_live {
                s.follow_live = false;
                s.playing = false;
                s.pos_ms = Some(live_now() - 300.0);
            }
        }
        "on_air" => {
            let c = ch()?;
            c.state.lock().on_air = b["on"].as_bool().unwrap_or(true);
        }

        // ---- playlists ----
        "playlist_new" => {
            let n = a.store.lock().new_playlist(b["name"].as_str().unwrap_or("Playlist").to_string());
            return Ok(json!({"id": n}));
        }
        "playlist_rename" => {
            let mut s = a.store.lock();
            let p = s.playlist_mut(b["playlist"].as_u64().unwrap_or(0) as u32).ok_or("No such playlist")?;
            p.name = b["name"].as_str().unwrap_or("").to_string();
            s.save();
        }
        "playlist_delete" => {
            let mut s = a.store.lock();
            let pid = b["playlist"].as_u64().unwrap_or(0) as u32;
            if s.playlists.len() <= 1 {
                return Err("Keep at least one playlist".into());
            }
            s.playlists.retain(|p| p.id != pid);
            s.save();
        }
        "playlist_add" => {
            let ev = id(b)?;
            let mut s = a.store.lock();
            let speed = s.get(ev).map(|e| e.speed).ok_or("That clip no longer exists")?;
            let p = s.playlist_mut(b["playlist"].as_u64().unwrap_or(0) as u32).ok_or("No such playlist")?;
            p.items.push(PlaylistItem { event_id: ev, cam: idx(b, "cam"), speed, transition: "cut".into() });
            s.save();
        }
        "playlist_item" => {
            let mut s = a.store.lock();
            let p = s.playlist_mut(b["playlist"].as_u64().unwrap_or(0) as u32).ok_or("No such playlist")?;
            let i = idx(b, "index").ok_or("missing index")?;
            let it = p.items.get_mut(i).ok_or("No such row")?;
            if let Some(v) = num(b, "speed") {
                it.speed = v.clamp(-400.0, 400.0);
            }
            if b.get("cam").is_some() {
                it.cam = idx(b, "cam");
            }
            if let Some(v) = b["transition"].as_str() {
                it.transition = v.to_string();
            }
            s.save();
        }
        "playlist_remove" => {
            let mut s = a.store.lock();
            let p = s.playlist_mut(b["playlist"].as_u64().unwrap_or(0) as u32).ok_or("No such playlist")?;
            let i = idx(b, "index").ok_or("missing index")?;
            if i < p.items.len() {
                p.items.remove(i);
            }
            s.save();
        }
        "playlist_move" => {
            let mut s = a.store.lock();
            let p = s.playlist_mut(b["playlist"].as_u64().unwrap_or(0) as u32).ok_or("No such playlist")?;
            let (f, t) = (idx(b, "from").ok_or("missing from")?, idx(b, "to").ok_or("missing to")?);
            if f < p.items.len() && t < p.items.len() {
                let it = p.items.remove(f);
                p.items.insert(t, it);
            }
            s.save();
        }
        "playlist_play" => {
            let pid = b["playlist"].as_u64().unwrap_or(0) as u32;
            let from = idx(b, "from").unwrap_or(0);
            let items: Vec<QueueItem> = {
                let s = a.store.lock();
                let p = s.playlists.iter().find(|p| p.id == pid).ok_or("No such playlist")?;
                p.items
                    .iter()
                    .skip(from)
                    .filter_map(|it| {
                        let e = s.get(it.event_id)?;
                        Some(QueueItem { event_id: e.id, cam: it.cam.or(e.angles.first().copied()).unwrap_or(0), in_ms: e.in_ms, out_ms: e.out_ms, speed: it.speed })
                    })
                    .collect()
            };
            let Some(first) = items.first().cloned() else { return Err("The playlist is empty".into()) };
            let c = ch()?;
            c.cue(first.cam, first.in_ms, first.out_ms, first.speed, Some(first.event_id));
            let mut s = c.state.lock();
            s.queue = items[1..].to_vec();
            s.playlist = Some(pid);
            s.playing = b["start"].as_bool().unwrap_or(true);
        }

        // ---- OBS ----
        "take" => a.obs.take_replay().await.map_err(|e| e.to_string())?,
        "back" => a.obs.back_to_live().await.map_err(|e| e.to_string())?,
        "obs_settings" => {
            {
                let mut c = a.cfg.write();
                if let Some(v) = b["url"].as_str() {
                    c.obs.url = crate::obs::normalize_url(v);
                }
                if let Some(v) = b["password"].as_str() {
                    c.obs.password = v.to_string();
                }
                if let Some(v) = b["replay_scene"].as_str() {
                    c.obs.replay_scene = v.to_string();
                }
                if let Some(v) = b["transition"].as_str() {
                    c.obs.transition = v.to_string();
                }
                *a.obs.cfg.lock() = c.obs.clone();
            }
            a.save_cfg().map_err(|e| e.to_string())?;
            a.obs.start();
        }

        // ---- inputs ----
        "camera_set" => {
            let i = idx(b, "i").ok_or("missing i")?;
            let mut cam: CameraCfg = serde_json::from_value(b["cam"].clone()).map_err(|e| format!("Bad camera settings: {e}"))?;
            let old = a.cams.read().get(i).cloned().ok_or("No such camera")?;
            let before = old.cfg.lock().clone();
            cam.id = before.id.clone();
            let mut note = Value::Null;
            if let SourceCfg::ObsScene { obs_name } = &cam.source {
                if before.source != cam.source {
                    if let Err(e) = a.obs.ensure_ndi_output(obs_name).await {
                        note = json!(format!("Saved, but OBS could not turn on the NDI output: {e}"));
                    }
                }
            }
            a.cfg.write().cameras[i] = cam.clone();
            a.save_cfg().map_err(|e| e.to_string())?;
            if before.source != cam.source || before.offset_ms != cam.offset_ms {
                old.stop();
                a.cams.write()[i] = CamRuntime::new(cam);
                a.start_camera(i);
            } else {
                *old.cfg.lock() = cam;
            }
            return Ok(json!({"note": note}));
        }
        "camera_add" => {
            let i = {
                let mut c = a.cfg.write();
                let id = c.free_id();
                let n = c.cameras.len() + 1;
                let cam = CameraCfg { id, name: format!("Camera {n}"), short: format!("C{n}"), team: String::new(), source: SourceCfg::Test, offset_ms: 0 };
                c.cameras.push(cam.clone());
                a.cams.write().push(CamRuntime::new(cam));
                c.cameras.len() - 1
            };
            a.save_cfg().map_err(|e| e.to_string())?;
            a.start_camera(i);
            return Ok(json!({"i": i}));
        }
        "camera_remove" => {
            // Footage stays on disk (footage/<id>); only the input is removed.
            let i = idx(b, "i").ok_or("missing i")?;
            let n = a.cams.read().len();
            if i >= n || n <= 1 {
                return Err("Keep at least one input".into());
            }
            let rt = a.cams.write().remove(i);
            rt.stop();
            a.cfg.write().cameras.remove(i);
            a.save_cfg().map_err(|e| e.to_string())?;
            let fix = |c: usize| if c > i { c - 1 } else { c };
            {
                let mut s = a.store.lock();
                for e in &mut s.events {
                    e.angles = e.angles.iter().filter(|c| **c != i).map(|c| fix(*c)).collect();
                }
                for p in &mut s.playlists {
                    for it in &mut p.items {
                        it.cam = it.cam.filter(|c| *c != i).map(fix);
                    }
                }
                s.save();
            }
            for c in &a.channels {
                let mut s = c.state.lock();
                s.cam = if s.cam == i { 0 } else { fix(s.cam) };
            }
        }
        "obs_ndi" => {
            let name = b["name"].as_str().ok_or("missing name")?;
            let ndi = a.obs.ensure_ndi_output(name).await.map_err(|e| e.to_string())?;
            return Ok(json!({"ndi": ndi}));
        }
        "settings" => {
            {
                let mut c = a.cfg.write();
                if let Some(v) = b["width"].as_u64() {
                    c.width = v as u32;
                }
                if let Some(v) = b["height"].as_u64() {
                    c.height = v as u32;
                }
                if let Some(v) = b["fps"].as_u64() {
                    c.fps = (v as u32).clamp(1, 120);
                }
                if let Some(v) = b["bitrate_mbps"].as_u64() {
                    c.bitrate_mbps = (v as u32).clamp(2, 200);
                }
                if let Some(v) = b["buffer_minutes"].as_u64() {
                    c.buffer_minutes = v as u32;
                }
                if let Some(v) = b["encoder"].as_str() {
                    c.encoder = v.to_string();
                }
            }
            a.save_cfg().map_err(|e| e.to_string())?;
            *a.restart_needed.lock() = true;
        }
        _ => return Err(format!("Unknown action \"{what}\"")),
    }
    Ok(Value::Null)
}

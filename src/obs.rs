//! obs-websocket v5 client for the OBS PC: lists scenes and sources, turns on an NDI output
//! (DistroAV "NDI Dedicated Output" filter) for an OBS scene picked as "OBS Scene (NDI)", and
//! takes the replay scene to program / back to the previous scene.

use crate::config::{obs_ndi_name, ObsCfg};
use anyhow::{anyhow, bail, Result};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use parking_lot::Mutex;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message;

/// DistroAV's NDI output filter (src/ndi-filter.cpp: id "ndi_filter", setting "ndi_filter_ndiname").
pub const NDI_FILTER_KIND: &str = "ndi_filter";
pub const NDI_FILTER_NAME: &str = "SCC Replay NDI";

type Req = (String, Value, oneshot::Sender<Result<Value>>);

pub struct Obs {
    pub cfg: Mutex<ObsCfg>,
    pub status: Mutex<String>,
    pub connected: Mutex<bool>,
    /// Program scene before "Take replay", for "Back to live".
    pub before_replay: Mutex<Option<String>>,
    pub program: Mutex<String>,
    tx: Mutex<Option<mpsc::UnboundedSender<Req>>>,
    gen: Mutex<u64>,
}

/// Turns whatever was typed into a WebSocket address OBS accepts:
/// "10.0.0.5", "10.0.0.5:4455", "http://10.0.0.5", "ws://host:4455/" -> "ws://10.0.0.5:4455".
/// https:// and wss:// become wss://. No port means OBS's default 4455.
pub fn normalize_url(input: &str) -> String {
    let t = input.trim();
    if t.is_empty() {
        return String::new();
    }
    let lower = t.to_ascii_lowercase();
    let (secure, rest) = match lower.find("://") {
        Some(i) => (matches!(&lower[..i], "https" | "wss"), &t[i + 3..]),
        None => (false, t),
    };
    let host_port = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    let host_port = host_port.rsplit('@').next().unwrap_or(host_port); // drop user:pass@
    let has_port = if host_port.starts_with('[') {
        host_port.contains("]:")
    } else {
        host_port.matches(':').count() == 1 && host_port.rsplit(':').next().is_some_and(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
    };
    let host_port = host_port.trim_end_matches(':');
    format!("{}://{}{}", if secure { "wss" } else { "ws" }, host_port, if has_port { "" } else { ":4455" })
}

/// Plain-language reason a connection failed.
fn explain_connect(url: &str, e: &tokio_tungstenite::tungstenite::Error) -> String {
    let host = url.split("://").nth(1).unwrap_or(url);
    let m = e.to_string().to_lowercase();
    if m.contains("refused") {
        format!("{host} answered, but nothing is listening on that port. In OBS: Tools > WebSocket Server Settings > Enable WebSocket server, and check the port (default 4455).")
    } else if m.contains("timed out") || m.contains("unreachable") || m.contains("no route") {
        format!("Can't reach {host}. Check the OBS PC's IP address, that both PCs are on the same network, and that Windows Firewall on the OBS PC allows OBS (port 4455).")
    } else if m.contains("dns") || m.contains("resolve") || m.contains("lookup") || m.contains("known") {
        format!("\"{host}\" isn't a known PC name. Use the OBS PC's IP address (OBS: Tools > WebSocket Server Settings > Show Connect Info).")
    } else {
        format!("Could not connect to {host} ({e})")
    }
}

pub fn auth_string(password: &str, salt: &str, challenge: &str) -> String {
    let b64 = base64::engine::general_purpose::STANDARD;
    let secret = b64.encode(Sha256::digest(format!("{password}{salt}").as_bytes()));
    b64.encode(Sha256::digest(format!("{secret}{challenge}").as_bytes()))
}

impl Obs {
    pub fn new(cfg: ObsCfg) -> Arc<Self> {
        Arc::new(Obs {
            cfg: Mutex::new(cfg),
            status: Mutex::new("Not connected".into()),
            connected: Mutex::new(false),
            before_replay: Mutex::new(None),
            program: Mutex::new(String::new()),
            tx: Mutex::new(None),
            gen: Mutex::new(0),
        })
    }

    /// Keeps a connection open (reconnects every 3 s). Call again after changing the settings.
    pub fn start(self: &Arc<Self>) {
        let my_gen = {
            let mut g = self.gen.lock();
            *g += 1;
            *g
        };
        *self.tx.lock() = None;
        let me = self.clone();
        tokio::spawn(async move {
            while *me.gen.lock() == my_gen {
                let url = me.cfg.lock().url.clone();
                if url.trim().is_empty() {
                    *me.status.lock() = "OBS link off (no address)".into();
                    return;
                }
                if let Err(e) = me.session(my_gen).await {
                    *me.connected.lock() = false;
                    *me.tx.lock() = None;
                    if *me.gen.lock() == my_gen {
                        *me.status.lock() = format!("OBS: {e}");
                    }
                }
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
        });
    }

    async fn session(self: &Arc<Self>, my_gen: u64) -> Result<()> {
        let (url, password) = {
            let c = self.cfg.lock();
            (normalize_url(&c.url), c.password.clone())
        };
        let host = url.split("://").nth(1).unwrap_or(&url).to_string();
        *self.status.lock() = format!("Connecting to {host}…");
        let (ws, _) = tokio::time::timeout(Duration::from_secs(4), tokio_tungstenite::connect_async(url.as_str()))
            .await
            .map_err(|_| anyhow!("No answer from {host}. Check the OBS PC's IP address and that Windows Firewall on the OBS PC allows OBS (port 4455)."))?
            .map_err(|e| anyhow!("{}", explain_connect(&url, &e)))?;
        let (mut wr, mut rd) = ws.split();
        let hello = next_json(&mut rd).await?;
        if hello["op"] != 0 {
            bail!("unexpected first message");
        }
        let mut ident = json!({"rpcVersion": 1, "eventSubscriptions": 4}); // Scenes events
        if let Some(a) = hello["d"]["authentication"].as_object() {
            if password.is_empty() {
                bail!("OBS asks for a password. Copy it from OBS: Tools > WebSocket Server Settings > Show Connect Info.");
            }
            let (salt, ch) = (a["salt"].as_str().unwrap_or(""), a["challenge"].as_str().unwrap_or(""));
            ident["authentication"] = json!(auth_string(&password, salt, ch));
        }
        wr.send(Message::Text(json!({"op": 1, "d": ident}).to_string())).await?;
        let id = next_json(&mut rd).await.map_err(|e| {
            let m = e.to_string();
            if m.contains("4009") || m.to_lowercase().contains("auth") || password.is_empty() {
                anyhow!("Wrong password. Copy it from OBS: Tools > WebSocket Server Settings > Show Connect Info.")
            } else {
                anyhow!("OBS closed the connection while logging in ({m})")
            }
        })?;
        if id["op"] != 2 {
            bail!("OBS refused the connection");
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<Req>();
        *self.tx.lock() = Some(tx);
        *self.connected.lock() = true;
        *self.status.lock() = format!("Connected to {host}");
        let me = self.clone();
        tokio::spawn(async move {
            if let Ok(v) = me.call("GetCurrentProgramScene", json!({})).await {
                *me.program.lock() = v["currentProgramSceneName"].as_str().unwrap_or("").to_string();
            }
        });

        let mut pending: HashMap<String, oneshot::Sender<Result<Value>>> = HashMap::new();
        let mut n: u64 = 0;
        loop {
            if *self.gen.lock() != my_gen {
                return Ok(());
            }
            tokio::select! {
                req = rx.recv() => {
                    let Some((kind, data, reply)) = req else { return Ok(()) };
                    n += 1;
                    let rid = format!("r{n}");
                    let msg = json!({"op": 6, "d": {"requestType": kind, "requestId": rid, "requestData": data}});
                    if let Err(e) = wr.send(Message::Text(msg.to_string())).await {
                        let _ = reply.send(Err(anyhow!("send failed: {e}")));
                        bail!("connection lost");
                    }
                    pending.insert(rid, reply);
                }
                msg = rd.next() => {
                    let Some(msg) = msg else { bail!("OBS closed the connection") };
                    let msg = msg?;
                    let Message::Text(t) = msg else { continue };
                    let v: Value = serde_json::from_str(&t).unwrap_or(Value::Null);
                    match v["op"].as_i64() {
                        Some(7) => {
                            let d = &v["d"];
                            if let Some(reply) = d["requestId"].as_str().and_then(|r| pending.remove(r)) {
                                let st = &d["requestStatus"];
                                let res = if st["result"].as_bool() == Some(true) {
                                    Ok(d["responseData"].clone())
                                } else {
                                    Err(anyhow!("{} (code {})", st["comment"].as_str().unwrap_or("OBS error"), st["code"]))
                                };
                                let _ = reply.send(res);
                            }
                        }
                        Some(5) => {
                            if v["d"]["eventType"] == "CurrentProgramSceneChanged" {
                                *self.program.lock() = v["d"]["eventData"]["sceneName"].as_str().unwrap_or("").to_string();
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    pub async fn call(&self, kind: &str, data: Value) -> Result<Value> {
        let tx = self.tx.lock().clone().ok_or_else(|| anyhow!("OBS is not connected ({})", self.status.lock()))?;
        let (otx, orx) = oneshot::channel();
        tx.send((kind.to_string(), data, otx)).map_err(|_| anyhow!("OBS is not connected"))?;
        tokio::time::timeout(Duration::from_secs(5), orx).await.map_err(|_| anyhow!("OBS did not answer"))?.map_err(|_| anyhow!("OBS connection closed"))?
    }

    /// Scenes and inputs (sources) in OBS, for the Source dropdown.
    pub async fn list(&self) -> Result<(Vec<String>, Vec<String>)> {
        let sc = self.call("GetSceneList", json!({})).await?;
        let mut scenes: Vec<String> = sc["scenes"].as_array().map(|a| a.iter().filter_map(|s| s["sceneName"].as_str().map(String::from)).collect()).unwrap_or_default();
        scenes.reverse(); // OBS lists bottom-up
        let inp = self.call("GetInputList", json!({})).await?;
        let inputs = inp["inputs"].as_array().map(|a| a.iter().filter_map(|s| s["inputName"].as_str().map(String::from)).collect()).unwrap_or_default();
        Ok((scenes, inputs))
    }

    /// Adds (or updates) the NDI output filter on an OBS scene/source so the replay PC can record it.
    pub async fn ensure_ndi_output(&self, obs_name: &str) -> Result<String> {
        let ndi = obs_ndi_name(obs_name);
        let settings = json!({"ndi_filter_ndiname": ndi});
        let made = self
            .call("CreateSourceFilter", json!({"sourceName": obs_name, "filterName": NDI_FILTER_NAME, "filterKind": NDI_FILTER_KIND, "filterSettings": settings}))
            .await;
        if let Err(e) = made {
            let msg = e.to_string();
            if msg.contains("code 601") {
                // Already there: make sure the name is right and it is switched on.
                self.call("SetSourceFilterSettings", json!({"sourceName": obs_name, "filterName": NDI_FILTER_NAME, "filterSettings": settings})).await?;
            } else if msg.contains("code 604") || msg.to_lowercase().contains("kind") {
                bail!("DistroAV (NDI) is not installed in OBS, so OBS can't send \"{obs_name}\" over NDI");
            } else {
                return Err(e);
            }
        }
        self.call("SetSourceFilterEnabled", json!({"sourceName": obs_name, "filterName": NDI_FILTER_NAME, "filterEnabled": true})).await?;
        Ok(ndi)
    }

    pub async fn take_replay(&self) -> Result<()> {
        let (scene, tr) = {
            let c = self.cfg.lock();
            (c.replay_scene.clone(), c.transition.clone())
        };
        let cur = self.call("GetCurrentProgramScene", json!({})).await?;
        let cur = cur["currentProgramSceneName"].as_str().unwrap_or("").to_string();
        if cur != scene {
            *self.before_replay.lock() = Some(cur);
        }
        if !tr.is_empty() {
            self.call("SetCurrentSceneTransition", json!({"transitionName": tr})).await?;
        }
        self.call("SetCurrentProgramScene", json!({"sceneName": scene})).await?;
        Ok(())
    }

    pub async fn back_to_live(&self) -> Result<()> {
        let Some(prev) = self.before_replay.lock().clone() else { bail!("No scene to go back to (Take replay was not used)") };
        let tr = self.cfg.lock().transition.clone();
        if !tr.is_empty() {
            self.call("SetCurrentSceneTransition", json!({"transitionName": tr})).await?;
        }
        self.call("SetCurrentProgramScene", json!({"sceneName": prev})).await?;
        Ok(())
    }
}

async fn next_json<S>(rd: &mut S) -> Result<Value>
where
    S: StreamExt<Item = std::result::Result<Message, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let m = tokio::time::timeout(Duration::from_secs(4), rd.next()).await.map_err(|_| anyhow!("timed out"))?;
        match m {
            Some(Ok(Message::Text(t))) => return Ok(serde_json::from_str(&t)?),
            Some(Ok(Message::Close(f))) => bail!("closed{}", f.map(|f| format!(" {} {}", u16::from(f.code), f.reason)).unwrap_or_default()),
            None => bail!("closed"),
            Some(Ok(_)) => continue,
            Some(Err(e)) => bail!("{e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forgiving_addresses() {
        for (i, o) in [
            ("http://10.230.5.125", "ws://10.230.5.125:4455"),
            ("10.230.5.125", "ws://10.230.5.125:4455"),
            ("10.230.5.125:4460", "ws://10.230.5.125:4460"),
            (" ws://10.0.0.2:4455/ ", "ws://10.0.0.2:4455"),
            ("HTTP://obs-pc:4455/path", "ws://obs-pc:4455"),
            ("https://obs.example", "wss://obs.example:4455"),
            ("wss://obs.example:443", "wss://obs.example:443"),
            ("10.0.0.2:", "ws://10.0.0.2:4455"),
            ("localhost", "ws://localhost:4455"),
        ] {
            assert_eq!(normalize_url(i), o, "{i}");
        }
    }
    #[test]
    fn auth_matches_protocol_example() {
        // Values computed per the obs-websocket v5 spec: base64(sha256(base64(sha256(pw+salt)) + challenge)).
        let a = auth_string("supersecretpassword", "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=", "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY=");
        assert_eq!(a.len(), 44);
        assert_eq!(a, auth_string("supersecretpassword", "lM1GncleQOaCu9lT1yeUZhFYnqhsLLP1G5lAGo3ixaI=", "+IxH4CnCiqpX1rM9scsNynZzbOe4KhDeYcTNS3PDaeY="));
    }
}

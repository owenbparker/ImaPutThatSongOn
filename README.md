# SCC Replay

Multi-camera instant replay for SCC's OBS productions, in the style of vMix Replay / Vizrt 3Play.
It runs on its **own replay PC**: it records every input into a rolling buffer, lets the operator
mark and replay moments from any angle at any speed, and sends replay channels **A** and **B** back
to OBS over NDI (`SCC Replay A`, `SCC Replay B`).

## Run it

1. Unzip `SCC-Replay-…-win64.zip` anywhere (e.g. `C:\SCC Replay`) and start **SCC Replay.exe**.
   The operator screen opens (Edge app window) at `http://127.0.0.1:8790`; other PCs on the network
   can open `http://<replay-pc>:8790`.
2. Install the **NDI runtime** (NDI Tools, or DistroAV) on the replay PC for NDI inputs and the
   A/B outputs. Local capture devices record without NDI.
3. **Inputs** (top bar): for each input pick a Source:
   - **OBS Scene (NDI)** – a prebuilt OBS scene. SCC Replay connects to OBS and switches on an NDI
     output (DistroAV "NDI Dedicated Output" filter) for that scene.
   - **Local device** – a capture card / camera on the replay PC, recorded directly at full quality.
     Extra options such as `-video_size 1920x1080 -framerate 60` can be added.
   - **NDI source** – a camera or PC already on the network as NDI.
   - **Stream (SRT/UDP)** – e.g. `srt://0.0.0.0:9000?mode=listener`.
   - **Custom (ffmpeg)** / **Test pattern**.
4. **Settings**: OBS WebSocket address + password, the replay scene used by TAKE, and the recording
   format (default 1080p60, NVIDIA HEVC 40 Mbps per input; falls back to H.264 / CPU).
5. In OBS (on the OBS PC), install the plugin from the `OBS plugin` folder
   (`Install-SCC-Replay-OBS-plugin.cmd`, OBS closed), then **Sources > + > SCC Replay Channel**:
   type the replay PC's IP, pick the channel and the Transport (HEVC on any network, Uncompressed
   with 10 GbE, Same PC). The NDI outputs `SCC Replay A` / `SCC Replay B` still work too.

## Operating

| Key | Action |
| --- | --- |
| Space | Play / pause the selected channel |
| I / O, Enter | Mark In / Out, save clip |
| F5 / F6 / F7 | Clip of the last 5 / 10 / 20 s |
| ← / → (Shift) | Frame step (1 s) |
| J, Q/W/E/R | Reverse, 25/50/75/100 % |
| 1–9 (Shift) | Angle on the selected (other) channel |
| Tab, G | Switch channel, back to live |
| Home / End | Go to In / Out |
| T / Y | TAKE replay scene in OBS / back |

Clip list: click a camera cell to cue that angle, click the event number to cue all channels.
Playlists play clips back-to-back at each row's speed. Both panels can pop out (picture in
picture) or go full screen.

## Data

Everything is kept in `data\` next to the exe (or `--data <folder>`):
`config.json` (inputs/settings), `events.json` (clips, pages, playlists) – both saved atomically
with a `.bak` copy – and `footage\<input id>\runN\` (1-second segments). Footage is never
overwritten; clips from earlier sessions stay playable after a restart. `Keep footage` in Settings
(minutes) limits disk use; 0 keeps everything.

## Build

`cargo build --release` (Rust stable). Needs `ffmpeg` next to the exe or on PATH.
`cargo test` runs the unit tests. CI builds the Windows zip on every push and publishes a release
from `main`.

API for Companion / scripts: `GET /api/state`, `POST /api/do {"do": "...", ...}` (see `src/api.rs`).

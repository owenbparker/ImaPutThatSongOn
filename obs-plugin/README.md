# SCC Replay Channel (OBS plugin)

Adds **SCC Replay Channel** to OBS's *Add source* list. It shows a replay channel (A, B, ...) from
the SCC Replay app, normally running on the replay PC.

Install: close OBS, run `Install-SCC-Replay-OBS-plugin.cmd` (copies `scc-replay-source.dll` to
`%ProgramData%\obs-studio\plugins\scc-replay-source\bin\64bit`). Built for OBS 32 (64-bit Windows).

Source settings:
- **Transport**: HEVC (any network; GPU stream decoded by OBS with hardware decode, ~2 frames delay),
  Uncompressed (exact pixels, ~1.5 Gbit/s at 1080p60, needs 10 GbE), Same PC (uncompressed over
  loopback when SCC Replay runs on the OBS PC).
- **Replay PC address** and **SCC Replay port** (8790).
- **Channel**: read from the app (Refresh button), A/B if it can't be reached.
- **Status**: connected / connecting / what is wrong.

Protocol: HEVC = `GET /stream/<channel>.ts` (MPEG-TS). Uncompressed = TCP port (app port + 7),
send `SCCR RAW <channel>\n`, receive frames: 32-byte header `SCRF`, width, height, fps_num,
fps_den, format (1 = NV12), length, reserved (u32 little-endian), then the NV12 bytes.

Build (Windows, MSVC): see `.github/workflows/build.yml` job `obs-plugin` (OBS 32.0.1 headers +
an import library made from OBS's own obs.dll).

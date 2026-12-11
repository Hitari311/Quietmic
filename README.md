# QuietMic

Krisp-style AI noise suppression for Windows. It cleans your real microphone in real time with
**DeepFilterNet3** (a deep-learning speech enhancer, full-band 48 kHz, 10 ms frames) and sends the
result to a virtual cable that Discord, Zoom, OBS, games etc. use as the microphone.

```
Real mic ──► QuietMic (DeepFilterNet3 → voice gate → volume/limiter) ──► CABLE Input
                                   └──► (optional) your headphones       │
                            Discord mic = "CABLE Output" ◄───────────────┘
```

**Download:** Releases → *QuietMic latest build* → `quietmic.exe` (rebuilt on every push to `main`).

## Setup (one time)

1. Install **VB-Audio Virtual Cable** (free, https://vb-audio.com/Cable/) and reboot.
2. Run `quietmic.exe`.
   - *Microphone*: your real mic.
   - *Send to*: **CABLE Input (VB-Audio Virtual Cable)**, picked automatically when found.
   - Press **Start**.
3. In Discord → Settings → Voice & Video:
   - Input device: **CABLE Output (VB-Audio Virtual Cable)**
   - **Noise Suppression: None** (otherwise Discord's Krisp runs on top of this)
   - Turn off Echo Cancellation / Automatic Gain Control if your voice sounds pumpy.
4. Make sure your Windows *default speaker* is your real headphones/speakers, not CABLE Input.

## Controls

| Control | What it does |
|---|---|
| Noise suppression ON/OFF | Instant bypass to compare before/after (the model keeps running, so no glitch) |
| Strength (dB) | 100 = remove all non-voice (Krisp-like). 20–40 keeps some room ambience |
| Output volume | ±12 dB, with a limiter so it never clips |
| Full silence between words | Voice gate: hard-mutes when the model hears no speech (kills keyboard clicks while you're quiet) |
| Gate sensitivity | Lower opens for quieter voices; raise if noise still slips through |
| Hear myself | Plays the cleaned voice to your headphones for testing |
| Startup | Auto-turn-on, and open with Windows (minimized) |

QuietMic reconnects by itself if a device is unplugged or Windows changes its format, and keeps
retrying at login until your audio devices appear. Only one copy can run at a time.

Settings: `%APPDATA%\QuietMic\settings.json`.

## Build

GitHub Actions builds and tests `quietmic.exe` on every push. Locally: install Rust, then
`cargo build --release`. The model is embedded in the exe; no Python, PyTorch or internet needed.

## Notes

- Latency ≈ 30–50 ms total (model look-ahead + buffers), comparable to Krisp.
- CPU: typically 3–10 % of one core on a modern CPU (shown in the app). The processing thread
  runs at high priority so games don't cause crackles.
- Mic or cable not at 48 kHz? It's resampled automatically; setting both to 48 kHz in Windows
  Sound settings gives the best quality.
- Stereo mics with only one live channel are detected automatically (it follows the louder channel).
- Difference from Krisp: Krisp ships its own signed audio driver and is trained to remove nearby
  *voices* too. QuietMic uses VB-Cable as the driver; DeepFilterNet removes noise very well but
  background talkers are only partly reduced (the voice gate helps while you're not speaking).

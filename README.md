# QuietMic

Krisp-style AI noise suppression for Windows. It cleans your real microphone in real time with
**DeepFilterNet3** (a deep-learning speech enhancer, full-band 48 kHz, 10 ms frames) and sends the
result to a virtual cable that Discord, Zoom, OBS, games etc. use as the microphone.

```
Real mic ──► QuietMic (DeepFilterNet3 + optional voice gate) ──► CABLE Input
                                                                    │
                            Discord mic = "CABLE Output" ◄──────────┘
```

## Setup (one time)

1. Install **VB-Audio Virtual Cable** (free, vb-audio.com/Cable) and reboot.
2. Run `quietmic.exe`.
   - *Microphone*: your real mic.
   - *Send to*: **CABLE Input (VB-Audio Virtual Cable)** (picked automatically when found).
   - Press **Start**.
3. In Discord → Settings → Voice & Video:
   - Input device: **CABLE Output (VB-Audio Virtual Cable)**
   - Turn **Noise Suppression to None** (otherwise Discord's Krisp runs on top of this).
   - Turn off Echo Cancellation / Automatic Gain Control if your voice sounds pumpy.
   - Set Input Sensitivity to automatic, or low, since the signal is already clean.

## Controls

| Control | What it does |
|---|---|
| Noise suppression ON/OFF | Bypass to compare before/after |
| Strength (dB) | 100 = remove all non-voice (Krisp-like). 20–40 keeps some room ambience |
| Voice gate | Hard-mutes the mic between words when the model hears no speech |
| Gate sensitivity | Lower opens for quieter voices; raise if keyboard clicks still slip through |

Settings are saved to `%APPDATA%\QuietMic\settings.json`.

## Build

GitHub Actions builds `quietmic.exe` on every push (see `.github/workflows/build.yml`, artifact
"QuietMic-windows"). Locally: install Rust, then `cargo build --release`.

The DeepFilterNet3 model is embedded in the exe; no Python, no PyTorch, no internet needed at runtime.

## Notes

- Latency ≈ 30–50 ms total (model look-ahead + buffers), comparable to Krisp.
- CPU: typically 3–10 % of one core on a modern CPU (shown in the app).
- Mic or cable not at 48 kHz? It's resampled automatically; setting both to 48 kHz in Windows
  Sound settings gives the best quality.
- Difference from Krisp: Krisp ships its own signed audio driver and removes background *voices*
  more aggressively. QuietMic uses VB-Cable as the driver; DeepFilterNet removes noise very well
  but nearby talkers are only partly reduced (the voice gate helps when you're not speaking).

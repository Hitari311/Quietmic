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
| 🎤 Mute | Sends silence to the cable (Ctrl+Alt+M; via hotkey/tray a short cue confirms mute/unmute in your headphones) |
| Noise suppression ON/OFF | Instant bypass to compare before/after (the model keeps running, so no glitch) |
| ⌨ Keyboard & mouse mode | On by default. Removes key/mouse clicks *before* the AI hears them and stops clicks from opening your mic. Adds ~31 ms delay |
| Click removal (dB) | How strongly detected clicks are removed (default 30) |
| Click detection sensitivity | Default 0 = only crisp clicks (mouse, sharp keys), never touches your voice. Raise to catch softer keys |
| Strength (dB) | 100 = remove all non-voice (Krisp-like). 20–40 keeps some room ambience |
| Output volume | ±12 dB, with a limiter so it never clips |
| Full silence between words | (when keyboard mode is off) hard-mutes when the model hears no speech |
| Voice sensitivity | Lower opens for quieter voices; raise if noise still slips through |
| Hear myself | Plays the cleaned voice to your headphones for testing |
| 🎙 Test your voice | Record 6 s, play original vs. cleaned in your headphones, save both as WAVs. The app then checks the recording itself: voice level kept, steady level (no flutter), no dropouts, mic not clipping — each ✓ or ⚠ with a hint |
| Startup & reset | Auto-turn-on, open with Windows (in the tray), close-to-tray, reset to recommended settings |

**Hotkeys (work in any app):** **Ctrl+Alt+M** mutes/unmutes your cleaned mic everywhere at once
(Discord, Telegram, OBS…), **Ctrl+Alt+N** toggles noise suppression. Also in the tray menu.

**Tray:** closing the window keeps QuietMic running in the system tray (like Krisp), so Discord /
Telegram keep getting your clean voice. Left-click the tray icon to show the window; right-click for
the menu (show, noise suppression, mute, quit). The audio engine runs on its own background thread, so auto-reconnect keeps
working while the window is hidden.

QuietMic reconnects by itself if a device is unplugged or Windows changes its format, and keeps
retrying at login until your audio devices appear. Only one copy can run at a time.

Settings: `%APPDATA%\QuietMic\settings.json`. Log: `%APPDATA%\QuietMic\quietmic.log` (starts,
errors, reconnects, audio glitches, crashes; "Open log folder" under Startup & reset). Attach it
when reporting a problem.

Launching QuietMic while it's already running (e.g. hidden in the tray) brings the window back.
**Updating:** just run the new `quietmic.exe`. If a different build is running, it hands over
(the old one quits, the new one starts). This works from 0.2.0 on; when coming from an older build,
quit the old one from the tray first.
The window remembers its size, position and which sections were open. On the very first launch the
setup help opens by itself.

Supported devices: any sample rate (band-limited resampling) and every sample format Windows
reports (8/16/32/64-bit integer, 32/64-bit float).

## Updates

QuietMic updates itself (Advanced → ⬆ Updates, on by default). It checks GitHub shortly after
starting and every 6 hours; a new version downloads in the background and installs when you click
**Restart now**, after 10 minutes without talking (never while muted), or the next time QuietMic
starts. The download is checked against the published SHA-256 before anything is replaced, and
the previous version is kept as `quietmic.old.exe` until the new one is running.

When an update is waiting, the tray menu also shows **⬆ Restart to install update**, and the
Updates section lists what's new since your version.

Safety nets: CI only publishes an exe that passed all tests and started its engine
(`quietmic.exe --self-test`). If a freshly installed version crashes when it starts, QuietMic
puts the previous version back by itself, restarts it, and never installs that release again
(it waits for a newer one).

Keep `quietmic.exe` in a folder you can write to (e.g. Documents), not Program Files.

**New releases need GitHub Actions minutes.** Builds run on GitHub's Windows machines. For a
private repository the free plan includes a limited number of minutes per month (Windows
minutes count double); when they run out, pushes stop building and no new release appears
until the minutes reset, the spending limit is raised, or the repository is made public
(public repositories build for free).

**Private repository:** GitHub only shows releases of a private repository to signed-in users,
so the updater needs a token: GitHub → Settings → Developer settings → Personal access tokens →
Fine-grained tokens → Generate new token, *Repository access: Only select repositories →
Quietmic*, *Permissions → Contents: Read-only*. Paste it into Advanced → ⬆ Updates → GitHub
token. (Or make the repository public and no token is needed.)

## Troubleshooting: voice sounds robotic / choppy

1. Look at **glitches** in the status line while you talk. If it keeps rising, the audio is
   breaking up: close heavy apps, and set your mic and CABLE Input/Output to **48000 Hz** in
   Windows Sound settings (Properties → Advanced).
2. Turn off the other app's own noise suppression (Discord: Noise Suppression = None; Telegram:
   disable its noise suppression if your version has it). Two suppressors in a row sound robotic.
3. Still metallic? Lower **strength** to 50–60 dB.

4. Open the log folder: lines like `audio glitches: …` show when the audio broke up.

**Adaptive cable buffer** (the fix for robotic voices on Telegram): VB-Cable can ask for audio
in big chunks (40 ms+ at a time). A fixed 30 ms buffer ran dry on every request, causing constant
tiny dropouts. The buffer now sizes itself to the largest request of the last 30 s (×1.5 + 10 ms),
grows by 15 ms after any glitch, and shrinks back 5 ms per calm minute. It also covers, before
they cause a glitch, a cable whose callbacks arrive late and then catch up (a busy Windows audio
engine) and mics that deliver big chunks (Bluetooth headsets: 60 ms at a time → ~105 ms). Normal
setups stay at 30 ms. The status line shows the current size and "Copy diagnostics" says why.
A real-time CI test simulating 43 ms requests runs glitch-free (buffer settles at ~74 ms), and
the offline device simulator (`tools/local-check`) covers late/bursty cables, Bluetooth mics,
clock drift, unplugging, sleep/resume and default-device changes.

If a glitch does happen, it is a 2 ms fade down and back up rather than a hard cut, so it sounds
like a short dip instead of a crackle.

**Watchdog:** if the mic silently stops delivering audio (sleep/resume, USB hiccup) QuietMic
reconnects after 3 s (an unplugged device is retried after 0.5, 1 and 2 s, then every 3 s); if it stays silent it points you to Windows' microphone privacy setting.

Since this version, QuietMic never cuts or inserts audio to stay in sync with the cable; it
nudges the playback rate by at most 1 % (normally a few hundredths of a percent) instead (clock
drift compensation), and the voice gate
has hysteresis so soft syllables are not chopped.

## Voice level fix ("my voice sounds far away")

DeepFilterNet's runtime skips its deep-filtering stage for frames it judges 20–30 dB "clean"
while still applying its band gains, which on their own turn the voice body down. In a normal
room (a little PC/fan noise) that made the voice quieter and fluttery. QuietMic runs both stages
up to the same threshold (`engine::model_params`). Measured in CI on clean studio speech
(VoiceBank + LibriSpeech) with added fan-like noise:

| background noise (voice-to-noise) | library default: level / flutter | QuietMic: level / flutter | noise removal |
|---|---|---|---|
| quiet room (30 dB) | −2.7 dB / 4.9 dB | −0.1 dB / 0.2 dB | same |
| PC / fan (25 dB) | −5.0 dB / 4.5 dB | −0.1 dB / 0.2 dB | same |
| mild fan (20 dB) | −5.1 dB / 5.2 dB | −0.2 dB / 0.3 dB | same |

A regression check in CI fails the evaluation if the voice ever flutters or drops again.

QuietMic also treats frames the model rates below −5 dB local SNR as pure noise (library default
−10 dB): up to 6 dB more noise removed in pauses (e.g. white noise at 20 dB: −26.5 → −32.9 dB), with
the voice — including soft syllables and word endings — unchanged to within 0.1 dB.

## How keyboard mode works

Measured in CI on real speech with synthetic key clicks (see `src/eval.rs`):

1. **Click detector** on the raw mic at 1 ms resolution: the band above 6 kHz must jump 10× over
   the previous 4 ms (clicks start instantly, speech ramps up) and 6× over the 200 ms median, then
   fall back within 7 ms (so "sss" / "shh" are not clicks). Quiet room: ~75% of clicks found,
   ~0.3 false hits per second; at the lowest sensitivity, zero false hits.
2. **Pre-model declicker**: the click's band above 1 kHz is cross-faded out
   with a linear-phase filter *before* DeepFilterNet. This matters because DeepFilterNet
   reacts to a click in the middle of a word by briefly distorting the voice around it; removing
   the click first cut that error by ~11 dB in the quiet-room test, and click leftovers in pauses
   (above 2 kHz) by a further ~7 dB vs. DeepFilterNet alone.
3. **Look-ahead voice gate** after the model: it only opens for ≥ 20 ms of sustained speech, so a
   click alone can never open the mic, and since it looks 20 ms ahead, word onsets are not cut.
   It opens at 0 dB voice-to-noise and, once open, stays open down to −6 dB (hysteresis), so soft
   syllables aren't chopped. CI result with 10 real human typing recordings: **typing while you're
   silent is completely muted** (0 of 1059 frames audible, vs 17 with DeepFilterNet alone).

Keystrokes while you talk: the voice-level fix below also fixed these (the model had been skipping
its deep-filtering stage around keystrokes). CI, error vs. the ideal output, lower is better:
10 real human typing recordings +7.7 → −6.9 dB; recorded key sounds −2.9 → −11.9 dB. The pre-model
declicker is now neutral during speech; it stays on because it takes typing-while-silent from
16 leaked frames to 0.

## Analysing a voice test

`tools/analyze_voice_test.py original.wav cleaned.wav` (Python 3 + numpy + scipy) reports dropouts,
waveform cuts, clipping, level, how much of each frequency band of the voice was kept, and level
flutter — the usual causes of "robotic", "choppy" or "far away" complaints.

## Build

The window's top-right corner shows the build ID (e.g. `0.1.0 build 1a2b3c4`) — mention it when
reporting a problem.

Tests (`cargo test --release`, run in CI on Windows) include an end-to-end run of the real
processing thread with the AI model: 3 s of audio at 44.1 kHz while toggling noise suppression,
keyboard mode and mute, checking for cuts/jumps, wrong length, clipping and mute leaks.


GitHub Actions builds and tests `quietmic.exe` on every push, runs the real-speech evaluation,
and uploads before/after WAVs ("QuietMic-eval-audio") so you can listen. Locally: install Rust,
then `cargo build --release`. The model is embedded in the exe; no Python, PyTorch or internet needed.

## Notes

- Added delay (shown in the app): model 30 ms + cable buffer (30 ms, more if VB-Cable asks for big
  chunks) + ~10 ms; keyboard mode adds ~31 ms. Typically 70–110 ms; fine for calls.
- CPU: about 10 % of one core in CI measurements (shown in the app). The processing thread
  runs at high priority so games don't cause crackles.
- Mic or cable not at 48 kHz? It's resampled automatically; setting both to 48 kHz in Windows
  Sound settings gives the best quality.
- Stereo mics with only one live channel are detected automatically (it follows the louder channel).
- Difference from Krisp: Krisp ships its own signed audio driver and is trained to remove nearby
  *voices* too. QuietMic uses VB-Cable as the driver; DeepFilterNet removes noise very well but
  background talkers are only partly reduced (the voice gate helps while you're not speaking).

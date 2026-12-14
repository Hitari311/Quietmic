# Changelog

## 0.3.2

- **Voice suddenly very quiet for a few minutes, then normal again:** call apps with automatic
  gain control (Telegram, Discord, browsers using WebRTC) can turn the cable's *recording*
  volume ("CABLE Output") down in Windows when something is loud, and raise it again only
  slowly. QuietMic now watches that volume and puts it back to 100 % (and unmutes it) within a
  second, shows a note in the window when it does, and logs it. Advanced → "Keep the cable's
  volume at 100%" (on by default).

## 0.3.1

**Starts minimized**
- QuietMic now opens straight into the tray (Startup & reset → "Start minimized (in the tray)",
  on by default). The window still opens the first time, until a cable output is chosen.
  Click the tray icon, or open QuietMic again, to show it. "Restart now" after an update keeps
  the window the way you left it.

**Sound — no more clicks on changes**
- Switching keyboard mode while talking no longer clicks: the switch happens inside a short
  fade (the mode adds 30 ms of delay, so the audio used to jump in time).
- Volume changes glide over 10 ms (dragging the slider while talking used to crackle).
- The cable output fades in/out over 2 ms when it starts, pauses to refill its buffer, or runs
  dry, and crossfades over an emergency trim after a stall: a glitch is now a short soft dip
  instead of a crackle.
- Stereo / multi-channel mics: live channels are averaged and changes glide over ~10 ms instead
  of hard-switching to the louder channel (which could click on stereo mics such as a QuadCast
  in stereo mode). Dead or hiss-only channels are still left out, and a phase-inverted second
  channel can never cancel the voice.
- The cable buffer now sizes itself *before* a glitch happens: it also covers mics that deliver
  audio in big chunks (Bluetooth headsets: 60 ms at a time → 105 ms buffer instead of 4
  glitches while learning) and a cable whose callbacks come late and then catch up (a busy
  Windows audio engine — the robotic-voice case). Normal mics and cables stay at 30 ms.
- Unplugging the headphones used for "hear yourself" no longer cuts your voice in the call for
  ~2 s: only the monitor stops, and it comes back on the next default speakers.
- Garbage samples (NaN/inf) from a misbehaving mic driver can no longer break the noise
  suppression until restart; if the model's output ever turns invalid, it restarts itself.
- Reconnects faster after a device hiccup (retries after 0.5 s, 1 s, 2 s, then every 3 s;
  a re-plugged cable is back within ~0.5 s).
- The "Added delay" readout now matches the measured delay (it left out ~20 ms of mic capture
  and frame collection): ~115 ms with keyboard mode, ~85 ms without, at a 30 ms buffer.
- "Copy diagnostics" explains the cable buffer size (cable callback size and lateness, mic
  chunk size, glitch margin).
- Clock drift compensation handles badly clocked devices (up to ±3 %; was ±0.8 %): a cable
  running 1.5 % fast used to run dry every few seconds (50 ms gaps); now it's glitch-free. The
  correction no longer overshoots (it stops integrating while the level is already returning),
  it works in real time steps (correct for Bluetooth mics' irregular updates), and it forgets
  the learned mismatch after an emergency trim.
- Drift control steers on a smoothed queue level (as if the cable drained it continuously, not in
  10 ms chunks). Steering on the raw sawtooth made the correction wobble by up to ~0.7 % (a slow,
  faint pitch waver); now < 0.2 % in the model, and in the simulator.
- Fixed: the buffer size of the previous session leaked into the next one (e.g. after
  switching from a Bluetooth headset to a USB mic, or on the very first start, where it was 0).
  The output then waited far too long — or far too little — before (re)starting, which caused
  dropouts right after a device change. Found by the simulator's chaos test.
- The log now records the context of each glitch (time since start, buffer target, queue level,
  cable/mic timing), so a report shows why it happened.
- While reconnecting after an unplug / stalled mic, the window says "Reconnecting…" instead
  of "Stopped".
- New test: every setting changed while talking (volume, strength, click settings, keyboard
  mode, voice gate, threshold, suppression on/off) must stay click-free.

**Updates**
- Pasting a corrected GitHub token re-checks for updates at once.
- "What's new" leaves out test/docs-only changes.

**Builds**
- CI uses fewer GitHub Actions minutes: docs-only pushes don't build, the audio evaluation runs
  only when audio code changed, tests compile without link-time optimization, and dependency
  versions are pinned (Cargo.lock) after the first passing build.
- `tools/local-check/run.sh`: compiles and tests the audio engine, DSP and updater with plain
  `rustc`, for when CI can't run. It includes a device simulator (fake mics and cables on real
  time threads): unplug/replug, Windows default-mic change, silently stalled mic, cable missing
  at login, clock drift, late/bursty cable callbacks, Bluetooth-style chunky mics, 8–96 kHz
  and every sample format. All pass with zero glitches after the first second.

## 0.3.0

- **Auto-update.** QuietMic checks the `latest` GitHub release 20 s after starting and every
  6 hours. A new build downloads in the background, is checked (size, SHA-256, valid Windows
  program) and swapped in next to the running exe. It installs on "Restart now", by itself after
  10 minutes without speech (never while muted), or at the next start. Updates downloaded this
  way don't trigger SmartScreen. While the repository is private, a read-only GitHub token is
  needed (Advanced → ⬆ Updates).
  When an update is ready, the Updates section lists what's new since your version.
- Safety net for updates: CI runs `quietmic.exe --self-test` (loads the model, cleans 1 s of
  audio) on the exact exe before publishing it; the previous exe is kept for 2 minutes after
  an update; renames retry if an antivirus briefly locks the new file.
- Tray menu checkmarks, tray icon and tooltip now follow the hotkeys even while the window is
  hidden; the tooltip shows "MIC MUTED". Quitting (or being replaced by an update) removes the
  tray icon properly instead of leaving a ghost icon.
- Checked on a female voice too (VoiceBank p257): voice level holds (−0.3 dB at 20 dB SNR); the
  current model thresholds are as good as any alternative tried.

## 0.2.0

**Sound**
- Fixed "my voice sounds far away": in a normal room (a little PC/fan noise) the model turned the
  voice down ~5 dB and made it flutter ~5 dB. Both model stages now run together
  (voice level −5.0 → −0.1 dB, flutter 4.5 → 0.2 dB). Also fixed keystrokes while talking
  (real typing +7.7 → −6.9 dB).
- Fixed robotic voice on Telegram: adaptive cable buffer sized to how VB-Cable requests audio,
  grows on glitches, shrinks back when calm; fills at once when it grows.
- Clock-drift compensation instead of cutting/inserting audio; glitch-free on/off crossfade.
- More noise removed in pauses (frames below −5 dB local SNR treated as noise), voice unchanged.
- Band-limited resampler for Bluetooth (16 kHz), 44.1 kHz and 96 kHz devices.
- Smooth per-sample limiter (no gain steps on loud voices).
- Keyboard mode: typing while silent fully muted; look-ahead 30 → 20 ms (10 ms less delay).

**App**
- Tray icon (close to tray), global hotkeys Ctrl+Alt+M (mute) / Ctrl+Alt+N (suppression).
- 🎙 Test your voice: record, compare original vs. cleaned, save WAVs, automatic ✓/⚠ analysis
  (level, flutter, dropouts, clipping).
- Status line: glitches (total and last minute), adaptive buffer size, CPU, voice SNR.
- Mic clipping warning, added-delay readout, strength presets, Advanced section, setup help
  (opens on first launch), reset to recommended settings, copy diagnostics, log file.
- Follows Windows default-device changes; reconnects after unplugging, sleep/resume (watchdog);
  hint when Windows blocks microphone access; refuses the virtual cable as the mic.
- Second launch shows the running window; a different build (an update) takes over instead.
- Tray: left-click shows the window. Mute via hotkey/tray plays a short cue in your headphones. Hotkeys moved to Ctrl+Alt (Ctrl+Shift+M is Discord's mute).
- Window size/position remembered; app icon; start-with-Windows follows the exe if moved.
- All device sample formats supported; settings saved atomically and migrated across versions.

**Quality**
- 38 automated tests on Windows (incl. real-time pipeline simulations and a one-minute endurance run) plus 3 evaluation checks on
  real speech and real keyboard recordings (see README).

## 0.1.0
- First version: DeepFilterNet3 noise suppression to VB-Cable, keyboard mode, basic UI.

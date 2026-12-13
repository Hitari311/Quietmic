# Changelog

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

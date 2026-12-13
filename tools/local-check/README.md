# Offline checks (no cargo, no crates.io, no Windows)

`./run.sh` compiles everything except the window (`main.rs`, tray, hotkeys) with plain `rustc`
and runs the unit tests plus a device simulation. Small stand-ins replace the external crates:

| crate | stand-in |
|---|---|
| cpal | simulated devices (`cpal.rs`, module `sim`): fake mics and cables on real-time threads; unplug, stall, default changes, clock drift, late callbacks, chunky mics, every sample format |
| deep_filter | **not the neural net**: a pure 30 ms delay (same latency as the model) |
| rtrb, ndarray, anyhow, dirs | minimal re-implementations of the parts QuietMic uses |
| serde_json, sha2 | tiny JSON parser, SHA-256 |

What it can catch: compile errors in those modules, timing/buffering/reconnect bugs, clicks
on setting changes, updater logic (also live against GitHub: `LIVE=1 GH_TOKEN=… ./run.sh`).
What it can't: anything about how the real model sounds, Windows APIs, or the window — that's
what CI (`.github/workflows/build.yml`) is for.

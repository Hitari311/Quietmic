#!/bin/sh
# Offline checks without cargo or crates.io, with plain rustc:
#  - dsp, resample, analysis (std only)
#  - updater.rs with stand-ins for serde_json / sha2
#  - engine.rs with stand-ins for cpal (no devices), rtrb, ndarray, anyhow and deep_filter
#    (a pure 30 ms delay instead of the neural net): checks buffering, timing, toggles, fades
# Not a replacement for CI (no Windows, no real model), but catches compile errors and logic bugs.
#   tools/local-check/run.sh            unit tests
#   LIVE=1 GH_TOKEN=... tools/local-check/run.sh   also the live updater test against GitHub
set -e
cd "$(dirname "$0")"
out=${TMPDIR:-/tmp}/quietmic-local-check
mkdir -p "$out"
rustc --edition 2021 --crate-type rlib -O serde_json.rs -o "$out/libserde_json.rlib"
rustc --edition 2021 --crate-type rlib -O sha2.rs -o "$out/libsha2.rlib"
for c in anyhow ndarray rtrb cpal; do rustc --edition 2021 --crate-type rlib -O $c.rs -o "$out/lib$c.rlib"; done
rustc --edition 2021 --crate-type rlib -O df.rs -L "$out" --extern anyhow="$out/libanyhow.rlib" --extern ndarray="$out/libndarray.rlib" -o "$out/libdf.rlib"
rustc --edition 2021 --test -O --cfg quietmic_offline engine_harness.rs -L "$out" --extern anyhow="$out/libanyhow.rlib" --extern ndarray="$out/libndarray.rlib" \
  --extern df="$out/libdf.rlib" --extern rtrb="$out/librtrb.rlib" --extern cpal="$out/libcpal.rlib" -o "$out/engine"
rustc --edition 2021 --test -O dsp_harness.rs -o "$out/dsp" 
rustc --edition 2021 --test -O updater_harness.rs -A unused_imports \
  --extern serde_json="$out/libserde_json.rlib" --extern sha2="$out/libsha2.rlib" -o "$out/updater"
"$out/dsp"
"$out/updater"
"$out/engine" --test-threads=1
if [ -n "$LIVE" ]; then QUIETMIC_EVAL_GH_TOKEN="$GH_TOKEN" "$out/updater" --ignored --nocapture eval_updater_live; fi

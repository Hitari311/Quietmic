#!/bin/sh
# Offline checks without cargo or crates.io: compiles the std-only modules (dsp, resample,
# analysis) and the updater (with tiny stand-ins for serde_json/sha2 and the rest of the app)
# with plain rustc and runs their unit tests. Useful when CI can't run.
#   tools/local-check/run.sh            unit tests
#   LIVE=1 GH_TOKEN=... tools/local-check/run.sh   also the live updater test against GitHub
set -e
cd "$(dirname "$0")"
out=${TMPDIR:-/tmp}/quietmic-local-check
mkdir -p "$out"
rustc --edition 2021 --crate-type rlib -O serde_json.rs -o "$out/libserde_json.rlib"
rustc --edition 2021 --crate-type rlib -O sha2.rs -o "$out/libsha2.rlib"
rustc --edition 2021 --test -O dsp_harness.rs -o "$out/dsp" 
rustc --edition 2021 --test -O updater_harness.rs -A unused_imports \
  --extern serde_json="$out/libserde_json.rlib" --extern sha2="$out/libsha2.rlib" -o "$out/updater"
"$out/dsp"
"$out/updater"
if [ -n "$LIVE" ]; then QUIETMIC_EVAL_GH_TOKEN="$GH_TOKEN" "$out/updater" --ignored --nocapture eval_updater_live; fi

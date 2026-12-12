"""Analyse a QuietMic voice-test pair (original.wav, cleaned.wav).

Reports: dropouts (sudden silences inside speech), discontinuities (sample jumps typical of cut
audio), clipping, level, and how much of the voice's spectrum the cleaner removed (heavy
removal in the 1-4 kHz band during speech sounds muffled/robotic).

usage: python3 analyze_voice_test.py original.wav cleaned.wav
"""
import sys

import numpy as np
from scipy.io import wavfile
from scipy.signal import stft


def load(p):
    sr, x = wavfile.read(p)
    if x.dtype.kind == "i":
        x = x.astype(np.float32) / np.iinfo(x.dtype).max
    if x.ndim > 1:
        x = x[:, 0]
    return sr, x.astype(np.float32)


def frames_db(x, n):
    m = len(x) // n
    e = (x[: m * n].reshape(m, n) ** 2).mean(1)
    return 10 * np.log10(e + 1e-12)


def main(a, b):
    sr, o = load(a)
    _, c = load(b)
    n = sr // 100  # 10 ms
    # align (cleaned is delayed by the model + keyboard look-ahead)
    best, lag = -1, 0
    seg = o[: sr * 4]
    for L in range(0, int(0.12 * sr), 24):
        v = np.dot(seg[: len(seg) - L], c[L : L + len(seg) - L]) if L < len(c) else 0
        if v > best:
            best, lag = v, L
    c = c[lag:]
    m = min(len(o), len(c))
    o, c = o[:m], c[:m]
    print(f"length {m / sr:.1f} s, cleaned delay {lag / sr * 1000:.0f} ms")

    od, cd = frames_db(o, n), frames_db(c, n)
    speech = od > np.percentile(od, 60)
    print(f"original peak {20*np.log10(np.abs(o).max()+1e-9):.1f} dBFS, cleaned peak {20*np.log10(np.abs(c).max()+1e-9):.1f} dBFS")
    clip = np.mean(np.abs(c) > 0.99) * 100
    print(f"clipping: {clip:.3f}% of samples")

    # dropouts: cleaned frame >25 dB below original while original is speech, isolated (<60 ms)
    drop = speech & (cd < od - 25)
    runs, cur = [], 0
    for d in drop:
        if d:
            cur += 1
        elif cur:
            runs.append(cur)
            cur = 0
    short = [r for r in runs if r <= 6]
    print(f"short dropouts inside speech (<=60 ms): {len(short)}  (choppy if > ~2 per 6 s)")

    # discontinuities: sample-to-sample jumps far above the local norm
    d = np.abs(np.diff(c))
    loc = np.convolve(d, np.ones(480) / 480, mode="same") + 1e-6
    jumps = np.sum((d > 6 * loc) & (d > 0.05))
    print(f"waveform discontinuities: {jumps}  (cut/inserted audio if > 0)")

    # spectral loss in speech frames by band
    f, _, O = stft(o, sr, nperseg=1024, noverlap=512)
    _, _, C = stft(c, sr, nperseg=1024, noverlap=512)
    k = min(O.shape[1], C.shape[1])
    Op, Cp = np.abs(O[:, :k]) ** 2, np.abs(C[:, :k]) ** 2
    fe = 10 * np.log10(Op.sum(0) + 1e-12)
    sp = fe > np.percentile(fe, 60)
    for lo, hi in [(80, 300), (300, 1000), (1000, 4000), (4000, 8000), (8000, 20000)]:
        band = (f >= lo) & (f < hi)
        r = 10 * np.log10(Cp[band][:, sp].sum() / (Op[band][:, sp].sum() + 1e-12) + 1e-12)
        print(f"  speech energy kept {lo:>5}-{hi:<5} Hz: {r:+.1f} dB")
    # roughness: frame-to-frame fluctuation of the cleaned level in speech (warbly/robotic)
    fl = np.abs(np.diff(cd))[speech[1:]]
    fo = np.abs(np.diff(od))[speech[1:]]
    print(f"level flutter in speech: cleaned {fl.mean():.1f} dB/10ms vs original {fo.mean():.1f}")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])

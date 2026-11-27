#!/usr/bin/env python3
"""Spectrum of `ferrite-sdr --iq-burst` dumps: is a mirror in the dongle's bytes?

For every complete 8192-sample burst it FFTs two stages:

  raw  the u8 bytes exactly as librtlsdr delivered them (only centred)
  bal  the FFT input ferrite's waterfall uses (after DC blocker + balancer)

averages the power over all bursts, then lists the strongest peaks with the
level of each peak's mirror bin (the same offset on the other side of the LO).

  mirror in raw  → the dongle sends it; hardware / driver
  mirror only in bal → ferrite creates it; a bug between USB and the FFT

Pure Python, no numpy:

  python3 tools/burst_spectrum.py ferrite-burst.csv --lo 57.700
"""

import argparse
import cmath
import csv
import math
import sys
from collections import defaultdict

N = 8192


def fft(x):
    """Iterative radix-2 FFT, in place on a list of complex."""
    n = len(x)
    j = 0
    for i in range(1, n):
        bit = n >> 1
        while j & bit:
            j ^= bit
            bit >>= 1
        j |= bit
        if i < j:
            x[i], x[j] = x[j], x[i]
    size = 2
    while size <= n:
        w_step = cmath.exp(-2j * math.pi / size)
        half = size // 2
        for start in range(0, n, size):
            w = 1.0
            for k in range(half):
                a = x[start + k]
                b = x[start + k + half] * w
                x[start + k] = a + b
                x[start + k + half] = a - b
                w *= w_step
        size *= 2
    return x


HANN = [0.5 * (1 - math.cos(2 * math.pi * k / N)) for k in range(N)]
HANN_SUM = sum(HANN)


def power(iq):
    """fftshift'd power spectrum, linear, normalised so a full-scale tone is 1."""
    spec = fft([s * w for s, w in zip(iq, HANN)])
    p = [abs(c / HANN_SUM) ** 2 for c in spec]
    return p[N // 2:] + p[: N // 2]


def db(x):
    return 10 * math.log10(max(x, 1e-20))


def read_bursts(path):
    """{burst: {'raw': [complex], 'bal': [complex], 'balance_on': int}}, complete ones only."""
    bursts = defaultdict(lambda: {"raw": [], "bal": [], "balance_on": 0})
    with open(path, newline="") as f:
        for r in csv.DictReader(f):
            b = bursts[int(r["burst"])]
            b["balance_on"] = int(r["balance_on"])
            b["raw"].append(complex((int(r["raw_i"]) - 127.4) / 128, (int(r["raw_q"]) - 127.4) / 128))
            b["bal"].append(complex(float(r["bal_i"]), float(r["bal_q"])))
    complete = {k: v for k, v in bursts.items() if len(v["raw"]) == N}
    dropped = len(bursts) - len(complete)
    return complete, dropped


def peaks(p, count, guard):
    """Strongest local maxima, skipping `guard` bins either side of DC."""
    dc = N // 2
    cand = [
        k
        for k in range(1, N - 1)
        if abs(k - dc) > guard and p[k] >= p[k - 1] and p[k] >= p[k + 1]
    ]
    cand.sort(key=lambda k: p[k], reverse=True)
    picked = []
    for k in cand:
        if all(abs(k - q) > 4 for q in picked):
            picked.append(k)
        if len(picked) == count:
            break
    return picked


def band_max(p, k, half=2):
    return max(p[max(0, k - half): k + half + 1])


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("path")
    ap.add_argument("--fs", type=float, default=2.4e6, help="sample rate, Hz (default 2.4e6)")
    ap.add_argument("--lo", type=float, help="centre frequency in MHz, to print absolute frequencies")
    ap.add_argument("--top", type=int, default=8, help="peaks to list (default 8)")
    ap.add_argument("--guard", type=int, default=8, help="bins either side of DC to ignore (default 8)")
    args = ap.parse_args()

    bursts, dropped = read_bursts(args.path)
    if not bursts:
        sys.exit("no complete bursts in the file")

    groups = defaultdict(list)
    for b in bursts.values():
        groups[b["balance_on"]].append(b)

    bin_hz = args.fs / N
    print(f"{len(bursts)} complete bursts ({dropped} partial skipped), {bin_hz:.0f} Hz/bin")

    for on, group in sorted(groups.items()):
        avg = {}
        for stage in ("raw", "bal"):
            acc = [0.0] * N
            for b in group:
                for k, v in enumerate(power(b[stage])):
                    acc[k] += v
            avg[stage] = [v / len(group) for v in acc]

        floor = sorted(avg["raw"])[N // 2]
        print(f"\n== IQ bal {'ON' if on else 'OFF'}: {len(group)} bursts, "
              f"raw noise floor (median bin) {db(floor):.1f} dB ==")
        print(f"{'offset kHz':>11} {'freq MHz':>10} {'peak dB':>8} "
              f"{'raw mirror':>11} {'bal mirror':>11}   (mirror relative to peak)")
        for k in peaks(avg["raw"], args.top, args.guard):
            off = (k - N // 2) * bin_hz
            mk = N - k  # same offset, other side of the LO
            freq = f"{args.lo + off / 1e6:10.4f}" if args.lo is not None else f"{'':>10}"
            peak = band_max(avg["raw"], k)
            raw_m = db(band_max(avg["raw"], mk)) - db(peak)
            bal_m = db(band_max(avg["bal"], mk)) - db(band_max(avg["bal"], k))
            print(f"{off / 1e3:11.1f} {freq} {db(peak):8.1f} {raw_m:+11.1f} {bal_m:+11.1f}")


if __name__ == "__main__":
    main()

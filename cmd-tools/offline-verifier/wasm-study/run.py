"""Compare the existing interpreter path, standalone Rust and the offline cgo build."""
import argparse
import csv
from hashlib import sha256
from pathlib import Path
from statistics import median
import subprocess
import tempfile

from controls import cases

ROOT = Path(__file__).resolve().parent
MODES = ("go", "rust", "hybrid")
ROUNDS = 5


def inputs(tmp):
    with (ROOT / "mainnet.csv").open() as stream:
        rows = list(csv.DictReader(stream))
    samples = {}
    for row in rows:
        key = row["sha256"]
        path = ROOT / "modules" / (key + ".wasm")
        data = path.read_bytes()
        if len(data) != int(row["bytes"]) or sha256(data).hexdigest() != key:
            raise ValueError(f"fixture mismatch: {path}")
        samples[key] = ("mainnet", key, "accept", path)
    for name, (accept, data) in cases().items():
        path = tmp / (name + ".wasm")
        path.write_bytes(data)
        samples[sha256(data).hexdigest()] = ("control", name, "accept" if accept else "reject", path)
    return samples


def measure(binary, ordered, samples):
    paths = [samples[k][3] for k in ordered]
    output = subprocess.check_output([binary, "--modules", *paths], text=True)
    lines = output.splitlines()
    if len(lines) != len(ordered):
        raise ValueError(f"incomplete output: {binary}")
    result = {}
    for key, line in zip(ordered, lines):
        digest, verdict, ns = line.split()
        if digest != key or verdict not in ("accept", "reject") or int(ns) <= 0:
            raise ValueError(f"unexpected result: {line}")
        result[key] = (verdict, int(ns))
    return result


def run(binaries, out):
    out.mkdir(exist_ok=True, parents=True)
    with tempfile.TemporaryDirectory() as directory:
        samples = inputs(Path(directory))
        keys = sorted(samples)
        timings = {}
        decisions = {}
        with (out / "timings.csv").open("w", newline="") as stream:
            writer = csv.writer(stream)
            writer.writerow(["round", "mode", "sha256", "verdict", "ns"])
            for i in range(ROUNDS + 1):
                # First pass warms caches. Rotate implementations and module order.
                order = keys[i:] + keys[:i]
                if i % 2:
                    order.reverse()
                for mode in MODES[i % 3:] + MODES[:i % 3]:
                    measured = measure(binaries[mode], order, samples)
                    for key, (verdict, ns) in measured.items():
                        pair = (key, mode)
                        if decisions.setdefault(pair, verdict) != verdict:
                            raise ValueError(f"non-repeatable decision: {key} {mode}")
                        if i:
                            writer.writerow([i, mode, key, verdict, ns])
                            timings.setdefault(pair, []).append(ns)
                    stream.flush()
                print(f"pass {i}/{ROUNDS} finished", flush=True)
        mismatch = 0
        with (out / "decisions.csv").open("w", newline="") as stream:
            writer = csv.writer(stream)
            writer.writerow(["group", "sample", "sha256", "expected", *MODES, "go_ms", "rust_ms", "hybrid_ms", "go_over_hybrid"])
            for key, (group, name, expected, _) in samples.items():
                verdicts = [decisions[key, m] for m in MODES]
                times = [median(timings[key, m]) / 1e6 for m in MODES]
                mismatch += any(v != expected for v in verdicts)
                writer.writerow([group, name, key, expected, *verdicts, *[f"{t:.6f}" for t in times], f"{times[0]/times[2]:.2f}"])
        print(f"{len(samples)} unique samples; {mismatch} expectation or implementation mismatches")
        return bool(mismatch)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for mode in MODES:
        parser.add_argument(mode, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    raise SystemExit(run({m: getattr(args, m).resolve() for m in MODES}, args.output))

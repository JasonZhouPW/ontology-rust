"""Compare per-transaction transcripts and optionally time in-memory replay."""
import argparse
import hashlib
from itertools import zip_longest
from pathlib import Path
import subprocess
import tempfile

from groups import benchmark, check_tx_rejections, group_inputs


ROOT = Path(__file__).resolve().parent
CHECKPOINTS = {
    20942351: "8380568b603d84e52bbfe7d014a4938bc43d539a8d17f5c271d517336f550c8f",
    20951014: "fd3dfb093f2a6155ce272af5f08e577e50038c1ba4cee57bfed8e8fd6e73384a",
}


def corpus():
    paths = []
    for entry in (ROOT / "SHA256SUMS").read_text().splitlines():
        digest, name = entry.split()
        path = ROOT / name
        if hashlib.sha256(path.read_bytes()).hexdigest() != digest:
            raise ValueError(f"fixture digest mismatch: {path}")
        paths.append(path)
    return paths


def check(binaries, paths):
    results = [subprocess.check_output([binary, *paths]) for binary in binaries]
    if results[0] != results[1]:
        for go, rust in zip_longest(results[0].splitlines(), results[1].splitlines(), fillvalue=b""):
            if go != rust:
                for i, (a, b) in enumerate(zip_longest(go.split(), rust.split())):
                    if a != b:
                        location = f"transaction {i-5}" if i >= 5 else f"header field {i}"
                        raise ValueError(f"height {go.split()[:1]}, {location}: Go={a!r} Rust={b!r}")
        raise ValueError("transcript whitespace differs")
    lines = results[0].decode().splitlines()
    if len(lines) != len(paths):
        raise ValueError("incomplete transcript")
    for path, line in zip(paths, lines):
        height, block_hash, *_ = line.split()
        if int(height) != int(path.stem) or CHECKPOINTS.get(int(height), block_hash) != block_hash:
            raise ValueError(f"unexpected height or checkpoint: {path}")
    return lines


def check_rejections(binaries):
    empty = (ROOT / "testdata/00000001.bin").read_bytes()
    signed = (ROOT / "testdata/20951000.bin").read_bytes()
    # Last four bytes of the empty block encode tx count.
    bad_header = bytearray(empty)
    bad_header[-5] ^= 1
    # The final tx signature immediately precedes the length-prefixed CHECKSIG program.
    bad_tx = bytearray(signed)
    if bad_tx[-36:-34] != bytes([35, 33]) or bad_tx[-1] != 0xac:
        raise ValueError("unexpected fixture witness layout")
    bad_tx[-37] ^= 1
    cases = {"header signature": bad_header, "transaction signature": bad_tx,
             "truncated field": empty[:-1], "trailing data": empty + bytes(1)}
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "control.bin"
        for name, data in cases.items():
            path.write_bytes(data)
            for binary in binaries:
                result = subprocess.run([binary, path], capture_output=True)
                if result.returncode != 1:
                    raise ValueError(f"{binary}: expected clean rejection of {name}")
            print(f"both rejected: {name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("go", type=Path)
    parser.add_argument("rust", type=Path)
    parser.add_argument("--bench", action="store_true")
    parser.add_argument("--output", default="benchmark.csv")
    args = parser.parse_args()
    binaries = [args.go.resolve(), args.rust.resolve()]
    genesis_prefix = [
        ROOT / ("testdata" if height == 1 else "node-testdata") / f"{height:08}.bin"
        for height in range(6)
    ]
    check(binaries, genesis_prefix)
    print("Go/Rust matched mainnet genesis and blocks 1-5")
    paths = corpus()
    lines = check(binaries, paths)
    groups, counts = group_inputs(paths, lines)
    check_rejections(binaries)
    check_tx_rejections(binaries, groups)
    if args.bench:
        benchmark(binaries, groups, counts, args.output)

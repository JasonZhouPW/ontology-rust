"""Slice transactions by agreed wire sizes. Benchmark packs contain height, length and bytes."""
from collections import defaultdict, Counter
import csv
from pathlib import Path
from statistics import median
import struct
import subprocess
import tempfile


def density(n):
    if n == 0:
        return "0"
    if n == 1:
        return "1"
    if n < 10:
        return "2-9"
    if n < 100:
        return "10-99"
    return "100+"


def pack(height, raw):
    return struct.pack("<II", height, len(raw)) + raw


def group_inputs(paths, lines):
    groups = defaultdict(bytearray)
    counts = Counter()
    cross = Counter()
    for path, line in zip(paths, lines):
        height, _, _, _, count, *txs = line.split()
        height, count = int(height), int(count)
        if count != len(txs):
            raise ValueError(f"incomplete block {height}")
        raw = path.read_bytes()
        bucket = density(count)
        labels = ["all", bucket]
        if all(t.split("/")[7] != "deploy-wasm" for t in txs):
            labels.append("without-wasm-deploy")
        for label in labels:
            key = ("block", label)
            groups[key].extend(pack(height, raw))
            counts[key] += 1
        fields = [tx.split("/") for tx in txs]
        offset = len(raw) - sum(int(f[9]) for f in fields)
        if offset < 4 or int.from_bytes(raw[offset-4:offset], "little") != count:
            raise ValueError(f"transaction offset mismatch at {height}")
        for f in fields:
            size = int(f[9])
            sample = pack(height, raw[offset:offset+size])
            offset += size
            labels = [f[7]]
            if f[8]:
                labels.append("threshold")
            for label in labels:
                key = ("tx", label)
                groups[key].extend(sample)
                counts[key] += 1
                cross[bucket, label] += 1
    for (bucket, label), count in sorted(cross.items()):
        print(f"density={bucket} type={label} matched_transactions={count}")
    return groups, counts


def benchmark(binaries, groups, counts, output):
    with tempfile.TemporaryDirectory() as directory, Path(output).open("w", newline="") as stream:
        writer = csv.writer(stream)
        writer.writerow(["mode", "group", "items", "round", "repeats", "go_ns", "rust_ns"])
        for (mode, label), data in groups.items():
            path = Path(directory) / "corpus.pack"
            path.write_bytes(data)

            def measure(binary, repeat):
                return int(subprocess.check_output([binary, "--bench", mode, str(repeat), path]))

            warm = [measure(binary, 1) for binary in binaries]
            repeats = min(1000, max(1, round(150_000_000 / max(warm))))
            times = [[], []]
            for i in range(7):
                for j in ([0, 1] if i % 2 == 0 else [1, 0]):
                    times[j].append(measure(binaries[j], repeats))
                writer.writerow([mode, label, counts[mode, label], i+1, repeats, times[0][-1], times[1][-1]])
            stream.flush()
            go, rust = [median(a) / (1000 * repeats * counts[mode, label]) for a in times]
            print(f"{mode} {label} n={counts[mode,label]} Go={go:.2f} Rust={rust:.2f} us/item Rust/Go={rust/go:.3f}", flush=True)


def check_tx_rejections(binaries, groups):
    # Keep header verification out of these controls, so each rejection
    # exercises the transaction decoder/validator in isolation.
    def first(label):
        data = groups["tx", label]
        height, size = struct.unpack_from("<II", data)
        return height, bytearray(data[8:8 + size])

    def blob(raw, offset):
        prefix = raw[offset]
        offset += 1
        if prefix >= 253:
            width = 1 << (prefix - 252)
            size = int.from_bytes(raw[offset:offset + width], "little")
            offset += width
        else:
            size = prefix
        return offset, offset + size

    cases = {}
    height, raw = first("deploy-neo")
    _, flag = blob(raw, 42)
    raw[flag] = 2
    cases["deploy VM flag"] = pack(height, raw)
    height, raw = first("deploy-wasm")
    start, _ = blob(raw, 42)
    raw[start] ^= 1
    cases["WASM magic"] = pack(height, raw)
    height, raw = first("eip155")
    # Last field is the 32-byte s scalar of this fixed legacy transaction.
    if raw[-33] != 0xa0:
        raise ValueError("unexpected EIP155 fixture")
    raw[-32:] = bytes(32)
    cases["EIP155 scalar"] = pack(height, raw)
    height, raw = first("threshold")
    # Alter a signature in a 5-of-7 witness. Locate the witness by its
    # verification script, even when the payer has a separate single witness.
    _, offset = blob(raw, 42)
    offset += 1 + 20 * raw[offset]
    count = raw[offset]
    offset += 1
    for _ in range(count):
        begin, offset = blob(raw, offset)
        code, offset = blob(raw, offset)
        if raw[code] == 0x55 and raw[offset - 1] == 0xae:
            raw[begin + 3] ^= 1
            break
    else:
        raise ValueError("missing threshold witness")
    cases["threshold signature"] = pack(height, raw)
    with tempfile.TemporaryDirectory() as directory:
        path = Path(directory) / "tx.pack"
        for name, sample in cases.items():
            path.write_bytes(sample)
            for binary in binaries:
                result = subprocess.run([binary, "--bench", "tx", "1", path], capture_output=True)
                if result.returncode != 1:
                    raise ValueError(f"{binary}: expected clean rejection of {name}")
            print(f"both rejected: {name}")

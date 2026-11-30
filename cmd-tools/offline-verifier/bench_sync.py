"""Replay fixed mainnet ranges over loopback; compare wall time and persisted results."""
import base64
import argparse
from contextlib import contextmanager
from hashlib import sha256
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import sqlite3
import statistics
import subprocess
import tempfile
import threading
import time
import zipfile

from ledger_rows import ledger_rows, legacy

ROOT = Path(__file__).resolve().parent
CONFIG = 20865689
CONFIG_HASH = "00bfc7ee51a88f0e66cce43821e282fbf6131a9a76a91681ca191379335ac2b9"
ARCHIVE_HASH = "706591b0be530b07753b8a6707ad5e978daa7c6bcd5a929812d1acb2358cd7a8"


def load(folder, first, last):
    archive = ROOT / "node-testdata/sync-history.zip"
    assert sha256(archive.read_bytes()).hexdigest() == ARCHIVE_HASH
    files = {}
    with zipfile.ZipFile(archive) as z:
        for h in [*range(first, last + 1), CONFIG]:
            name = f"{h:08}.bin"
            path = next((p for d in ("node-testdata", "testdata")
                         if (p := ROOT / d / name).is_file()), None)
            if path is None:
                path = folder / name
                path.write_bytes(z.read(name))
            files[h] = path
    return files


def oracle(binaries, files):
    blocks = [p for h, p in files.items() if h != CONFIG]
    transcripts = [subprocess.check_output([exe, *blocks]) for exe in binaries]
    assert all(x == transcripts[0] for x in transcripts)
    rows = {}
    for line in transcripts[0].decode().splitlines():
        height, digest, root, _, count, *txs = line.split()
        h = int(height)
        raw = files[h].read_bytes()
        assert h not in rows and bytes.fromhex(root)[::-1] == raw[36:68]
        entries = [(t.split("/")[0], int(t.split("/")[-1])) for t in txs]
        assert len(entries) == int(count)
        rows[h] = digest, entries, raw
    assert list(rows) == [h for h in files if h != CONFIG]
    return rows


@contextmanager
def source(rows, intercept=None):
    def envelope(value):
        return json.dumps({"Error": 0, "Result": value}, separators=(",", ":")).encode()
    routes = {"/api/v1/block/height": envelope(max(rows))}
    for h, (digest, _, raw) in rows.items():
        routes[f"/api/v1/block/hash/{h}"] = envelope(digest)
        routes[f"/api/v1/block/details/height/{h}?raw=1"] = envelope(raw.hex())

    class Handler(BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"
        disable_nagle_algorithm = True

        def do_GET(self):
            body = routes.get(self.path)
            if body is None:
                self.send_error(404)
                return
            if intercept is not None:
                body = intercept(self.path, body)
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    with ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
        thread = threading.Thread(target=server.serve_forever)
        thread.start()
        try:
            yield f"127.0.0.1:{server.server_port}"
        finally:
            server.shutdown()
            thread.join()


def check_store(db, rows, exe):
    heights = []
    for row in ledger_rows(db, exe):
        h = row["height"]
        heights.append(h)
        digest, entries, original = rows[h]
        assert row["hash"] == digest and base64.b64decode(row["raw"]) == original, h
        offset = len(original) - sum(size for _, size in entries)
        ranges = []
        for _, size in entries:
            ranges.append([offset, size])
            offset += size
        assert row["txs"] == [tx for tx, _ in entries] and row["ranges"] == ranges, h
    assert heights == list(rows)


def writer_probe(db, stop, ready, busy_spans):
    # A separate diagnostic run; sampling perturbs the writer. This measures
    # consecutive failed attempts to reserve a write txn, not mutex hold time.
    conn = sqlite3.connect(db, timeout=0, isolation_level=None)
    since = None
    try:
        while not stop.is_set():
            now = time.perf_counter()
            try:
                conn.execute("BEGIN IMMEDIATE")
                conn.execute("ROLLBACK")
                if since is not None:
                    busy_spans.append(now - since)
                    since = None
            except sqlite3.OperationalError as e:
                if "locked" not in str(e):
                    raise
                if since is None:
                    since = now
            ready.set()
            stop.wait(.001)
        if since is not None:
            busy_spans.append(time.perf_counter() - since)
    finally:
        conn.close()


def replay(exe, peer, files, rows, folder, probe=False):
    db = folder / "chain.db"
    first = min(rows)
    def node(*args):
        return subprocess.check_output([exe, "node", *args], text=True).strip()
    if first:
        node("init", db, str(first), rows[first][0], files[first])
        node("enable-vbft", db, files[CONFIG], CONFIG_HASH)
    stop, ready = threading.Event(), threading.Event()
    spans = []
    probe = probe and legacy(db)
    if probe:
        assert first  # use an initialized DB for the writer probe
        worker = threading.Thread(target=writer_probe, args=(db, stop, ready, spans))
        worker.start()
        assert ready.wait(5)
    try:
        start = time.perf_counter()
        tip = node("sync", db, peer)
        elapsed = time.perf_counter() - start
    finally:
        if probe:
            stop.set()
            worker.join()
    assert tip == f"{max(rows)} {rows[max(rows)][0]}"
    check_store(db, rows, exe)
    return elapsed, max(spans, default=0) if probe else None


def compare(args, folder, first, last):
    files = load(folder, first, last)
    bins = {"before": args.before, "after": args.after}
    rows = oracle([args.go, *bins.values()], files)
    print(f"range={first}-{last} synced_tx={sum(len(v[1]) for h,v in rows.items() if h>first)} "
          f"all_tx={sum(len(v[1]) for v in rows.values())} last_hash={rows[last][0]}", flush=True)
    times = {k: [] for k in bins}
    with source(rows) as peer:
        for i in range(args.rounds + 1):
            for key in (list(bins) if i % 2 == 0 else list(reversed(bins))):
                with tempfile.TemporaryDirectory(dir=folder) as d:
                    elapsed, _ = replay(bins[key], peer, files, rows, Path(d))
                if i:
                    times[key].append(elapsed)
            if i:
                print(f"pair={i} before={times['before'][-1]:.4f}s after={times['after'][-1]:.4f}s", flush=True)
        print("median_seconds", {k: round(statistics.median(v), 5) for k, v in times.items()}, flush=True)
        if first:
            for key, exe in bins.items():
                with tempfile.TemporaryDirectory(dir=folder) as d:
                    _, busy = replay(exe, peer, files, rows, Path(d), probe=True)
                    if busy is not None:
                        print(f"{key} longest_observed_busy_ms={busy * 1000:.2f}", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("before", "after", "go"):
        parser.add_argument(name, type=lambda s: Path(s).resolve())
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    if args.rounds < 1:
        parser.error("at least one paired round required")
    with tempfile.TemporaryDirectory() as d:
        for first, last in ((0, 96), (20911827, 20911843)):
            compare(args, Path(d), first, last)

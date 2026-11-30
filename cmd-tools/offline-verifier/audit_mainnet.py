"""Compare a stopped Rust genesis database or anchored mainnet windows with Go."""
import argparse
import json
from pathlib import Path
import subprocess
import tempfile
import threading
import time
from http.server import ThreadingHTTPServer
from urllib.request import urlopen

from ledger_rows import ledger_rows
from compare import CHECKPOINTS
from live_sync import Relay, RUST, SOURCE

ORACLE = "dappnode2.ont.io"
BOUNDARIES = (414_100, 2_800_000, 3_000_000, 6_300_000, 8_500_000, 8_550_000, 8_600_000, 9_000_000,
              9_400_000, 11_700_000, 13_920_000, 13_920_628, 16_490_000, 17_370_000, 19_500_000,
              20_000_000, 20_770_894, 20_800_000, 20_942_351, 20_951_000, 20_951_014, 21_045_689)


def get(host, path):
    with urlopen(f"https://{host}:10334/api/v1/block/{path}", timeout=15) as response:
        body = response.read((64 << 20) + 4097)
    if len(body) > (64 << 20) + 4096:
        raise ValueError("oversize public block response")
    value = json.loads(body)
    if value["Error"] != 0:
        raise ValueError(f"{host}/{path}: {value['Error']}")
    return value["Result"]


def details(height):
    result = get(ORACLE, f"details/height/{height}")
    if result["Header"]["Height"] != height:
        raise ValueError(f"wrong remote height for {height}")
    return result


def payload(block):
    return json.loads(bytes.fromhex(block["Header"]["ConsensusPayload"]))


def cli(*args):
    return subprocess.check_output([RUST, "node", *map(str, args)], text=True,
                                   stderr=subprocess.PIPE).strip()


def replay(dbpath, go, config=None):
    count = ntx = 0
    with tempfile.TemporaryFile(mode="w+") as log, subprocess.Popen(
            [go, "--replay", *([config] if config else [])], stdin=subprocess.PIPE, stdout=log) as ref:
        try:
            for row in ledger_rows(dbpath):
                count += 1
                ntx += len(row["txs"])
                ref.stdin.write(json.dumps(row).encode() + b"\n")
        finally:
            ref.stdin.close()
        if ref.wait() or not count:
            raise ValueError(f"Go replay failed for {dbpath}")
        expect = (f"MATCH {row['height']} {row['hash']} blocks={count} txs={ntx} "
                  f"config={row['config_height']} changes=")
        log.seek(0)
        report = next((line.strip() for line in log if line.startswith(expect)), None)
        if report is None:
            raise ValueError(f"incomplete Go replay, expected {expect}")
        print(report, flush=True)


def raw_file(folder, height):
    path = folder / f"{height}.bin"
    path.write_bytes(bytes.fromhex(get(SOURCE, f"details/height/{height}?raw=1")))
    return path


def anchor(folder, height):
    block = details(height)
    info = payload(block)
    cfg = height if info["new_chain_config"] else info["last_config_block_num"]
    config = raw_file(folder, cfg)
    db = folder / "node.redb"
    cli("init", db, height, block["Hash"], raw_file(folder, height))
    cli("enable-vbft", db, config, get(ORACLE, f"hash/{cfg}"))
    return db, config


def match_remote(dbpath):
    for row in ledger_rows(dbpath):
        h, digest = row["height"], row["hash"]
        block = details(h)
        if digest != block["Hash"] or row["txs"] != [t["Hash"] for t in block["Transactions"]]:
            raise ValueError(f"Go REST mismatch at {h}")
        if CHECKPOINTS.get(h, digest) != digest:
            raise ValueError(f"mainnet checkpoint hash differs at {h}")
    if row["ActiveConfig"] != payload(details(row["config_height"]))["new_chain_config"]:
        raise ValueError("active committee differs")


def windows(go, boundaries):
    failures = 0
    for boundary in boundaries:
        with tempfile.TemporaryDirectory() as name:
            folder = Path(name)
            first = boundary - 2
            print("window", first, boundary + 2, flush=True)
            try:
                db, config = anchor(folder, first)
                for h in range(first + 1, boundary + 3):
                    cli("import", db, raw_file(folder, h))
            except subprocess.CalledProcessError as exc:
                if exc.cmd[2] not in ("init", "import"):
                    raise
                rejected = Path(exc.cmd[-1])
                oracle = details(int(rejected.stem))
                line = subprocess.check_output([go, rejected], text=True).split()
                if line[:2] != [rejected.stem, oracle["Hash"]]:
                    raise ValueError(f"Go disagrees with public chain at {rejected.stem}")
                print("DIVERGENCE", rejected.stem, oracle["Hash"], "Go accepted, Rust",
                      exc.stderr.strip(), flush=True)
                failures += 1
                continue
            match_remote(db)
            replay(db, go, config)
    if failures:
        raise SystemExit(f"{failures} window(s) diverged")


def follow_tip(go, seconds):
    with tempfile.TemporaryDirectory() as name:
        folder = Path(name)
        first = get(SOURCE, "height")
        db, config = anchor(folder, first)
        relay = ThreadingHTTPServer(("127.0.0.1", 0), Relay)
        threading.Thread(target=relay.serve_forever, daemon=True).start()
        print("following live tip from", first, flush=True)
        try:
            start = time.monotonic()
            while time.monotonic() - start < seconds:
                cli("sync", db, f"127.0.0.1:{relay.server_port}")
                time.sleep(5)
        finally:
            relay.shutdown()
            relay.server_close()
        if json.loads(cli("status", db))["height"] <= first:
            raise RuntimeError("no new mainnet height observed")
        match_remote(db)
        replay(db, go, config)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("go", type=Path)
    commands = parser.add_subparsers(dest="mode", required=True)
    commands.add_parser("ledger").add_argument("db", type=Path)
    commands.add_parser("windows").add_argument("boundaries", type=int, nargs="*", default=[])
    commands.add_parser("tip").add_argument("--seconds", type=int, default=120)
    args = parser.parse_args()
    go = args.go.resolve()
    if args.mode == "ledger":
        replay(args.db, go)
    elif args.mode == "windows":
        windows(go, args.boundaries or BOUNDARIES)
    else:
        follow_tip(go, args.seconds)

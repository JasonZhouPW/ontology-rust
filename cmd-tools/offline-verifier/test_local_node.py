"""Run two real local Rust processes against pinned mainnet blocks, in a temporary directory."""
from contextlib import contextmanager
import json
from pathlib import Path
import select
from ledger_rows import ledger_rows
import subprocess
import tempfile
import time
from urllib.request import ProxyHandler, build_opener

ROOT = Path(__file__).resolve().parent
CLI = [str(ROOT / "target/release/ont-offline-verify"), "node"]
FIRST, LAST = 21097338, 21097343
ANCHOR = "81cd31920a4f75c9efe66733cf57a97074d92af79d0b4bfea19992f87f1420fe"
TIP = "0930633edb32a34f4f26e346bcee5f4056c1ae37bf0bf61845de8281a713dcee"
TX = "2f2cf0c351d0ce13ce6ade2ca09276f78f23c791cd88cf04cbfdf9e31aab220f"
HTTP = build_opener(ProxyHandler({}))


def block(height):
    return ROOT / "testdata" / f"{height}.bin"


def cli(*args, ok=True):
    r = subprocess.run([*CLI, *map(str, args)], capture_output=True, text=True, timeout=15)
    if r.returncode != (0 if ok else 1):
        raise AssertionError((args, r.returncode, r.stdout, r.stderr))
    return r.stdout.strip()


@contextmanager
def server(db, *peer):
    p = subprocess.Popen([*CLI, "serve", db, "127.0.0.1:0", *peer],
                         stdout=subprocess.PIPE, text=True)
    try:
        if not select.select([p.stdout], [], [], 10)[0]:
            raise TimeoutError("node startup")
        line = p.stdout.readline().strip()
        if not line.startswith("listening http://127.0.0.1:"):
            raise RuntimeError(line)
        yield line.split("http://")[1]
    finally:
        p.kill()
        p.wait(timeout=5)
        p.stdout.close()


def query(address, path):
    with HTTP.open(f"http://{address}/api/v1/{path}", timeout=3) as r:
        data = json.load(r)
    assert data["Error"] == 0
    return data["Result"]


def wait_height(address, target):
    until = time.monotonic() + 10
    while time.monotonic() < until:
        if query(address, "block/height") == target:
            return
        time.sleep(0.1)
    raise AssertionError(f"node did not reach {target}")


def smoke(folder):
    source, mirror = folder / "source.db", folder / "mirror.db"
    cli("init", source, FIRST, "0" * 64, block(FIRST), ok=False)
    for db in (source, mirror):
        cli("init", db, FIRST, ANCHOR, block(FIRST))
    cli("import", source, block(FIRST + 2), ok=False)
    damaged = folder / "truncated.bin"
    damaged.write_bytes(block(FIRST + 1).read_bytes()[:-1])
    cli("import", source, damaged, ok=False)
    assert cli("tip", source) == f"{FIRST} {ANCHOR}"

    with server(source) as a:
        cli("import", source, block(FIRST + 1))
        cli("sync", mirror, a)
        assert cli("tip", mirror).split()[0] == str(FIRST + 1)
        with server(mirror, a) as b:
            cli("import", source, block(FIRST + 2))
            wait_height(b, FIRST + 2)
        # Follower was killed while serving. Advance the peer while it is offline.
        cli("import", source, *(block(h) for h in range(FIRST + 3, LAST + 1)))
        with server(mirror, a) as b:
            wait_height(b, LAST)
            assert cli("sync", mirror, a) == f"{LAST} {TIP}"
            assert query(b, f"block/hash/{LAST}") == TIP
            assert query(b, f"block/details/height/{LAST}?raw=1") == block(LAST).read_bytes().hex()
            assert query(b, f"transaction/{TX}?raw=1") == block(LAST).read_bytes()[-242:].hex()
            with HTTP.open(f"http://{b}/api/v1/block/hash/{LAST+1}") as response:
                assert response.status == 200 and json.load(response)["Error"] == 44003
    cli("init", mirror, FIRST, ANCHOR, block(FIRST))
    cli("import", mirror, block(LAST))
    cli("init", mirror, LAST, TIP, block(LAST), ok=False)
    summary = json.loads(cli("check", mirror))
    assert summary["blocks"] == summary["transactions"] == 6
    print(f"PASS: 2 nodes, 6 linked blocks, 6 indexed transactions, recovered tip {LAST} {TIP}")


def genesis_sync(folder):
    fixtures = ROOT / "node-testdata"
    genesis = fixtures / "00000000.bin"
    genesis_hash = "1b8fa7f242d0eeb4395f89cbb59e4c29634047e33245c4914306e78a88e14ce5"
    final_tip = "5 7ce53556b7e44410c02e214eb699af68a4047801d4cf5ba589dec4124558e7c5"
    source, mirror = folder / "genesis-source.db", folder / "genesis-mirror.db"
    altered = folder / "altered-genesis.bin"
    altered.write_bytes(genesis.read_bytes()[:-1])
    cli("init", source, 0, genesis_hash, altered, ok=False)
    assert cli("init", source) == f"0 {genesis_hash}"
    with server(source) as peer:
        cli("import", source, ROOT / "testdata/00000001.bin", fixtures / "00000002.bin")
        with server(mirror, peer) as follower:  # new DB; automatic genesis bootstrap
            wait_height(follower, 2)
            assert query(follower, "block/details/height/0?raw=1") == genesis.read_bytes().hex()
        cli("import", source, *(fixtures / f"{h:08}.bin" for h in (3, 4, 5)))
        with server(mirror, peer) as follower:
            wait_height(follower, 5)
        assert cli("sync", folder / "new-sync.db", peer) == final_tip
    assert cli("init", mirror) == final_tip
    assert json.loads(cli("status", mirror))["vbft_config_height"] == 0
    assert json.loads(cli("check", mirror))["blocks"] == 6
    first, *_ = ledger_rows(mirror)
    assert len(first["txs"]) == 10
    offset, size = first["ranges"][0]
    unsigned = folder / "genesis-tx.bin"
    unsigned.write_bytes(genesis.read_bytes()[offset:offset+size])
    cli("submit", mirror, unsigned, ok=False)
    print(f"PASS mainnet genesis: cold start, 10 indexed genesis transactions, resumed at {final_tip}")


def pipeline_failure(folder):
    from bench_sync import load, source
    from threading import Event, Lock

    files = load(folder, 0, 9)
    # Only hash replies for genesis and the restart height are needed here.
    rows = {}
    for h in range(10):
        digest = subprocess.check_output([CLI[0], files[h]], text=True).split()[1]
        rows[h] = digest, [], files[h].read_bytes()
    started, release, mutex = Event(), Event(), Lock()
    requests = set()
    def reorder(path, body):
        if "/details/height/" in path:
            h = int(path.split("/")[-1].split("?")[0])
            with mutex:
                requests.add(h)
                if requests >= {1, 2, 3, 4}:
                    started.set()
            if h == 1:
                if not release.wait(5):
                    raise TimeoutError("test did not release height 1")
            if h == 3:
                return json.dumps({"Error": 0, "Result": rows[h][2][:-1].hex()}).encode()
        return body

    db = folder / "pipeline.db"
    with source(rows, reorder) as peer:
        with subprocess.Popen([*CLI, "sync", db, peer], stderr=subprocess.PIPE, text=True) as proc:
            try:
                assert started.wait(5)
                assert cli("tip", db) == f"0 {rows[0][0]}"
                with mutex:
                    assert requests == {1, 2, 3, 4}
            finally:
                release.set()
            _, error = proc.communicate(timeout=10)
            assert proc.returncode == 1 and "height 3:" in error, error
    assert cli("tip", db) == f"2 {rows[2][0]}"
    with source(rows) as peer:
        # Both processes may verify the same prefix before either obtains the write lock.
        command = [*CLI, "sync", db, peer]
        with subprocess.Popen(command, stdout=subprocess.PIPE, text=True) as other:
            assert cli("sync", db, peer) == f"9 {rows[9][0]}"
            out, _ = other.communicate(timeout=10)
            assert other.returncode == 0 and out.strip() == f"9 {rows[9][0]}"
    print("PASS bounded window, out-of-order delivery, stop before failed height and concurrent resume")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as d:
        pipeline_failure(Path(d))
        genesis_sync(Path(d))
        smoke(Path(d))

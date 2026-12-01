"""Local integration of Rust discovery, VBFT, pending transactions, and WASM execution."""
from contextlib import ExitStack, contextmanager
import json
from pathlib import Path
import select
import sqlite3
import subprocess
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import Request

from ledger_rows import ledger_rows
from migrate_sqlite import migrate
from test_local_node import (CLI, ANCHOR, FIRST, HTTP, LAST, ROOT, TIP, TX, block, cli,
                             query, server, wait_height)

CONFIG = ROOT / "node-testdata/21045689.bin"
CONFIG_HASH = "c60929fb41ca4250ed54cb09dde62fbbcb22ca608a672f6d2fd2bd6098f37650"
DEPLOY = "2b7cf00949b0e276260e0e8f35cad502689abee8c454d5787c2105069cfbeba8"


def wait(check):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if check():
            return
        time.sleep(.1)
    raise AssertionError("timed out waiting for discovery or transaction relay")


def submit(address, raw):
    req = Request(f"http://{address}/api/v1/transaction",
                  data=json.dumps({"Data": raw.hex()}).encode(),
                  headers={"Content-Type": "application/json"})
    with HTTP.open(req, timeout=3) as resp:
        return json.load(resp)


def mesh(folder):
    a, b, c = (folder / f"{letter}.db" for letter in "abc")
    for db in (a, b, c):
        cli("init", db, FIRST, ANCHOR, block(FIRST))
        cli("enable-vbft", db, CONFIG, "0" * 64, ok=False)
        assert json.loads(cli("status", db))["vbft_config_height"] is None
        cli("enable-vbft", db, CONFIG, CONFIG_HASH)
        assert json.loads(cli("status", db))["vbft_config_height"] == 21045689

    raw = block(LAST).read_bytes()[-242:]
    with ExitStack() as nodes:
        source = nodes.enter_context(server(a))
        relay = ExitStack()
        nodes.callback(relay.close)
        seed = relay.enter_context(server(b, source))
        follower = nodes.enter_context(server(c, seed))
        wait(lambda: source in query(follower, "node/peers")["peers"])
        url = f"http://{source}/api/v1/transaction"
        body = json.dumps({"Data": raw.hex()}).encode()
        request = Request(url + "?pre%45xec=1", data=body, headers={"Content-Type": "application/json"})
        with HTTP.open(request, timeout=3) as response:
            assert json.load(response)["Error"] == 47001
        request = Request(url, data=body, headers={"Content-Type":"application/json", "Origin":"https://example.invalid"})
        try:
            HTTP.open(request, timeout=3)
        except HTTPError as err:
            assert err.code == 403
        else:
            raise AssertionError("unexpected browser origin accepted")
        assert query(source, "mempool") == []
        assert submit(source, raw)["Result"] == submit(source, raw)["Result"] == TX
        wait(lambda: query(follower, "mempool") == [TX])
        assert query(follower, f"mempool/{TX}") == raw.hex()
        assert query(follower, "mempool/txcount") == [1, 0]
        assert query(follower, "mempool/txhashlist") == [list(bytes.fromhex(TX)[::-1])]
        assert query(follower, f"mempool/txstate/{TX}") == {
            "State": [{"Height": 0, "Type": 0, "ErrCode": 0}], "Raw": raw.hex()}

        assert submit(source, raw[:-1])["Error"] == 43001
        relay.close()
        # The seed is offline. Only the peer learned from it has the new blocks.
        cli("import", a, *(block(h) for h in range(FIRST + 1, LAST + 1)))
        wait_height(follower, LAST)
        assert query(follower, "mempool") == []
        assert query(follower, f"block/hash/{LAST}") == TIP
        assert query(follower, f"transaction/{TX}?raw=1") == raw.hex()
    assert json.loads(cli("pool", b)) == [TX]  # relay still had the unconfirmed tx on shutdown
    assert json.loads(cli("status", c))["vbft_config_height"] == 21045689
    print("PASS 3 nodes: seed failover, 5 VBFT certificates and VRFs, signed tx relay and removal")


@contextmanager
def wire_node(db, seed=None, key=None):
    args = [*CLI, "serve", db, "127.0.0.1:0", "--p2p", "127.0.0.1:0"]
    if key:
        args += ["--p2p-key", key]
    if seed:
        args += ["--p2p-seed", seed]
    with subprocess.Popen(args, stdout=subprocess.PIPE, text=True) as node:
        try:
            if not select.select([node.stdout], [], [], 10)[0]:
                raise TimeoutError("P2P listener startup")
            http, tcp = node.stdout.readline().strip(), node.stdout.readline().strip()
            assert http.startswith("listening http://127.") and tcp.startswith("p2p tcp://127."), (http, tcp)
            yield http.split("://")[1], tcp.split("://")[1]
        finally:
            node.kill()


def wire_mesh(folder):
    fixtures = ROOT / "node-testdata"
    source, follower = [folder / f"wire-rotation-{x}.db" for x in (1, 2)]
    for db in (source, follower):
        cli("init", db, 182, "f8d274552ffce68559fdeaf41f75902b344bbdb025b138e3ff7163ddd10f6adb",
            fixtures / "00000182.bin")
        cli("enable-vbft", db, fixtures / "00000000.bin",
            "1b8fa7f242d0eeb4395f89cbb59e4c29634047e33245c4914306e78a88e14ce5")
    cli("import", source, fixtures / "00000183.bin", fixtures / "00000184.bin")
    with wire_node(source) as (_, seed), wire_node(follower, seed) as (f, _):
        wait(lambda: query(f,"block/height")==184)
        assert query(f,"block/hash/184")=="505aea5d919fc1902f0195a8e0645b2e8c6e724178ed5cdd7b99f67ad89bc8dd"
        assert query(f,"node/connectioncount")==1
    assert json.loads(cli("status",follower))["vbft_config_height"]==183

    a,b,c = [folder/f"wire-pool-{x}.db" for x in (1,2,3)]
    for db in (a,b,c):
        cli("init", db, FIRST, ANCHOR, block(FIRST))
        cli("enable-vbft", db, CONFIG, CONFIG_HASH)
    keys = [
        "02258c158de0941fa496a3e7f6ed1f60fed3d3e677062881e816e41b9aa89c2db5",
        "02180db34cb88dabd710f54dd4e0f22943ef5f52095bf626eec9654664c6a5f3a4",
        "02fb3cff770ccd9ff9abbc99ae40b49266963ca250c10e7264c88ac3b4eb0984bb",
    ]
    with wire_node(a,key=keys[0]) as (http_a,tcp_a), wire_node(b,tcp_a,keys[1]) as (http_b,tcp_b):
        wait(lambda: query(http_b,"node/connectioncount")==1)
        with wire_node(c,tcp_b,keys[2]) as (http_c,_):
            wait(lambda: query(http_c,"node/connectioncount")>=2)
            assert submit(http_a,block(LAST).read_bytes()[-242:])["Result"]==TX
            wait(lambda: query(http_c,"mempool")==[TX] and query(http_b,"mempool")==[TX])
    assert json.loads(cli("pool",c))==[TX]
    print("PASS TCP DHT discovery and transaction inventory relay across three peers, authenticated rotation at 183")


def vm(folder):
    db = folder / "contract.db"
    cli("init", db, 16720441, "90e974a2cc8e3f39a3f67dafb491b2320de53b4decc8e1dfedbefba720e55243",
        block(16720441))
    for method, expected in [("name", b"Staked ONT"), ("symbol", b"stONT")]:
        arg = bytes([len(method)]) + method.encode()
        result = json.loads(cli("call", db, DEPLOY, arg.hex()))
        assert bytes.fromhex(result["output"]) == bytes([len(expected)]) + expected
        assert result["height"] == 16720441 and 0 < result["fuel_used"] < 1_000_000
    # This method needs the historical contract storage.
    cli("call", db, DEPLOY, "0b" + b"totalSupply".hex(), ok=False)
    # An invoke-only WASM module asks the native ONT contract for its symbol,
    # copies the nested return buffer at offset 48, then returns those bytes.
    def blob(data):
        assert len(data) < 128
        return bytes([len(data)]) + data

    def section(number, body):
        return bytes([number]) + blob(body)

    names = [("call_contract", 0), ("get_call_output", 1), ("call_output_length", 2), ("return", 3)]
    imports = b"".join(blob(b"env") + blob(("ontio_" + name).encode()) + bytes([0, index])
                       for name, index in names)
    signatures = bytes.fromhex("05 60037f7f7f017f 60017f00 6000017f 60027f7f00 600000")
    data = bytes(19) + b"\x01" + b"\x00\x06symbol\x00"
    instructions = bytes.fromhex("00 4100 4114 4109 1000 1a 4130 1001 4130 1002 1003 0b")
    bridge = folder / "native-symbol.wasm"
    bridge.write_bytes(b"\0asm\x01\0\0\0" + section(1, signatures) + section(2, b"\x04" + imports)
                       + section(3, bytes([1, 4])) + section(5, bytes([1, 0, 1]))
                       + section(7, b"\x01" + blob(b"invoke") + bytes([0, 4]))
                       + section(10, b"\x01" + blob(instructions))
                       + section(11, bytes.fromhex("010041000b") + blob(data)))
    assert json.loads(cli("preexec", db, bridge, ""))["output"] == b"ONT".hex()
    # Valid invoke() that loops until its execution budget is exhausted.
    loop = folder / "loop.wasm"
    loop.write_bytes(bytes.fromhex("0061736d0100000001040160000003020100070a0106696e766f6b650000"
                                   "0a0901070003400c000b0b"))
    run = subprocess.run([*CLI, "preexec", db, loop, ""], capture_output=True, text=True, timeout=5)
    assert run.returncode == 1 and "fuel" in run.stderr, run.stderr
    print("PASS metered WASM: two historical contract methods, stateful call rejection and fuel exhaustion")


def rotation(folder):
    db = folder / "rotation.db"
    fixtures = ROOT / "node-testdata"
    early = folder / "early-rotation.db"
    cli("init", early, 182, "f8d274552ffce68559fdeaf41f75902b344bbdb025b138e3ff7163ddd10f6adb",
        fixtures / "00000182.bin")
    cli("enable-vbft", early, fixtures / "00000000.bin",
        "1b8fa7f242d0eeb4395f89cbb59e4c29634047e33245c4914306e78a88e14ce5")
    cli("import", early, fixtures / "00000183.bin", fixtures / "00000184.bin")
    assert json.loads(cli("status", early)) == {
        "height": 184, "hash": "505aea5d919fc1902f0195a8e0645b2e8c6e724178ed5cdd7b99f67ad89bc8dd",
        "anchor_height": 182, "executed_height": None,
        "native_state_height": None, "native_write_set_hash": None,
        "vbft_config_height": 183,
    }
    cli("init", db, 21045688, "0ac4e01e721633c84f47b8a86d9ba08fd842807bff5626bf1058f68eb71a31ca",
        fixtures / "21045688.bin")
    cli("enable-vbft", db, fixtures / "20985689.bin",
        "e9545b3841997e01f9280253c8c8d295f41d9c4fa6ab74d4be3430003af7465f")
    cli("import", db, CONFIG, fixtures / "21045690.bin")
    assert cli("tip", db) == "21045690 b31fd88f8f712f8070443d965f392798247c8f05f6e7cb1d7d87683a86cacec7"
    assert json.loads(cli("status", db))["vbft_config_height"] == 21045689
    row = next(row for row in list(ledger_rows(db)) if row["height"] == 21045689)
    start, size = row["ranges"][0]
    raw = CONFIG.read_bytes()
    governance = folder / "commit-dpos.bin"
    governance.write_bytes(raw[start:start+size])
    cli("submit", db, governance, ok=False)
    print("PASS historical VBFT rotation, new committee and governance tx pool rejection")


def migration(folder):
    src, dest = folder / "old.sqlite", folder / "migrated.redb"
    with sqlite3.connect(src) as db:
        db.executescript("PRAGMA application_id=0x4f4e544c; PRAGMA user_version=1;"
                         "CREATE TABLE blocks(height INTEGER PRIMARY KEY,hash TEXT,raw BLOB);"
                         "CREATE TABLE transactions(hash TEXT,height INTEGER,offset INTEGER,size INTEGER);")
        raw = block(FIRST).read_bytes()
        db.execute("INSERT INTO blocks VALUES (?,?,?)", (FIRST, ANCHOR, raw))
        fields = subprocess.check_output([CLI[0], block(FIRST)], text=True).split()[5:]
        offset = len(raw) - sum(int(tx.split("/")[-1]) for tx in fields)
        for tx in fields:
            digest, *_, size = tx.split("/")
            db.execute("INSERT INTO transactions VALUES (?,?,?,?)", (digest, FIRST, offset, int(size)))
            offset += int(size)
    before = src.read_bytes()
    cli("init", src, ok=False)
    migrate(src, dest)
    assert src.read_bytes() == before
    assert cli("tip", dest) == f"{FIRST} {ANCHOR}"
    assert json.loads(cli("pool", dest)) == []
    # Bad legacy offsets must fail validation before the destination becomes visible.
    with sqlite3.connect(src) as db:
        db.execute("UPDATE transactions SET offset=offset+1")
    broken = folder / "broken.redb"
    try:
        migrate(src, broken)
    except ValueError:
        assert not broken.exists()
    else:
        raise AssertionError("invalid indexes migrated")
    try:
        migrate(src, dest)
    except FileExistsError:
        assert cli("tip", dest) == f"{FIRST} {ANCHOR}"
    else:
        raise AssertionError("migration replaced an existing file")
    print("PASS SQLite v1 migration, rejection of damaged indexes, atomic publication")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        folder = Path(tmp)
        rotation(folder)
        migration(folder)
        vm(folder)
        mesh(folder)
        wire_mesh(folder)

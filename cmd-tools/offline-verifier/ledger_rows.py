"""Stream the same logical ledger snapshot from redb or a legacy SQLite archive."""
import base64
from contextlib import closing
import json
from pathlib import Path
import sqlite3
import subprocess

NODE = Path(__file__).resolve().parent / "target/release/ont-offline-verify"


def legacy(path):
    with Path(path).open("rb") as src:
        return src.read(16) == b"SQLite format 3\0"


def sqlite_snapshot(path):
    db = sqlite3.connect(Path(path).resolve().as_uri() + "?mode=ro", uri=True)
    db.execute("BEGIN")
    return db


def sqlite_rows(db):
    tip = db.execute("SELECT max(height) FROM blocks").fetchone()[0]
    version = db.execute("PRAGMA user_version").fetchone()[0]
    cfg = db.execute("SELECT height,config FROM vbft WHERE id=1").fetchone() if version == 2 else None
    txs = iter(db.execute("SELECT height,hash,offset,size FROM transactions ORDER BY height,offset"))
    tx = next(txs, None)
    for h, digest, raw in db.execute("SELECT height,hash,raw FROM blocks ORDER BY height"):
        ids, ranges = [], []
        while tx and tx[0] == h:
            ids.append(tx[1])
            ranges.append(list(tx[2:]))
            tx = next(txs, None)
        row = dict(height=h, hash=digest, raw=base64.b64encode(raw).decode(), txs=ids, ranges=ranges)
        if h == tip and cfg:
            row.update(ActiveConfig=json.loads(cfg[1]), config_height=cfg[0])
        yield row
    if tx:
        raise ValueError("orphaned SQLite transaction index")


def ledger_rows(path, binary=NODE):
    if legacy(path):
        with closing(sqlite_snapshot(path)) as db:
            yield from sqlite_rows(db)
    else:
        with subprocess.Popen([binary, "node", "export", path], stdout=subprocess.PIPE) as proc:
            try:
                for line in proc.stdout:
                    yield json.loads(line)
            finally:
                proc.stdout.close()
            if proc.wait():
                raise ValueError("redb export or integrity verification failed")

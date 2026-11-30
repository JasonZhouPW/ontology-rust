"""Verify and migrate a stopped Ontology SQLite v1/v2 ledger to a new redb file."""
import argparse
from contextlib import closing
from itertools import zip_longest
import json
import os
from pathlib import Path
import subprocess
import tempfile

from ledger_rows import NODE, ledger_rows, sqlite_rows, sqlite_snapshot


def command(*args):
    return subprocess.check_output([NODE, "node", *map(str, args)], text=True).strip()


def migrate(source, destination, config=None):
    if destination.exists():
        raise FileExistsError(destination)
    with closing(sqlite_snapshot(source)) as src, tempfile.TemporaryDirectory(dir=destination.parent) as temp:
        stage = Path(temp) / "ledger.redb"
        version = src.execute("PRAGMA user_version").fetchone()[0]
        if src.execute("PRAGMA application_id").fetchone() != (0x4f4e544c,) or version not in (1, 2):
            raise ValueError("expected Ontology SQLite schema v1 or v2")
        if src.execute("PRAGMA integrity_check").fetchall() != [("ok",)] or src.execute("PRAGMA foreign_key_check").fetchone():
            raise ValueError("source integrity check failed")
        blocks = iter(src.execute("SELECT height,hash,raw FROM blocks ORDER BY height"))
        first, digest, raw = next(blocks)
        anchor = Path(temp) / "anchor.bin"
        anchor.write_bytes(raw)
        command("init", stage, first, digest, anchor)
        active = src.execute("SELECT height FROM vbft WHERE id=1").fetchone() if version == 2 else None
        if first and active:
            if config:
                command("enable-vbft", stage, *config)
            else:
                # An anchor carrying its own configuration can authenticate itself.
                try:
                    command("enable-vbft", stage, anchor, digest)
                except subprocess.CalledProcessError as exc:
                    raise ValueError("supply --config FILE TRUSTED_HASH for the anchor's earlier committee") from exc
        batch = []
        for _, _, raw in blocks:
            part = Path(temp) / f"{len(batch)}.bin"
            part.write_bytes(raw)
            batch.append(part)
            if len(batch) == 128:
                command("import", stage, *batch)
                batch.clear()
        if batch:
            command("import", stage, *batch)
        pending = []
        if version == 2:
            for txid, raw in src.execute("SELECT hash,raw FROM mempool ORDER BY rowid"):
                anchor.write_bytes(raw)
                if command("submit", stage, anchor) != txid:
                    raise ValueError("pending transaction hash mismatch")
                pending.append(txid)
        if json.loads(command("pool", stage)) != pending:
            raise ValueError("pending order mismatch")
        for old, new in zip_longest(sqlite_rows(src), ledger_rows(stage)):
            if old and new and first == 0 and not active:
                # Genesis is always certified by the new node.
                new.pop("ActiveConfig", None)
                new.pop("config_height", None)
            if new != old:
                raise ValueError(f"ledger migration differs at height {old and old['height']}")
        status = command("status", stage)
        # Publish on the same filesystem, without replacing an existing destination.
        with stage.open("rb") as f:
            os.fsync(f.fileno())
        os.link(stage, destination)
        parent = os.open(destination.parent, os.O_RDONLY)
        try:
            os.fsync(parent)
        finally:
            os.close(parent)
        return status


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("source", type=Path)
    parser.add_argument("destination", type=Path)
    parser.add_argument("--config", nargs=2, metavar=("FILE", "TRUSTED_HASH"))
    args = parser.parse_args()
    print(migrate(args.source, args.destination, args.config))

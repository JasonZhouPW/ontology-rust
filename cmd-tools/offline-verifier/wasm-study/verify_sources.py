"""Check the pinned module bytes, block hashes and transaction IDs against a mainnet REST node."""
import argparse
import csv
from hashlib import sha256
import json
from pathlib import Path
from urllib.request import urlopen

root = Path(__file__).resolve().parent
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--node", default="https://dappnode2.ont.io:10334")
args = parser.parse_args()
blocks = {}
with (root / "mainnet.csv").open() as stream:
    for row in csv.DictReader(stream):
        h = row["height"]
        if h not in blocks:
            with urlopen(f"{args.node}/api/v1/block/details/height/{h}", timeout=30) as response:
                result = json.load(response)
            if result["Error"] != 0:
                raise ValueError(f"node error: {result['Desc']}")
            blocks[h] = result["Result"]
        block = blocks[h]
        if block["Hash"] != row["block_hash"] or block["Header"]["Height"] != int(h):
            raise ValueError(f"block mismatch: {h}")
        tx = next(t for t in block["Transactions"] if t["Hash"] == row["tx_hash"])
        payload = tx["Payload"]
        if (tx["TxType"], payload["VmType"]) != (208, 3):
            raise ValueError(f"not a WASM deploy: {tx['Hash']}")
        data = bytes.fromhex(payload["Code"])
        digest = sha256(data).hexdigest()
        if digest != row["sha256"] or len(data) != int(row["bytes"]):
            raise ValueError(f"module mismatch: {tx['Hash']}")
        if data != (root / "modules" / f"{digest}.wasm").read_bytes():
            raise ValueError(f"local bytes differ: {digest}")
        print(h, tx["Hash"], digest)

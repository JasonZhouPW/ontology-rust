"""Compare Rust's local HTTP responses to Go's serializer for every pinned fixture."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
from urllib.request import Request
from test_local_node import ROOT, HTTP, cli, server


def post(base, path, data):
    request = Request(f"http://{base}{path}", json.dumps(data).encode(),
                      {"Content-Type": "application/json"})
    with HTTP.open(request, timeout=15) as response:
        return json.load(response)


def check_fixture(ref, path, db):
    raw = path.read_bytes().hex()
    expected = json.loads(subprocess.check_output([ref, "--api-block", path]))
    h, block_id = expected["Header"]["Height"], expected["Hash"]
    cli("init", db, h, block_id, path)
    with server(db) as addr:
        def rpc(method, params):
            resp = post(addr, "/", {"jsonrpc": "2.0", "method": method, "params": params, "id": "client"})
            assert resp["id"] == "client" and resp["desc"] == "SUCCESS", (path.name, method, resp)
            return resp["result"]

        def rest(path, action, result):
            with HTTP.open(f"http://{addr}/api/v1/{path}", timeout=15) as response:
                assert json.load(response) == {"Error": 0, "Action": action, "Desc": "SUCCESS",
                                               "Version": "1.0.0", "Result": result}, (path, action)

        txs = expected["Transactions"]
        ids = {"Height": h, "Hash": block_id, "Transactions": [tx["Hash"] for tx in txs]}
        assert rpc("getbestblockhash", []) == block_id
        assert rpc("getblockcount", []) == h + 1
        assert rpc("getblockhash", [h]) == block_id
        assert rpc("getblock", [h, 1]) == expected, (path.name, "getblock")
        assert rpc("getblock", [block_id]) == raw
        assert rpc("getblocktxsbyheight", [h]) == ids
        rest(f"block/transactions/height/{h}", "getblocktxsbyheight", ids)
        rest(f"block/details/hash/{block_id}", "getblockbyhash", expected)
        for tx in txs:
            txid = tx["Hash"]
            assert rpc("getrawtransaction", [txid, 1]) == tx
            assert rpc("getblockheightbytxhash", [txid]) == h
            rest(f"transaction/{txid}", "gettransaction", tx)
        eth = json.loads(subprocess.check_output([ref, "--api-eth", path])) or []
        if txs:
            average = sum(tx["GasPrice"] for tx in txs) // len(txs)
            if average:
                assert rpc("getgasprice", []) == {"gasprice": average, "height": h}
        if eth and h >= 13_920_000 // 4096 * 4096:
            result = post(addr, "/eth", {"jsonrpc": "2.0", "method": "eth_getBlockByNumber",
                                         "params": ["latest", False], "id": 1})
            assert result["error"]["message"] == "block receipt bloom unavailable"
        for tx in eth:
            result = post(addr, "/eth", {"jsonrpc":"2.0","method":"eth_getTransactionByHash",
                                         "params":[tx["hash"]], "id":1})
            assert result == {"jsonrpc":"2.0","result":tx,"id":1}, (path, tx["hash"], result)
        result = post(addr, "/query", {"query": """
            query Header($hash:H256!) { first:getBlockByHash(hash:$hash) {
              header { ...H } transactions {hash height}
            }} fragment H on Header { hash height consensusData }
        """, "variables": {"hash": block_id}})
        assert result == {"data": {"first": {"header": {"hash": block_id, "height": h,
            "consensusData": str(expected["Header"]["ConsensusData"])},
            "transactions": [{"hash": tx["Hash"], "height": h} for tx in txs]}}}, (path, result)
    return len(txs), len(eth)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as folder:
        paths = [ROOT / "node-testdata/00000000.bin", *sorted((ROOT / "testdata").glob("*.bin"))]
        counts = [check_fixture(sys.argv[1], p, Path(folder) / p.name) for p in paths]
        total, ethereum = map(sum, zip(*counts))
        print(f"PASS Go/Rust APIs: {len(paths)} blocks and {total} individual transactions, {ethereum} Ethereum RPC transaction objects")

"""Sample a native Rust follower against Ontology mainnet over a local read-only relay."""
import argparse
import csv
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import threading
import time

ROOT = Path(__file__).resolve().parent
RUST = ROOT / "target/release/ont-offline-verify"
SOURCE = "dappnode1.ont.io"
PATH = re.compile(r"/api/v1/block/(height|hash/[0-9]+|details/height/[0-9]+\?raw=1)")


class Relay(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    upstream = None

    def log_message(self, *_):
        pass

    def handle(self):
        try:
            super().handle()
        except (BrokenPipeError, ConnectionResetError):
            pass  # A killed follower can leave keep-alive connections open.

    def do_GET(self):
        if not PATH.fullmatch(self.path):
            self.send_error(404)
            return
        try:
            if self.upstream is None:
                self.upstream = http.client.HTTPSConnection(SOURCE, 10334, timeout=8)
            self.upstream.request("GET", self.path)
            response = self.upstream.getresponse()
            limit = (64 << 20) + 4096 if "details" in self.path else 4096
            data = response.read(limit + 1)
            if response.status != 200 or len(data) > limit:
                raise ValueError(f"upstream status {response.status}, bytes {len(data)}")
            # Record the remote watermark and the handshake after each process start.
            if "details" not in self.path:
                value = json.loads(data)["Result"]
                if self.path.endswith("/height"):
                    self.server.remote_height = value
                print(self.path, value, flush=True)
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True
        except (OSError, http.client.HTTPException, ValueError, KeyError) as exc:
            self.close_connection = True
            print("relay", self.path, exc, file=sys.stderr, flush=True)
            try:
                self.send_error(502)
            except OSError:
                pass

    def finish(self):
        try:
            super().finish()
        finally:
            if self.upstream:
                self.upstream.close()


def node(db, operation):
    return json.loads(subprocess.check_output([RUST, "node", operation, db]))


def tip(db):
    status = node(db, "status")
    return status["height"], status["hash"]


def check_database(db):
    status = node(db, "check")
    if status["blocks"] != status["height"] + 1:
        raise ValueError("gap in genesis run")
    return status["height"], status["hash"]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    parser.add_argument("--seconds", type=int, required=True)
    parser.add_argument("--interrupt-after", type=int, default=90)
    parser.add_argument("--stall-seconds", type=int, default=120,
                        help="stop if there is no commit while behind the public source")
    args = parser.parse_args()
    if args.seconds < 1 or args.interrupt_after < 0 or args.stall_seconds < 1:
        parser.error("expected positive run and stall durations and nonnegative interruption time")
    args.directory = args.directory.resolve()
    args.directory.mkdir(parents=True, exist_ok=True)
    path = args.directory / "node.redb"
    if not path.exists() and (args.directory / "node.sqlite").exists():
        parser.error("migrate node.sqlite to node.redb before resuming this directory")
    subprocess.run([RUST, "node", "init", path], check=True)
    relay = ThreadingHTTPServer(("127.0.0.1", 0), Relay)
    relay.remote_height = None
    threading.Thread(target=relay.serve_forever, daemon=True).start()
    peer = "127.0.0.1:" + str(relay.server_port)
    start = time.monotonic()
    interrupted = False
    restart_tip = None
    # One new CSV per invocation, with the same database across invocations.
    samples = args.directory / f"samples-{time.time_ns()}.csv"
    with samples.open("x") as out:
        initial = tip(path)[0]
        last_height, last_progress = initial, start
        writer = csv.writer(out)
        writer.writerow(["unix_s", "elapsed_s", "pid", "height", "hash", "rust_rss_KiB", "db_bytes", "allocated_bytes"])
        def launch():
            return subprocess.Popen([RUST, "node", "serve", path, "127.0.0.1:0", peer])
        proc = launch()
        try:
            while True:
                elapsed = time.monotonic() - start
                if proc.poll() is not None:
                    raise RuntimeError(f"Rust follower exited {proc.returncode}")
                height, digest = tip(path)
                rss = int(subprocess.check_output(["ps", "-o", "rss=", "-p", str(proc.pid)]))
                stat = path.stat()
                writer.writerow([round(time.time(), 3), round(elapsed, 3), proc.pid, height, digest, rss,
                                 stat.st_size, stat.st_blocks * 512])
                out.flush()
                if shutil.disk_usage(path.parent).free < 8 << 30:
                    raise RuntimeError("less than 8 GiB free")
                if height > last_height or height == relay.remote_height:
                    last_height, last_progress = height, time.monotonic()
                elif time.monotonic() - last_progress >= args.stall_seconds:
                    raise RuntimeError(f"no progress at {height}, source {relay.remote_height}")
                if elapsed >= args.seconds:
                    break
                if args.interrupt_after and elapsed >= args.interrupt_after and not interrupted and height > initial:
                    proc.kill()
                    proc.wait()
                    # Reopen the durable redb commit before restarting the follower.
                    subprocess.run([RUST, "node", "status", path], check=True)
                    restart_tip = check_database(path)
                    print("SIGKILL recovered", restart_tip, flush=True)
                    interrupted = True
                    proc = launch()
                time.sleep(min(5, max(0, args.seconds - elapsed)))
        finally:
            proc.terminate()
            proc.wait()
            relay.shutdown()
            relay.server_close()
        subprocess.run([RUST, "node", "status", path], check=True)
        end = check_database(path)
        if args.interrupt_after and (not restart_tip or end[0] <= restart_tip[0] or
                subprocess.check_output([RUST, "node", "hash", path, str(restart_tip[0])], text=True).strip() != restart_tip[1]):
            raise RuntimeError("resume unverified")
        print("final", end, "samples", samples, flush=True)


if __name__ == "__main__":
    main()

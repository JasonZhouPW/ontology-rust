"""Build the host Go reference or the experimental native Wagon policy variant."""
import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("output", type=Path)
parser.add_argument("--native-wasm", action="store_true")
parser.add_argument("--test-genesis-sync", action="store_true",
                    help="sync the release Rust binary from a local Go ledger and REST handlers")
parser.add_argument("--test-native", action="store_true",
                    help="compare mainnet and Polaris fork rules and native execution with the Rust release binary")
parser.add_argument("--test-vbft", action="store_true",
                    help="compare Rust round roles and signed commits with the Go consensus package")
args = parser.parse_args()
root = Path(__file__).resolve().parent
package = root.parents[1] / "smartcontract/service/wasmvm"
nojit = """func WasmjitValidate([]byte) error { return errors.New("offline verifier has no JIT") }
func invokeJit(*WasmVmService, *states.WasmContractParam, []byte) ([]byte,error) {
    return nil, errors.New("offline verifier has no JIT")
}
"""
with tempfile.TemporaryDirectory() as directory:
    temp = Path(directory)
    replacement = temp / "nojit.go"
    replacement.write_text('package wasmvm\nimport ("errors"; "github.com/ontio/ontology/smartcontract/states")\n' + nojit)
    files = {str(package / "wasmjit_runtime.go"): str(replacement)}
    if args.native_wasm:
        subprocess.run(["cargo", "build", "--release", "--locked", "--lib"], cwd=root, check=True)
        source = package / "utils.go"
        before = "validate.VerifyWasmCodeFromRust(code)"
        original = source.read_text()
        if original.count(before) != 1:
            raise RuntimeError("unexpected interpreter validator call site")
        (temp / "utils.go").write_text(original.replace(before, "nativeWagonValidate(code)"))
        files[str(source)] = str(temp / "utils.go")

        library = root / "target/release/libont_wasm_policy.a"
        libs = "-framework Security -framework CoreFoundation -liconv" if platform.system()=="Darwin" else "-ldl -lpthread"
        bridge = (root / "wasm-study/bridge.go.txt").read_text()
        bridge = bridge.replace("#include", f'#cgo LDFLAGS: "{library}" {libs} -lm\n#include', 1)
        replacement.write_text(bridge + "\n" + nojit +
                               "\n// Rust archive " + sha256(library.read_bytes()).hexdigest())
    overlay = temp / "overlay.json"
    overlay.write_text(json.dumps({"Replace": files}))
    subprocess.run(["go", "build", "-overlay", str(overlay), "-o",
                    str(args.output.resolve()), "./reference"], cwd=root, check=True)
    if args.test_genesis_sync:
        # Mount the actual Go handlers on httptest loopback listeners. Only the
        # test binary gets these mounts. Production listeners bind all interfaces.
        for pkg, declaration in {
            "graphql": 'http.Handle("/query", &relay.Handler{Schema:ontSchema})',
            "restful/restful": 'http.Handle("/api/", InitRestServer().(*restServer).router)',
            "websocket/websocket": 'ws:=InitWsServer(); ws.registryMethod(); http.HandleFunc("/ws",ws.webSocketHandler)',
        }.items():
            name = pkg.split("/")[-1]
            imports = 'import "net/http"\n'
            if name == "graphql":
                imports += 'import "github.com/graph-gophers/graphql-go/relay"\n'
            mount = temp / (name + "_mount.go")
            mount.write_text(f"package {name}\n{imports}func init(){{{declaration}}}\n")
            files[str(root.parents[1] / "http" / pkg / "zz_reference_loopback.go")] = str(mount)
        overlay.write_text(json.dumps({"Replace": files}))
        test_bin = temp / "genesis-sync.test"
        subprocess.run(["go", "test", "-c", "-overlay", str(overlay), "-o",
                        str(test_bin), "./reference"], cwd=root, check=True)
        subprocess.run([str(test_bin), "-test.run", "^TestRustSyncFromGoGenesis$", "-test.timeout", "60s"],
                       cwd=temp, env={**os.environ, "ONT_GENESIS_TEST_ROOT": str(root)}, check=True)

    if args.test_native:
        subprocess.run(["go", "test", "-count=1", "-overlay", str(overlay), "-run", "^TestRustNative$", "-v", "./reference"],
                       cwd=root, env={**os.environ, "ONT_GENESIS_TEST_ROOT": str(root)}, check=True)

    if args.test_vbft:
        package = root.parents[1] / "consensus/vbft"
        files[str(package / "zz_rust_stake_test.go")] = str(root / "reference/testdata/vbft_stakes_test.go")
        files[str(package / "zz_rust_live_test.go")] = str(root / "reference/testdata/vbft_live_test.go")
        files[str(package / "zz_rust_sign_test.go")] = str(root / "reference/testdata/vbft_sign_test.go")
        overlay.write_text(json.dumps({"Replace": files}))
        subprocess.run(["go", "test", "-count=1", "-overlay", str(overlay), "-run", "^TestRustVBFT", "-v", "./consensus/vbft"],
                       cwd=root.parents[1], env={**os.environ, "ONT_GENESIS_TEST_ROOT": str(root)}, check=True)

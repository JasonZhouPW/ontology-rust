package main

import (
	"archive/zip"
	"encoding/json"
	"fmt"
	"io/fs"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/ontio/ontology/common/config"
	"github.com/ontio/ontology/common/constants"
	"github.com/ontio/ontology/core/genesis"
	"github.com/ontio/ontology/core/ledger"
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/events"
	"github.com/ontio/ontology/http/base/rest"
)

// Use the node's ledger and REST handlers with an ephemeral loopback listener.
func TestRustSyncFromGoGenesis(t *testing.T) {
	root := os.Getenv("ONT_GENESIS_TEST_ROOT")
	if root == "" {
		t.Skip("run build_native_reference.py with --test-genesis-sync")
	}
	keys, err := config.DefConfig.GetBookkeepers()
	if err != nil {
		t.Fatal(err)
	}
	first, err := genesis.BuildGenesisBlock(keys, config.MainNetConfig)
	if err != nil {
		t.Fatal(err)
	}
	events.Init()
	ledger.DefLedger, err = ledger.InitLedger(t.TempDir(), constants.STATE_HASH_HEIGHT_MAINNET, keys, first)
	if err != nil {
		t.Fatal(err)
	}
	defer ledger.DefLedger.Close()
	archive, err := zip.OpenReader(filepath.Join(root, "node-testdata", "sync-history.zip"))
	if err != nil {
		t.Fatal(err)
	}
	defer archive.Close()
	rust := filepath.Join(root, "target", "release", "ont-offline-verify")
	tokenDB := filepath.Join(t.TempDir(), "tokens.redb")
	owner, err := types.AddressFromMultiPubKeys(keys, (5*len(keys)+6)/7)
	if err != nil {
		t.Fatal(err)
	}
	compareTokenAPIs(t, rust, tokenDB, owner)
	const last = 96
	for h := 1; h <= last; h++ {
		dir := "node-testdata"
		if h == 1 {
			dir = "testdata"
		}
		var files fs.FS = os.DirFS(filepath.Join(root, dir))
		if h > 5 {
			files = &archive.Reader
		}
		raw, err := fs.ReadFile(files, fmt.Sprintf("%08d.bin", h))
		if err != nil {
			t.Fatal(err)
		}
		block, err := types.BlockFromRawBytes(raw)
		if err != nil {
			t.Fatal(err)
		}
		result, err := ledger.DefLedger.ExecuteBlock(block)
		if err != nil {
			t.Fatalf("execute height %d: %v", h, err)
		}
		if err = ledger.DefLedger.SubmitBlock(block, nil, result); err != nil {
			t.Fatalf("height %d: %v", h, err)
		}
		if h <= 7 {
			path := filepath.Join(t.TempDir(), "block.bin")
			if e := os.WriteFile(path, raw, 0600); e != nil {
				t.Fatal(e)
			}
			if b, e := exec.Command(rust, "node", "import", tokenDB, path).CombinedOutput(); e != nil {
				t.Fatalf("import %s %v", b, e)
			}
			if h == 6 {
				compareTokenAPIs(t, rust, tokenDB, owner)
			}
			if h == 7 {
				checkUnknownTokenState(t, rust, tokenDB, owner)
			}
		}

	}
	mux := http.NewServeMux()
	mux.HandleFunc("GET /api/v1/block/height", func(w http.ResponseWriter, r *http.Request) {
		json.NewEncoder(w).Encode(rest.GetBlockHeight(nil))
	})
	mux.HandleFunc("GET /api/v1/block/hash/{h}", func(w http.ResponseWriter, r *http.Request) {
		json.NewEncoder(w).Encode(rest.GetBlockHash(map[string]interface{}{"Height": r.PathValue("h")}))
	})
	mux.HandleFunc("GET /api/v1/block/details/height/{h}", func(w http.ResponseWriter, r *http.Request) {
		json.NewEncoder(w).Encode(rest.GetBlockByHeight(map[string]interface{}{"Height": r.PathValue("h"), "Raw": r.URL.Query().Get("raw")}))
	})
	server := httptest.NewServer(mux)
	defer server.Close()
	rustDB := filepath.Join(t.TempDir(), "rust.db")
	output, err := exec.Command(rust, "node", "sync", rustDB, strings.TrimPrefix(server.URL, "http://")).CombinedOutput()
	want := fmt.Sprintf("%d %s", last, ledger.DefLedger.GetCurrentBlockHash().ToHexString())
	if err != nil || strings.TrimSpace(string(output)) != want {
		t.Fatalf("sync: %s, %v; expected %s", output, err, want)
	}
	compareLocalAPIs(t, rust, rustDB, root)
	t.Run("GoRustTCP", func(t *testing.T) {
		t.Run("legacy", func(t *testing.T) { compareP2P(t, rust, false) })
		t.Run("dht", func(t *testing.T) { compareP2P(t, rust, true) })
	})
}

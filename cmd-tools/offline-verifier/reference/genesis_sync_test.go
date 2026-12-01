package main

import (
	"archive/zip"
	"bufio"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"github.com/gorilla/websocket"
	"github.com/ontio/ontology/common"
	"github.com/ontio/ontology/core/states"
	"github.com/ontio/ontology/core/store"
	sc "github.com/ontio/ontology/core/store/common"
	api "github.com/ontio/ontology/http/base/common"
	"github.com/ontio/ontology/smartcontract/service/native/utils"
	"github.com/stretchr/testify/require"
	"io/fs"
	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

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
	oldEvents := config.DefConfig.Common.EnableEventLog
	config.DefConfig.Common.EnableEventLog = true
	defer func() { config.DefConfig.Common.EnableEventLog = oldEvents }()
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
		path := filepath.Join(t.TempDir(), "block.bin")
		if e := os.WriteFile(path, raw, 0600); e != nil {
			t.Fatal(e)
		}
		if h == 7 {
			compareEventSubscription(t, rust, tokenDB, path, result)
		} else if b, e := exec.Command(rust, "node", "import", tokenDB, path).CombinedOutput(); e != nil {
			t.Fatalf("import %s %v", b, e)
		}
		if h == 6 || h == 7 || h == 19 || h == 53 || h == 54 || h == 65 || h == last {
			compareTokenAPIs(t, rust, tokenDB, owner)
		}
		compareExecutedBlock(t, rust, tokenDB, block, result)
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
	// An independently initialized high anchor has no executable parent state.
	anchorDB := filepath.Join(t.TempDir(), "anchor.redb")
	raw, err := fs.ReadFile(&archive.Reader, fmt.Sprintf("%08d.bin", last))
	require.NoError(t, err)
	path := filepath.Join(t.TempDir(), "anchor.bin")
	require.NoError(t, os.WriteFile(path, raw, 0600))
	out, err := exec.Command(rust, "node", "init", anchorDB, fmt.Sprint(last), ledger.DefLedger.GetCurrentBlockHash().ToHexString(), path).CombinedOutput()
	require.NoError(t, err, string(out))
	checkUnknownTokenState(t, rust, anchorDB, owner)
	t.Run("GoRustTCP", func(t *testing.T) {
		t.Run("legacy", func(t *testing.T) { compareP2P(t, rust, false) })
		t.Run("dht", func(t *testing.T) { compareP2P(t, rust, true) })
	})
}

func compareExecutedBlock(t *testing.T, binary, db string, block *types.Block, result store.ExecuteResult) {
	t.Helper()
	cmd := exec.Command(binary, "node", "serve", db, "127.0.0.1:0")
	out, err := cmd.StdoutPipe()
	require.NoError(t, err)
	require.NoError(t, cmd.Start())
	defer func() { cmd.Process.Kill(); cmd.Wait() }()
	scanner := bufio.NewScanner(out)
	require.True(t, scanner.Scan())
	base := strings.TrimPrefix(scanner.Text(), "listening ") + "/api/v1/"
	read := func(path string) json.RawMessage {
		t.Helper()
		res, err := http.Get(base + path)
		require.NoError(t, err)
		defer res.Body.Close()
		var envelope struct {
			Error  int
			Result json.RawMessage
		}
		require.NoError(t, json.NewDecoder(res.Body).Decode(&envelope))
		require.Zero(t, envelope.Error, path)
		return envelope.Result
	}
	expected := make([]api.ExecuteNotify, 0, len(result.Notify))
	for _, n := range result.Notify {
		_, v := api.GetExecuteNotify(n)
		expected = append(expected, v)
		data, err := json.Marshal(v)
		require.NoError(t, err)
		require.JSONEq(t, string(data), string(read("smartcode/event/txhash/"+n.TxHash.ToHexString())))
	}
	data, err := json.Marshal(expected)
	require.NoError(t, err)
	require.JSONEq(t, string(data), string(read(fmt.Sprintf("smartcode/event/transactions/%d", block.Header.Height))))
	result.WriteSet.ForEach(func(k, v []byte) {
		require.True(t, len(k) > 21 && k[0] == byte(sc.ST_STORAGE))
		var contract common.Address
		copy(contract[:], k[1:21])
		require.Contains(t, []common.Address{utils.OntIDContractAddress, utils.AuthContractAddress, utils.OntContractAddress, utils.OngContractAddress}, contract)
		var val []byte
		if len(v) > 0 {
			var err error
			val, err = states.GetValueFromRawStorageItem(v)
			require.NoError(t, err)
		}
		require.JSONEq(t, fmt.Sprintf("%q", hex.EncodeToString(val)), string(read("storage/"+contract.ToHexString()+"/"+hex.EncodeToString(k[21:]))))
	})
	status, err := exec.Command(binary, "node", "status", db).Output()
	require.NoError(t, err)
	var state struct {
		Height uint32 `json:"native_state_height"`
		Change string `json:"native_write_set_hash"`
	}
	require.NoError(t, json.Unmarshal(status, &state))
	require.Equal(t, block.Header.Height, state.Height)
	require.Equal(t, result.Hash.ToHexString(), state.Change)
}

func compareEventSubscription(t *testing.T, binary, db, path string, result store.ExecuteResult) {
	t.Helper()
	cmd := exec.Command(binary, "node", "serve", db, "127.0.0.1:0", "--ws", "127.0.0.1:0")
	out, err := cmd.StdoutPipe()
	require.NoError(t, err)
	require.NoError(t, cmd.Start())
	defer func() { cmd.Process.Kill(); cmd.Wait() }()
	scanner := bufio.NewScanner(out)
	require.True(t, scanner.Scan())
	require.True(t, scanner.Scan())
	endpoint := strings.TrimPrefix(scanner.Text(), "websocket ")
	connect := func(contract common.Address) *websocket.Conn {
		conn, _, err := websocket.DefaultDialer.Dial(endpoint, nil)
		require.NoError(t, err)
		t.Cleanup(func() { conn.Close() })
		require.NoError(t, conn.SetReadDeadline(time.Now().Add(10*time.Second)))
		require.NoError(t, conn.WriteJSON(map[string]interface{}{"Action": "subscribe", "SubscribeEvent": true, "ContractsFilter": []string{contract.ToHexString()}, "SubscribeBlockTxHashs": true}))
		var sub struct {
			Error  int
			Result struct{ SubscribeEvent bool }
		}
		require.NoError(t, conn.ReadJSON(&sub))
		require.Zero(t, sub.Error)
		require.True(t, sub.Result.SubscribeEvent)
		return conn
	}
	matched := connect(utils.OntIDContractAddress)
	other := connect(utils.OngContractAddress)
	b, err := exec.Command(binary, "node", "import", db, path).CombinedOutput()
	require.NoError(t, err, string(b))
	for _, n := range result.Notify {
		var push struct {
			Action string
			Error  int
			Result json.RawMessage
		}
		require.NoError(t, matched.ReadJSON(&push))
		require.Equal(t, "Notify", push.Action)
		require.Zero(t, push.Error)
		_, notify := api.GetExecuteNotify(n)
		data, err := json.Marshal(notify)
		require.NoError(t, err)
		require.JSONEq(t, string(data), string(push.Result))
	}
	for _, conn := range []*websocket.Conn{matched, other} {
		var block struct {
			Action string
			Result struct{ Height uint32 }
		}
		require.NoError(t, conn.ReadJSON(&block))
		require.Equal(t, "sendblocktxhashs", block.Action)
		require.EqualValues(t, 7, block.Result.Height)
	}
}

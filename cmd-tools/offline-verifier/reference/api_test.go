package main

import (
	"bufio"
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math/big"

	"net/http"
	"net/http/httptest"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"

	gethrpc "github.com/ethereum/go-ethereum/rpc"
	"github.com/gorilla/websocket"
	"github.com/ontio/ontology/common"
	"github.com/ontio/ontology/core/ledger"
	"github.com/ontio/ontology/http/base/actor"
	"github.com/ontio/ontology/http/ethrpc/eth"
	netAPI "github.com/ontio/ontology/http/ethrpc/net"
	"github.com/ontio/ontology/http/ethrpc/web3"
	_ "github.com/ontio/ontology/http/graphql"
	"github.com/ontio/ontology/http/jsonrpc"
	_ "github.com/ontio/ontology/http/restful/restful"
	_ "github.com/ontio/ontology/http/websocket/websocket"
	p2p "github.com/ontio/ontology/p2pserver/net/protocol"
	"github.com/ontio/ontology/smartcontract/service/native/utils"
	"github.com/stretchr/testify/require"
)

// Supply the same isolated peer topology as the Rust process. The Go
// actor layer returns sentinel counts when its service has not been wired.
type isolatedNet struct{ p2p.P2P }

func (isolatedNet) GetConnectionCnt() uint32      { return 0 }
func (isolatedNet) GetMaxPeerBlockHeight() uint64 { return 0 }

func compareLocalAPIs(t *testing.T, binary, db, root string) {
	t.Helper()
	actor.SetNetServer(isolatedNet{})
	defer actor.SetNetServer(nil)
	start := func(db string) (string, string, string) {
		cmd := exec.Command(binary, "node", "serve", db, "127.0.0.1:0", "--ws", "127.0.0.1:0", "--eth", "127.0.0.1:0")
		out, err := cmd.StdoutPipe()
		if err != nil {
			t.Fatal(err)
		}
		cmd.Stderr = os.Stderr
		if err = cmd.Start(); err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { cmd.Process.Kill(); cmd.Wait() })
		scanner := bufio.NewScanner(out)
		address := func(prefix string) string {
			if !scanner.Scan() || !strings.HasPrefix(scanner.Text(), prefix) {
				t.Fatalf("expected %s address, got %v", prefix, scanner.Text())
			}
			return strings.TrimPrefix(scanner.Text(), prefix)
		}
		return address("listening "), address("websocket "), address("ethereum ")
	}
	base, _, ethURL := start(db)
	ont := httptest.NewServer(jsonrpc.NewRPCHandler())
	defer ont.Close()
	ethRPC := gethrpc.NewServer()
	for ns, impl := range map[string]interface{}{"eth": eth.NewEthereumAPI(nil), "net": netAPI.NewPublicNetAPI(), "web3": web3.NewAPI()} {
		if err := ethRPC.RegisterName(ns, impl); err != nil {
			t.Fatal(err)
		}
	}
	ethGo := httptest.NewServer(ethRPC)
	defer ethGo.Close()
	client := http.Client{Timeout: 5 * time.Second}
	type call struct {
		method string
		params []interface{}
	}
	request := func(url string, c call) interface{} {
		body, _ := json.Marshal(map[string]interface{}{"id": "case", "jsonrpc": "2.0", "method": c.method, "params": c.params})
		resp, err := client.Post(url, "application/json", bytes.NewReader(body))
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		decoder := json.NewDecoder(resp.Body)
		decoder.UseNumber()
		var v interface{}
		if err = decoder.Decode(&v); err != nil {
			t.Fatal(err)
		}
		return v
	}
	first, err := ledger.DefLedger.GetBlockByHeight(0)
	if err != nil {
		t.Fatal(err)
	}
	tx := first.Transactions[0].Hash().ToHexString()
	unknown := strings.Repeat("0", 64)
	cases := []call{
		{"getbestblockhash", nil}, {"getblockcount", nil}, {"getblockhash", []interface{}{uint32(96)}},
		{"getnetworkid", nil}, {"getconnectioncount", nil}, {"getsyncstatus", nil},
		{"getblock", []interface{}{0, 1}}, {"getblock", []interface{}{0}}, {"getblock", []interface{}{first.Hash().ToHexString(), 1}},
		{"getblocktxsbyheight", []interface{}{0}}, {"getrawtransaction", []interface{}{tx, 1}}, {"getrawtransaction", []interface{}{tx}},
		{"getblockheightbytxhash", []interface{}{tx}}, {"getmerkleproof", []interface{}{tx}},
		{"getmerkleproof", []interface{}{unknown}}, {"getblockhash", nil}, {"getblockhash", []interface{}{97}}, {"getblock", []interface{}{97}},
		{"getblock", []interface{}{unknown}}, {"getrawtransaction", []interface{}{unknown}}, {"getrawtransaction", []interface{}{1}},
		{"getblockheightbytxhash", []interface{}{unknown}}, {"doesnotexist", nil}, {"sendrawtransaction", []interface{}{"zz"}},
	}
	for _, c := range cases {
		if got, want := request(base, c), request(ont.URL, c); !reflect.DeepEqual(got, want) {
			t.Fatalf("%s differs: Go %v Rust %v", c.method, want, got)
		}
	}
	firstHash := first.Hash()
	ethCases := []call{
		{"eth_blockNumber", nil},
		{"eth_chainId", nil},
		{"net_version", nil},
		{"eth_accounts", nil},
		{"eth_protocolVersion", nil},
		{"eth_syncing", nil},
		{"eth_mining", nil},
		{"eth_hashrate", nil},
		{"eth_coinbase", nil},
		{"web3_sha3", []interface{}{"0x1234"}},
		{"eth_getBlockTransactionCountByNumber", []interface{}{0}},
		{"eth_getBlockTransactionCountByHash", []interface{}{"0x" + fmt.Sprintf("%x", firstHash[:])}},
		{"eth_getTransactionByHash", []interface{}{"0x" + unknown}},
		{"eth_getBlockByNumber", []interface{}{"latest", true}},
		{"eth_getBlockByNumber", []interface{}{"0x0", false}},
		{"eth_getBlockByNumber", []interface{}{"earliest", false}},
		{"eth_getBlockByHash", []interface{}{fmt.Sprintf("0x%x", firstHash[:]), true}},
		{"eth_getUncleByBlockNumberAndIndex", []interface{}{"0x1", "0x0"}},
		{"eth_getUncleByBlockHashAndIndex", []interface{}{"0x" + unknown, "0x0"}},
		{"eth_sign", []interface{}{"0x" + unknown[:40], "0x"}},
		{"eth_sendTransaction", []interface{}{map[string]interface{}{}}},
		{"eth_getProof", []interface{}{"0x" + unknown[:40], []string{}, "latest"}},
	}
	for _, c := range ethCases {
		if got, want := request(ethURL, c), request(ethGo.URL, c); !reflect.DeepEqual(got, want) {
			t.Fatalf("%s differs: Go %v Rust %v", c.method, want, got)
		}
	}
	goServer := httptest.NewServer(http.DefaultServeMux)
	defer goServer.Close()
	decode := func(resp *http.Response, err error) interface{} {
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		var v interface{}
		d := json.NewDecoder(resp.Body)
		d.UseNumber()
		if err := d.Decode(&v); err != nil {
			t.Fatal(err)
		}
		return v
	}
	paths := []string{"block/height", "block/hash/0", "block/hash/97", "block/details/hash/" + unknown,
		"block/details/height/0", "block/details/height/0?raw=1", "block/details/height/97", "block/details/height/no",
		"block/height/txhash/" + tx, "block/height/txhash/" + unknown, "transaction/" + tx, "transaction/" + unknown,
		"block/transactions/height/0", "merkleproof/" + tx, "node/syncstatus", "node/connectioncount", "networkid"}
	for _, p := range paths {
		path := "/api/v1/" + p
		if got, want := decode(client.Get(base+path)), decode(client.Get(goServer.URL+path)); !reflect.DeepEqual(got, want) {
			t.Fatalf("REST %s: Go %v Rust %v", p, want, got)
		}
	}
	qs := []string{"{getBlockHash(height: 97)}", "{getBlockByHeight(height:1){header{height consensusData txsRoot prevHash nextBookkeeper bookkeepers sigData} transactions{hash}}}",
		"{getTx(hash:\"" + tx + "\"){nonce txType gasLimit payer payload{code ... on DeployCode{vmType version desc}} sigs{M pubKeys sigData}}}"}
	for _, q := range qs {
		raw, _ := json.Marshal(map[string]string{"query": q})
		post := func(base string) interface{} {
			return decode(client.Post(base+"/query", "application/json", bytes.NewReader(raw)))
		}
		if got, want := post(base), post(goServer.URL); !reflect.DeepEqual(got, want) {
			t.Fatalf("GraphQL %s: Go %v Rust %v", q, want, got)
		}
	}
	wsDB := filepath.Join(t.TempDir(), "ws.redb")
	_, wsURL, _ := start(wsDB)
	ws, _, err := websocket.DefaultDialer.Dial(wsURL, nil)
	if err != nil {
		t.Fatal(err)
	}
	defer ws.Close()
	ws.SetReadDeadline(time.Now().Add(10 * time.Second))
	goWS, _, err := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(goServer.URL, "http")+"/ws", nil)
	if err != nil {
		t.Fatal(err)
	}
	defer goWS.Close()
	goWS.SetReadDeadline(time.Now().Add(10 * time.Second))
	action := func(req map[string]interface{}) map[string]interface{} {
		req["Id"] = "ws"
		if err := ws.WriteJSON(req); err != nil {
			t.Fatal(err)
		}
		var r map[string]interface{}
		if err := ws.ReadJSON(&r); err != nil || r["Id"] != "ws" || r["Error"] != float64(0) {
			t.Fatalf("ws %v: %v %v", req, r, err)
		}
		if err := goWS.WriteJSON(req); err != nil {
			t.Fatal(err)
		}
		var want map[string]interface{}
		if err := goWS.ReadJSON(&want); err != nil || !reflect.DeepEqual(want, r) {
			t.Fatalf("WS %v: Go %v Rust %v, %v", req, want, r, err)
		}
		return r
	}
	if action(map[string]interface{}{"Action": "getblockhash", "Height": 0})["Result"] != first.Hash().ToHexString() {
		t.Fatal("WS block hash mismatch")
	}
	action(map[string]interface{}{"Action": "subscribe", "SubscribeBlockTxHashs": true})
	path := filepath.Join(root, "testdata", "00000001.bin")
	if b, err := exec.Command(binary, "node", "import", wsDB, path).CombinedOutput(); err != nil {
		t.Fatalf("import: %s %v", b, err)
	}
	var push struct {
		Action string
		Result struct{ Height uint32 }
	}
	if err := ws.ReadJSON(&push); err != nil || push.Action != "sendblocktxhashs" || push.Result.Height != 1 {
		t.Fatalf("WS push: %v %v", push, err)
	}
	fmt.Printf("PASS local handlers: %d Ontology RPC, %d Ethereum RPC, %d REST, %d GraphQL, WebSocket query and committed block notification\n", len(cases), len(ethCases), len(paths), len(qs))
}

type emptyAccountPool struct{ eth.TxPoolService }

func (emptyAccountPool) Nonce(common.Address) uint64 { return 0 }

func compareTokenAPIs(t *testing.T, binary, db string, owner common.Address) {
	t.Helper()
	cmd := exec.Command(binary, "node", "serve", db, "127.0.0.1:0", "--ws", "127.0.0.1:0")
	out, e := cmd.StdoutPipe()
	require.NoError(t, e)
	cmd.Stderr = os.Stderr
	require.NoError(t, cmd.Start())
	defer func() { cmd.Process.Kill(); cmd.Wait() }()
	sc := bufio.NewScanner(out)
	require.True(t, sc.Scan())
	base := strings.TrimPrefix(sc.Text(), "listening ")
	require.True(t, sc.Scan())
	ws, _, e := websocket.DefaultDialer.Dial(strings.TrimPrefix(sc.Text(), "websocket "), nil)
	require.NoError(t, e)
	defer ws.Close()
	handlers := httptest.NewServer(nil)
	defer handlers.Close()
	goWS, _, e := websocket.DefaultDialer.Dial("ws"+strings.TrimPrefix(handlers.URL, "http")+"/ws", nil)
	require.NoError(t, e)
	defer goWS.Close()
	ont := httptest.NewServer(jsonrpc.NewRPCHandler())
	defer ont.Close()
	erpc := gethrpc.NewServer()
	require.NoError(t, erpc.RegisterName("eth", eth.NewEthereumAPI(emptyAccountPool{})))
	ethServer := httptest.NewServer(erpc)
	defer ethServer.Close()
	client := http.Client{Timeout: 4 * time.Second}
	read := func(resp *http.Response, e error) interface{} {
		t.Helper()
		require.NoError(t, e)
		defer resp.Body.Close()
		var v interface{}
		d := json.NewDecoder(resp.Body)
		d.UseNumber()
		require.NoError(t, d.Decode(&v))
		return v
	}
	post := func(url string, arg interface{}) interface{} {
		t.Helper()
		data, e := json.Marshal(arg)
		require.NoError(t, e)
		return read(client.Post(url, "application/json", bytes.NewReader(data)))
	}
	batch := map[string]interface{}{"id": 1, "jsonrpc": "2.0", "method": "getbalancesv2", "params": []string{owner.ToBase58(), utils.OntContractAddress.ToBase58(), owner.ToBase58()}}
	require.Equal(t, post(ont.URL, batch), post(base, batch))
	checkToken := func(method string, params []string, path string, fields map[string]interface{}) {
		t.Helper()
		req := map[string]interface{}{"id": 1, "jsonrpc": "2.0", "method": method, "params": params}
		require.Equal(t, post(ont.URL, req), post(base, req), "RPC %s %v", method, params)
		path = "/api/v1/" + strings.TrimPrefix(method, "get") + "/" + path
		require.Equal(t, read(client.Get(handlers.URL+path)), read(client.Get(base+path)), "REST %s", path)
		fields["Action"], fields["Id"] = method, "token-query"
		wres := func(c *websocket.Conn) interface{} {
			require.NoError(t, c.SetReadDeadline(time.Now().Add(3*time.Second)))
			require.NoError(t, c.WriteJSON(fields))
			var v interface{}
			require.NoError(t, c.ReadJSON(&v))
			return v
		}
		require.Equal(t, wres(goWS), wres(ws), "WS %s %v", method, params)
	}
	for _, contract := range []common.Address{utils.OntContractAddress, utils.OngContractAddress, utils.OntIDContractAddress, utils.AuthContractAddress, utils.ParamContractAddress, utils.GovernanceContractAddress, {}} {
		for _, addr := range []common.Address{contract, common.AddressFromVmCode(contract[:])} {
			for _, verbose := range []int{0, 1} {
				params := []interface{}{addr.ToHexString(), verbose}
				req := map[string]interface{}{"id": 1, "jsonrpc": "2.0", "method": "getcontractstate", "params": params}
				require.Equal(t, post(ont.URL, req), post(base, req))
				path := fmt.Sprintf("/api/v1/contract/%s?raw=%d", addr.ToHexString(), 1-verbose)
				require.Equal(t, read(client.Get(handlers.URL+path)), read(client.Get(base+path)))
			}
		}
	}
	for _, a := range []common.Address{owner, utils.OntContractAddress, {}} {
		addr := a.ToBase58()
		for _, method := range []string{"getbalance", "getbalancev2", "getgrantong", "getunboundong"} {
			checkToken(method, []string{addr}, addr, map[string]interface{}{"Addr": addr})
		}
		for _, method := range []string{"getallowance", "getallowancev2"} {
			for _, asset := range []string{"Ont", "ONG"} {
				from := utils.OntContractAddress.ToHexString()
				params := []string{asset, from, addr}
				checkToken(method, params, strings.Join(params, "/"), map[string]interface{}{"Asset": asset, "From": from, "To": addr})
			}
		}
		q := map[string]string{"query": fmt.Sprintf(`{getBalance(addr:"%s"){ont ong height}}`, addr)}
		require.Equal(t, post(handlers.URL+"/query", q), post(base+"/query", q))
		for _, m := range []string{"eth_getBalance", "eth_getCode", "eth_getTransactionCount", "eth_getStorageAt"} {
			params := []interface{}{fmt.Sprintf("0x%x", a[:])}
			if m == "eth_getStorageAt" {
				params = append(params, "0x00")
			}
			params = append(params, "latest")
			req := map[string]interface{}{"id": 1, "jsonrpc": "2.0", "method": m, "params": params}
			require.Equal(t, post(ethServer.URL, req), post(base+"/eth", req), m)
		}
	}
	// Compare the same persisted account through the command-line native ABI.
	arg := common.NewZeroCopySink(nil)
	utils.EncodeAddress(arg, owner)
	nativeOut, err := exec.Command(binary, "node", "native-call", db, hex.EncodeToString(utils.OntContractAddress[:]), "balanceOf", hex.EncodeToString(arg.Bytes())).Output()
	require.NoError(t, err)
	resp := post(ont.URL, map[string]interface{}{"id": 1, "jsonrpc": "2.0", "method": "getbalance", "params": []string{owner.ToBase58()}}).(map[string]interface{})
	amount, ok := new(big.Int).SetString(resp["result"].(map[string]interface{})["ont"].(string), 10)
	require.True(t, ok)
	require.Equal(t, hex.EncodeToString(common.BigIntToNeoBytes(amount)), strings.TrimSpace(string(nativeOut)))
	grantRequest := map[string]interface{}{"id": 1, "jsonrpc": "2.0", "method": "getgrantong", "params": []string{owner.ToBase58()}}
	grant := post(ont.URL, grantRequest).(map[string]interface{})
	require.Equal(t, json.Number("0"), grant["error"])
	if ledger.DefLedger.GetCurrentBlockHeight() < 54 {
		require.NotEqual(t, "0", grant["result"])
	} else {
		require.Equal(t, "0", grant["result"])
	}
	fmt.Printf("holder grant at height %d: %s (10^-9 ONG)\n", ledger.DefLedger.GetCurrentBlockHeight(), grant["result"])
	for _, method := range []string{"getgrantong", "getunboundong"} {
		for _, addr := range []string{owner.ToHexString(), "invalid"} {
			checkToken(method, []string{addr}, addr, map[string]interface{}{"Addr": addr})
		}
	}
	for _, params := range [][]string{{"eth", owner.ToBase58(), owner.ToBase58()}, {"ont", "invalid", owner.ToBase58()}, {"ong", owner.ToBase58(), "invalid"}} {
		checkToken("getallowancev2", params, strings.Join(params, "/"), map[string]interface{}{"Asset": params[0], "From": params[1], "To": params[2]})
	}
	fmt.Printf("PASS Go/Rust token & account APIs at height %d: three addresses, RPC, REST, WS, GraphQL and Ethereum RPC\n", ledger.DefLedger.GetCurrentBlockHeight())
}

func checkUnknownTokenState(t *testing.T, binary, db string, owner common.Address) {
	t.Helper()
	cmd := exec.Command(binary, "node", "serve", db, "127.0.0.1:0")
	out, e := cmd.StdoutPipe()
	require.NoError(t, e)
	require.NoError(t, cmd.Start())
	defer func() { cmd.Process.Kill(); cmd.Wait() }()
	sc := bufio.NewScanner(out)
	require.True(t, sc.Scan())
	base := strings.TrimPrefix(sc.Text(), "listening ") + "/api/v1/"
	addr := owner.ToBase58()
	client := http.Client{Timeout: 3 * time.Second}
	for _, path := range []string{"balance/" + addr, "allowance/ont/" + addr + "/" + addr, "allowancev2/ong/" + addr + "/" + addr, "grantong/" + addr, "unboundong/" + addr} {
		resp, e := client.Get(base + path)
		require.NoError(t, e)
		var value struct{ Error uint32 }
		e = json.NewDecoder(resp.Body).Decode(&value)
		resp.Body.Close()
		require.NoError(t, e)
		require.Equal(t, uint32(45001), value.Error, path)
	}
}

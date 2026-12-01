package main

import (
	"bytes"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	ethcrypto "github.com/ethereum/go-ethereum/crypto"
	"github.com/ontio/ontology-crypto/keypair"
	"github.com/ontio/ontology/account"
	"github.com/ontio/ontology/common"
	"github.com/ontio/ontology/common/config"
	"github.com/ontio/ontology/common/constants"
	"github.com/ontio/ontology/core/genesis"
	"github.com/ontio/ontology/core/ledger"
	"github.com/ontio/ontology/core/signature"
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/events"
	"github.com/ontio/ontology/smartcontract"
	"github.com/ontio/ontology/smartcontract/context"
	"github.com/ontio/ontology/smartcontract/service/native"
	remote "github.com/ontio/ontology/smartcontract/service/native/cross_chain/common"
	_ "github.com/ontio/ontology/smartcontract/service/native/init"
	"github.com/ontio/ontology/smartcontract/service/native/testsuite"
	"github.com/ontio/ontology/smartcontract/service/native/utils"
	"github.com/ontio/ontology/smartcontract/storage"
	"github.com/stretchr/testify/require"
	"math/big"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"testing"
)

func TestRustNative(t *testing.T) {
	root := os.Getenv("ONT_GENESIS_TEST_ROOT")
	if root == "" {
		t.Skip("run build_native_reference.py with --test-native")
	}
	rust := filepath.Join(root, "target", "release", "ont-offline-verify")
	orig := *config.DefConfig.P2PNode
	g, eventLog := config.DefConfig.Genesis, config.DefConfig.Common.EnableEventLog
	t.Cleanup(func() {
		*config.DefConfig.P2PNode = orig
		config.DefConfig.Genesis = g
		config.DefConfig.Common.EnableEventLog = eventLog
	})
	config.DefConfig.Common.EnableEventLog = true
	events.Init()
	for _, name := range []string{"mainnet", "polaris"} {
		t.Run(name, func(t *testing.T) {
			id := uint32(1)
			cfg := config.MainNetConfig
			if name == "polaris" {
				id = 2
				cfg = config.PolarisConfig
			}
			config.DefConfig.Genesis = cfg
			config.DefConfig.P2PNode.NetworkId = id
			config.DefConfig.P2PNode.EVMChainId = config.GetEip155ChainID(id)
			run := func(args ...string) []byte {
				t.Helper()
				cmd := exec.Command(rust, append([]string{"--network", name, "node"}, args...)...)
				out, e := cmd.CombinedOutput()
				require.NoError(t, e, "%s", out)
				return bytes.TrimSpace(out)
			}
			ks, e := config.DefConfig.GetBookkeepers()
			require.NoError(t, e)
			genesisBlock, e := genesis.BuildGenesisBlock(ks, cfg)
			require.NoError(t, e)
			db := filepath.Join(t.TempDir(), "ledger.redb")
			require.Contains(t, string(run("init", db)), genesisBlock.Hash().ToHexString())
			goLedger, e := ledger.InitLedger(t.TempDir(), config.GetStateHashCheckHeight(id), ks, genesisBlock)
			require.NoError(t, e)
			defer goLedger.Close()
			owner, e := types.AddressFromMultiPubKeys(ks, (5*len(ks)+6)/7)
			require.NoError(t, e)
			for _, v := range []struct{ token, owner common.Address }{{utils.OntContractAddress, owner}, {utils.OngContractAddress, utils.OntContractAddress}} {
				balance, e := goLedger.GetStorageItem(v.token, v.owner[:])
				require.NoError(t, e)
				require.Len(t, balance, 8)
				n := new(big.Int).SetUint64(binary.LittleEndian.Uint64(balance))
				require.Positive(t, n.Sign())
				args := common.NewZeroCopySink(nil)
				utils.EncodeAddress(args, v.owner)
				got := run("native-call", db, hex.EncodeToString(v.token[:]), "balanceOf", hex.EncodeToString(args.Bytes()))
				require.Equal(t, hex.EncodeToString(common.BigIntToNeoBytes(n)), string(got))
			}
			wrong := "mainnet"
			if name == "mainnet" {
				wrong = "polaris"
			}
			require.Error(t, exec.Command(rust, "--network", wrong, "node", "status", db).Run())
			heights := map[uint32]bool{0: true, 1: true}
			for _, h := range []uint32{config.GetStateHashCheckHeight(id), config.GetOpcodeUpdateCheckHeight(id), config.GetGasRoundTuneHeight(id), config.GetContractApiDeprecateHeight(), config.GetSelfGovRegisterHeight(), config.GetOntFsHeight(), config.GetNewOntIdHeight(), config.GetNewPeerCostHeight(), config.GetUserFeeSplitHeight(), config.GetTrackDestroyedContractHeight(), config.GetAddDecimalsHeight(), config.GetBurnONGHeight(), config.GetCheckHeaderSigQuorumHeight(), config.GetUint64WrappingHeight(), config.GetDisableLegacyContractsHeight(), config.GetEvmPragueHeight(), config.GetEnableExtraSignersHeight(), 414100, 2800000, 13920628} {
				heights[h] = true
				heights[h+1] = true
				if h > 0 {
					heights[h-1] = true
				}
			}
			deadline := constants.GENESIS_BLOCK_TIMESTAMP + config.GetOntHolderUnboundDeadline()
			for h := range heights {
				height := strconv.FormatUint(uint64(h), 10)
				flags := map[string]interface{}{}
				require.NoError(t, json.Unmarshal(run("forks", height, strconv.FormatUint(uint64(deadline), 10)), &flags))
				for k, want := range map[string]bool{"new_neovm_opcodes": h > config.GetOpcodeUpdateCheckHeight(id), "state_hash": h >= config.GetStateHashCheckHeight(id), "gas_rounding": h > config.GetGasRoundTuneHeight(id), "new_ontid": h >= config.GetNewOntIdHeight(), "deprecated_contract_api": h >= config.GetContractApiDeprecateHeight(), "self_governance": h >= config.GetSelfGovRegisterHeight(), "set_peer_cost": h >= config.GetNewPeerCostHeight(), "new_peer_cost_split": h > config.GetNewPeerCostHeight(), "ontfs_available": h >= config.GetOntFsHeight() && h < config.GetDisableLegacyContractsHeight(), "track_destroyed": h >= config.GetTrackDestroyedContractHeight(), "decimals_v2": h >= config.GetAddDecimalsHeight(), "burn_ong_method": h >= config.GetBurnONGHeight(), "fee_split_fix": h > config.GetUserFeeSplitHeight(), "extra_signers": h >= config.GetEnableExtraSignersHeight(), "strict_quorum": h >= config.GetCheckHeaderSigQuorumHeight(), "strict_ont_transfer": h > config.GetUint64WrappingHeight(), "prague": h >= config.GetEvmPragueHeight(), "legacy_contracts_disabled": h >= config.GetDisableLegacyContractsHeight(), "after_holder_deadline": false, "cross_chain_new_proof": h > config.GetCrossChainHeight(), "adjusted_gas_refund_block": h == 13920628, "governance_v2": h >= 414100, "new_withdraw": h > 2800000} {
					require.Equal(t, want, flags[k], "%s %s at %d", name, k, h)
				}
				for _, pre := range []bool{false, true} {
					a := []string{"native-methods", height}
					if pre {
						a = append(a, "--preexec")
					}
					got := map[string][]string{}
					require.NoError(t, json.Unmarshal(run(a...), &got))
					require.Len(t, got, len(native.Contracts))
					for addr, reg := range native.Contracts {
						svc := &native.NativeService{Height: h, PreExec: pre, ServiceMap: map[string]native.Handler{}}
						reg(svc)
						names := []string{}
						for k := range svc.ServiceMap {
							names = append(names, k)
						}
						sort.Strings(names)
						require.Equal(t, names, got[hex.EncodeToString(addr[:])], "%s height %d contract %d preexec %v", name, h, addr[19], pre)
					}
				}
			}
			t.Logf("compared %d heights, both execution modes and all 11 contracts", len(heights))
			for _, ts := range []uint32{constants.GENESIS_BLOCK_TIMESTAMP, deadline - 1, deadline, deadline + 1} {
				t.Run(fmt.Sprint(ts), func(t *testing.T) {
					nativeBatch(t, rust, name, config.GetAddDecimalsHeight(), ts)
				})
			}
			var extra []uint32
			if name == "mainnet" {
				extra = []uint32{config.GetNewOntIdHeight() - 1, config.GetAddDecimalsHeight() - 1, config.GetBurnONGHeight()}
			}
			extra = append(extra, config.GetDisableLegacyContractsHeight()-1, config.GetDisableLegacyContractsHeight())
			for _, h := range extra {
				t.Run(fmt.Sprintf("height-%d", h), func(t *testing.T) { nativeBatch(t, rust, name, h, deadline+1) })
			}
		})
	}
}

func nativeBatch(t *testing.T, rust, name string, h, ts uint32) {
	t.Helper()
	signer := account.NewAccount("")
	a := signer.Address
	b := common.Address{24}
	cache := storage.NewCacheDB(testsuite.NewOverlayDB())
	tx := &types.Transaction{SignedAddr: []common.Address{a, b}}
	sc := &smartcontract.SmartContract{Gas: 50000, Config: &smartcontract.Config{Tx: tx, Time: ts, Height: h}, CacheDB: cache}
	sc.PushContext(&context.Context{ContractAddress: a})
	batch := []map[string]string{}
	results := []string{}
	call := func(addr common.Address, m string, input []byte) {
		t.Helper()
		svc := &native.NativeService{Height: h, Time: ts, Tx: tx, ContextRef: sc, CacheDB: cache, ServiceMap: map[string]native.Handler{}}
		res, e := svc.NativeCall(addr, m, input)
		require.NoError(t, e, m)
		results = append(results, hex.EncodeToString(res))
		sender := sc.CurrentContext().ContractAddress
		batch = append(batch, map[string]string{"contract": hex.EncodeToString(addr[:]), "method": m, "args": hex.EncodeToString(input), "caller": hex.EncodeToString(sender[:])})
	}
	field := func(parts ...interface{}) []byte {
		s := common.NewZeroCopySink(nil)
		for _, v := range parts {
			switch x := v.(type) {
			case int:
				utils.EncodeVarUint(s, uint64(x))
			case common.Address:
				utils.EncodeAddress(s, x)
			case []byte:
				s.WriteVarBytes(x)
			case string:
				s.WriteString(x)
			default:
				t.Fatalf("unexpected field %T", v)
			}
		}
		return s.Bytes()
	}
	ont, ong := utils.OntContractAddress, utils.OngContractAddress
	call(ont, "init", field(field(1, a, 1000000000)))
	call(ong, "init", nil)
	call(utils.ParamContractAddress, "init", field(field(1, "gasPrice", "500", a)))
	call(utils.ParamContractAddress, "getGlobalParam", field(1, "gasPrice"))
	call(utils.ParamContractAddress, "setGlobalParam", field(1, "gasPrice", "501"))
	call(utils.ParamContractAddress, "createSnapshot", nil)
	did := "did:ont:" + a.ToBase58()
	pk := keypair.SerializePublicKey(signer.PublicKey)
	call(utils.OntIDContractAddress, "regIDWithPublicKey", field(did, pk))
	call(utils.OntIDContractAddress, "getKeyState", field(did, 1))
	call(utils.AuthContractAddress, "initContractAdmin", field(did))
	call(utils.AuthContractAddress, "initContractAdmin", field(did))
	call(utils.GovernanceContractAddress, "getAddressFee", field(b))
	call(utils.GovernanceContractAddress, "getAuthorizeInfo", field(b, hex.EncodeToString(pk)))
	var recovery common.Address
	recovery[19] = 1
	recoveryKey, err := ethcrypto.ToECDSA(ethcrypto.Keccak256([]byte("offline precompile fixture")))
	require.NoError(t, err)
	digest := ethcrypto.Keccak256([]byte("ontology native bridge test"))
	sig, err := ethcrypto.Sign(digest, recoveryKey)
	require.NoError(t, err)
	input := make([]byte, 128)
	copy(input, digest)
	input[63] = 27 + sig[64]
	copy(input[64:], sig[:64])
	recoverAddress := func(data []byte) {
		call(utils.SystemContractAddress, "evmInvoke", field(a, recovery, data))
		require.Equal(t, fmt.Sprintf("%024x%x", 0, ethcrypto.PubkeyToAddress(recoveryKey.PublicKey).Bytes()), results[len(results)-1])
	}
	recoverAddress(input)
	complement := new(big.Int).Sub(ethcrypto.S256().Params().N, new(big.Int).SetBytes(sig[32:64]))
	complement.FillBytes(input[96:])
	input[63] = 27 + (sig[64] ^ 1)
	recoverAddress(append(input, 0xff))
	input[32] = 1
	call(utils.SystemContractAddress, "evmInvoke", field(a, recovery, input))
	input[32], input[63] = 0, 0
	call(utils.SystemContractAddress, "evmInvoke", field(a, recovery, input))
	call(utils.SystemContractAddress, "evmInvoke", field(a, recovery, digest))
	for i := byte(2); i <= 4; i++ {
		var addr common.Address
		addr[19] = i
		call(utils.SystemContractAddress, "evmInvoke", field(a, addr, "native bridge"))
	}
	if h >= config.GetTrackDestroyedContractHeight() {
		call(utils.ParamContractAddress, "addDestroyedContract", field(2, a, b))
		call(utils.ParamContractAddress, "removeDestroyedContract", field(1, a))
	}
	for _, addr := range []common.Address{ont, ong} {
		methods := []string{"name", "symbol", "decimals", "totalSupply"}
		if h >= config.GetAddDecimalsHeight() {
			methods = append(methods, "decimalsV2", "totalSupplyV2")
		}
		for _, m := range methods {
			call(addr, m, nil)
		}
	}
	call(ont, "transfer", field(1, a, b, 4))
	call(ont, "approve", field(a, b, 3))
	call(ont, "allowance", field(a, b))
	call(ont, "transferFrom", field(b, a, b, 2))
	if h >= config.GetAddDecimalsHeight() {
		call(ont, "transferV2", field(1, a, b, 19))
		call(ont, "approveV2", field(a, b, 17))
		call(ont, "allowance", field(a, b))
		call(ont, "allowanceV2", field(a, b))
		call(ont, "transferFromV2", field(b, a, b, 7))
		call(ont, "balanceOfV2", field(b))
		call(ont, "totalAllowanceV2", field(a))
	}
	call(ont, "unboundOngToGovernance", nil)
	call(ong, "balanceOf", field(b))
	call(ong, "allowance", field(ont, b))
	sc.PushContext(&context.Context{ContractAddress: ont})
	call(ong, "transfer", field(1, ont, a, 16))
	sc.PopContext()
	call(ong, "approve", field(a, b, 5))
	call(ong, "transferFrom", field(b, a, b, 3))
	call(ong, "totalAllowance", field(a))
	if h >= config.GetAddDecimalsHeight() {
		call(ong, "transferV2", field(1, a, b, 19))
		call(ong, "approveV2", field(a, b, 17))
		call(ong, "allowance", field(a, b))
		call(ong, "allowanceV2", field(a, b))
		call(ong, "transferFromV2", field(b, a, b, 7))
		call(ong, "balanceOfV2", field(b))
	}
	if h < config.GetDisableLegacyContractsHeight() {
		payload, _ := json.Marshal(map[string]interface{}{"new_chain_config": map[string]interface{}{"peers": []interface{}{map[string]interface{}{"index": 1, "id": hex.EncodeToString(pk)}}}})
		header := remote.Header{ChainID: 17, ConsensusPayload: payload}
		call(utils.HeaderSyncContractAddress, "syncGenesisHeader", field(common.SerializeToBytes(&header)))
		next := remote.Header{ChainID: 17, Height: 1, PrevBlockHash: header.Hash(), ConsensusPayload: []byte("{}"), Bookkeepers: []keypair.PublicKey{signer.PublicKey}}
		digest := next.Hash()
		sig, e := signature.Sign(signer, digest[:])
		require.NoError(t, e)
		next.SigData = [][]byte{sig}
		raw := common.SerializeToBytes(&next)
		call(utils.HeaderSyncContractAddress, "syncBlockHeader", field(a, 2, raw, raw))
		call(utils.CrossChainContractAddress, "createCrossChainTx", field(5, []byte("dest"), "receive", []byte("payload")))
		call(utils.LockProxyContractAddress, "bindProxy", field(5, []byte("remote")))
		call(utils.LockProxyContractAddress, "getProxyHash", field(5))
		if h >= config.GetOntFsHeight() {
			call(utils.OntFSContractAddress, "FsGetGlobalParam", nil)
		}
	}
	if h >= config.GetBurnONGHeight() {
		call(ong, "burnOng", nil)
		call(ong, "totalSupplyV2", nil)
	}
	hash := tx.Hash()
	request := map[string]interface{}{"gas": 50000, "height": h, "timestamp": ts, "storage": map[string]string{}, "tx_hash": hex.EncodeToString(hash[:]), "witnesses": []string{hex.EncodeToString(a[:]), hex.EncodeToString(b[:])}, "calls": batch}
	path := filepath.Join(t.TempDir(), "calls.json")
	run := func() ([]byte, error) {
		enc, e := json.Marshal(request)
		require.NoError(t, e)
		require.NoError(t, os.WriteFile(path, enc, 0600))
		return exec.Command(rust, "--network", name, "node", "native-replay", path).CombinedOutput()
	}
	out, e := run()
	require.NoError(t, e, "%s", out)
	state := map[string]string{}
	it := cache.NewIterator(nil)
	defer it.Release()
	for ok := it.First(); ok; ok = it.Next() {
		state[hex.EncodeToString(it.Key())] = hex.EncodeToString(it.Value())
	}
	notifications := []map[string]interface{}{}
	for _, v := range sc.Notifications {
		notifications = append(notifications, map[string]interface{}{"ContractAddress": v.ContractAddress.ToHexString(), "States": v.States})
	}
	hashes := []string{}
	for _, hash := range sc.CrossHashes {
		hashes = append(hashes, hex.EncodeToString(hash[:]))
	}
	destroyed := map[string]uint32{}
	for _, addr := range []common.Address{a, b} {
		yes, e := cache.IsContractDestroyed(addr)
		require.NoError(t, e)
		if yes {
			destroyed[hex.EncodeToString(addr[:])] = h
		}
	}
	want, e := json.Marshal(map[string]interface{}{"gas_left": sc.Gas, "destroyed": destroyed, "results": results, "storage": state, "notifications": notifications, "cross_hashes": hashes})
	require.NoError(t, e)
	// JSONEq uses float64. Preserve all integer digits in token events and EVM gas.
	exact := func(data []byte) interface{} {
		var v interface{}
		d := json.NewDecoder(bytes.NewReader(data))
		d.UseNumber()
		require.True(t, json.Valid(data))
		require.NoError(t, d.Decode(&v))
		return v
	}
	require.Equal(t, exact(want), exact(out))
	// A later failed call discards this entire isolated batch.
	bad := field(1, b, a, 1000)
	svc := &native.NativeService{Height: h, Time: ts, Tx: tx, ContextRef: sc, CacheDB: cache, ServiceMap: map[string]native.Handler{}}
	_, err = svc.NativeCall(ont, "transfer", bad)
	require.Error(t, err)
	request["calls"] = append(batch, map[string]string{"contract": hex.EncodeToString(ont[:]), "method": "transfer", "args": hex.EncodeToString(bad)})
	out, err = run()
	require.Error(t, err)
	require.False(t, json.Valid(out))
}

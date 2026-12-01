// Mounted in the Go consensus package to run its VM, native contract and getChainConfig.
package vbft

import (
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"github.com/ontio/ontology/common/config"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ontio/ontology-crypto/keypair"
	"github.com/ontio/ontology/account"
	"github.com/ontio/ontology/common"
	vb "github.com/ontio/ontology/consensus/vbft/config"
	"github.com/ontio/ontology/core/payload"
	"github.com/ontio/ontology/core/signature"
	"github.com/ontio/ontology/core/states"
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/core/utils"
	"github.com/ontio/ontology/core/validation"
	"github.com/ontio/ontology/merkle"
	"github.com/ontio/ontology/smartcontract"
	gov "github.com/ontio/ontology/smartcontract/service/native/governance"
	_ "github.com/ontio/ontology/smartcontract/service/native/init"
	"github.com/ontio/ontology/smartcontract/service/native/ont"
	"github.com/ontio/ontology/smartcontract/service/native/testsuite"
	nu "github.com/ontio/ontology/smartcontract/service/native/utils"
	"github.com/ontio/ontology/smartcontract/storage"
	"github.com/stretchr/testify/require"
)

func TestRustVBFTChainStake(t *testing.T) {
	const endHeight = 29 // the rotation at 28 executes Go governance V2 (parent view 7)
	root, dir := os.Getenv("ONT_GENESIS_TEST_ROOT"), t.TempDir()
	path := filepath.Join(dir, "genesis")
	r := rustHarness{root, "local:" + path}
	var keys []string
	var accounts []*account.Account
	var nodes []*rustValidatorProcess
	holder := account.NewAccount("")
	who := hex.EncodeToString(holder.Address[:])
	base := []uint64{400, 300, 200, 100, 50}
	var candidates []map[string]interface{}
	db := testsuite.NewOverlayDB()
	cache := storage.NewCacheDB(db)
	contract := nu.GovernanceContractAddress
	put := func(k string, suffix, raw []byte) {
		cache.Put(nu.ConcatKey(contract, []byte(k), suffix), states.GenRawStorageItem(raw))
	}
	peers := &gov.PeerPoolMap{PeerPoolMap: map[string]*gov.PeerPoolItem{}}
	for i, v := range base {
		a := account.NewAccount("")
		id := hex.EncodeToString(keypair.SerializePublicKey(a.PublicKey))
		keys = append(keys, id)
		accounts = append(accounts, a)
		candidates = append(candidates, map[string]interface{}{"index": i, "id": id, "stake": v})
		node := &rustValidatorProcess{db: filepath.Join(dir, fmt.Sprintf("node%d", i))}
		nodes = append(nodes, node)
		t.Cleanup(node.stop)
		status := gov.ConsensusStatus
		if i == 4 {
			status = gov.CandidateStatus
		}
		peers.PeerPoolMap[id] = &gov.PeerPoolItem{Index: uint32(i), Address: a.Address, PeerPubkey: id, Status: status, InitPos: v}
		put(gov.PEER_ATTRIBUTES, keypair.SerializePublicKey(a.PublicKey), common.SerializeToBytes(&gov.PeerAttributes{PeerPubkey: id, MaxAuthorize: 20 * v}))
	}
	b, err := json.Marshal(map[string]interface{}{"candidates": candidates, "l": 16, "balances": map[string]uint64{who: 750}})
	require.NoError(t, err)
	spec := filepath.Join(dir, "pool.json")
	require.NoError(t, os.WriteFile(spec, b, 0600))
	genesis := rustHarness{root, "mainnet"}.run(t, nil, append([]string{"vbft-local-genesis", "1530316800", "4", "--governance", spec}, keys[:4]...)...)
	require.NoError(t, os.WriteFile(path, genesis, 0600))
	parent, info := readVBFT(t, path)
	cfg := info.NewChainConfig
	stakeTx := func(method string, nonce, amount uint32, signer *account.Account) string {
		param := gov.AuthorizeForPeerParam{Address: holder.Address, PeerPubkeyList: []string{keys[4]}, PosList: []uint32{amount}}
		code, e := utils.BuildNativeInvokeCode(contract, 0, method, []interface{}{param})
		require.NoError(t, e)
		mut := utils.NewInvokeTransaction(code)
		mut.Nonce = nonce
		mut.Payer = signer.Address
		mut.GasLimit = 50000
		hash := mut.Hash()
		sig, e := signature.Sign(signer, hash[:])
		require.NoError(t, e)
		mut.Sigs = []types.Sig{{PubKeys: []keypair.PublicKey{signer.PublicKey}, M: 1, SigData: [][]byte{sig}}}
		tx, e := mut.IntoImmutable()
		require.NoError(t, e)
		name := filepath.Join(dir, fmt.Sprint("tx", nonce))
		require.NoError(t, os.WriteFile(name, tx.ToArray(), 0600))
		return name
	}
	deposit := stakeTx("authorizeForPeer", 1, 500, holder)
	withdraw := stakeTx("unAuthorizeForPeer", 2, 500, holder)
	for i, n := range nodes {
		r.run(t, nil, "init", n.db)
		r.run(t, nil, "vbft-journal-init", n.db+".votes", keys[i])
	}
	before := string(r.run(t, nil, "governance-state", nodes[0].db))
	for _, bad := range []string{stakeTx("authorizeForPeer", 3, 500, accounts[0]), stakeTx("authorizeForPeer", 4, 1000, holder), stakeTx("authorizeForPeer", 5, 1, holder)} {
		require.Error(t, r.cmd(nil, "submit", nodes[0].db, bad).Run())
	}
	require.Equal(t, before, string(r.run(t, nil, "governance-state", nodes[0].db)))
	props, _, _ := buildPeerRoles(1, info.Proposer, info.VrfValue, cfg)
	r.run(t, nil, "submit", nodes[props[0]].db, deposit)
	var seeds []string
	for i, n := range nodes {
		n.start(t, r, accounts[i], seeds...)
		seeds = append(seeds, n.p2p)
	}
	wait := func(h uint32) {
		require.Eventually(t, func() bool {
			for _, n := range nodes {
				out, e := r.cmd(nil, "tip", n.db).Output()
				var tip uint32
				if _, err := fmt.Sscan(string(out), &tip); e != nil || err != nil || tip < h {
					return false
				}
			}
			return true
		}, 120*time.Second, 200*time.Millisecond)
	}
	wait(4)
	for _, n := range nodes {
		r.run(t, nil, "submit", n.db, withdraw)
	}
	wait(8)
	nodes[4].stop()
	nodes[4].start(t, r, accounts[4], seeds[:4]...)
	wait(endHeight)
	// Seed the Go contract storage once. Every subsequent read uses VM writes.
	curve := &gov.SplitCurve{Yi: make([]uint32, 101)}
	for i := range curve.Yi {
		curve.Yi[i] = 1
	}
	sink := common.NewZeroCopySink(nil)
	require.NoError(t, curve.Serialization(sink))
	put(gov.SPLIT_CURVE, nil, sink.Bytes())
	sink = common.NewZeroCopySink(nil)
	require.NoError(t, peers.Serialization(sink))
	for _, v := range []uint32{0, 1} {
		put(gov.PEER_POOL, gov.GetUint32Bytes(v), sink.Bytes())
	}
	put(gov.GLOBAL_PARAM, nil, common.SerializeToBytes(&gov.GlobalParam{CandidateNum: 5, PosLimit: 20, A: 50, B: 50, Yita: 5}))
	put(gov.VBFT_CONFIG, nil, common.SerializeToBytes(&gov.Configuration{N: 5, K: 4, C: 1, L: 16, MaxBlockChangeView: 4}))
	put(gov.PRE_CONFIG, nil, common.SerializeToBytes(&gov.PreConfig{Configuration: &gov.Configuration{}}))
	var buf bytes.Buffer
	view := gov.GovernanceView{View: 1}
	require.NoError(t, view.Serialize(&buf))
	put(gov.GOVERNANCE_VIEW, nil, buf.Bytes())
	for a, v := range map[common.Address]uint64{holder.Address: 750, contract: 1050} {
		cache.Put(ont.GenBalanceKey(nu.OntContractAddress, a), states.NativeTokenBalanceFromInteger(v).MustToStorageItemBytes())
	}
	cache.Commit()
	mirror := filepath.Join(dir, "replay")
	r.run(t, nil, "init", mirror)
	var stakeCalls int
	tree := merkle.NewTree(0, nil, nil)
	tree.AppendHash(parent.Header.TransactionsRoot)
	for h := uint32(1); h <= endHeight; h++ {
		block := localBlock(t, nodes[0], int(h))
		hash := block.Hash()
		for _, n := range nodes[1:] {
			require.Equal(t, hash, localBlock(t, n, int(h)).Hash())
		}
		require.Equal(t, parent.Hash(), block.Header.PrevBlockHash)
		var current vb.VbftBlockInfo
		require.NoError(t, json.Unmarshal(block.Header.ConsensusPayload, &current))
		props, _, _ := buildPeerRoles(h, info.Proposer, info.VrfValue, cfg)
		require.Contains(t, props, current.Proposer)
		require.NoError(t, verifyVrf(accounts[current.Proposer].PublicKey, h, info.VrfValue, current.VrfValue, current.VrfProof))
		require.GreaterOrEqual(t, len(block.Header.Bookkeepers), 3)
		allowed := map[string]bool{}
		for _, p := range cfg.Peers {
			allowed[p.ID] = true
		}
		for i, k := range block.Header.Bookkeepers {
			id := hex.EncodeToString(keypair.SerializePublicKey(k))
			require.True(t, allowed[id])
			delete(allowed, id)
			require.NoError(t, signature.Verify(k, hash[:], block.Header.SigData[i]))
		}
		gv, e := GetGovernanceView(db.GetWriteSet())
		require.NoError(t, e)
		require.Equal(t, gv.Height, current.LastConfigBlockNum)
		if h%4 == 0 {
			cfg, e = getChainConfig(db.GetWriteSet(), h, true)
			require.NoError(t, e)
			require.Equal(t, cfg, current.NewChainConfig)
			want := []uint32{0, 1, 2, 3}
			if h == 4 {
				want = []uint32{4, 0, 1, 2}
			}
			var got []uint32
			for _, p := range cfg.Peers {
				got = append(got, p.Index)
			}
			require.Equal(t, want, got)
			require.Len(t, block.Transactions, 1)
			require.Equal(t, utils.CreateGovernaceTransaction(h).Hash(), block.Transactions[0].Hash())
		} else {
			require.Nil(t, current.NewChainConfig)
		}
		var leaf common.Uint256
		for _, tx := range block.Transactions {
			leaf = tx.Hash()
			if h%4 != 0 {
				stakeCalls++
				require.Zero(t, int(validation.VerifyTransaction(tx, false)))
			}
			sc := &smartcontract.SmartContract{Gas: tx.GasLimit, CacheDB: cache, Config: &smartcontract.Config{Height: h, Time: block.Header.Timestamp, Tx: tx}}
			engine, e := sc.NewExecuteEngine(tx.Payload.(*payload.InvokeCode).Code, types.InvokeNeo)
			require.NoError(t, e)
			_, e = engine.Invoke()
			require.NoError(t, e, "Go execution at %d", h)
			cache.Commit()
		}
		require.Equal(t, leaf, block.Header.TransactionsRoot)
		tree.AppendHash(leaf)
		require.Equal(t, tree.Root(), block.Header.BlockRoot)
		encoded, e := json.Marshal(current)
		require.NoError(t, e)
		require.Equal(t, encoded, block.Header.ConsensusPayload)
		file := filepath.Join(dir, "block")
		require.NoError(t, os.WriteFile(file, common.SerializeToBytes(block), 0600))
		if h == 4 {
			// Certify a counterfactual configuration computed without the included delegation.
			basePeers := make([]*config.VBFTPeerStakeInfo, len(keys))
			for i, id := range keys {
				basePeers[i] = &config.VBFTPeerStakeInfo{Index: uint32(i), PeerPubkey: id, InitPos: base[i]}
			}
			wrong, e := vb.GenesisChainConfig(&config.VBFTConfig{K: 4, C: 1, L: 16, MaxBlockChangeView: 4}, basePeers, common.Uint256{}, h)
			require.NoError(t, e)
			wrong.View = 2
			alt := current
			alt.NewChainConfig = wrong
			other, e := types.BlockFromRawBytes(common.SerializeToBytes(block))
			require.NoError(t, e)
			other.Header.ConsensusPayload, e = json.Marshal(alt)
			require.NoError(t, e)
			other.Header.Bookkeepers = nil
			other.Header.SigData = nil
			sum := hashData(other.Header.ToArrayUnsigned())
			for _, a := range accounts[:3] {
				sig, e := signature.Sign(a, sum[:])
				require.NoError(t, e)
				other.Header.Bookkeepers = append(other.Header.Bookkeepers, a.PublicKey)
				other.Header.SigData = append(other.Header.SigData, sig)
			}
			badFile := file + ".stale"
			require.NoError(t, os.WriteFile(badFile, common.SerializeToBytes(other), 0600))
			snapshot := r.run(t, nil, "governance-state", mirror)
			out, e := r.cmd(nil, "import", mirror, badFile).CombinedOutput()
			require.Error(t, e)
			require.Contains(t, string(out), "local governance transition")
			require.Equal(t, snapshot, r.run(t, nil, "governance-state", mirror))
			require.Equal(t, fmt.Sprintf("%d %s", h-1, parent.Hash().ToHexString()), strings.TrimSpace(string(r.run(t, nil, "tip", mirror))))
		}
		r.run(t, nil, "import", mirror, file)
		var state struct {
			View, Height uint32
			Seed         common.Uint256
			Balances     map[string]uint64
			Escrow       uint64
			Peers        map[string]struct {
				Init      uint64 `json:"init_pos"`
				Total     uint64 `json:"total_pos"`
				Consensus bool
				Positions map[string]struct {
					Consensus, Candidate, New, Unfrozen uint64
					WC                                  uint64 `json:"withdraw_consensus"`
					WP                                  uint64 `json:"withdraw_candidate"`
				}
			}
		}
		require.NoError(t, json.Unmarshal(r.run(t, nil, "governance-state", mirror), &state))
		gv, e = GetGovernanceView(db.GetWriteSet())
		require.NoError(t, e)
		require.Equal(t, gv.View, state.View)
		abiView := strings.TrimSpace(string(r.run(t, nil, "native-call", mirror, hex.EncodeToString(contract[:]), "getView", "")))
		require.Equal(t, hex.EncodeToString(gov.GetUint32Bytes(gv.View)), abiView)
		require.Equal(t, gv.Height, state.Height)
		require.Equal(t, gv.TxHash, state.Seed)
		sp := &gov.PeerPoolMap{}
		item, e := nu.GetStorageItem(cache, nu.ConcatKey(contract, []byte(gov.PEER_POOL), gov.GetUint32Bytes(gv.View)))
		require.NoError(t, e)
		require.NoError(t, sp.Deserialization(common.NewZeroCopySource(item.Value)))
		for id, p := range sp.PeerPoolMap {
			rp := state.Peers[id]
			require.Equal(t, p.InitPos, rp.Init)
			require.Equal(t, p.TotalPos, rp.Total)
			require.Equal(t, p.Status == gov.ConsensusStatus, rp.Consensus)
		}
		for a, want := range map[common.Address]uint64{holder.Address: state.Balances[who], contract: state.Escrow} {
			balance, e := nu.GetNativeTokenBalance(cache, ont.GenBalanceKey(nu.OntContractAddress, a))
			require.NoError(t, e)
			require.Equal(t, balance.MustToInteger64(), want)
		}
		item, e = nu.GetStorageItem(cache, nu.ConcatKey(contract, gov.AUTHORIZE_INFO_POOL, keypair.SerializePublicKey(accounts[4].PublicKey), holder.Address[:]))
		require.NoError(t, e)
		if item != nil {
			pos := &gov.AuthorizeInfo{}
			require.NoError(t, pos.Deserialization(common.NewZeroCopySource(item.Value)))
			args := common.NewZeroCopySink(nil)
			nu.EncodeAddress(args, holder.Address)
			args.WriteString(keys[4])
			abi := strings.TrimSpace(string(r.run(t, nil, "native-call", mirror, hex.EncodeToString(contract[:]), "getAuthorizeInfo", hex.EncodeToString(args.Bytes()))))
			require.Equal(t, hex.EncodeToString(common.SerializeToBytes(pos)), abi)
			rp := state.Peers[keys[4]].Positions[who]
			require.Equal(t, []uint64{pos.ConsensusPos, pos.CandidatePos, pos.NewPos, pos.WithdrawConsensusPos, pos.WithdrawCandidatePos, pos.WithdrawUnfreezePos}, []uint64{rp.Consensus, rp.Candidate, rp.New, rp.WC, rp.WP, rp.Unfrozen})
		}
		parent, info = block, &current
	}
	require.Equal(t, 2, stakeCalls)
	r.run(t, nil, "check", mirror)
	for _, n := range nodes {
		n.stop()
		r.run(t, nil, "check", n.db)
	}
	t.Log("Go NeoVM executed the two signed stake calls and seven commitDpos transactions; stake state and committee matched through height 29")
}

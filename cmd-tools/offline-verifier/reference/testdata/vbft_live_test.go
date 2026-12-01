// Mounted beside the Go VBFT implementation by --test-vbft.
package vbft

import (
	"bufio"
	"bytes"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"net"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ontio/ontology-crypto/ec"
	"github.com/ontio/ontology-crypto/keypair"
	"github.com/ontio/ontology/account"
	"github.com/ontio/ontology/common"
	"github.com/ontio/ontology/common/config"
	vconfig "github.com/ontio/ontology/consensus/vbft/config"
	"github.com/ontio/ontology/core/signature"
	"github.com/ontio/ontology/core/states"
	scommon "github.com/ontio/ontology/core/store/common"
	"github.com/ontio/ontology/core/store/overlaydb"
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/core/utils"
	"github.com/ontio/ontology/merkle"
	pc "github.com/ontio/ontology/p2pserver/common"
	"github.com/ontio/ontology/p2pserver/handshake"
	mt "github.com/ontio/ontology/p2pserver/message/types"
	"github.com/ontio/ontology/p2pserver/peer"
	gov "github.com/ontio/ontology/smartcontract/service/native/governance"
	nutils "github.com/ontio/ontology/smartcontract/service/native/utils"
	"github.com/stretchr/testify/require"
)

type rustValidatorProcess struct {
	cmd           *exec.Cmd
	http, p2p, db string
}

func (v *rustValidatorProcess) stop() {
	if v.cmd != nil {
		v.cmd.Process.Kill()
		v.cmd.Wait()
		v.cmd = nil
	}
}
func (node *rustValidatorProcess) start(t *testing.T, r rustHarness, account *account.Account, seeds ...string) {
	t.Helper()
	args := []string{"serve", node.db, "127.0.0.1:0", "--p2p", "127.0.0.1:0", "--vbft-validator", node.db + ".votes"}
	for _, s := range seeds {
		args = append(args, "--p2p-seed", s)
	}
	cmd := r.cmd(account.PrivateKey.(*ec.PrivateKey).D.FillBytes(make([]byte, 32)), args...)
	out, e := cmd.StdoutPipe()
	require.NoError(t, e)
	cmd.Stderr = os.Stderr
	require.NoError(t, cmd.Start())
	node.cmd = cmd
	sc := bufio.NewScanner(out)
	require.True(t, sc.Scan())
	node.http = strings.TrimPrefix(sc.Text(), "listening ")
	require.True(t, sc.Scan())
	node.p2p = strings.TrimPrefix(sc.Text(), "p2p tcp://")
}

func TestRustVBFTLive(t *testing.T) {
	root := os.Getenv("ONT_GENESIS_TEST_ROOT")
	dir := t.TempDir()
	genesisFile := filepath.Join(dir, "genesis.bin")
	r := rustHarness{root, "local:" + genesisFile}
	var accounts [4]*account.Account
	var nodes [4]*rustValidatorProcess
	keys := rustCommittee{}
	pubhex := []string{}
	for i := range accounts {
		a := account.NewAccount("")
		accounts[i] = a
		keys[uint32(i)] = a.PublicKey
		pubhex = append(pubhex, hex.EncodeToString(keypair.SerializePublicKey(a.PublicKey)))
		nodes[i] = &rustValidatorProcess{db: filepath.Join(dir, fmt.Sprintf("ledger%d", i))}
		t.Cleanup(nodes[i].stop)
	}
	gen := rustHarness{root, "mainnet"}.run(t, nil, append([]string{"vbft-local-genesis", "1700000000", "4"}, pubhex...)...)
	require.NoError(t, os.WriteFile(genesisFile, gen, 0600))
	genesis, info := readVBFT(t, genesisFile)
	cfg := info.NewChainConfig
	p, _, _ := buildPeerRoles(1, info.Proposer, info.VrfValue, cfg)
	primary, backup := p[0], p[1]
	for i, node := range nodes {
		r.run(t, nil, "init", node.db)
		r.run(t, nil, "vbft-journal-init", node.db+".votes", pubhex[i])
	}
	start := func(i uint32, seeds ...string) { nodes[i].start(t, r, accounts[i], seeds...) }
	start(backup)
	// The Go observer uses its normal handshake, wire decoder and message verifiers.
	hash := genesis.Hash()
	oldMagic := config.DefConfig.P2PNode.NetworkMagic
	config.DefConfig.P2PNode.NetworkMagic = 0x70000000 | (binary.LittleEndian.Uint32(hash[:4]) & 0x0fffffff)
	defer func() { config.DefConfig.P2PNode.NetworkMagic = oldMagic }()
	conn, e := net.DialTimeout("tcp", nodes[backup].p2p, 3*time.Second)
	require.NoError(t, e)
	defer conn.Close()
	identity := peer.NewPeerInfo(pc.PseudoPeerIdFromUint64(1002), 0, 1, true, 0, 0, 0, "1.17.0", "127.0.0.1")
	_, e = handshake.HandshakeClient(identity, nil, conn)
	require.NoError(t, e)
	require.NoError(t, conn.SetDeadline(time.Now().Add(25*time.Second)))
	seen := map[MsgType]bool{}
	observe := func() BftConsensusMsg {
		t.Helper()
		for {
			frame, _, err := mt.ReadMessage(conn)
			require.NoError(t, err)
			c, ok := frame.(*mt.Consensus)
			if !ok {
				continue
			}
			require.NoError(t, c.Cons.Verify())
			m, err := DeserializeVbftMsg(&c.Cons)
			require.NoError(t, err)
			msg := m.(BftConsensusMsg)
			require.NoError(t, msg.Verify(keys))
			require.Equal(t, keypair.SerializePublicKey(keys[uint32(c.Cons.BookkeeperIndex)]), keypair.SerializePublicKey(c.Cons.Owner))
			if msg.GetBlockNum() == 1 {
				seen[msg.Type()] = true
				return msg
			}
		}
	}
	proposal := observe().(*blockProposalMsg)
	require.Equal(t, backup, proposal.Proposer)
	require.NoError(t, verifyVrf(keys[backup], 1, info.VrfValue, proposal.VrfValue, proposal.VrfProof))
	require.Equal(t, "0 "+genesis.Hash().ToHexString(), strings.TrimSpace(string(r.run(t, nil, "tip", nodes[backup].db))))
	// Restart the proposer after its durable vote, before any quorum was possible.
	nodes[backup].stop()
	start(backup)
	conn.Close()
	conn, e = net.DialTimeout("tcp", nodes[backup].p2p, 3*time.Second)
	require.NoError(t, e)
	defer conn.Close()
	_, e = handshake.HandshakeClient(identity, nil, conn)
	require.NoError(t, e)
	require.NoError(t, conn.SetDeadline(time.Now().Add(45*time.Second)))
	repeated := observe().(*blockProposalMsg)
	require.Equal(t, SerializeVbftMsg(proposal), SerializeVbftMsg(repeated))
	for i := range nodes {
		if uint32(i) != primary && uint32(i) != backup {
			start(uint32(i), nodes[backup].p2p)
		}
	}
	for !seen[BlockCommitMessage] || !seen[BlockEndorseMessage] {
		observe()
	}
	start(primary, nodes[backup].p2p)
	require.Eventually(t, func() bool {
		for _, v := range nodes {
			out, err := r.cmd(nil, "tip", v.db).Output()
			if err != nil || !strings.HasPrefix(string(out), "3 ") {
				return false
			}
		}
		return true
	}, 65*time.Second, 400*time.Millisecond)
	tree := merkle.NewTree(0, nil, nil)
	tree.AppendHash(genesis.Header.TransactionsRoot)
	prev, prevInfo := genesis, info
	for h := 1; h <= 3; h++ {
		b := localBlock(t, nodes[0], h)
		d := b.Hash()
		for _, v := range nodes[1:] {
			require.Equal(t, d, localBlock(t, v, h).Hash())
		}
		require.Equal(t, prev.Hash(), b.Header.PrevBlockHash)
		require.Empty(t, b.Transactions)
		tree.AppendHash(common.Uint256{})
		require.Equal(t, tree.Root(), b.Header.BlockRoot)
		var current vconfig.VbftBlockInfo
		require.NoError(t, json.Unmarshal(b.Header.ConsensusPayload, &current))
		props, _, _ := buildPeerRoles(uint32(h), prevInfo.Proposer, prevInfo.VrfValue, cfg)
		require.Contains(t, props, current.Proposer)
		require.NoError(t, verifyVrf(keys[current.Proposer], uint32(h), prevInfo.VrfValue, current.VrfValue, current.VrfProof))
		distinct := map[string]bool{}
		for i, k := range b.Header.Bookkeepers {
			byteKey := hex.EncodeToString(keypair.SerializePublicKey(k))
			require.Contains(t, pubhex, byteKey)
			require.False(t, distinct[byteKey])
			distinct[byteKey] = true
			require.NoError(t, signature.Verify(k, d[:], b.Header.SigData[i]))
		}
		require.GreaterOrEqual(t, len(distinct), 3)
		if h == 1 {
			require.Equal(t, proposal.BlockHash, d)
			require.Equal(t, backup, current.Proposer)
		}
		prev, prevInfo = b, &current
	}
	t.Log("four Rust validators agreed on three certified blocks; Go verified proposal, endorsement, commit, VRF and compact Merkle roots")
}

// Exercise the other wire direction. A Rust endorser rebuilds a fresh Go
// primary proposal; a Go commit then seals the same header in the Rust ledger.
func TestRustVBFTGoProposer(t *testing.T) {
	root := os.Getenv("ONT_GENESIS_TEST_ROOT")
	dir := t.TempDir()
	path := filepath.Join(dir, "genesis.bin")
	r := rustHarness{root, "local:" + path}
	var accounts [4]*account.Account
	keys := rustCommittee{}
	var pubs []string
	for i := range accounts {
		a := account.NewAccount("")
		accounts[i] = a
		keys[uint32(i)] = a.PublicKey
		pubs = append(pubs, hex.EncodeToString(keypair.SerializePublicKey(a.PublicKey)))
	}
	gen := rustHarness{root, "mainnet"}.run(t, nil, append([]string{"vbft-local-genesis", "1700000000", "2"}, pubs...)...)
	require.NoError(t, os.WriteFile(path, gen, 0600))
	genesis, info := readVBFT(t, path)
	p, e, c := buildPeerRoles(1, info.Proposer, info.VrfValue, info.NewChainConfig)
	leader := p[0]
	endorser := e[0]
	var committer uint32
	for _, i := range c {
		if i != endorser && i != leader {
			committer = i
			break
		}
	}
	require.NotEqual(t, endorser, committer)
	require.NotEqual(t, leader, committer)
	node := &rustValidatorProcess{db: filepath.Join(dir, "ledger")}
	t.Cleanup(node.stop)
	r.run(t, nil, "init", node.db)
	r.run(t, nil, "vbft-journal-init", node.db+".votes", pubs[endorser])
	node.start(t, r, accounts[endorser])
	hash := genesis.Hash()
	magic := config.DefConfig.P2PNode.NetworkMagic
	config.DefConfig.P2PNode.NetworkMagic = 0x70000000 | (binary.LittleEndian.Uint32(hash[:4]) & 0x0fffffff)
	defer func() { config.DefConfig.P2PNode.NetworkMagic = magic }()
	conn, err := net.DialTimeout("tcp", node.p2p, 3*time.Second)
	require.NoError(t, err)
	defer conn.Close()
	_, err = handshake.HandshakeClient(peer.NewPeerInfo(pc.PseudoPeerIdFromUint64(5321), 0, 1, true, 0, 0, 0, "1.17.0", "127.0.0.1"), nil, conn)
	require.NoError(t, err)
	require.NoError(t, conn.SetDeadline(time.Now().Add(18*time.Second)))
	value, proof, err := computeVrf(accounts[leader].PrivateKey, 1, info.VrfValue)
	require.NoError(t, err)
	payload, err := json.Marshal(vconfig.VbftBlockInfo{Proposer: leader, VrfValue: value, VrfProof: proof, LastConfigBlockNum: 0})
	require.NoError(t, err)
	tree := merkle.NewTree(0, nil, nil)
	tree.AppendHash(common.Uint256{})
	tree.AppendHash(common.Uint256{})
	h := &types.Header{Height: 1, PrevBlockHash: hash, Timestamp: uint32(time.Now().Unix()), ConsensusData: 1, ConsensusPayload: payload, BlockRoot: tree.Root()}
	digest := h.Hash()
	leaderSig, err := signature.Sign(accounts[leader], digest[:])
	require.NoError(t, err)
	proposal := &blockProposalMsg{Proposer: leader, VrfValue: value, VrfProof: proof, BlockHeight: 1, BlockTime: h.Timestamp, BlockHash: digest, EmptyBlockHash: digest, Sig: leaderSig, EmptySig: leaderSig}
	send := func(i uint32, msg ConsensusMsg) {
		env := mt.ConsensusPayload{BookkeeperIndex: uint16(i), Owner: keys[i], Data: SerializeVbftMsg(msg)}
		sink := common.NewZeroCopySink(nil)
		env.SerializationUnsigned(sink)
		sig, err := signature.Sign(accounts[i], sink.Bytes())
		require.NoError(t, err)
		env.Signature = sig
		wire := common.NewZeroCopySink(nil)
		mt.WriteMessage(wire, &mt.Consensus{Cons: env})
		_, err = conn.Write(wire.Bytes())
		require.NoError(t, err)
	}
	send(leader, proposal)
	var endorsement *blockEndorseMsg
	for endorsement == nil {
		msg, _, err := mt.ReadMessage(conn)
		require.NoError(t, err)
		if frame, ok := msg.(*mt.Consensus); ok {
			require.NoError(t, frame.Cons.Verify())
			inner, err := DeserializeVbftMsg(&frame.Cons)
			require.NoError(t, err)
			endorsement, _ = inner.(*blockEndorseMsg)
		}
	}
	require.Equal(t, endorser, endorsement.Endorser)
	require.Equal(t, digest, endorsement.EndorsedBlockHash)
	require.NoError(t, endorsement.Verify(keys))
	sig, err := signature.Sign(accounts[committer], digest[:])
	require.NoError(t, err)
	good := &blockCommitMsg{Committer: committer, BlockProposer: leader, BlockNum: 1, CommitBlockHash: digest, CommitterSig: sig, EndorsersSig: map[uint32][]byte{leader: leaderSig, endorser: endorsement.EndorserSig}}
	send(committer, good)
	require.Eventually(t, func() bool {
		out, err := r.cmd(nil, "tip", node.db).Output()
		return err == nil && strings.TrimSpace(string(out)) == "1 "+digest.ToHexString()
	}, 8*time.Second, 100*time.Millisecond)
	// Import the same body again with a different valid certificate. Keep the first
	// block bytes; a single signature on the same header still cannot pass.
	alternate := filepath.Join(dir, "alternate.bin")
	writeCertificate := func(n int) {
		h.Bookkeepers = nil
		h.SigData = nil
		for _, a := range accounts[:n] {
			sig, e := signature.Sign(a, digest[:])
			require.NoError(t, e)
			h.Bookkeepers = append(h.Bookkeepers, a.PublicKey)
			h.SigData = append(h.SigData, sig)
		}
		require.NoError(t, os.WriteFile(alternate, common.SerializeToBytes(&types.Block{Header: h}), 0600))
	}
	writeCertificate(4)
	r.run(t, nil, "import", node.db, alternate)
	writeCertificate(1)
	out, err := r.cmd(nil, "import", node.db, alternate).CombinedOutput()
	require.Error(t, err)
	require.Contains(t, string(out), "quorum")
	require.Equal(t, "1 "+digest.ToHexString(), strings.TrimSpace(string(r.run(t, nil, "tip", node.db))))

}

func localBlock(t *testing.T, v *rustValidatorProcess, h int) *types.Block {
	client := http.Client{Timeout: 2 * time.Second}
	t.Helper()
	resp, err := client.Get(fmt.Sprintf("%s/api/v1/block/details/height/%d?raw=1", v.http, h))
	require.NoError(t, err)
	defer resp.Body.Close()
	var reply struct {
		Error  int
		Result string
	}
	require.NoError(t, json.NewDecoder(resp.Body).Decode(&reply))
	require.Zero(t, reply.Error)
	raw, err := hex.DecodeString(reply.Result)
	require.NoError(t, err)
	b, err := types.BlockFromRawBytes(raw)
	require.NoError(t, err)
	return b
}

// The private genesis fixes candidate stakes. Go computes each new view independently.
func TestRustVBFTGovernanceRotation(t *testing.T) {
	root, dir := os.Getenv("ONT_GENESIS_TEST_ROOT"), t.TempDir()
	genesisFile, poolFile := filepath.Join(dir, "genesis"), filepath.Join(dir, "pool.json")
	r := rustHarness{root, "local:" + genesisFile}
	const interval = 3
	var accounts []*account.Account
	var nodes []*rustValidatorProcess
	var keys []string
	peers := &gov.PeerPoolMap{PeerPoolMap: map[string]*gov.PeerPoolItem{}}
	var candidates []map[string]interface{}
	// Tied active stakes exercise Go's public-key tie-break. Candidate 4 displaces 3.
	for i, stake := range []uint64{40, 30, 30, 0, 50} {
		a := account.NewAccount("")
		accounts = append(accounts, a)
		id := hex.EncodeToString(keypair.SerializePublicKey(a.PublicKey))
		keys = append(keys, id)
		candidates = append(candidates, map[string]interface{}{"index": i, "id": id, "stake": stake})
		peers.PeerPoolMap[id] = &gov.PeerPoolItem{Index: uint32(i), PeerPubkey: id, InitPos: stake / 2, TotalPos: stake - stake/2}
		node := &rustValidatorProcess{db: filepath.Join(dir, fmt.Sprintf("ledger%d", i))}
		nodes = append(nodes, node)
		t.Cleanup(node.stop)
	}
	bootstrap, err := json.Marshal(map[string]interface{}{"l": 16, "candidates": candidates})
	require.NoError(t, err)
	require.NoError(t, os.WriteFile(poolFile, bootstrap, 0600))
	raw := rustHarness{root, "mainnet"}.run(t, nil, append([]string{"vbft-local-genesis", "1700000000", "3", "--governance", poolFile}, keys[:4]...)...)
	require.NoError(t, os.WriteFile(genesisFile, raw, 0600))
	prev, info := readVBFT(t, genesisFile)
	cfg := info.NewChainConfig
	var seeds []string
	for i, node := range nodes {
		r.run(t, nil, "init", node.db)
		r.run(t, nil, "vbft-journal-init", node.db+".votes", keys[i])
		node.start(t, r, accounts[i], seeds...)
		seeds = append(seeds, node.p2p)
	}
	waitHeight := func(nodes []*rustValidatorProcess, height int) {
		t.Helper()
		require.Eventually(t, func() bool {
			for _, v := range nodes {
				b, e := r.cmd(nil, "tip", v.db).Output()
				var h int
				if e != nil {
					return false
				}
				if _, e = fmt.Sscan(string(b), &h); e != nil || h < height {
					return false
				}
			}
			return true
		}, 60*time.Second, 300*time.Millisecond)
	}
	waitHeight(nodes, 4)
	// Restart the newly admitted validator with the same database and vote journal.
	nodes[4].stop()
	nodes[4].start(t, r, accounts[4], seeds[:4]...)
	waitHeight(nodes, 7)
	tree := merkle.NewTree(0, nil, nil)
	tree.AppendHash(prev.Header.TransactionsRoot)
	mem := overlaydb.NewMemDB(0, 0)
	put := func(key, value []byte) {
		raw := append([]byte{byte(scommon.ST_STORAGE)}, nutils.GovernanceContractAddress[:]...)
		mem.Put(append(raw, key...), states.GenRawStorageItem(value))
	}
	put([]byte(gov.PRE_CONFIG), common.SerializeToBytes(&gov.PreConfig{Configuration: &gov.Configuration{}}))
	put([]byte(gov.VBFT_CONFIG), common.SerializeToBytes(&gov.Configuration{N: 5, K: 4, C: 1, L: 16, MaxBlockChangeView: interval}))
	var seed common.Uint256
	var last uint32
	audit := filepath.Join(dir, "audit")
	r.run(t, nil, "init", audit)
	blockPath := filepath.Join(dir, "import.bin")
	for h := uint32(1); h <= 7; h++ {
		b := localBlock(t, nodes[0], int(h))
		digest := b.Hash()
		for _, node := range nodes[1:] {
			require.Equal(t, digest, localBlock(t, node, int(h)).Hash())
		}
		require.Equal(t, prev.Hash(), b.Header.PrevBlockHash)
		var current vconfig.VbftBlockInfo
		require.NoError(t, json.Unmarshal(b.Header.ConsensusPayload, &current))
		require.Equal(t, last, current.LastConfigBlockNum)
		props, _, _ := buildPeerRoles(h, info.Proposer, info.VrfValue, cfg)
		require.Contains(t, props, current.Proposer)
		allowed := map[string]bool{}
		for _, p := range cfg.Peers {
			allowed[p.ID] = true
		}
		require.NoError(t, verifyVrf(accounts[current.Proposer].PublicKey, h, info.VrfValue, current.VrfValue, current.VrfProof))
		for i, pk := range b.Header.Bookkeepers {
			id := hex.EncodeToString(keypair.SerializePublicKey(pk))
			require.True(t, allowed[id])
			delete(allowed, id)
			require.NoError(t, signature.Verify(pk, digest[:], b.Header.SigData[i]))
		}
		require.GreaterOrEqual(t, len(b.Header.Bookkeepers), 3)
		var leaf common.Uint256
		if h%interval == 0 {
			var view bytes.Buffer
			gv := gov.GovernanceView{View: cfg.View, Height: last, TxHash: seed}
			require.NoError(t, gv.Serialize(&view))
			put([]byte(gov.GOVERNANCE_VIEW), view.Bytes())
			for _, p := range peers.PeerPoolMap {
				p.Status = gov.CandidateStatus
			}
			for _, p := range cfg.Peers {
				peers.PeerPoolMap[p.ID].Status = gov.ConsensusStatus
			}
			sink := common.NewZeroCopySink(nil)
			require.NoError(t, peers.Serialization(sink))
			put(append([]byte(gov.PEER_POOL), gov.GetUint32Bytes(gv.View)...), sink.Bytes())
			next, e := getChainConfig(mem, h, true)
			require.NoError(t, e)
			require.Equal(t, next, current.NewChainConfig)
			require.Equal(t, uint32(4), next.Peers[0].Index)
			tx := utils.CreateGovernaceTransaction(h)
			require.Len(t, b.Transactions, 1)
			require.Equal(t, tx.ToArray(), b.Transactions[0].ToArray())
			leaf = tx.Hash()
			cfg, last, seed = next, h, leaf
		} else {
			require.Nil(t, current.NewChainConfig)
			require.Empty(t, b.Transactions)
		}
		encoded, e := json.Marshal(current)
		require.NoError(t, e)
		require.Equal(t, encoded, b.Header.ConsensusPayload)
		require.Equal(t, leaf, b.Header.TransactionsRoot)
		tree.AppendHash(leaf)
		require.Equal(t, tree.Root(), b.Header.BlockRoot)
		if h == 3 || h == 4 {
			// Decode a fresh header to avoid Go's memoized block hash.
			bad, e := types.BlockFromRawBytes(common.SerializeToBytes(b))
			require.NoError(t, e)
			voters := []int{0, 1, 2}
			if h == 3 {
				var wrong vconfig.VbftBlockInfo
				require.NoError(t, json.Unmarshal(encoded, &wrong))
				wrong.NewChainConfig.View++
				bad.Header.ConsensusPayload, e = json.Marshal(wrong)
				require.NoError(t, e)
			} else {
				voters = []int{0, 1, 3}
			} // retired signer
			bad.Header.Bookkeepers = nil
			bad.Header.SigData = nil
			hash := hashData(bad.Header.ToArrayUnsigned())
			for _, i := range voters {
				sig, e := signature.Sign(accounts[i], hash[:])
				require.NoError(t, e)
				bad.Header.Bookkeepers = append(bad.Header.Bookkeepers, accounts[i].PublicKey)
				bad.Header.SigData = append(bad.Header.SigData, sig)
			}
			require.NoError(t, os.WriteFile(blockPath, common.SerializeToBytes(bad), 0600))
			out, e := r.cmd(nil, "import", audit, blockPath).CombinedOutput()
			require.Error(t, e)
			if h == 3 {
				require.Contains(t, string(out), "local governance transition")
			} else {
				require.Contains(t, string(out), "VBFT signer")
			}
			require.Equal(t, fmt.Sprintf("%d %s", h-1, prev.Hash().ToHexString()), strings.TrimSpace(string(r.run(t, nil, "tip", audit))))
		}
		require.NoError(t, os.WriteFile(blockPath, common.SerializeToBytes(b), 0600))
		r.run(t, nil, "import", audit, blockPath)
		prev, info = b, &current
	}
	for _, node := range nodes {
		node.stop()
		r.run(t, nil, "check", node.db)
	}
	r.run(t, nil, "check", audit)
	t.Log("five validators agreed through height 7, Go matched both rotations, newcomer restarted, invalid config and retired signer rejected")
}

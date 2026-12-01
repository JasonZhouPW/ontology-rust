// Mounted beside the Go VBFT implementation by --test-vbft.
package vbft

import (
	"bufio"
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
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/merkle"
	pc "github.com/ontio/ontology/p2pserver/common"
	"github.com/ontio/ontology/p2pserver/handshake"
	mt "github.com/ontio/ontology/p2pserver/message/types"
	"github.com/ontio/ontology/p2pserver/peer"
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
	client := http.Client{Timeout: 2 * time.Second}
	block := func(v *rustValidatorProcess, h int) *types.Block {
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
		b := block(nodes[0], h)
		d := b.Hash()
		for _, v := range nodes[1:] {
			require.Equal(t, d, block(v, h).Hash())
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

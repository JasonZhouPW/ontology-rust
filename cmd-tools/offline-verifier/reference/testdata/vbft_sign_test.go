// Mounted in consensus/vbft by build_native_reference.py so the comparison uses production code.
package vbft

import (
	"archive/zip"
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io/fs"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strconv"
	"testing"

	"github.com/ontio/ontology-crypto/ec"
	"github.com/ontio/ontology-crypto/keypair"
	"github.com/ontio/ontology/account"
	"github.com/ontio/ontology/common"
	vconfig "github.com/ontio/ontology/consensus/vbft/config"
	"github.com/ontio/ontology/core/signature"
	"github.com/ontio/ontology/core/types"
	p2pmsg "github.com/ontio/ontology/p2pserver/message/types"
)

type rustCommittee map[uint32]keypair.PublicKey

func (c rustCommittee) GetPeerPubKey(i uint32) keypair.PublicKey { return c[i] }

type rustHarness struct{ root, network string }

func (r rustHarness) cmd(input []byte, args ...string) *exec.Cmd {
	cmd := exec.Command(filepath.Join(r.root, "target/release/ont-offline-verify"), append([]string{"--network", r.network, "node"}, args...)...)
	cmd.Stdin = bytes.NewReader(input)
	return cmd
}
func (r rustHarness) run(t *testing.T, input []byte, args ...string) []byte {
	t.Helper()
	out, err := r.cmd(input, args...).CombinedOutput()
	if err != nil {
		t.Fatalf("%v: %s: %v", args, out, err)
	}
	return out
}
func readVBFT(t *testing.T, path string) (*types.Block, *vconfig.VbftBlockInfo) {
	t.Helper()
	raw, e := os.ReadFile(path)
	if e != nil {
		t.Fatal(e)
	}
	b, e := types.BlockFromRawBytes(raw)
	if e != nil {
		t.Fatal(e)
	}
	var info vconfig.VbftBlockInfo
	if e = json.Unmarshal(b.Header.ConsensusPayload, &info); e != nil {
		t.Fatal(e)
	}
	return b, &info
}
func (r rustHarness) roles(t *testing.T, db string, height uint32, info *vconfig.VbftBlockInfo, cfg *vconfig.ChainConfig) {
	t.Helper()
	var got struct {
		Height                           uint32
		Proposers, Endorsers, Committers []uint32
	}
	if err := json.Unmarshal(r.run(t, nil, "vbft-round", db), &got); err != nil {
		t.Fatal(err)
	}
	p, e, c := buildPeerRoles(height, info.Proposer, info.VrfValue, cfg)
	if got.Height != height || !reflect.DeepEqual(p, got.Proposers) || !reflect.DeepEqual(e, got.Endorsers) || !reflect.DeepEqual(c, got.Committers) {
		t.Fatalf("height %d: Go %v/%v/%v, Rust %+v", height, p, e, c, got)
	}
}

func TestRustVBFTFixtureRoles(t *testing.T) {
	root := os.Getenv("ONT_GENESIS_TEST_ROOT")
	for _, tc := range []struct {
		net, config string
		anchor, end uint32
	}{
		{"mainnet", "00000000.bin", 0, 96}, {"polaris", "polaris-genesis.bin", 0, 0},
		{"mainnet", "00000000.bin", 182, 184}, {"mainnet", "20985689.bin", 21045688, 21045690},
	} {
		t.Run(fmt.Sprintf("%s-%d", tc.net, tc.anchor), func(t *testing.T) {
			r := rustHarness{root, tc.net}
			dir := t.TempDir()
			db := filepath.Join(dir, "ledger")
			archive, err := zip.OpenReader(filepath.Join(root, "node-testdata/sync-history.zip"))
			if err != nil {
				t.Fatal(err)
			}
			defer archive.Close()
			fixture := func(h uint32) string {
				if h == 0 {
					return filepath.Join(root, "node-testdata", tc.config)
				}
				if h >= 6 && h <= 96 {
					name := fmt.Sprintf("%08d.bin", h)
					data, e := fs.ReadFile(&archive.Reader, name)
					if e != nil {
						t.Fatal(e)
					}
					path := filepath.Join(dir, name)
					if e = os.WriteFile(path, data, 0600); e != nil {
						t.Fatal(e)
					}
					return path
				}
				dir := "node-testdata"
				if h == 1 {
					dir = "testdata"
				}
				return filepath.Join(root, dir, fmt.Sprintf("%08d.bin", h))
			}
			cfgFile := filepath.Join(root, "node-testdata", tc.config)
			cfgBlock, cfgInfo := readVBFT(t, cfgFile)
			cfg := cfgInfo.NewChainConfig
			if tc.anchor == 0 {
				r.run(t, nil, "init", db)
			} else {
				b, _ := readVBFT(t, fixture(tc.anchor))
				r.run(t, nil, "init", db, fmt.Sprint(tc.anchor), b.Hash().ToHexString(), fixture(tc.anchor))
				r.run(t, nil, "enable-vbft", db, cfgFile, cfgBlock.Hash().ToHexString())
			}
			for h := tc.anchor; h <= tc.end; h++ {
				path := fixture(h)
				if h > tc.anchor {
					r.run(t, nil, "import", db, path)
				}
				_, parent := readVBFT(t, path)
				if parent.NewChainConfig != nil {
					cfg = parent.NewChainConfig
				}
				r.roles(t, db, h+1, parent, cfg)
			}
		})
	}
}

func signedFixture(t *testing.T, path string, h, time uint32, prev common.Uint256, info vconfig.VbftBlockInfo, accounts []*account.Account) *types.Block {
	t.Helper()
	data, err := json.Marshal(info)
	if err != nil {
		t.Fatal(err)
	}
	block := &types.Block{Header: &types.Header{Height: h, Timestamp: time, PrevBlockHash: prev, ConsensusPayload: data}}
	digest := block.Hash()
	for _, a := range accounts {
		sig, err := signature.Sign(a, digest[:])
		if err != nil {
			t.Fatal(err)
		}
		block.Header.Bookkeepers = append(block.Header.Bookkeepers, a.PublicKey)
		block.Header.SigData = append(block.Header.SigData, sig)
	}
	if err = os.WriteFile(path, common.SerializeToBytes(block), 0600); err != nil {
		t.Fatal(err)
	}
	return block
}

func TestRustVBFTCommit(t *testing.T) {
	r := rustHarness{os.Getenv("ONT_GENESIS_TEST_ROOT"), "mainnet"}
	dir := t.TempDir()
	cfg := &vconfig.ChainConfig{View: 1, N: 4, C: 1, MaxBlockChangeView: 100}
	keys := rustCommittee{}
	accounts := make([]*account.Account, cfg.N)
	for i := range accounts {
		id := uint32(i)
		a := account.NewAccount("")
		accounts[i] = a
		keys[id] = a.PublicKey
		cfg.Peers = append(cfg.Peers, &vconfig.PeerConfig{Index: id, ID: hex.EncodeToString(keypair.SerializePublicKey(a.PublicKey))})
	}
	cfg.PosTable = []uint32{0, 0, 0, 0} // also exercises Go's ordered peer fallback
	info := vconfig.VbftBlockInfo{VrfValue: make([]byte, 65), NewChainConfig: cfg, LastConfigBlockNum: 40}
	anchorPath := filepath.Join(dir, "anchor")
	anchor := signedFixture(t, anchorPath, 40, 100, common.Uint256{}, info, accounts)
	p, _, c := buildPeerRoles(41, info.Proposer, info.VrfValue, cfg)
	leader, voter := p[0], c[0]
	vrf, proof, err := computeVrf(accounts[leader].PrivateKey, 41, info.VrfValue)
	if err != nil {
		t.Fatal(err)
	}
	next := vconfig.VbftBlockInfo{Proposer: leader, VrfValue: vrf, VrfProof: proof, LastConfigBlockNum: 40}
	var dbs [2]string
	var blocks [2]*types.Block
	for i := range dbs {
		dbs[i] = filepath.Join(dir, "ledger"+strconv.Itoa(i))
		childPath := filepath.Join(dir, "child"+strconv.Itoa(i))
		blocks[i] = signedFixture(t, childPath, 41, 101+uint32(i), anchor.Hash(), next, accounts)
		r.run(t, nil, "init", dbs[i], "40", anchor.Hash().ToHexString(), anchorPath)
		r.run(t, nil, "enable-vbft", dbs[i], anchorPath, anchor.Hash().ToHexString())
		r.roles(t, dbs[i], 41, &info, cfg)
		r.run(t, nil, "import", dbs[i], childPath)
	}
	pub := keypair.SerializePublicKey(keys[voter])
	priv := accounts[voter].PrivateKey.(*ec.PrivateKey).D.FillBytes(make([]byte, 32))
	journal := filepath.Join(dir, "journal")
	r.run(t, nil, "vbft-journal-init", journal, hex.EncodeToString(pub))
	// The local signing path also checks role, certified height, network and key shape.
	for _, tc := range []struct {
		name           string
		key            []byte
		height, reason string
	}{
		{"unselected proposer", accounts[leader].PrivateKey.(*ec.PrivateKey).D.FillBytes(make([]byte, 32)), "41", "not a committer"},
		{"missing child", priv, "42", "requires a certified local block"},
		{"short key", priv[:31], "41", "expected 32 raw"},
		{"trailing byte", append(append([]byte(nil), priv...), 0), "41", "expected 32 raw"},
	} {
		out, e := r.cmd(tc.key, "vbft-commit-replay", dbs[0], journal, tc.height).CombinedOutput()
		if e == nil || !bytes.Contains(out, []byte(tc.reason)) {
			t.Fatalf("%s: %s", tc.name, out)
		}
	}
	polaris := rustHarness{r.root, "polaris"}
	other := filepath.Join(dir, "polaris-journal")
	polaris.run(t, nil, "vbft-journal-init", other, hex.EncodeToString(pub))
	if out, e := r.cmd(priv, "vbft-commit-replay", dbs[0], other, "41").CombinedOutput(); e == nil || !bytes.Contains(out, []byte("wrong journal network")) {
		t.Fatalf("network binding: %s", out)
	}
	// Two independent processes see different certified local histories. Only one may sign.
	type result struct {
		index int
		out   []byte
		err   error
	}
	results := make(chan result, 2)
	for i, db := range dbs {
		go func(index int, ledger string) {
			out, e := r.cmd(priv, "vbft-commit-replay", ledger, journal, "41").CombinedOutput()
			results <- result{index, out, e}
		}(i, db)
	}
	a, b := <-results, <-results
	if a.err != nil {
		a, b = b, a
	}
	if a.err != nil || b.err == nil {
		t.Fatalf("expected exactly one commit: %s / %s", a.out, b.out)
	}
	if again, e := r.cmd(priv, "vbft-commit-replay", dbs[b.index], journal, "41").CombinedOutput(); e == nil || !bytes.Contains(again, []byte("conflicting or stale")) {
		t.Fatalf("conflict after restart: %s", again)
	}
	if again := r.run(t, priv, "vbft-commit-replay", dbs[a.index], journal, "41"); !bytes.Equal(again, a.out) {
		t.Fatal("non-identical retry")
	}
	var reply struct {
		Payload, Hash     string
		Height, Committer uint32
	}
	if e := json.Unmarshal(a.out, &reply); e != nil {
		t.Fatal(e)
	}
	raw, e := hex.DecodeString(reply.Payload)
	if e != nil {
		t.Fatal(e)
	}
	digest := blocks[a.index].Hash()
	var outer p2pmsg.ConsensusPayload
	if e = outer.Deserialization(common.NewZeroCopySource(raw)); e != nil {
		t.Fatal(e)
	}
	if e = outer.Verify(); e != nil {
		t.Fatal(e)
	}
	if !bytes.Equal(outer.ToArray(), raw) || !bytes.Equal(keypair.SerializePublicKey(outer.Owner), pub) || uint32(outer.BookkeeperIndex) != voter {
		t.Fatal("outer payload differs")
	}
	msg, e := DeserializeVbftMsg(&outer)
	if e != nil {
		t.Fatal(e)
	}
	commit, ok := msg.(*blockCommitMsg)
	if !ok || commit.CommitBlockHash != digest || commit.Committer != voter || commit.BlockProposer != leader || commit.BlockNum != 41 || commit.CommitForEmpty || len(commit.EndorsersSig) != 0 || reply.Hash != digest.ToHexString() || reply.Height != 41 || reply.Committer != voter {
		t.Fatal("commit fields differ")
	}
	if e = commit.Verify(keys); e != nil {
		t.Fatal(e)
	}
	if !bytes.Equal(SerializeVbftMsg(commit), outer.Data) {
		t.Fatal("inner payload differs")
	}
}

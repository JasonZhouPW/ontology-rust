package main

import (
	"bufio"
	"bytes"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/ontio/ontology/common"
	"github.com/ontio/ontology/core/ledger"
	pc "github.com/ontio/ontology/p2pserver/common"
	"github.com/ontio/ontology/p2pserver/handshake"
	mp "github.com/ontio/ontology/p2pserver/message/msg_pack"
	mt "github.com/ontio/ontology/p2pserver/message/types"
	"github.com/ontio/ontology/p2pserver/peer"
	"github.com/ontio/ontology/p2pserver/protocols"
	"github.com/stretchr/testify/require"
)

// Exercise both handshake roles and both data directions using the Go codec
// and real ledger. Every connection uses an ephemeral loopback port.
func compareP2P(t *testing.T, binary string, modern bool) {
	l := ledger.DefLedger
	last := l.GetCurrentBlockHeight()
	seed, err := net.ListenTCP("tcp4", &net.TCPAddr{IP: net.IPv4(127, 0, 0, 1)})
	require.NoError(t, err)
	defer seed.Close()
	db := filepath.Join(t.TempDir(), "wire.redb")
	cmd := exec.Command(binary, "node", "serve", db, "127.0.0.1:0", "--p2p", "127.0.0.1:0", "--p2p-seed", seed.Addr().String())
	// Public-only routing IDs generated with the Rust node p2p-key command.
	parseID := func(s string) *pc.PeerKeyId {
		data, err := hex.DecodeString(s)
		require.NoError(t, err)
		sink := common.NewZeroCopySink(nil)
		sink.WriteVarBytes(data)
		id := new(pc.PeerKeyId)
		require.NoError(t, id.Deserialization(common.NewZeroCopySource(sink.Bytes())))
		return id
	}
	var key1, key2, rustID *pc.PeerKeyId
	if modern {
		const key = "02258c158de0941fa496a3e7f6ed1f60fed3d3e677062881e816e41b9aa89c2db5"
		cmd.Args = append(cmd.Args, "--p2p-key", key)
		rustID = parseID(key)
		key1 = parseID("02180db34cb88dabd710f54dd4e0f22943ef5f52095bf626eec9654664c6a5f3a4")
		key2 = parseID("02fb3cff770ccd9ff9abbc99ae40b49266963ca250c10e7264c88ac3b4eb0984bb")
	}
	out, err := cmd.StdoutPipe()
	require.NoError(t, err)
	cmd.Stderr = os.Stderr
	require.NoError(t, cmd.Start())
	defer func() { cmd.Process.Kill(); cmd.Wait() }()
	scanner := bufio.NewScanner(out)
	require.True(t, scanner.Scan())
	require.True(t, scanner.Scan())
	require.True(t, strings.HasPrefix(scanner.Text(), "p2p tcp://"))
	addr := strings.TrimPrefix(scanner.Text(), "p2p tcp://")
	require.NoError(t, seed.SetDeadline(time.Now().Add(8*time.Second)))
	c, err := seed.Accept()
	require.NoError(t, err)
	defer c.Close()
	info := peer.NewPeerInfo(pc.PseudoPeerIdFromUint64(1001), 0, 1, true, 0, uint16(seed.Addr().(*net.TCPAddr).Port), uint64(last), "1.17.0", seed.Addr().String())
	if modern {
		info.Id = key1.Id
	}
	remote, err := handshake.HandshakeServer(info, key1, c)
	require.NoError(t, err)
	require.Equal(t, uint64(0), remote.Height())
	if modern {
		require.Equal(t, rustID.Id, remote.Id)
	}
	send := func(c net.Conn, msg mt.Message) {
		t.Helper()
		sink := common.NewZeroCopySink(nil)
		mt.WriteMessage(sink, msg)
		_, err := c.Write(sink.Bytes())
		require.NoError(t, err)
	}
	receive := func(c net.Conn) mt.Message {
		t.Helper()
		require.NoError(t, c.SetDeadline(time.Now().Add(8*time.Second)))
		m, _, err := mt.ReadMessage(c)
		require.NoError(t, err)
		return m
	}
	for h := uint32(0); h < last; {
		switch m := receive(c).(type) {
		case *mt.FindNodeReq:
			require.True(t, modern)
			require.Equal(t, rustID.Id, m.TargetID)
			send(c, &mt.FindNodeResp{TargetID: m.TargetID})
		case *mt.AddrReq:
			send(c, mp.NewAddrs(nil))
		case *mt.Ping:
			send(c, mp.NewPongMsg(uint64(last)))
		case *mt.HeadersReq:
			headers, err := protocols.GetHeadersFromHash(m.HashStart, m.HashEnd)
			require.NoError(t, err)
			send(c, mp.NewHeaders(headers))
		case *mt.DataReq:
			require.Equal(t, common.BLOCK, m.DataType)
			b, err := l.GetBlockByHash(m.Hash)
			require.NoError(t, err)
			require.Equal(t, h+1, b.Header.Height)
			root, err := l.GetStateMerkleRoot(h + 1)
			require.NoError(t, err)
			send(c, mp.NewBlock(b, nil, root))
			h++
		default:
			t.Fatalf("unexpected %T", m)
		}
	}
	require.Eventually(t, func() bool {
		out, err := exec.Command(binary, "node", "tip", db).Output()
		return err == nil && strings.TrimSpace(string(out)) == fmt.Sprintf("%d %s", last, l.GetCurrentBlockHash().ToHexString())
	}, 8*time.Second, 100*time.Millisecond)
	// Ask Rust for its indexed headers and blocks with a second Go peer.
	inbound, err := net.DialTimeout("tcp", addr, 3*time.Second)
	require.NoError(t, err)
	defer inbound.Close()
	info.Id = pc.PseudoPeerIdFromUint64(1002)
	if modern {
		info.Id = key2.Id
	}
	remote, err = handshake.HandshakeClient(info, key2, inbound)
	require.NoError(t, err)
	require.Equal(t, uint64(last), remote.Height())
	send(inbound, mp.NewHeadersReq(l.GetBlockHash(last-1)))
	for {
		msg := receive(inbound)
		if hs, ok := msg.(*mt.BlkHeader); ok {
			require.Len(t, hs.BlkHdr, 1)
			require.Equal(t, l.GetCurrentBlockHash(), hs.BlkHdr[0].Hash())
			break
		}
	}
	if modern {
		send(inbound, &mt.FindNodeReq{TargetID: key1.Id})
		reply, ok := receive(inbound).(*mt.FindNodeResp)
		require.True(t, ok)
		require.Equal(t, key1.Id, reply.TargetID)
		require.Len(t, reply.CloserPeers, 1)
		require.Equal(t, key1.Id, reply.CloserPeers[0].ID)
		require.Equal(t, seed.Addr().String(), reply.CloserPeers[0].Address)
	}
	send(inbound, mp.NewBlkDataReq(l.GetCurrentBlockHash()))
	b, ok := receive(inbound).(*mt.Block)
	require.True(t, ok)
	require.Equal(t, l.GetCurrentBlockHash(), b.Blk.Hash())
	// Verify every Rust height against Go, independently of the transfer protocol.
	dump, err := exec.Command(binary, "node", "export", db).Output()
	require.NoError(t, err)
	decoder := json.NewDecoder(bytes.NewReader(dump))
	for h := uint32(0); h <= last; h++ {
		var row struct {
			Height uint32
			Hash   string
			Txs    []string
		}
		require.NoError(t, decoder.Decode(&row))
		block, err := l.GetBlockByHeight(h)
		require.NoError(t, err)
		require.Equal(t, h, row.Height)
		require.Equal(t, block.Hash().ToHexString(), row.Hash)
		require.Len(t, row.Txs, len(block.Transactions))
		for i, tx := range block.Transactions {
			require.Equal(t, tx.Hash().ToHexString(), row.Txs[i])
		}
	}
	require.Equal(t, io.EOF, decoder.Decode(new(interface{})))
	fmt.Printf("PASS Go/Rust TCP (DHT %t): both handshake roles, %d ordered block requests, reverse header/block serving, per-height hashes and transaction order\n", modern, last)

}

// Replay the Rust store's ordered export against an independent Go mainnet ledger.
// The optional config file selects a sparse, header-and-transaction-only window.
package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"github.com/ontio/ontology/core/store"
	api "github.com/ontio/ontology/http/base/common"
	"io"
	"os"
	"reflect"

	"github.com/ontio/ontology/common/config"
	"github.com/ontio/ontology/common/constants"
	vconfig "github.com/ontio/ontology/consensus/vbft/config"
	"github.com/ontio/ontology/core/genesis"
	"github.com/ontio/ontology/core/ledger"
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/core/utils"
	"github.com/ontio/ontology/core/validation"
	ontErrors "github.com/ontio/ontology/errors"
	"github.com/ontio/ontology/events"
)

type replayRow struct {
	Height         uint32
	Hash           string
	Raw            []byte
	Txs            []string
	ActiveConfig   *vconfig.ChainConfig
	NativeReceipts json.RawMessage `json:"native_receipts"`
	NativeChange   *string         `json:"native_write_set_hash"`
}

func compareReceipts(raw json.RawMessage, result store.ExecuteResult) error {
	expected := make([]api.ExecuteNotify, 0, len(result.Notify))
	for _, n := range result.Notify {
		_, event := api.GetExecuteNotify(n)
		expected = append(expected, event)
	}
	want, err := json.Marshal(expected)
	if err != nil {
		return err
	}
	decode := func(b []byte) (interface{}, error) {
		var v interface{}
		d := json.NewDecoder(bytes.NewReader(b))
		d.UseNumber()
		err := d.Decode(&v)
		return v, err
	}
	a, err := decode(raw)
	if err != nil {
		return err
	}
	b, err := decode(want)
	if err != nil {
		return err
	}
	if !reflect.DeepEqual(a, b) {
		return errors.New("Go/Rust transaction receipts differ")
	}
	return nil
}

func replayRows(opts []string) error {
	if len(opts) > 1 {
		return errors.New("expected --replay [trusted-config.bin]")
	}
	var previous *types.Block
	var cfg *vconfig.ChainConfig
	var active uint32
	var configHash string
	var rotations []uint32
	if len(opts) == 1 {
		data, err := os.ReadFile(opts[0])
		if err != nil {
			return err
		}
		block, err := types.BlockFromRawBytes(data)
		if err != nil {
			return err
		}
		info, err := vconfig.VbftBlock(block.Header)
		if err != nil {
			return err
		}
		cfg, active, configHash = info.NewChainConfig, block.Header.Height, block.Hash().ToHexString()
		if cfg == nil {
			return errors.New("missing trusted configuration")
		}
	} else {
		keys, err := config.DefConfig.GetBookkeepers()
		if err != nil {
			return err
		}
		first, err := genesis.BuildGenesisBlock(keys, config.MainNetConfig)
		if err != nil {
			return err
		}
		dir, err := os.MkdirTemp("", "ont-replay-")
		if err != nil {
			return err
		}
		defer os.RemoveAll(dir)
		config.DefConfig.Common.EnableEventLog = true
		events.Init()
		ledger.DefLedger, err = ledger.InitLedger(dir, constants.STATE_HASH_HEIGHT_MAINNET, keys, first)
		if err != nil {
			return err
		}
		defer ledger.DefLedger.Close()
	}
	decoder := json.NewDecoder(os.Stdin)
	blocks, txs, nativeBlocks, nativeTxs := 0, 0, 0, 0
	for {
		var row replayRow
		err := decoder.Decode(&row)
		if err == io.EOF {
			break
		}
		if err != nil {
			return err
		}
		block, err := types.BlockFromRawBytes(row.Raw)
		if err != nil {
			return fmt.Errorf("height %d: %w", row.Height, err)
		}
		h := block.Header
		if h.Height != row.Height || block.Hash().ToHexString() != row.Hash || len(block.Transactions) != len(row.Txs) {
			return fmt.Errorf("Go/Rust block or transaction count mismatch at %d", row.Height)
		}
		for i, tx := range block.Transactions {
			if tx.Hash().ToHexString() != row.Txs[i] {
				return fmt.Errorf("height %d transaction %d mismatch", h.Height, i)
			}
		}
		if previous != nil && (h.Height != previous.Header.Height+1 || h.PrevBlockHash != previous.Hash() || h.Timestamp <= previous.Header.Timestamp) {
			return fmt.Errorf("broken chain at %d", h.Height)
		}
		info, err := vconfig.VbftBlock(h)
		if err != nil {
			return err
		}
		if len(opts) == 0 {
			if previous == nil {
				if h.Height != 0 {
					return errors.New("first block must be genesis")
				}
				if err := verifyGenesis(row.Raw); err != nil {
					return err
				}
			} else {
				result, err := ledger.DefLedger.ExecuteBlock(block)
				if err != nil {
					return fmt.Errorf("execute %d: %w", h.Height, err)
				}
				if row.NativeChange != nil {
					if *row.NativeChange != result.Hash.ToHexString() {
						return fmt.Errorf("Go/Rust native write set differs at %d", h.Height)
					}
					if int(h.Height) != nativeBlocks+1 {
						return fmt.Errorf("discontinuous native coverage at %d", h.Height)
					}
					if err := compareReceipts(row.NativeReceipts, result); err != nil {
						return fmt.Errorf("receipts at %d: %w", h.Height, err)
					}
					nativeTxs += len(result.Notify)
					nativeBlocks++
				}
				if err := ledger.DefLedger.SubmitBlock(block, nil, result); err != nil {
					return fmt.Errorf("submit %d: %w", h.Height, err)
				}
			}
			if ledger.DefLedger.GetCurrentBlockHash() != block.Hash() {
				return fmt.Errorf("Go committed hash differs at %d", h.Height)
			}
		} else if previous == nil {
			if info.NewChainConfig != nil {
				if configHash != row.Hash || active != h.Height {
					return errors.New("anchor configuration hash mismatch")
				}
			} else if info.LastConfigBlockNum != active || active >= h.Height {
				return errors.New("anchor does not reference supplied configuration")
			}
		} else if err := verifyWindowBlock(block, cfg); err != nil {
			return fmt.Errorf("height %d: %w", h.Height, err)
		}
		if info.NewChainConfig != nil {
			active, cfg = h.Height, info.NewChainConfig
			rotations = append(rotations, h.Height)
		}
		if row.ActiveConfig != nil {
			if len(opts) == 0 {
				cfg, active, err = ledger.DefLedger.LoadCfgFromBlock(h.Height)
				if err != nil {
					return err
				}
			}
			if cfg == nil || cfg.Hash() != row.ActiveConfig.Hash() {
				return fmt.Errorf("Go/Rust active committee differs at %d", h.Height)
			}
		}
		previous = block
		blocks++
		txs += len(row.Txs)
	}
	if previous == nil {
		return errors.New("empty replay")
	}
	fmt.Printf("MATCH %d %s blocks=%d txs=%d config=%d changes=%v native_write_sets=%d native_receipts=%d\n", previous.Header.Height, previous.Hash().ToHexString(), blocks, txs, active, rotations, nativeBlocks, nativeTxs)
	return nil
}

// Match ledger_store.verifyHeader and verifyBlockTransactions at an explicit
// anchor, where the full historical VM state is unavailable.
func verifyWindowBlock(block *types.Block, cfg *vconfig.ChainConfig) error {
	h := block.Header
	members := make(map[string]bool, len(cfg.Peers))
	for _, p := range cfg.Peers {
		members[p.ID] = true
	}
	legacy := h.Height < config.GetCheckHeaderSigQuorumHeight()
	quorum := cfg.Quorum()
	if legacy {
		quorum = cfg.C + 1
	}
	if err := h.VerifyMultiSignature(members, legacy, quorum); err != nil {
		return err
	}
	governance := utils.CreateGovernaceTransaction(h.Height).Hash()
	for _, tx := range block.Transactions {
		if tx.Hash() == governance {
			continue
		}
		if err := validation.VerifyTransaction(tx, h.Height >= config.GetEnableExtraSignersHeight()); err != ontErrors.ErrNoError {
			return fmt.Errorf("tx %s: %v", tx.Hash().ToHexString(), err)
		}
	}
	return nil
}

// Command reference prints a deterministic transcript for each input block.
package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"strings"

	ethCommon "github.com/ethereum/go-ethereum/common"
	"github.com/ontio/ontology/common"
	"github.com/ontio/ontology/common/config"
	"github.com/ontio/ontology/common/constants"
	"github.com/ontio/ontology/core/genesis"
	"github.com/ontio/ontology/core/payload"
	"github.com/ontio/ontology/core/signature"
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/core/validation"
	ontErrors "github.com/ontio/ontology/errors"
	api "github.com/ontio/ontology/http/base/common"
	ethAPI "github.com/ontio/ontology/http/ethrpc/utils"
)

func verifyGenesis(raw []byte) error {
	keys, err := config.DefConfig.GetBookkeepers()
	if err != nil {
		return err
	}
	genesisBlock, err := genesis.BuildGenesisBlock(keys, config.MainNetConfig)
	if err != nil {
		return err
	}
	if !bytes.Equal(genesisBlock.ToArray(), raw) {
		return fmt.Errorf("mainnet genesis bytes differ from Go constructor")
	}
	return nil
}

func verify(raw []byte, output io.Writer) error {
	src := common.NewZeroCopySource(raw)
	var block types.Block
	if err := block.Deserialization(src); err != nil {
		return err
	}
	if src.Len() != 0 {
		return fmt.Errorf("trailing bytes")
	}
	h := block.Header
	hash := block.Hash()
	if h.Height == 0 {
		if err := verifyGenesis(raw); err != nil {
			return err
		}
	} else if len(h.SigData) == 0 || len(h.Bookkeepers) != len(h.SigData) {
		return fmt.Errorf("expected signed header")
	}
	for i, k := range h.Bookkeepers {
		if err := signature.Verify(k, hash[:], h.SigData[i]); err != nil {
			return err
		}
	}
	if h.Height != 0 {
		for _, tx := range block.Transactions {
			if e := validation.VerifyTransaction(tx, h.Height >= constants.ENABLE_EXTRA_SIGNERS_IN_TX_MAINNET); e != ontErrors.ErrNoError {
				return fmt.Errorf("tx %s: %v", tx.Hash().ToHexString(), e)
			}
		}
	}
	var line strings.Builder
	fmt.Fprintf(&line, "%d %s %s %d %d", h.Height, hash.ToHexString(), h.TransactionsRoot.ToHexString(), len(h.SigData), len(block.Transactions))
	for _, tx := range block.Transactions {
		var category string
		switch tx.TxType {
		case types.Deploy:
			category = "deploy-neo"
			if tx.Payload.(*payload.DeployCode).VmType() == payload.WASMVM_TYPE {
				category = "deploy-wasm"
			}
		case types.InvokeNeo:
			category = "invoke-neo"
		case types.InvokeWasm:
			category = "invoke-wasm"
		case types.EIP155:
			category = "eip155"
		}
		var thresholds []string
		for _, sig := range tx.Sigs {
			if len(sig.PubKeys) > 1 {
				thresholds = append(thresholds, fmt.Sprintf("%dof%d", sig.M, len(sig.PubKeys)))
			}
		}
		fmt.Fprintf(&line, " %s/%d/%02x/%d/%d/%d/%x/%s/%s/%d", tx.Hash().ToHexString(), len(tx.Sigs), tx.TxType, tx.Nonce, tx.GasPrice, tx.GasLimit, tx.Payer[:], category, strings.Join(thresholds, "+"), len(tx.Raw))
	}
	fmt.Fprintln(output, line.String())
	return nil
}

func main() {
	types.CheckChainID = true
	if len(os.Args) > 1 && (os.Args[1] == "--api-block" || os.Args[1] == "--api-eth") {
		for _, path := range os.Args[2:] {
			raw, err := os.ReadFile(path)
			if err == nil {
				var block *types.Block
				block, err = types.BlockFromRawBytes(raw)
				if err == nil {
					if os.Args[1] == "--api-block" {
						err = json.NewEncoder(os.Stdout).Encode(api.GetBlockInfo(block))
					} else {
						_, _, txs := ethAPI.EthTransactionsFromOntology(block.Transactions, ethCommon.Hash(block.Hash()), uint64(block.Header.Height))
						err = json.NewEncoder(os.Stdout).Encode(txs)
					}
				}
			}
			if err != nil {
				fmt.Fprintln(os.Stderr, err)
				os.Exit(1)
			}
		}
		return
	}
	if len(os.Args) > 1 && os.Args[1] == "--replay" {
		if err := replayRows(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		return
	}
	if len(os.Args) > 1 && os.Args[1] == "--modules" {
		if err := modules(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		return
	}
	if len(os.Args) > 1 && os.Args[1] == "--bench" {
		if err := benchmark(os.Args[2:]); err != nil {
			fmt.Fprintln(os.Stderr, err)
			os.Exit(1)
		}
		return
	}
	if len(os.Args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: reference BLOCK.bin ...")
		os.Exit(2)
	}
	for _, path := range os.Args[1:] {
		raw, err := os.ReadFile(path)
		if err == nil {
			err = verify(raw, os.Stdout)
		}
		if err != nil {
			fmt.Fprintln(os.Stderr, path, err)
			os.Exit(1)
		}
	}
}

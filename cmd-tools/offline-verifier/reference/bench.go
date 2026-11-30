package main

import (
	"encoding/binary"
	"fmt"
	"io"
	"os"
	"strconv"
	"time"

	"github.com/ontio/ontology/common"
	"github.com/ontio/ontology/common/constants"
	"github.com/ontio/ontology/core/types"
	"github.com/ontio/ontology/core/validation"
	ontErrors "github.com/ontio/ontology/errors"
)

// Trusted benchmark packs contain length-delimited copies of the pinned corpus.
func benchmark(args []string) error {
	if len(args) != 3 {
		return fmt.Errorf("expected MODE REPEATS PACK")
	}
	mode := args[0]
	if mode != "block" && mode != "tx" {
		return fmt.Errorf("unknown benchmark mode")
	}
	rounds, err := strconv.Atoi(args[1])
	if err != nil || rounds < 1 {
		return fmt.Errorf("invalid repetitions")
	}
	buf, err := os.ReadFile(args[2])
	if err != nil {
		return err
	}
	type sample struct {
		height uint32
		raw    []byte
	}
	var samples []sample
	for len(buf) > 0 {
		if len(buf) < 8 {
			return io.ErrUnexpectedEOF
		}
		height := binary.LittleEndian.Uint32(buf)
		size := uint64(binary.LittleEndian.Uint32(buf[4:]))
		buf = buf[8:]
		if size > uint64(len(buf)) {
			return io.ErrUnexpectedEOF
		}
		samples = append(samples, sample{height, buf[:size]})
		buf = buf[size:]
	}
	start := time.Now()
	for i := 0; i < rounds; i++ {
		for _, s := range samples {
			if mode == "block" {
				if err := verify(s.raw, io.Discard); err != nil {
					return err
				}
			} else {
				src := common.NewZeroCopySource(s.raw)
				var tx types.Transaction
				if err := tx.Deserialization(src); err != nil {
					return err
				}
				if src.Len() != 0 {
					return fmt.Errorf("trailing bytes")
				}
				if code := validation.VerifyTransaction(&tx, s.height >= constants.ENABLE_EXTRA_SIGNERS_IN_TX_MAINNET); code != ontErrors.ErrNoError {
					return fmt.Errorf("invalid transaction: %v", code)
				}
			}
		}
	}
	fmt.Println(time.Since(start).Nanoseconds())
	return nil
}

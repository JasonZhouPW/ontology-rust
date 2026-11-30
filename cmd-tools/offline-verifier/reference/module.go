package main

import (
	"crypto/sha256"
	"fmt"
	"github.com/ontio/ontology/common/config"
	"github.com/ontio/ontology/smartcontract/service/wasmvm"
	"os"
	"strings"
	"time"
)

func modules(paths []string) error {
	if len(paths) == 0 {
		return fmt.Errorf("expected module files")
	}
	for _, path := range paths {
		data, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		if len(data) > 512*1024 {
			return fmt.Errorf("outside the deployment envelope: %s", path)
		}
		start := time.Now()
		_, err = wasmvm.ReadWasmModule(data, config.InterpVerifyMethod)
		elapsed := time.Since(start)
		verdict := "accept"
		if err != nil {
			if strings.HasPrefix(err.Error(), "read wasm module failed:") {
				return fmt.Errorf("validator internal failure for %s: %w", path, err)
			}
			verdict = "reject"
		}
		fmt.Printf("%x %s %d\n", sha256.Sum256(data), verdict, elapsed.Nanoseconds())
	}
	return nil
}

// Package pgarbortest provides test helpers that isolate each test on its own CoW branch.
package pgarbortest

import (
	"context"
	"fmt"
	"os"
	"sync/atomic"
	"testing"
	"time"

	pgarbor "github.com/alliecatowo/pgarbor/bindings/go"
)

var branchSeq atomic.Uint64

// NewBranch creates a unique scratch copy-on-write branch forked from db and registers t.Cleanup
// to delete it when the test finishes.
func NewBranch(t testing.TB, db pgarbor.DB) pgarbor.DB {
	t.Helper()
	name := fmt.Sprintf("ephemeral-%d-%d", os.Getpid(), branchSeq.Add(1))
	ctx := context.Background()
	fork, err := db.Fork(ctx, name)
	if err != nil {
		t.Fatalf("pgarbortest: create branch %q: %v", name, err)
	}
	t.Cleanup(func() {
		cleanupCtx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
		defer cancel()
		_ = db.Delete(cleanupCtx, name)
	})
	return fork
}

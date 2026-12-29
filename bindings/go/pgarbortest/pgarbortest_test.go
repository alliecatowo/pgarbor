package pgarbortest

import (
	"context"
	"os"
	"path/filepath"
	"testing"

	pgarbor "github.com/alliecatowo/pgarbor/bindings/go"
)

func testBinary() string {
	if bin := os.Getenv("PGARBOR_BIN"); bin != "" {
		return bin
	}
	cand := filepath.Join("..", "..", "..", "target", "debug", "pgarbor")
	if _, err := os.Stat(cand); err == nil {
		return cand
	}
	return ""
}

func TestNewBranchCleansUp(t *testing.T) {
	ctx := context.Background()
	db := pgarbor.DB{File: filepath.Join(t.TempDir(), "test.pga"), Binary: testBinary()}
	if err := db.Init(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Query(ctx, "CREATE TABLE items(id int PRIMARY KEY)"); err != nil {
		t.Fatal(err)
	}

	var created string
	t.Run("isolated", func(t *testing.T) {
		br := NewBranch(t, db)
		created = br.Branch
		if _, err := br.Query(ctx, "INSERT INTO items VALUES (1)"); err != nil {
			t.Fatal(err)
		}
		res, err := br.Query(ctx, "SELECT count(*) FROM items")
		if err != nil || len(res) != 1 || res[0].Rows[0][0].(interface{ String() string }).String() != "1" {
			t.Fatalf("unexpected branch rows: %#v, err=%v", res, err)
		}
	})

	branches, err := db.Branches(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for _, b := range branches {
		if b.Name == created {
			t.Fatalf("branch %q was not cleaned up by t.Cleanup", created)
		}
	}
	res, err := db.Query(ctx, "SELECT count(*) FROM items")
	if err != nil || len(res) != 1 || res[0].Rows[0][0].(interface{ String() string }).String() != "0" {
		t.Fatalf("main was modified: %#v, err=%v", res, err)
	}
}

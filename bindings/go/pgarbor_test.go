package pgarbor

import (
	"context"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"testing"
)

func TestBranches(t *testing.T) {
	ctx := context.Background()
	db := DB{File: filepath.Join(t.TempDir(), "orchard.pga"), Binary: os.Getenv("PGARBOR_BIN")}
	if err := db.Init(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Query(ctx, "CREATE TABLE t(id bigint PRIMARY KEY, label text); INSERT INTO t VALUES (9223372036854775807,NULL)"); err != nil {
		t.Fatal(err)
	}
	fork, err := db.Fork(ctx, "review")
	if err != nil {
		t.Fatal(err)
	}
	if _, err = fork.Query(ctx, "DELETE FROM t"); err != nil {
		t.Fatal(err)
	}
	rows, err := db.Query(ctx, "SELECT * FROM t")
	if err != nil || len(rows) != 1 || len(rows[0].Rows) != 1 || rows[0].Rows[0][0] != json.Number("9223372036854775807") || rows[0].Rows[0][1] != nil {
		t.Fatalf("rows = %#v, err = %v", rows, err)
	}
	_, err = db.Query(ctx, "SELECT 1/0")
	var sqlErr *Error
	if !errors.As(err, &sqlErr) || sqlErr.SQLState != "22012" {
		t.Fatal(err)
	}
	ctx, cancel := context.WithCancel(ctx)
	cancel()
	if _, err = db.Query(ctx, "SELECT 1"); !errors.Is(err, context.Canceled) {
		t.Fatal(err)
	}
}

func TestSymlinkParent(t *testing.T) {
	root := t.TempDir()
	dir := filepath.Join(root, "actual", "child")
	if err := os.MkdirAll(dir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(dir, filepath.Join(root, "link")); err != nil {
		t.Skip(err)
	}
	db := DB{File: root + "/link/../orchard.pga", Binary: os.Getenv("PGARBOR_BIN")}
	if err := db.Init(context.Background()); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(root, "actual", "orchard.pga")); err != nil {
		t.Fatal(err)
	}
}

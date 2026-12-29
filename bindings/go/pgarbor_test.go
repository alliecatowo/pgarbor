package pgarbor

import (
	"context"
	"encoding/json"
	"errors"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func testBinary(t *testing.T) string {
	t.Helper()
	if bin := os.Getenv("PGARBOR_BIN"); bin != "" {
		return bin
	}
	cand := filepath.Join("..", "..", "target", "debug", "pgarbor")
	if _, err := os.Stat(cand); err == nil {
		return cand
	}
	return ""
}

func TestBranches(t *testing.T) {
	ctx := context.Background()
	db := DB{File: filepath.Join(t.TempDir(), "orchard.pga"), Binary: testBinary(t)}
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

func TestSDKOperationsAndEphemeralBranch(t *testing.T) {
	ctx := context.Background()
	db := DB{File: filepath.Join(t.TempDir(), "sdk.pga"), Binary: testBinary(t)}
	if err := db.Init(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Query(ctx, "CREATE TABLE base_t(id int PRIMARY KEY)"); err != nil {
		t.Fatal(err)
	}
	if err := db.Snapshot(ctx, "main", "v1"); err != nil {
		t.Fatal(err)
	}
	snapBranch, err := db.BranchFromSnapshot(ctx, "from-snap", "main", "v1")
	if err != nil {
		t.Fatal(err)
	}
	if snapBranch.Branch != "from-snap" {
		t.Fatalf("unexpected branch: %q", snapBranch.Branch)
	}
	feat, err := db.Fork(ctx, "feat")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := feat.Query(ctx, "CREATE TABLE feat_only(x int)"); err != nil {
		t.Fatal(err)
	}
	diff, err := db.Diff(ctx, "feat", "main")
	if err != nil {
		t.Fatal(err)
	}
	found := false
	for _, c := range diff.Schema {
		if c.Kind == "added" && c.Name == "public.feat_only" {
			found = true
		}
	}
	if !found {
		t.Fatalf("expected public.feat_only in diff: %#v", diff)
	}
	undoRep, err := db.Undo(ctx, "feat", UndoOptions{To: "main", UndoBackup: "feat-bak"})
	if err != nil {
		t.Fatal(err)
	}
	if undoRep.UndoBranch != "feat-bak" {
		t.Fatalf("unexpected undo report: %#v", undoRep)
	}
	afterUndo, err := db.Diff(ctx, "feat", "main")
	if err != nil || len(afterUndo.Schema) != 0 {
		t.Fatalf("expected empty diff after undo, got %#v, err=%v", afterUndo, err)
	}
	if err := db.Reset(ctx, "feat", "feat-bak"); err != nil {
		t.Fatal(err)
	}
	afterReset, err := db.Diff(ctx, "feat", "main")
	if err != nil || len(afterReset.Schema) == 0 {
		t.Fatalf("expected schema diff after reset, got %#v, err=%v", afterReset, err)
	}
	// Test auto-undo (no explicit target) against a branch with a retained fork point.
	autoFeat, err := db.Fork(ctx, "auto-feat")
	if err != nil {
		t.Fatal(err)
	}
	if _, err := autoFeat.Query(ctx, "CREATE TABLE auto_only(y int)"); err != nil {
		t.Fatal(err)
	}
	autoUndo, err := db.Undo(ctx, "auto-feat")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasPrefix(autoUndo.UndoBranch, "auto-feat-undo-") {
		t.Fatalf("unexpected auto undo backup name: %#v", autoUndo)
	}
	afterAutoUndo, err := db.Diff(ctx, "auto-feat", "main")
	if err != nil || len(afterAutoUndo.Schema) != 0 {
		t.Fatalf("expected empty diff after auto undo, got %#v, err=%v", afterAutoUndo, err)
	}

	var ephemeralName string
	sentinel := errors.New("boom")
	err = db.WithEphemeralBranch(ctx, func(br DB) error {
		ephemeralName = br.Branch
		return sentinel
	})
	if !errors.Is(err, sentinel) {
		t.Fatalf("expected sentinel error, got %v", err)
	}
	branches, err := db.Branches(ctx)
	if err != nil {
		t.Fatal(err)
	}
	for _, b := range branches {
		if b.Name == ephemeralName {
			t.Fatalf("ephemeral branch %q was not deleted", ephemeralName)
		}
	}
	if err := db.Delete(ctx, "from-snap"); err != nil {
		t.Fatal(err)
	}
	status, err := db.Status(ctx)
	if err != nil || !status.Exists || !status.Readable {
		t.Fatalf("status = %#v, err = %v", status, err)
	}
	compact, err := db.Compact(ctx)
	if err != nil || compact.Report.NewPageCount == 0 {
		t.Fatalf("compact = %#v, err = %v", compact, err)
	}
	doctor, err := db.Doctor(ctx)
	if err != nil || !doctor.OK {
		t.Fatalf("doctor = %#v, err = %v", doctor, err)
	}
}

func TestBranchURL(t *testing.T) {
	got, err := BranchURL("postgres://postgres@127.0.0.1:5432/postgres?sslmode=disable", "feat/login")
	if err != nil {
		t.Fatal(err)
	}
	want := "postgres://postgres@127.0.0.1:5432/postgres%40feat%2Flogin?sslmode=disable"
	if got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
	got, err = BranchURL("postgres://postgres@127.0.0.1:5432/app%40old?sslmode=disable", "next")
	if err != nil {
		t.Fatal(err)
	}
	want = "postgres://postgres@127.0.0.1:5432/app%40next?sslmode=disable"
	if got != want {
		t.Fatalf("got %q, want %q", got, want)
	}
}

func TestStartServer(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	db := DB{File: filepath.Join(t.TempDir(), "srv.pga"), Binary: testBinary(t)}
	if err := db.Init(ctx); err != nil {
		t.Fatal(err)
	}
	srv, err := db.StartServer(ctx, ServerOptions{NoRegistry: true})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := srv.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	if srv.Port() <= 0 || !strings.HasPrefix(srv.DSN(), "postgres://") {
		t.Fatalf("unexpected server DSN=%q port=%d", srv.DSN(), srv.Port())
	}
	branchDSN, err := srv.BranchDSN("agent/1")
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(branchDSN, "%40agent%2F1") {
		t.Fatalf("unexpected branch DSN: %q", branchDSN)
	}
	conn, err := net.DialTimeout("tcp", srv.Addr(), 2*time.Second)
	if err != nil {
		t.Fatalf("failed to connect to %s: %v", srv.Addr(), err)
	}
	_ = conn.Close()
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
	db := DB{File: root + "/link/../orchard.pga", Binary: testBinary(t)}
	if err := db.Init(context.Background()); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(filepath.Join(root, "actual", "orchard.pga")); err != nil {
		t.Fatal(err)
	}
}

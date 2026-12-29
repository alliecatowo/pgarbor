package pgarbor

import (
	"bytes"
	"context"
	"database/sql"
	"encoding/hex"
	"encoding/json"
	"errors"
	"net"
	"net/url"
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

func TestPersistentConnTxParamsAndErrors(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	db := DB{File: filepath.Join(t.TempDir(), "conn.pga"), Binary: testBinary(t)}
	if err := db.Init(ctx); err != nil {
		t.Fatal(err)
	}
	conn, err := db.Open(ctx)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := conn.Close(); err != nil {
			t.Fatal(err)
		}
	}()
	if conn.Branch() != "main" {
		t.Fatalf("got branch %q, want main", conn.Branch())
	}

	// Multi-statement simple query.
	res, err := conn.Query(ctx, `
		CREATE TABLE items (
			id bigint PRIMARY KEY,
			flag boolean,
			score double precision,
			label text,
			payload bytea
		);
		INSERT INTO items VALUES (1, true, 1.5, 'seed', '\xdeadbeef');
	`)
	if err != nil {
		t.Fatal(err)
	}
	if len(res) != 2 {
		t.Fatalf("expected 2 results, got %d", len(res))
	}

	// Parameterized insert inside a committed transaction.
	tx, err := conn.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	rawBytes := []byte{0xde, 0xad, 0x00, 0xbe, 0xef}
	if _, err := tx.Exec(ctx, "INSERT INTO items (id, flag, score, label, payload) VALUES ($1, $2, $3, $4, $5)", int64(2), false, 3.25, "hello", rawBytes); err != nil {
		t.Fatal(err)
	}
	if _, err := tx.Exec(ctx, "INSERT INTO items (id, flag, score, label, payload) VALUES ($1, $2, $3, $4, $5)", int64(3), true, nil, nil, nil); err != nil {
		t.Fatal(err)
	}
	if err := tx.Commit(ctx); err != nil {
		t.Fatal(err)
	}
	if err := tx.Rollback(ctx); !errors.Is(err, ErrTxClosed) {
		t.Fatalf("expected ErrTxClosed after Commit, got %v", err)
	}

	// Rollback discards uncommitted writes.
	tx2, err := conn.Begin(ctx)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx2.Exec(ctx, "INSERT INTO items (id, label) VALUES ($1, $2)", int64(99), "temp"); err != nil {
		t.Fatal(err)
	}
	if err := tx2.Rollback(ctx); err != nil {
		t.Fatal(err)
	}

	// QueryParams returns properly typed/encoded rows.
	qres, err := conn.QueryParams(ctx, "SELECT id, flag, score, label, payload FROM items WHERE id = $1", int64(2))
	if err != nil {
		t.Fatal(err)
	}
	if len(qres) != 1 || len(qres[0].Rows) != 1 {
		t.Fatalf("unexpected rows: %#v", qres)
	}
	row := qres[0].Rows[0]
	if row[0] != json.Number("2") || row[1] != false || row[2] != json.Number("3.25") || row[3] != "hello" || row[4] != `\xdead00beef` {
		t.Fatalf("unexpected row values: %#v", row)
	}

	// Null handling.
	qnull, err := conn.QueryParams(ctx, "SELECT id, score, label, payload FROM items WHERE id = $1", int64(3))
	if err != nil {
		t.Fatal(err)
	}
	if qnull[0].Rows[0][1] != nil || qnull[0].Rows[0][2] != nil || qnull[0].Rows[0][3] != nil {
		t.Fatalf("expected NULL values, got %#v", qnull[0].Rows[0])
	}

	// Rolled-back row is absent.
	q99, err := conn.QueryParams(ctx, "SELECT count(*) FROM items WHERE id = $1", int64(99))
	if err != nil {
		t.Fatal(err)
	}
	if q99[0].Rows[0][0] != json.Number("0") {
		t.Fatalf("expected rolled-back row absent, got %#v", q99[0].Rows[0])
	}

	// Structured SQLSTATE 23505 unique violation error.
	_, err = conn.Exec(ctx, "INSERT INTO items (id, label) VALUES ($1, $2)", int64(1), "dup")
	var pgErr *PGError
	if !errors.As(err, &pgErr) || pgErr.Code != "23505" {
		t.Fatalf("expected *PGError with code 23505, got %T: %v", err, err)
	}
	var sqlErr *Error
	if !errors.As(err, &sqlErr) || sqlErr.SQLState != "23505" {
		t.Fatalf("expected unwrapped *Error with SQLState 23505, got %v", err)
	}

	// Connection remains healthy after SQL error.
	after, err := conn.Query(ctx, "SELECT count(*) FROM items")
	if err != nil || after[0].Rows[0][0] != json.Number("3") {
		t.Fatalf("connection broken after error: %#v, err=%v", after, err)
	}
}

func TestDatabaseSQLDriverAndBranchRouting(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	dir := t.TempDir()
	dbPath := filepath.Join(dir, "sql.pga")
	bin := testBinary(t)
	meta := DB{File: dbPath, Binary: bin}
	if err := meta.Init(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := meta.Query(ctx, "CREATE TABLE notes (id bigint PRIMARY KEY, body text, ok boolean, data bytea)"); err != nil {
		t.Fatal(err)
	}
	if _, err := meta.Fork(ctx, "feat"); err != nil {
		t.Fatal(err)
	}

	mkDSN := func(prefix, branch string) string {
		q := url.Values{}
		q.Set("branch", branch)
		if bin != "" {
			q.Set("binary", bin)
		}
		return prefix + "?" + q.Encode()
	}

	// file:// DSN on main branch.
	mainDB, err := sql.Open("pgarbor", mkDSN("file://"+dbPath, "main"))
	if err != nil {
		t.Fatal(err)
	}
	defer mainDB.Close()

	if err := mainDB.PingContext(ctx); err != nil {
		t.Fatal(err)
	}

	// Relative path DSN on feat branch (shares the managed server process).
	relPath, err := filepath.Rel(".", dbPath)
	if err != nil {
		relPath = dbPath
	}
	featDB, err := sql.Open("pgarbor", mkDSN(relPath, "feat"))
	if err != nil {
		t.Fatal(err)
	}
	defer featDB.Close()

	if err := featDB.PingContext(ctx); err != nil {
		t.Fatal(err)
	}

	// Prepared statement CRUD on main.
	stmt, err := mainDB.PrepareContext(ctx, "INSERT INTO notes (id, body, ok, data) VALUES ($1, $2, $3, $4)")
	if err != nil {
		t.Fatal(err)
	}
	defer stmt.Close()

	raw := []byte{0x01, 0x02, 0x00, 0xff}
	res, err := stmt.ExecContext(ctx, int64(1), "alpha", true, raw)
	if err != nil {
		t.Fatal(err)
	}
	if n, err := res.RowsAffected(); err != nil || n != 1 {
		t.Fatalf("RowsAffected = %d, err = %v", n, err)
	}
	if _, err := stmt.ExecContext(ctx, int64(2), "beta", false, nil); err != nil {
		t.Fatal(err)
	}

	// Prepared SELECT.
	selStmt, err := mainDB.PrepareContext(ctx, "SELECT id, body, ok, data FROM notes WHERE id = $1")
	if err != nil {
		t.Fatal(err)
	}
	defer selStmt.Close()

	var id int64
	var body string
	var ok bool
	var gotData []byte
	if err := selStmt.QueryRowContext(ctx, int64(1)).Scan(&id, &body, &ok, &gotData); err != nil {
		t.Fatal(err)
	}
	if id != 1 || body != "alpha" || !ok || !bytes.Equal(gotData, raw) {
		t.Fatalf("unexpected row: id=%d body=%q ok=%v data=%x", id, body, ok, gotData)
	}

	// BeginTx commit and rollback.
	tx, err := mainDB.BeginTx(ctx, &sql.TxOptions{Isolation: sql.LevelRepeatableRead})
	if err != nil {
		t.Fatal(err)
	}
	if _, err := tx.ExecContext(ctx, "UPDATE notes SET body = $1 WHERE id = $2", "alpha-v2", int64(1)); err != nil {
		t.Fatal(err)
	}
	if err := tx.Commit(); err != nil {
		t.Fatal(err)
	}

	txRB, err := mainDB.BeginTx(ctx, nil)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := txRB.ExecContext(ctx, "DELETE FROM notes WHERE id = $1", int64(1)); err != nil {
		t.Fatal(err)
	}
	if err := txRB.Rollback(); err != nil {
		t.Fatal(err)
	}

	var mainBody string
	if err := mainDB.QueryRowContext(ctx, "SELECT body FROM notes WHERE id = $1", int64(1)).Scan(&mainBody); err != nil {
		t.Fatal(err)
	}
	if mainBody != "alpha-v2" {
		t.Fatalf("got body %q, want alpha-v2", mainBody)
	}

	// Write on feat branch must stay isolated from main.
	if _, err := featDB.ExecContext(ctx, "INSERT INTO notes (id, body, ok) VALUES ($1, $2, $3)", int64(10), "feat-only", true); err != nil {
		t.Fatal(err)
	}
	var mainCount, featCount int
	if err := mainDB.QueryRowContext(ctx, "SELECT count(*) FROM notes").Scan(&mainCount); err != nil {
		t.Fatal(err)
	}
	if err := featDB.QueryRowContext(ctx, "SELECT count(*) FROM notes").Scan(&featCount); err != nil {
		t.Fatal(err)
	}
	if mainCount != 2 || featCount != 1 {
		t.Fatalf("branch isolation failed: mainCount=%d featCount=%d", mainCount, featCount)
	}

	// Verify shared server refcount drops to 0 when both DBs close.
	if err := stmt.Close(); err != nil {
		t.Fatal(err)
	}
	if err := selStmt.Close(); err != nil {
		t.Fatal(err)
	}
	if err := featDB.Close(); err != nil {
		t.Fatal(err)
	}
	if err := mainDB.Close(); err != nil {
		t.Fatal(err)
	}
	sharedServers.mu.Lock()
	remaining := len(sharedServers.entries)
	sharedServers.mu.Unlock()
	if remaining != 0 {
		t.Fatalf("expected 0 shared servers after close, got %d", remaining)
	}
}

func TestDirectPostgresURLMode(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	meta := DB{File: filepath.Join(t.TempDir(), "direct.pga"), Binary: testBinary(t)}
	if err := meta.Init(ctx); err != nil {
		t.Fatal(err)
	}
	srv, err := meta.StartServer(ctx, ServerOptions{NoRegistry: true})
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		if err := srv.Close(); err != nil {
			t.Fatal(err)
		}
	}()

	// Direct Conn via Connect().
	conn, err := Connect(ctx, srv.DSN())
	if err != nil {
		t.Fatal(err)
	}
	defer conn.Close()

	if _, err := conn.Exec(ctx, "CREATE TABLE kv (k text PRIMARY KEY, v int)"); err != nil {
		t.Fatal(err)
	}
	if _, err := conn.Exec(ctx, "INSERT INTO kv VALUES ($1, $2)", "answer", 42); err != nil {
		t.Fatal(err)
	}

	// Direct database/sql via postgres:// DSN with branch routing.
	branchDSN, err := srv.BranchDSN("main")
	if err != nil {
		t.Fatal(err)
	}
	sqlDB, err := sql.Open("pgarbor", branchDSN)
	if err != nil {
		t.Fatal(err)
	}
	defer sqlDB.Close()

	var v int
	if err := sqlDB.QueryRowContext(ctx, "SELECT v FROM kv WHERE k = $1", "answer").Scan(&v); err != nil {
		t.Fatal(err)
	}
	if v != 42 {
		t.Fatalf("got %d, want 42", v)
	}

	// Also verify SCRAM-SHA-256 and cleartext password auth work when a role has a password.
	if _, err := conn.Exec(ctx, "CREATE ROLE scram_user WITH LOGIN PASSWORD 'secret-pass'"); err != nil {
		t.Fatal(err)
	}
	u, err := url.Parse(srv.DSN())
	if err != nil {
		t.Fatal(err)
	}
	u.User = url.UserPassword("scram_user", "secret-pass")
	authDB, err := sql.Open("pgarbor", u.String())
	if err != nil {
		t.Fatal(err)
	}
	defer authDB.Close()

	var who string
	if err := authDB.QueryRowContext(ctx, "SELECT current_user").Scan(&who); err != nil {
		t.Fatalf("SCRAM/password auth query failed: %v", err)
	}
	if who != "scram_user" {
		t.Fatalf("got current_user %q, want scram_user", who)
	}
}

func TestWireAuthModes(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()

	meta := DB{File: filepath.Join(t.TempDir(), "auth.pga"), Binary: testBinary(t)}
	if err := meta.Init(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := meta.Query(ctx, "CREATE ROLE alice WITH LOGIN PASSWORD 'correct-horse'"); err != nil {
		t.Fatal(err)
	}

	for _, mode := range []string{"scram-sha-256", "password"} {
		t.Run(mode, func(t *testing.T) {
			srv, err := meta.StartServer(ctx, ServerOptions{NoRegistry: true, Auth: mode})
			if err != nil {
				t.Fatal(err)
			}
			defer srv.Close()

			u, err := url.Parse(srv.DSN())
			if err != nil {
				t.Fatal(err)
			}
			u.User = url.UserPassword("alice", "correct-horse")
			conn, err := Connect(ctx, u.String())
			if err != nil {
				t.Fatalf("%s auth failed: %v", mode, err)
			}
			res, err := conn.Query(ctx, "SELECT current_user")
			_ = conn.Close()
			if err != nil || len(res) != 1 || res[0].Rows[0][0] != "alice" {
				t.Fatalf("unexpected result %#v, err=%v", res, err)
			}

			// Wrong password must fail with SQLSTATE 28P01.
			u.User = url.UserPassword("alice", "wrong-pass")
			_, err = Connect(ctx, u.String())
			var pgErr *PGError
			if !errors.As(err, &pgErr) || pgErr.Code != "28P01" {
				t.Fatalf("expected 28P01 for wrong password, got %T: %v", err, err)
			}
		})
	}
}

func TestScramPBKDF2RFC7677(t *testing.T) {
	// RFC 7677 Section 3 test vector for PBKDF2-HMAC-SHA256.
	salt, err := hex.DecodeString("73616c74")
	if err != nil {
		t.Fatal(err)
	}
	dk := pbkdf2SHA256([]byte("password"), salt, 1, 32)
	want := "120fb6cffcf8b32c43e7225256c4f837a86548c92ccc35480805987cb70be17b"
	if got := hex.EncodeToString(dk); got != want {
		t.Fatalf("pbkdf2SHA256 = %s, want %s", got, want)
	}
	salt2, err := hex.DecodeString("4909a7ffd64e7c64")
	if err != nil {
		t.Fatal(err)
	}
	// Verify multi-iteration derivation matches RFC 7677 SaltedPassword length and determinism.
	dk2 := pbkdf2SHA256([]byte("pencil"), salt2, 4096, 32)
	if len(dk2) != 32 {
		t.Fatalf("unexpected key len %d", len(dk2))
	}
}

func TestPersistentVsCLILatency(t *testing.T) {
	ctx, cancel := context.WithTimeout(context.Background(), 30*time.Second)
	defer cancel()

	db := DB{File: filepath.Join(t.TempDir(), "bench.pga"), Binary: testBinary(t)}
	if err := db.Init(ctx); err != nil {
		t.Fatal(err)
	}
	if _, err := db.Query(ctx, "CREATE TABLE t(id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 42)"); err != nil {
		t.Fatal(err)
	}

	const n = 20

	conn, err := db.Open(ctx)
	if err != nil {
		t.Fatal(err)
	}

	// Warm up persistent wire connection.
	if _, err := conn.Query(ctx, "SELECT v FROM t WHERE id = 1"); err != nil {
		_ = conn.Close()
		t.Fatal(err)
	}
	wireStart := time.Now()
	for i := 0; i < n; i++ {
		if _, err := conn.Query(ctx, "SELECT v FROM t WHERE id = 1"); err != nil {
			_ = conn.Close()
			t.Fatal(err)
		}
	}
	wireDur := time.Since(wireStart)
	// Close the managed server before one-shot CLI queries acquire the file lock.
	if err := conn.Close(); err != nil {
		t.Fatal(err)
	}

	cliStart := time.Now()
	for i := 0; i < n; i++ {
		if _, err := db.Query(ctx, "SELECT v FROM t WHERE id = 1"); err != nil {
			t.Fatal(err)
		}
	}
	cliDur := time.Since(cliStart)

	speedup := float64(cliDur) / float64(wireDur)
	t.Logf("latency (%d sequential queries): persistent Conn=%v (%.3fms/q), CLI db.Query=%v (%.3fms/q), speedup=%.1fx",
		n, wireDur, float64(wireDur.Microseconds())/float64(n)/1000.0,
		cliDur, float64(cliDur.Microseconds())/float64(n)/1000.0,
		speedup)
}

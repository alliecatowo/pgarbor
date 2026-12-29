package pgarbor

import (
	"bufio"
	"context"
	"database/sql"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net"
	"net/url"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestBuildPgxConnStringPreservesParamsAndOptions(t *testing.T) {
	got, err := BuildPgxConnString(BranchConnOptions{
		BaseURL: "postgres://alice:s3cr3t@127.0.0.1:5432/app?application_name=api&sslmode=require#frag",
		Branch:  "feat/login",
	})
	if err != nil {
		t.Fatal(err)
	}
	u, err := url.Parse(got)
	if err != nil {
		t.Fatal(err)
	}
	if u.Scheme != "postgres" || u.Host != "127.0.0.1:5432" || u.Path != "/app" || u.Fragment != "frag" {
		t.Fatalf("unexpected URL components: %+v", u)
	}
	pass, _ := u.User.Password()
	if u.User.Username() != "alice" || pass != "s3cr3t" {
		t.Fatalf("unexpected userinfo: %v", u.User)
	}
	q := u.Query()
	if q.Get("application_name") != "api" || q.Get("sslmode") != "require" {
		t.Fatalf("existing query params lost: %v", q)
	}
	if q.Get("options") != "-c pgarbor.branch=feat/login" {
		t.Fatalf("got options=%q, want %q", q.Get("options"), "-c pgarbor.branch=feat/login")
	}
}

func TestBuildPgxConnStringMergesAndReplacesExistingBranchOption(t *testing.T) {
	base := "postgresql://pg@localhost:5433/db?options=" + url.QueryEscape("-c search_path=app -c pgarbor.branch=old --pgarbor.branch=older -cstatement_timeout=5000")
	got, err := BuildPgxConnString(BranchConnOptions{
		BaseURL:        base,
		Branch:         "review-1",
		User:           "bob",
		Password:       "pw",
		SSLMode:        "disable",
		Options:        "-c work_mem=8MB",
		ConnectTimeout: 1500 * time.Millisecond,
	})
	if err != nil {
		t.Fatal(err)
	}
	u, err := url.Parse(got)
	if err != nil {
		t.Fatal(err)
	}
	if u.User.Username() != "bob" {
		t.Fatalf("got user=%q, want bob", u.User.Username())
	}
	if pw, _ := u.User.Password(); pw != "pw" {
		t.Fatalf("got password=%q, want pw", pw)
	}
	q := u.Query()
	if q.Get("sslmode") != "disable" || q.Get("connect_timeout") != "2" {
		t.Fatalf("unexpected override params: %v", q)
	}
	wantOpts := "-c search_path=app -cstatement_timeout=5000 -c work_mem=8MB -c pgarbor.branch=review-1"
	if q.Get("options") != wantOpts {
		t.Fatalf("got options=%q, want %q", q.Get("options"), wantOpts)
	}
}

func TestBuildPgxConnStringEscapesSpacesAndRejectsInvalid(t *testing.T) {
	got, err := BuildPgxConnString(BranchConnOptions{
		BaseURL: "postgres://[::1]:5432/postgres",
		Branch:  "my branch\\x",
	})
	if err != nil {
		t.Fatal(err)
	}
	u, err := url.Parse(got)
	if err != nil {
		t.Fatal(err)
	}
	want := `-c pgarbor.branch=my\ branch\\x`
	if u.Query().Get("options") != want {
		t.Fatalf("got options=%q, want %q", u.Query().Get("options"), want)
	}

	cases := []BranchConnOptions{
		{BaseURL: "", Branch: "main"},
		{BaseURL: "mysql://localhost/db", Branch: "main"},
		{BaseURL: "postgres://localhost/db", Branch: ""},
		{BaseURL: "postgres://localhost/db", Branch: "-bad"},
		{BaseURL: "postgres://localhost/db", Branch: "bad\nbranch"},
	}
	for _, tc := range cases {
		if _, err := BuildPgxConnString(tc); err == nil {
			t.Fatalf("expected error for %+v, got nil", tc)
		}
	}
}

type fakeWireServer struct {
	ln       net.Listener
	mu       sync.Mutex
	startups []map[string]string
	wg       sync.WaitGroup
}

func startFakeWireServer(t *testing.T) *fakeWireServer {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	srv := &fakeWireServer{ln: ln}
	srv.wg.Add(1)
	go func() {
		defer srv.wg.Done()
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			srv.wg.Add(1)
			go func(c net.Conn) {
				defer srv.wg.Done()
				defer c.Close()
				srv.handle(c)
			}(conn)
		}
	}()
	t.Cleanup(func() {
		_ = ln.Close()
		srv.wg.Wait()
	})
	return srv
}

func (s *fakeWireServer) addr() string { return s.ln.Addr().String() }

func (s *fakeWireServer) lastStartup() map[string]string {
	s.mu.Lock()
	defer s.mu.Unlock()
	if len(s.startups) == 0 {
		return nil
	}
	cp := make(map[string]string, len(s.startups[len(s.startups)-1]))
	for k, v := range s.startups[len(s.startups)-1] {
		cp[k] = v
	}
	return cp
}

func (s *fakeWireServer) handle(conn net.Conn) {
	br := bufio.NewReader(conn)
	var lenBuf [4]byte
	if _, err := io.ReadFull(br, lenBuf[:]); err != nil {
		return
	}
	msgLen := int(binary.BigEndian.Uint32(lenBuf[:]))
	if msgLen < 8 || msgLen > 64*1024 {
		return
	}
	body := make([]byte, msgLen-4)
	if _, err := io.ReadFull(br, body); err != nil {
		return
	}
	params := make(map[string]string)
	parts := strings.Split(string(body[4:]), "\x00")
	for i := 0; i+1 < len(parts); i += 2 {
		if parts[i] == "" {
			break
		}
		params[parts[i]] = parts[i+1]
	}
	s.mu.Lock()
	s.startups = append(s.startups, params)
	s.mu.Unlock()

	// AuthOK + ReadyForQuery('I')
	writePGMsg(conn, 'R', []byte{0, 0, 0, 0})
	writePGMsg(conn, 'Z', []byte{'I'})

	for {
		msgType, err := br.ReadByte()
		if err != nil {
			return
		}
		if _, err := io.ReadFull(br, lenBuf[:]); err != nil {
			return
		}
		n := int(binary.BigEndian.Uint32(lenBuf[:])) - 4
		if n < 0 {
			return
		}
		payload := make([]byte, n)
		if _, err := io.ReadFull(br, payload); err != nil {
			return
		}
		switch msgType {
		case 'X':
			return
		case 'Q':
			// Respond with a single row containing the routed options string.
			var rd []byte
			rd = binary.BigEndian.AppendUint16(rd, 1)
			rd = append(rd, "options\x00"...)
			rd = binary.BigEndian.AppendUint32(rd, 0)
			rd = binary.BigEndian.AppendUint16(rd, 0)
			rd = binary.BigEndian.AppendUint32(rd, oidText)
			rd = binary.BigEndian.AppendUint16(rd, 0xffff)
			rd = binary.BigEndian.AppendUint32(rd, 0xffffffff)
			rd = binary.BigEndian.AppendUint16(rd, 0)
			writePGMsg(conn, 'T', rd)

			val := []byte(params["options"])
			var dr []byte
			dr = binary.BigEndian.AppendUint16(dr, 1)
			dr = binary.BigEndian.AppendUint32(dr, uint32(len(val)))
			dr = append(dr, val...)
			writePGMsg(conn, 'D', dr)
			writePGMsg(conn, 'C', []byte("SELECT 1\x00"))
			writePGMsg(conn, 'Z', []byte{'I'})
		}
	}
}

func writePGMsg(w io.Writer, msgType byte, body []byte) {
	hdr := make([]byte, 5)
	hdr[0] = msgType
	binary.BigEndian.PutUint32(hdr[1:5], uint32(len(body)+4))
	_, _ = w.Write(hdr)
	_, _ = w.Write(body)
}

func TestOpenBranchDBDirectWire(t *testing.T) {
	srv := startFakeWireServer(t)
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()

	db, err := OpenBranchDB(ctx, BranchConnOptions{
		BaseURL: "postgres://postgres@" + srv.addr() + "/app?options=-c%20search_path%3Dpublic",
		Branch:  "feat/pgx",
	})
	if err != nil {
		t.Fatal(err)
	}
	defer db.Close()

	var gotOpts string
	if err := db.QueryRowContext(ctx, "SELECT current_setting('pgarbor.branch')").Scan(&gotOpts); err != nil {
		t.Fatal(err)
	}
	want := "-c search_path=public -c pgarbor.branch=feat/pgx"
	if gotOpts != want {
		t.Fatalf("server saw options=%q, want %q", gotOpts, want)
	}
	startup := srv.lastStartup()
	if startup["database"] != "app" || startup["options"] != want {
		t.Fatalf("unexpected startup params: %+v", startup)
	}
}

func TestOpenBranchDBValidation(t *testing.T) {
	ctx := context.Background()
	if _, err := OpenBranchDB(ctx, BranchConnOptions{Branch: "main"}); err == nil {
		t.Fatal("expected error when neither BaseURL nor File is set")
	}
	if _, err := OpenBranchDB(ctx, BranchConnOptions{File: "app.pga", Branch: "-bad"}); err == nil {
		t.Fatal("expected error for invalid branch name")
	}
}

func TestWithEphemeralBranchLifecycleAndCleanup(t *testing.T) {
	srv := startFakeWireServer(t)
	dir := t.TempDir()
	logPath := filepath.Join(dir, "cli.log")
	scriptPath := filepath.Join(dir, "fake-pgarbor.sh")

	host, port, err := net.SplitHostPort(srv.addr())
	if err != nil {
		t.Fatal(err)
	}
	script := fmt.Sprintf(`#!/bin/sh
echo "$@" >> %q
case "$*" in
  *"branch create"*)
    echo '{"branch":{"name":"ok"}}'
    ;;
  *"branch delete"*)
    echo '{"deleted":true}'
    ;;
  *"serve "*)
    echo '{"event":"listening","host":%q,"port":%s,"url":"postgres://postgres@%s/postgres?sslmode=disable","branch":"ephemeral","pid":1234,"db_path":"test.pga"}'
    # Keep stdout open until interrupted.
    trap 'exit 0' INT TERM
    while true; do sleep 0.05; done
    ;;
  *)
    echo '{"statements":[]}'
    ;;
esac
`, logPath, host, port, srv.addr())

	if err := os.WriteFile(scriptPath, []byte(script), 0700); err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	base := DB{
		File:   filepath.Join(dir, "test.pga"),
		Branch: "main",
		Binary: scriptPath,
	}

	sentinel := errors.New("caller failure")
	var seenBranch string
	var seenOpts string
	err = WithEphemeralBranch(ctx, base, func(ctx context.Context, db *sql.DB, branch string) error {
		seenBranch = branch
		if err := db.QueryRowContext(ctx, "SELECT 1").Scan(&seenOpts); err != nil {
			return err
		}
		return sentinel
	})
	if !errors.Is(err, sentinel) {
		t.Fatalf("expected sentinel error, got %v", err)
	}
	if !strings.HasPrefix(seenBranch, "ephemeral-") {
		t.Fatalf("unexpected ephemeral branch name: %q", seenBranch)
	}

	logBytes, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatal(err)
	}
	logText := string(logBytes)
	if !strings.Contains(logText, "branch create "+seenBranch+" --from=main") {
		t.Fatalf("missing branch create call in log:\n%s", logText)
	}
	if !strings.Contains(logText, "branch delete "+seenBranch+" --yes") {
		t.Fatalf("missing branch delete cleanup call in log:\n%s", logText)
	}
	if !strings.Contains(logText, "serve ") {
		t.Fatalf("missing serve call in log:\n%s", logText)
	}
	startup := srv.lastStartup()
	if startup == nil || startup["database"] != "postgres@"+seenBranch {
		t.Fatalf("expected routed database postgres@%s, got %+v", seenBranch, startup)
	}
}

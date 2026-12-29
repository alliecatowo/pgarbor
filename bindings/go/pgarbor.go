// Package pgarbor runs a matching local PGArbor CLI. Each call opens a new
// process and session. Send an entire transaction in one Query call.
package pgarbor

import (
	"bufio"
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

// DB identifies one database file. The zero value of Binary uses PATH.
type DB struct{ File, Branch, Binary string }

var ephemeralSeq atomic.Uint64

type Column struct {
	Name    string `json:"name"`
	TypeOID uint32 `json:"type_oid"`
}
type Result struct {
	Tag     string   `json:"tag"`
	Columns []Column `json:"columns"`
	Rows    [][]any  `json:"rows"`
	Error   *Error   `json:"error"`
}
type Error struct {
	SQLState string `json:"sqlstate"`
	Message  string `json:"message"`
	Detail   string `json:"detail"`
	Hint     string `json:"hint"`
}

func (e *Error) Error() string {
	if e.SQLState == "" {
		return e.Message
	}
	return e.SQLState + ": " + e.Message
}

type report struct {
	Error      *Error   `json:"error"`
	Statements []Result `json:"statements"`
}

// BranchInfo describes a branch returned by Branches.
type BranchInfo struct {
	Name          string   `json:"name"`
	ID            string   `json:"id"`
	Parent        *string  `json:"parent"`
	IsDefault     bool     `json:"is_default"`
	State         string   `json:"state"`
	CreatedUnixMS uint64   `json:"created_unix_ms"`
	UpdatedUnixMS uint64   `json:"updated_unix_ms"`
	HeadSeq       uint64   `json:"head_seq"`
	Snapshots     []string `json:"snapshots"`
	Served        *bool    `json:"served,omitempty"`
}

type branchListReport struct {
	DBPath   string       `json:"db_path"`
	Branches []BranchInfo `json:"branches"`
}

// SchemaChange describes one schema difference from Diff.
type SchemaChange struct {
	Kind       string   `json:"kind"`
	ObjectType string   `json:"object_type"`
	Name       string   `json:"name"`
	Details    []string `json:"details"`
}

// DiffReport is returned by Diff.
type DiffReport struct {
	Branch   string         `json:"branch"`
	Against  *string        `json:"against"`
	Snapshot *string        `json:"snapshot"`
	BaseSeq  uint64         `json:"base_seq"`
	HeadSeq  uint64         `json:"head_seq"`
	Schema   []SchemaChange `json:"schema"`
}

// UndoOptions customizes Undo.
type UndoOptions struct {
	To         string
	UndoBackup string
}

// UndoReport is returned by Undo.
type UndoReport struct {
	Branch       string `json:"branch"`
	HeadSeq      uint64 `json:"head_seq"`
	UndoBranch   string `json:"undo_branch"`
	UndoBranchID string `json:"undo_branch_id"`
}

type historyRow struct {
	CommitSeq  uint64 `json:"commit_seq"`
	LSN        string `json:"lsn"`
	Time       string `json:"time"`
	TimeUnixUS int64  `json:"time_unix_us"`
	Kind       string `json:"kind"`
}

type historyReport struct {
	Branch  string       `json:"branch"`
	Entries []historyRow `json:"entries"`
}

type resetReport struct {
	Branch BranchInfo `json:"branch"`
}

// StatusReport mirrors `pgarbor --json status`.
type StatusReport struct {
	Path            string   `json:"path"`
	Exists          bool     `json:"exists"`
	FileLen         *uint64  `json:"file_len"`
	Readable        bool     `json:"readable"`
	DBUUID          *string  `json:"db_uuid"`
	FormatVersion   *uint32  `json:"format_version"`
	PageSize        *uint32  `json:"page_size"`
	CommitSeq       *uint64  `json:"commit_seq"`
	DefaultBranch   *string  `json:"default_branch"`
	Branches        *int     `json:"branches"`
	DeletedBranches *int     `json:"deleted_branches"`
	Problems        []string `json:"problems"`
}

// CompactStats mirrors `pgarbor_storage::CompactReport`.
type CompactStats struct {
	OldCommitSeq uint64 `json:"old_commit_seq"`
	NewCommitSeq uint64 `json:"new_commit_seq"`
	OldFileLen   uint64 `json:"old_file_len"`
	NewFileLen   uint64 `json:"new_file_len"`
	OldPageCount uint64 `json:"old_page_count"`
	NewPageCount uint64 `json:"new_page_count"`
}

// CompactReport mirrors `pgarbor --json compact`.
type CompactReport struct {
	Path   string       `json:"path"`
	Report CompactStats `json:"report"`
}

// DoctorCheck describes one check from Doctor.
type DoctorCheck struct {
	Name    string  `json:"name"`
	Status  string  `json:"status"`
	Message string  `json:"message"`
	Hint    *string `json:"hint"`
}

// DoctorReport mirrors `pgarbor --json doctor`.
type DoctorReport struct {
	Path   *string       `json:"path"`
	OK     bool          `json:"ok"`
	Checks []DoctorCheck `json:"checks"`
}

// ServerOptions configures StartServer.
type ServerOptions struct {
	Branch            string
	Host              string
	Port              int
	ReadOnly          bool
	DisableAutoBranch bool
	NoRegistry        bool
	Auth              string
	Settings          []string
}

type listeningEvent struct {
	Event     string  `json:"event"`
	Host      string  `json:"host"`
	Port      int     `json:"port"`
	URL       string  `json:"url"`
	SocketDir *string `json:"socket_dir"`
	Branch    string  `json:"branch"`
	PID       int     `json:"pid"`
	DBPath    string  `json:"db_path"`
}

// Server is a running `pgarbor serve` subprocess started by StartServer.
type Server struct {
	cmd       *exec.Cmd
	host      string
	port      int
	url       string
	branch    string
	pid       int
	done      chan error
	closeOnce sync.Once
	closeErr  error
}

// DSN returns the server's base PostgreSQL connection URL.
func (s *Server) DSN() string { return s.url }

// BranchDSN returns a routed PostgreSQL URL targeting branch via Wave 30 syntax.
func (s *Server) BranchDSN(branch string) (string, error) {
	return BranchURL(s.url, branch)
}

// Addr returns host:port for the listening socket.
func (s *Server) Addr() string { return fmt.Sprintf("%s:%d", s.host, s.port) }

// Port returns the bound TCP port.
func (s *Server) Port() int { return s.port }

// Branch returns the primary served branch name.
func (s *Server) Branch() string { return s.branch }

// PID returns the server process ID.
func (s *Server) PID() int { return s.pid }

// Close gracefully stops the server process and waits for it to exit.
func (s *Server) Close() error {
	s.closeOnce.Do(func() {
		if s.cmd == nil || s.cmd.Process == nil {
			return
		}
		_ = s.cmd.Process.Signal(os.Interrupt)
		timer := time.NewTimer(5 * time.Second)
		defer timer.Stop()
		select {
		case err := <-s.done:
			if err != nil {
				var exitErr *exec.ExitError
				if !errors.As(err, &exitErr) {
					s.closeErr = err
				}
			}
		case <-timer.C:
			_ = s.cmd.Process.Kill()
			<-s.done
		}
	})
	return s.closeErr
}

// BranchURL rewrites a PostgreSQL URL to route to branch using Wave 30 `database%40branch` syntax.
func BranchURL(baseURL, branch string) (string, error) {
	if baseURL == "" {
		return "", errors.New("pgarbor: baseURL must not be empty")
	}
	if branch == "" {
		return "", errors.New("pgarbor: branch must not be empty")
	}
	withoutHash, hash, hasHash := strings.Cut(baseURL, "#")
	withoutQuery, query, hasQuery := strings.Cut(withoutHash, "?")
	schemeIdx := strings.Index(withoutQuery, "://")
	if schemeIdx < 0 {
		return "", fmt.Errorf("pgarbor: invalid PostgreSQL URL %q", baseURL)
	}
	rest := withoutQuery[schemeIdx+3:]
	slashIdx := strings.IndexByte(rest, '/')
	var authority, rawDB string
	if slashIdx >= 0 {
		authority = withoutQuery[:schemeIdx+3+slashIdx]
		rawDB = rest[slashIdx+1:]
	} else {
		authority = withoutQuery
	}
	decodedDB := "postgres"
	if rawDB != "" {
		var err error
		decodedDB, err = url.PathUnescape(rawDB)
		if err != nil {
			return "", fmt.Errorf("pgarbor: invalid database path in URL: %w", err)
		}
	}
	baseDB := decodedDB
	if at := strings.LastIndexByte(decodedDB, '@'); at >= 0 {
		baseDB = decodedDB[:at]
	}
	if baseDB == "" {
		baseDB = "postgres"
	}
	out := authority + "/" + url.PathEscape(baseDB) + "%40" + url.PathEscape(branch)
	if hasQuery {
		out += "?" + query
	}
	if hasHash {
		out += "#" + hash
	}
	return out, nil
}

func (db DB) binary() string {
	if db.Binary == "" {
		return "pgarbor"
	}
	return db.Binary
}

func (db DB) path() (string, error) {
	if db.File == "" {
		return "", errors.New("pgarbor: missing file")
	}
	// Preserve the OS traversal of symlinks followed by "..". Prefixing a
	// relative path also keeps leading dashes out of CLI option parsing.
	if filepath.IsAbs(db.File) || filepath.VolumeName(db.File) != "" {
		return db.File, nil
	}
	return "." + string(filepath.Separator) + db.File, nil
}

func validateBranchName(name string) error {
	if name == "" || strings.HasPrefix(name, "-") {
		return errors.New("pgarbor: invalid branch name")
	}
	return nil
}

func nextEphemeralName(prefix string) string {
	seq := ephemeralSeq.Add(1)
	return fmt.Sprintf("%s-%d-%d", prefix, os.Getpid(), seq)
}

func parseCLIError(data []byte) *Error {
	var e Error
	if err := json.Unmarshal(data, &e); err == nil && (e.SQLState != "" || e.Message != "") {
		return &e
	}
	var wrapper struct {
		Error *Error `json:"error"`
	}
	if err := json.Unmarshal(data, &wrapper); err == nil && wrapper.Error != nil {
		return wrapper.Error
	}
	return nil
}

func (db DB) runRaw(ctx context.Context, input string, args ...string) ([]byte, []byte, error) {
	cmd := exec.CommandContext(ctx, db.binary(), append([]string{"--json"}, args...)...)
	cmd.Stdin = strings.NewReader(input)
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	err := cmd.Run()
	if ctx.Err() != nil {
		return nil, nil, ctx.Err()
	}
	return stdout.Bytes(), stderr.Bytes(), err
}

func (db DB) runJSON(ctx context.Context, input string, dst any, args ...string) error {
	stdout, stderr, err := db.runRaw(ctx, input, args...)
	if err != nil {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if cliErr := parseCLIError(stderr); cliErr != nil {
			return cliErr
		}
		if cliErr := parseCLIError(stdout); cliErr != nil {
			return cliErr
		}
		return fmt.Errorf("pgarbor: %w", err)
	}
	if dst == nil || len(bytes.TrimSpace(stdout)) == 0 {
		return nil
	}
	dec := json.NewDecoder(bytes.NewReader(stdout))
	dec.UseNumber()
	if parseErr := dec.Decode(dst); parseErr != nil {
		return fmt.Errorf("pgarbor: invalid CLI response: %w", parseErr)
	}
	return nil
}

func (db DB) run(ctx context.Context, input string, args ...string) ([]Result, error) {
	stdout, stderr, err := db.runRaw(ctx, input, args...)
	if err != nil && ctx.Err() != nil {
		return nil, ctx.Err()
	}
	payload := stdout
	if len(payload) == 0 && err != nil {
		payload = stderr
	}
	var response report
	decoder := json.NewDecoder(bytes.NewReader(payload))
	decoder.UseNumber()
	if parseErr := decoder.Decode(&response); parseErr != nil {
		if err != nil {
			return nil, fmt.Errorf("pgarbor: %w", err)
		}
		return nil, fmt.Errorf("pgarbor: invalid CLI response: %w", parseErr)
	}
	if response.Error != nil {
		return nil, response.Error
	}
	for _, s := range response.Statements {
		if s.Error != nil {
			return nil, s.Error
		}
	}
	if err != nil {
		return nil, err
	}
	return response.Statements, nil
}

// Init exclusively creates the file with its main branch.
func (db DB) Init(ctx context.Context) error {
	path, err := db.path()
	if err != nil {
		return err
	}
	_, err = db.run(ctx, "", "init", path)
	return err
}

func (db DB) branch() string {
	if db.Branch == "" {
		return "main"
	}
	return db.Branch
}

// Fork returns a new handle bound to the created branch. The parent is unchanged.
func (db DB) Fork(ctx context.Context, name string) (DB, error) {
	path, err := db.path()
	if err != nil {
		return DB{}, err
	}
	if err := validateBranchName(name); err != nil {
		return DB{}, err
	}
	if err := db.runJSON(ctx, "", nil, "branch", "create", name, "--from="+db.branch(), "--db", path); err != nil {
		return DB{}, err
	}
	db.Branch = name
	return db, nil
}

// Branches returns all active branches in the database.
func (db DB) Branches(ctx context.Context) ([]BranchInfo, error) {
	path, err := db.path()
	if err != nil {
		return nil, err
	}
	var rep branchListReport
	if err := db.runJSON(ctx, "", &rep, "branch", "list", "--db", path); err != nil {
		return nil, err
	}
	return rep.Branches, nil
}

// Delete deletes a branch (retained tombstone, restorable).
func (db DB) Delete(ctx context.Context, name string) error {
	path, err := db.path()
	if err != nil {
		return err
	}
	if err := validateBranchName(name); err != nil {
		return err
	}
	return db.runJSON(ctx, "", nil, "branch", "delete", name, "--yes", "--db", path)
}

// Diff returns schema changes on branch name compared against another branch (or its fork point if against is empty).
func (db DB) Diff(ctx context.Context, name, against string) (DiffReport, error) {
	path, err := db.path()
	if err != nil {
		return DiffReport{}, err
	}
	if err := validateBranchName(name); err != nil {
		return DiffReport{}, err
	}
	args := []string{"branch", "diff", name, "--db", path}
	if against != "" {
		if err := validateBranchName(against); err != nil {
			return DiffReport{}, err
		}
		args = append(args, "--against="+against)
	}
	var rep DiffReport
	if err := db.runJSON(ctx, "", &rep, args...); err != nil {
		return DiffReport{}, err
	}
	return rep, nil
}

// Reset resets branch name to match target's head.
func (db DB) Reset(ctx context.Context, name, target string) error {
	path, err := db.path()
	if err != nil {
		return err
	}
	if err := validateBranchName(name); err != nil {
		return err
	}
	if err := validateBranchName(target); err != nil {
		return err
	}
	return db.runJSON(ctx, "", nil, "branch", "reset", name, "--to-branch="+target, "--yes", "--db", path)
}

// Undo rewinds branch name to opts.To (timestamp/LSN, snapshot on name, or active branch) or to its
// latest prior history point when empty, preserving the previous head as a backup branch.
func (db DB) Undo(ctx context.Context, name string, opts ...UndoOptions) (UndoReport, error) {
	path, err := db.path()
	if err != nil {
		return UndoReport{}, err
	}
	if err := validateBranchName(name); err != nil {
		return UndoReport{}, err
	}
	var opt UndoOptions
	if len(opts) > 0 {
		opt = opts[0]
	}
	backup := opt.UndoBackup
	if backup == "" {
		backup = fmt.Sprintf("%s-undo-%d-%d", name, time.Now().UnixMilli(), ephemeralSeq.Add(1))
	}
	if opt.To == "" || strings.Contains(opt.To, "/") || strings.Contains(opt.To, ":") {
		target := opt.To
		if target == "" {
			branches, err := db.Branches(ctx)
			if err != nil {
				return UndoReport{}, err
			}
			var headSeq uint64
			found := false
			for _, b := range branches {
				if b.Name == name {
					headSeq = b.HeadSeq
					found = true
					break
				}
			}
			if !found {
				return UndoReport{}, &Error{SQLState: "42704", Message: fmt.Sprintf("branch %q does not exist", name)}
			}
			var hist historyReport
			if err := db.runJSON(ctx, "", &hist, "history", name, "--db", path); err != nil {
				return UndoReport{}, err
			}
			for i := len(hist.Entries) - 1; i >= 0; i-- {
				if hist.Entries[i].CommitSeq < headSeq {
					target = hist.Entries[i].LSN
					break
				}
			}
			if target == "" {
				return UndoReport{}, &Error{
					SQLState: "55000",
					Message:  fmt.Sprintf("branch %q has no prior commit, snapshot, or fork point to undo to", name),
				}
			}
		}
		var rep UndoReport
		if err := db.runJSON(ctx, "", &rep, "branch", "reset", name, "--at="+target, "--confirm", "--undo-name="+backup, "--db", path); err != nil {
			return UndoReport{}, err
		}
		return rep, nil
	}

	branches, err := db.Branches(ctx)
	if err != nil {
		return UndoReport{}, err
	}
	isSnapshot := false
	isBranch := false
	for _, b := range branches {
		if b.Name == name {
			for _, s := range b.Snapshots {
				if s == opt.To {
					isSnapshot = true
					break
				}
			}
		}
		if b.Name == opt.To {
			isBranch = true
		}
	}
	if !isSnapshot && !isBranch {
		return UndoReport{}, &Error{
			SQLState: "42704",
			Message:  fmt.Sprintf("undo target %q is not a valid timestamp/LSN, snapshot on %q, or active branch", opt.To, name),
		}
	}
	var bakInfo BranchInfo
	if err := db.runJSON(ctx, "", &bakInfo, "branch", "create", backup, "--from="+name, "--db", path); err != nil {
		return UndoReport{}, err
	}
	flag := "--to-branch=" + opt.To
	if isSnapshot {
		flag = "--to-snapshot=" + opt.To
	}
	var res resetReport
	if err := db.runJSON(ctx, "", &res, "branch", "reset", name, flag, "--yes", "--db", path); err != nil {
		return UndoReport{}, err
	}
	return UndoReport{
		Branch:       res.Branch.Name,
		HeadSeq:      res.Branch.HeadSeq,
		UndoBranch:   bakInfo.Name,
		UndoBranchID: bakInfo.ID,
	}, nil
}

// Snapshot creates a named snapshot label on branch.
func (db DB) Snapshot(ctx context.Context, branch, label string) error {
	path, err := db.path()
	if err != nil {
		return err
	}
	if err := validateBranchName(branch); err != nil {
		return err
	}
	if err := validateBranchName(label); err != nil {
		return err
	}
	return db.runJSON(ctx, "", nil, "branch", "snapshot", "create", branch, label, "--db", path)
}

// BranchFromSnapshot forks a new branch name from snapshot label on branch and returns a DB handle bound to it.
func (db DB) BranchFromSnapshot(ctx context.Context, name, branch, label string) (DB, error) {
	path, err := db.path()
	if err != nil {
		return DB{}, err
	}
	if err := validateBranchName(name); err != nil {
		return DB{}, err
	}
	if err := validateBranchName(branch); err != nil {
		return DB{}, err
	}
	if err := validateBranchName(label); err != nil {
		return DB{}, err
	}
	if err := db.runJSON(ctx, "", nil, "branch", "create", name, "--from="+branch, "--snapshot="+label, "--db", path); err != nil {
		return DB{}, err
	}
	db.Branch = name
	return db, nil
}

// Status returns a summary of the database file.
func (db DB) Status(ctx context.Context) (StatusReport, error) {
	path, err := db.path()
	if err != nil {
		return StatusReport{}, err
	}
	var rep StatusReport
	if err := db.runJSON(ctx, "", &rep, "status", path); err != nil {
		return StatusReport{}, err
	}
	return rep, nil
}

// Compact rewrites the database file without unreachable pages.
func (db DB) Compact(ctx context.Context) (CompactReport, error) {
	path, err := db.path()
	if err != nil {
		return CompactReport{}, err
	}
	var rep CompactReport
	if err := db.runJSON(ctx, "", &rep, "compact", path); err != nil {
		return CompactReport{}, err
	}
	return rep, nil
}

// Doctor runs read-only diagnostics on the database file.
func (db DB) Doctor(ctx context.Context) (DoctorReport, error) {
	path, err := db.path()
	if err != nil {
		return DoctorReport{}, err
	}
	var rep DoctorReport
	if err := db.runJSON(ctx, "", &rep, "doctor", path); err != nil {
		return DoctorReport{}, err
	}
	return rep, nil
}

// WithEphemeralBranch creates a unique scratch branch from db's current branch, runs fn, and always
// deletes the scratch branch afterwards (even if fn returns an error or panics).
func (db DB) WithEphemeralBranch(ctx context.Context, fn func(DB) error) error {
	name := nextEphemeralName("ephemeral")
	fork, err := db.Fork(ctx, name)
	if err != nil {
		return err
	}
	defer func() {
		cleanupCtx, cancel := context.WithTimeout(context.WithoutCancel(ctx), 10*time.Second)
		defer cancel()
		_ = db.Delete(cleanupCtx, name)
	}()
	return fn(fork)
}

// StartServer launches `pgarbor serve` with Wave 30 branch routing enabled (and --auto-branch unless
// disabled or read-only) on 127.0.0.1:0 by default. Call Close on the returned Server to stop it.
func (db DB) StartServer(ctx context.Context, opts ServerOptions) (*Server, error) {
	path, err := db.path()
	if err != nil {
		return nil, err
	}
	branch := opts.Branch
	if branch == "" {
		branch = db.branch()
	}
	host := opts.Host
	if host == "" {
		host = "127.0.0.1"
	}
	args := []string{
		"--json",
		"serve",
		path,
		"--branch=" + branch,
		"--branch-routing",
		"--host=" + host,
		"--port=" + strconv.Itoa(opts.Port),
	}
	if !opts.DisableAutoBranch && !opts.ReadOnly {
		args = append(args, "--auto-branch")
	}
	if opts.ReadOnly {
		args = append(args, "--read-only")
	}
	if opts.NoRegistry {
		args = append(args, "--no-registry")
	}
	if opts.Auth != "" {
		args = append(args, "--auth="+opts.Auth)
	}
	for _, s := range opts.Settings {
		args = append(args, "-c", s)
	}

	cmd := exec.Command(db.binary(), args...)
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return nil, fmt.Errorf("pgarbor: stdout pipe: %w", err)
	}
	var stderrBuf lockedBuffer
	cmd.Stderr = &stderrBuf
	if err := cmd.Start(); err != nil {
		return nil, fmt.Errorf("pgarbor: start serve: %w", err)
	}

	done := make(chan error, 1)
	ready := make(chan listeningEvent, 1)
	readErr := make(chan error, 1)
	go func() {
		scanner := bufio.NewScanner(stdout)
		scanner.Buffer(make([]byte, 0, 64*1024), 1024*1024)
		sent := false
		for scanner.Scan() {
			if sent {
				continue
			}
			line := bytes.TrimSpace(scanner.Bytes())
			if len(line) == 0 {
				continue
			}
			var ev listeningEvent
			if err := json.Unmarshal(line, &ev); err == nil && ev.Event == "listening" {
				ready <- ev
				sent = true
			}
		}
		if !sent {
			if err := scanner.Err(); err != nil {
				readErr <- err
			} else {
				readErr <- io.EOF
			}
		}
	}()
	go func() {
		done <- cmd.Wait()
	}()

	select {
	case ev := <-ready:
		return &Server{
			cmd:    cmd,
			host:   ev.Host,
			port:   ev.Port,
			url:    ev.URL,
			branch: ev.Branch,
			pid:    ev.PID,
			done:   done,
		}, nil
	case err := <-readErr:
		waitErr := <-done
		stderrText := strings.TrimSpace(stderrBuf.String())
		if cliErr := parseCLIError([]byte(stderrText)); cliErr != nil {
			return nil, cliErr
		}
		if stderrText != "" {
			return nil, fmt.Errorf("pgarbor: serve exited before listening: %s", stderrText)
		}
		if waitErr != nil {
			return nil, fmt.Errorf("pgarbor: serve exited before listening: %w", waitErr)
		}
		return nil, fmt.Errorf("pgarbor: serve closed stdout before listening: %w", err)
	case <-ctx.Done():
		_ = cmd.Process.Kill()
		<-done
		return nil, ctx.Err()
	}
}

type lockedBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (b *lockedBuffer) Write(p []byte) (int, error) {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.Write(p)
}

func (b *lockedBuffer) String() string {
	b.mu.Lock()
	defer b.mu.Unlock()
	return b.buf.String()
}

// Query runs a trusted SQL string. Numbers are json.Number. SQL NULL is nil.
// This adapter has no parameter binding. Never interpolate untrusted input.
func (db DB) Query(ctx context.Context, sql string) ([]Result, error) {
	path, err := db.path()
	if err != nil {
		return nil, err
	}
	return db.run(ctx, sql, "exec", path, "--branch="+db.branch(), "--command-stdin")
}

// ErrTxClosed is returned when a Tx method is called after Commit or Rollback.
var ErrTxClosed = errors.New("pgarbor: transaction is closed")

// Conn is a persistent PostgreSQL wire-protocol session bound to a single branch.
// Repeated queries stay on the same TCP socket with no subprocess spawning per call.
type Conn struct {
	wire      *wireConn
	server    *Server
	branch    string
	closeOnce sync.Once
	closeErr  error
}

// Open starts a managed `pgarbor serve --port 0 --branch-routing` process and returns a persistent
// wire-protocol Conn targeting db's branch. Close stops both the connection and the managed server.
func (db DB) Open(ctx context.Context) (*Conn, error) {
	branch := db.branch()
	srv, err := db.StartServer(ctx, ServerOptions{
		Branch:     branch,
		NoRegistry: true,
	})
	if err != nil {
		return nil, err
	}
	branchURL, err := srv.BranchDSN(branch)
	if err != nil {
		_ = srv.Close()
		return nil, err
	}
	cfg, _, err := parsePostgresURL(branchURL)
	if err != nil {
		_ = srv.Close()
		return nil, err
	}
	wc, err := dialWireConn(ctx, cfg)
	if err != nil {
		_ = srv.Close()
		return nil, err
	}
	return &Conn{
		wire:   wc,
		server: srv,
		branch: branch,
	}, nil
}

// Connect opens a persistent wire-protocol Conn directly to an existing postgres:// URL without
// spawning a subprocess.
func Connect(ctx context.Context, rawURL string) (*Conn, error) {
	cfg, branch, err := parsePostgresURL(rawURL)
	if err != nil {
		return nil, err
	}
	wc, err := dialWireConn(ctx, cfg)
	if err != nil {
		return nil, err
	}
	return &Conn{
		wire:   wc,
		branch: branch,
	}, nil
}

// Branch returns the branch this connection is routed to (may be empty for direct URLs without a branch).
func (c *Conn) Branch() string { return c.branch }

// Query executes one or more SQL statements over the simple query protocol on the persistent wire connection.
func (c *Conn) Query(ctx context.Context, sql string) ([]Result, error) {
	raw, err := c.wire.simpleQuery(ctx, sql)
	if err != nil {
		return nil, err
	}
	out := make([]Result, len(raw))
	for i, wr := range raw {
		out[i] = wr.toResult()
	}
	return out, nil
}

// QueryParams executes a parameterized SQL statement using the extended query protocol ($1..$N).
func (c *Conn) QueryParams(ctx context.Context, sql string, args ...any) ([]Result, error) {
	wr, err := c.wire.extendedQuery(ctx, sql, args)
	if err != nil {
		return nil, err
	}
	return []Result{wr.toResult()}, nil
}

// Exec executes SQL on the persistent wire connection and returns the final statement Result.
// When args are empty, simple query protocol is used so multi-statement DDL/DML works.
func (c *Conn) Exec(ctx context.Context, sql string, args ...any) (Result, error) {
	if len(args) == 0 {
		results, err := c.Query(ctx, sql)
		if err != nil {
			return Result{}, err
		}
		if len(results) == 0 {
			return Result{}, nil
		}
		return results[len(results)-1], nil
	}
	wr, err := c.wire.extendedQuery(ctx, sql, args)
	if err != nil {
		return Result{}, err
	}
	return wr.toResult(), nil
}

// Begin starts a transaction on the persistent wire connection.
func (c *Conn) Begin(ctx context.Context) (*Tx, error) {
	if _, err := c.wire.simpleQuery(ctx, "BEGIN"); err != nil {
		return nil, err
	}
	return &Tx{conn: c}, nil
}

// Close sends Terminate, closes the TCP connection, and shuts down the managed server if owned.
func (c *Conn) Close() error {
	c.closeOnce.Do(func() {
		wireErr := c.wire.close()
		var srvErr error
		if c.server != nil {
			srvErr = c.server.Close()
		}
		c.closeErr = errors.Join(wireErr, srvErr)
	})
	return c.closeErr
}

// Tx represents an active transaction on a persistent Conn.
type Tx struct {
	mu   sync.Mutex
	conn *Conn
	done bool
}

func (tx *Tx) ensureOpen() error {
	tx.mu.Lock()
	defer tx.mu.Unlock()
	if tx.done {
		return ErrTxClosed
	}
	return nil
}

// Query executes one or more SQL statements within the transaction.
func (tx *Tx) Query(ctx context.Context, sql string) ([]Result, error) {
	if err := tx.ensureOpen(); err != nil {
		return nil, err
	}
	return tx.conn.Query(ctx, sql)
}

// QueryParams executes a parameterized SQL statement within the transaction.
func (tx *Tx) QueryParams(ctx context.Context, sql string, args ...any) ([]Result, error) {
	if err := tx.ensureOpen(); err != nil {
		return nil, err
	}
	return tx.conn.QueryParams(ctx, sql, args...)
}

// Exec executes SQL within the transaction and returns the final statement Result.
func (tx *Tx) Exec(ctx context.Context, sql string, args ...any) (Result, error) {
	if err := tx.ensureOpen(); err != nil {
		return Result{}, err
	}
	return tx.conn.Exec(ctx, sql, args...)
}

// Commit commits the transaction.
func (tx *Tx) Commit(ctx context.Context) error {
	tx.mu.Lock()
	if tx.done {
		tx.mu.Unlock()
		return ErrTxClosed
	}
	tx.done = true
	tx.mu.Unlock()
	_, err := tx.conn.wire.simpleQuery(ctx, "COMMIT")
	return err
}

// Rollback aborts the transaction.
func (tx *Tx) Rollback(ctx context.Context) error {
	tx.mu.Lock()
	if tx.done {
		tx.mu.Unlock()
		return ErrTxClosed
	}
	tx.done = true
	tx.mu.Unlock()
	_, err := tx.conn.wire.simpleQuery(ctx, "ROLLBACK")
	return err
}

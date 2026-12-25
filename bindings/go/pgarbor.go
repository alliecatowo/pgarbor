// Package pgarbor runs a matching local PGArbor CLI. Each call opens a new
// process and session. Send an entire transaction in one Query call.
package pgarbor

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"os/exec"
	"path/filepath"
	"strings"
)

// DB identifies one database file. The zero value of Binary uses PATH.
type DB struct{ File, Branch, Binary string }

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
func (db DB) run(ctx context.Context, input string, args ...string) ([]Result, error) {
	bin := db.Binary
	if bin == "" {
		bin = "pgarbor"
	}
	cmd := exec.CommandContext(ctx, bin, append([]string{"--json"}, args...)...)
	cmd.Stdin = strings.NewReader(input)
	var stdout, stderr bytes.Buffer
	cmd.Stdout, cmd.Stderr = &stdout, &stderr
	err := cmd.Run()
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	if stdout.Len() == 0 && err != nil {
		stdout = stderr
	}
	var response report
	decoder := json.NewDecoder(&stdout)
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
	if name == "" || strings.HasPrefix(name, "-") {
		return DB{}, errors.New("pgarbor: invalid branch name")
	}
	_, err = db.run(ctx, "", "branch", "create", name, "--from="+db.branch(), "--db", path)
	if err != nil {
		return DB{}, err
	}
	db.Branch = name
	return db, nil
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

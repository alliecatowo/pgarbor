package pgarbor

import (
	"context"
	"database/sql"
	"errors"
	"fmt"
	"net/url"
	"strconv"
	"strings"
	"time"
)

// BranchConnOptions configures a branch-routed PostgreSQL connection string or *sql.DB session.
//
// In direct wire mode (BaseURL set), BuildPgxConnString preserves existing URL parameters and
// options while routing the session to Branch via `options=-c pgarbor.branch=<name>`.
// In managed local mode (BaseURL empty, File set), OpenBranchDB opens a *sql.DB through the
// built-in "pgarbor" database/sql driver backed by a shared refcounted `pgarbor serve` process.
type BranchConnOptions struct {
	// BaseURL is an existing postgres:// or postgresql:// connection URL for direct wire mode.
	BaseURL string
	// Branch selects the target PGArbor branch. Defaults to "main" in managed local mode;
	// required for BuildPgxConnString and direct OpenBranchDB calls.
	Branch string

	// File and Binary configure managed local `.pga` mode when BaseURL is empty.
	File              string
	Binary            string
	ReadOnly          bool
	DisableAutoBranch bool
	NoRegistry        bool
	Auth              string

	// Optional connection parameter overrides. Empty/zero values preserve BaseURL defaults.
	User           string
	Password       string
	SSLMode        string
	Options        string
	ConnectTimeout time.Duration
}

// BuildPgxConnString returns a PostgreSQL connection URL suitable for pgx, pgxpool, libpq, or the
// built-in "pgarbor" database/sql driver. Existing query parameters, userinfo, database path, and
// startup options are preserved while setting `options=-c pgarbor.branch=<branch>`.
//
// Note: the zero-dependency stdlib "pgarbor" wire driver supports sslmode disable/allow/prefer;
// for TLS modes (require/verify-ca/verify-full), pass the returned string directly to pgx/pgxpool.
func BuildPgxConnString(opts BranchConnOptions) (string, error) {
	raw := strings.TrimSpace(opts.BaseURL)
	if raw == "" {
		return "", errors.New("pgarbor: BaseURL must not be empty")
	}
	if err := validatePgxBranchName(opts.Branch); err != nil {
		return "", err
	}

	u, err := url.Parse(raw)
	if err != nil {
		return "", fmt.Errorf("pgarbor: invalid postgres URL: %w", err)
	}
	if u.Scheme != "postgres" && u.Scheme != "postgresql" {
		return "", fmt.Errorf("pgarbor: unsupported URL scheme %q", u.Scheme)
	}

	if opts.User != "" || opts.Password != "" {
		user := opts.User
		pass := opts.Password
		if u.User != nil {
			if user == "" {
				user = u.User.Username()
			}
			if pass == "" {
				pass, _ = u.User.Password()
			}
		}
		if pass != "" {
			u.User = url.UserPassword(user, pass)
		} else {
			u.User = url.User(user)
		}
	}

	q := u.Query()
	if opts.SSLMode != "" {
		q.Set("sslmode", opts.SSLMode)
	}
	if opts.ConnectTimeout > 0 {
		secs := int((opts.ConnectTimeout + time.Second - 1) / time.Second)
		q.Set("connect_timeout", strconv.Itoa(secs))
	}

	mergedOpts := mergeOptionsStrings(q.Get("options"), opts.Options)
	mergedOpts = setBranchOption(mergedOpts, opts.Branch)
	q.Set("options", mergedOpts)
	u.RawQuery = q.Encode()
	return u.String(), nil
}

// OpenBranchDB opens and pings a *sql.DB routed to opts.Branch using the built-in "pgarbor"
// database/sql wire driver (no pgx dependency required).
//
// When opts.BaseURL is set, it connects directly using BuildPgxConnString(opts).
// When opts.BaseURL is empty and opts.File is set, it opens a managed local server session
// routed to opts.Branch.
func OpenBranchDB(ctx context.Context, opts BranchConnOptions) (*sql.DB, error) {
	if ctx == nil {
		ctx = context.Background()
	}
	var dsn string
	var err error
	if strings.TrimSpace(opts.BaseURL) != "" {
		dsn, err = BuildPgxConnString(opts)
	} else {
		dsn, err = buildManagedBranchDSN(opts)
	}
	if err != nil {
		return nil, err
	}

	db, err := sql.Open("pgarbor", dsn)
	if err != nil {
		return nil, err
	}
	if err := db.PingContext(ctx); err != nil {
		_ = db.Close()
		return nil, err
	}
	return db, nil
}

// WithEphemeralBranch creates a unique scratch branch from base, opens a *sql.DB routed to that
// branch via OpenBranchDB, invokes fn, closes the *sql.DB, and always deletes the scratch branch
// (even if fn returns an error or panics).
func WithEphemeralBranch(ctx context.Context, base DB, fn func(ctx context.Context, db *sql.DB, branch string) error) error {
	if ctx == nil {
		ctx = context.Background()
	}
	if fn == nil {
		return errors.New("pgarbor: callback must not be nil")
	}
	return base.WithEphemeralBranch(ctx, func(br DB) error {
		sqlDB, err := OpenBranchDB(ctx, BranchConnOptions{
			File:       br.File,
			Binary:     br.Binary,
			Branch:     br.Branch,
			NoRegistry: true,
		})
		if err != nil {
			return err
		}
		// Close before returning so the managed server releases the file lock before Delete runs.
		defer sqlDB.Close()
		return fn(ctx, sqlDB, br.Branch)
	})
}

func buildManagedBranchDSN(opts BranchConnOptions) (string, error) {
	if strings.TrimSpace(opts.File) == "" {
		return "", errors.New("pgarbor: either BaseURL or File must be set")
	}
	branch := opts.Branch
	if branch == "" {
		branch = "main"
	}
	if err := validatePgxBranchName(branch); err != nil {
		return "", err
	}

	q := url.Values{}
	q.Set("branch", branch)
	if opts.Binary != "" {
		q.Set("binary", opts.Binary)
	}
	if opts.ReadOnly {
		q.Set("read_only", "true")
	}
	if opts.DisableAutoBranch {
		q.Set("auto_branch", "false")
	}
	if opts.NoRegistry {
		q.Set("no_registry", "true")
	}
	if opts.Auth != "" {
		q.Set("auth", opts.Auth)
	}
	if opts.User != "" {
		q.Set("user", opts.User)
	}
	if opts.Password != "" {
		q.Set("password", opts.Password)
	}
	if opts.ConnectTimeout > 0 {
		secs := int((opts.ConnectTimeout + time.Second - 1) / time.Second)
		q.Set("connect_timeout", strconv.Itoa(secs))
	}
	if opts.Options != "" {
		q.Set("options", opts.Options)
	}

	return opts.File + "?" + q.Encode(), nil
}

func validatePgxBranchName(branch string) error {
	if err := validateBranchName(branch); err != nil {
		return err
	}
	for _, r := range branch {
		if r < 0x20 || r == 0x7f {
			return fmt.Errorf("pgarbor: branch name %q contains control characters", branch)
		}
	}
	return nil
}

func mergeOptionsStrings(base, extra string) string {
	base = strings.TrimSpace(base)
	extra = strings.TrimSpace(extra)
	if base == "" {
		return extra
	}
	if extra == "" {
		return base
	}
	return base + " " + extra
}

// setBranchOption preserves existing libpq options while removing any prior pgarbor.branch
// setting and appending `-c pgarbor.branch=<branch>`.
func setBranchOption(existing, branch string) string {
	tokens := splitLibpqOptions(existing)
	kept := make([]string, 0, len(tokens)+2)
	for i := 0; i < len(tokens); i++ {
		tok := tokens[i]
		if (tok == "-c" || tok == "--") && i+1 < len(tokens) {
			next := tokens[i+1]
			if isPgarborBranchSetting(next) {
				i++
				continue
			}
			kept = append(kept, tok, next)
			i++
			continue
		}
		if strings.HasPrefix(tok, "-c") && isPgarborBranchSetting(strings.TrimPrefix(tok, "-c")) {
			continue
		}
		if strings.HasPrefix(tok, "--") && isPgarborBranchSetting(strings.TrimPrefix(tok, "--")) {
			continue
		}
		kept = append(kept, tok)
	}
	kept = append(kept, "-c", "pgarbor.branch="+escapeLibpqOptionValue(branch))
	return strings.Join(kept, " ")
}

func isPgarborBranchSetting(s string) bool {
	return strings.HasPrefix(strings.ToLower(s), "pgarbor.branch=")
}

func splitLibpqOptions(raw string) []string {
	var out []string
	var cur strings.Builder
	inToken := false
	escaped := false
	for _, r := range raw {
		if escaped {
			cur.WriteByte('\\')
			cur.WriteRune(r)
			escaped = false
			inToken = true
			continue
		}
		if r == '\\' {
			escaped = true
			inToken = true
			continue
		}
		if r == ' ' || r == '\t' || r == '\n' || r == '\r' {
			if inToken {
				out = append(out, cur.String())
				cur.Reset()
				inToken = false
			}
			continue
		}
		cur.WriteRune(r)
		inToken = true
	}
	if escaped {
		cur.WriteByte('\\')
	}
	if inToken {
		out = append(out, cur.String())
	}
	return out
}

func escapeLibpqOptionValue(v string) string {
	var b strings.Builder
	b.Grow(len(v))
	for _, r := range v {
		if r == ' ' || r == '\t' || r == '\\' {
			b.WriteByte('\\')
		}
		b.WriteRune(r)
	}
	return b.String()
}

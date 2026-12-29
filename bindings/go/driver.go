package pgarbor

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"errors"
	"fmt"
	"io"
	"net/url"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"
)

func init() {
	sql.Register("pgarbor", &pgarborDriver{})
}

type pgarborDriver struct{}

func (d *pgarborDriver) Open(name string) (driver.Conn, error) {
	c, err := d.OpenConnector(name)
	if err != nil {
		return nil, err
	}
	return c.Connect(context.Background())
}

func (d *pgarborDriver) OpenConnector(name string) (driver.Connector, error) {
	cfg, err := parseDriverDSN(name)
	if err != nil {
		return nil, err
	}
	return &pgarborConnector{drv: d, cfg: cfg}, nil
}

type driverConfig struct {
	direct    bool
	wire      wireDialConfig
	db        DB
	branch    string
	serverOpt ServerOptions
}

func parseDriverDSN(dsn string) (driverConfig, error) {
	if strings.TrimSpace(dsn) == "" {
		return driverConfig{}, errors.New("pgarbor: empty DSN")
	}
	if strings.HasPrefix(dsn, "postgres://") || strings.HasPrefix(dsn, "postgresql://") {
		wc, branch, err := parsePostgresURL(dsn)
		if err != nil {
			return driverConfig{}, err
		}
		return driverConfig{
			direct: true,
			wire:   wc,
			branch: branch,
		}, nil
	}

	var filePath string
	var query url.Values
	if strings.HasPrefix(dsn, "file://") {
		u, err := url.Parse(dsn)
		if err != nil {
			return driverConfig{}, fmt.Errorf("pgarbor: invalid file DSN: %w", err)
		}
		filePath = u.Path
		if u.Host != "" && u.Host != "localhost" {
			filePath = u.Host + filePath
		}
		query = u.Query()
	} else {
		rawPath, rawQuery, hasQuery := strings.Cut(dsn, "?")
		filePath = rawPath
		if hasQuery {
			var err error
			query, err = url.ParseQuery(rawQuery)
			if err != nil {
				return driverConfig{}, fmt.Errorf("pgarbor: invalid DSN query: %w", err)
			}
		} else {
			query = url.Values{}
		}
	}

	if filePath == "" {
		return driverConfig{}, errors.New("pgarbor: missing database file path in DSN")
	}

	branch := query.Get("branch")
	if branch == "" {
		branch = "main"
	}
	readOnly := parseBoolParam(query, "read_only") || parseBoolParam(query, "readonly")
	disableAutoBranch := false
	if v := query.Get("auto_branch"); v != "" {
		b, err := strconv.ParseBool(v)
		if err != nil {
			return driverConfig{}, fmt.Errorf("pgarbor: invalid auto_branch %q", v)
		}
		disableAutoBranch = !b
	}
	noRegistry := true
	if v := query.Get("no_registry"); v != "" {
		b, err := strconv.ParseBool(v)
		if err != nil {
			return driverConfig{}, fmt.Errorf("pgarbor: invalid no_registry %q", v)
		}
		noRegistry = b
	}

	user := query.Get("user")
	if user == "" {
		user = "postgres"
	}
	var connectTimeout time.Duration
	if ct := query.Get("connect_timeout"); ct != "" {
		secs, err := strconv.Atoi(ct)
		if err != nil || secs < 0 {
			return driverConfig{}, fmt.Errorf("pgarbor: invalid connect_timeout %q", ct)
		}
		connectTimeout = time.Duration(secs) * time.Second
	}

	return driverConfig{
		direct: false,
		db: DB{
			File:   filePath,
			Binary: query.Get("binary"),
		},
		branch: branch,
		serverOpt: ServerOptions{
			Branch:            "main",
			ReadOnly:          readOnly,
			DisableAutoBranch: disableAutoBranch,
			NoRegistry:        noRegistry,
			Auth:              query.Get("auth"),
		},
		wire: wireDialConfig{
			User:           user,
			Password:       query.Get("password"),
			SSLMode:        "disable",
			Options:        query.Get("options"),
			ConnectTimeout: connectTimeout,
		},
	}, nil
}

func parseBoolParam(q url.Values, key string) bool {
	v := q.Get(key)
	if v == "" {
		return false
	}
	b, err := strconv.ParseBool(v)
	return err == nil && b
}

type serverPoolKey struct {
	file              string
	binary            string
	readOnly          bool
	disableAutoBranch bool
	noRegistry        bool
	auth              string
}

type managedServer struct {
	key    serverPoolKey
	ready  chan struct{}
	server *Server
	err    error
	refs   int
}

var sharedServers = struct {
	mu      sync.Mutex
	entries map[serverPoolKey]*managedServer
}{
	entries: make(map[serverPoolKey]*managedServer),
}

func acquireManagedServer(ctx context.Context, db DB, opt ServerOptions) (*Server, func() error, error) {
	absFile := db.File
	if abs, err := filepath.Abs(db.File); err == nil {
		absFile = abs
	}
	key := serverPoolKey{
		file:              absFile,
		binary:            db.binary(),
		readOnly:          opt.ReadOnly,
		disableAutoBranch: opt.DisableAutoBranch,
		noRegistry:        opt.NoRegistry,
		auth:              opt.Auth,
	}

	sharedServers.mu.Lock()
	entry, exists := sharedServers.entries[key]
	if !exists {
		entry = &managedServer{
			key:   key,
			ready: make(chan struct{}),
			refs:  1,
		}
		sharedServers.entries[key] = entry
		sharedServers.mu.Unlock()

		srv, err := db.StartServer(ctx, opt)
		sharedServers.mu.Lock()
		entry.server = srv
		entry.err = err
		if err != nil {
			delete(sharedServers.entries, key)
		}
		close(entry.ready)
		sharedServers.mu.Unlock()
		if err != nil {
			return nil, nil, err
		}
	} else {
		entry.refs++
		sharedServers.mu.Unlock()

		select {
		case <-entry.ready:
		case <-ctx.Done():
			releaseManagedServer(entry)
			return nil, nil, ctx.Err()
		}
		if entry.err != nil {
			releaseManagedServer(entry)
			return nil, nil, entry.err
		}
	}

	var once sync.Once
	var relErr error
	release := func() error {
		once.Do(func() {
			relErr = releaseManagedServer(entry)
		})
		return relErr
	}
	return entry.server, release, nil
}

func releaseManagedServer(entry *managedServer) error {
	sharedServers.mu.Lock()
	entry.refs--
	var srv *Server
	if entry.refs <= 0 {
		if cur, ok := sharedServers.entries[entry.key]; ok && cur == entry {
			delete(sharedServers.entries, entry.key)
		}
		srv = entry.server
	}
	sharedServers.mu.Unlock()
	if srv != nil {
		return srv.Close()
	}
	return nil
}

type pgarborConnector struct {
	drv *pgarborDriver
	cfg driverConfig
}

func (c *pgarborConnector) Driver() driver.Driver {
	return c.drv
}

func (c *pgarborConnector) Connect(ctx context.Context) (driver.Conn, error) {
	if c.cfg.direct {
		wc, err := dialWireConn(ctx, c.cfg.wire)
		if err != nil {
			return nil, err
		}
		return &driverConn{wire: wc}, nil
	}

	srv, release, err := acquireManagedServer(ctx, c.cfg.db, c.cfg.serverOpt)
	if err != nil {
		return nil, err
	}
	dialCfg := c.cfg.wire
	branchURL, err := srv.BranchDSN(c.cfg.branch)
	if err != nil {
		_ = release()
		return nil, err
	}
	parsed, _, err := parsePostgresURL(branchURL)
	if err != nil {
		_ = release()
		return nil, err
	}
	dialCfg.Host = parsed.Host
	dialCfg.Port = parsed.Port
	dialCfg.Database = parsed.Database
	if dialCfg.User == "" {
		dialCfg.User = parsed.User
	}

	wc, err := dialWireConn(ctx, dialCfg)
	if err != nil {
		_ = release()
		return nil, err
	}
	return &driverConn{wire: wc, release: release}, nil
}

type driverConn struct {
	wire      *wireConn
	release   func() error
	closeOnce sync.Once
	closeErr  error
}

var (
	_ driver.Conn               = (*driverConn)(nil)
	_ driver.ConnPrepareContext = (*driverConn)(nil)
	_ driver.ConnBeginTx        = (*driverConn)(nil)
	_ driver.ExecerContext      = (*driverConn)(nil)
	_ driver.QueryerContext     = (*driverConn)(nil)
	_ driver.Pinger             = (*driverConn)(nil)
	_ driver.Validator          = (*driverConn)(nil)
)

func (c *driverConn) Close() error {
	c.closeOnce.Do(func() {
		wireErr := c.wire.close()
		var relErr error
		if c.release != nil {
			relErr = c.release()
		}
		c.closeErr = errors.Join(wireErr, relErr)
	})
	return c.closeErr
}

func (c *driverConn) IsValid() bool {
	return c.wire.isValid()
}

func (c *driverConn) Ping(ctx context.Context) error {
	if !c.wire.isValid() {
		return driver.ErrBadConn
	}
	if _, err := c.wire.simpleQuery(ctx, "SELECT 1"); err != nil {
		if !c.wire.isValid() {
			return driver.ErrBadConn
		}
		return err
	}
	return nil
}

func (c *driverConn) Begin() (driver.Tx, error) {
	return c.BeginTx(context.Background(), driver.TxOptions{})
}

func (c *driverConn) BeginTx(ctx context.Context, opts driver.TxOptions) (driver.Tx, error) {
	sqlStr, err := buildBeginSQL(opts)
	if err != nil {
		return nil, err
	}
	if _, err := c.wire.simpleQuery(ctx, sqlStr); err != nil {
		if !c.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return &driverTx{conn: c}, nil
}

func buildBeginSQL(opts driver.TxOptions) (string, error) {
	var parts []string
	parts = append(parts, "BEGIN")
	switch sql.IsolationLevel(opts.Isolation) {
	case sql.LevelDefault:
	case sql.LevelReadUncommitted:
		parts = append(parts, "ISOLATION LEVEL READ UNCOMMITTED")
	case sql.LevelReadCommitted:
		parts = append(parts, "ISOLATION LEVEL READ COMMITTED")
	case sql.LevelRepeatableRead:
		parts = append(parts, "ISOLATION LEVEL REPEATABLE READ")
	case sql.LevelSerializable:
		parts = append(parts, "ISOLATION LEVEL SERIALIZABLE")
	default:
		return "", fmt.Errorf("pgarbor: unsupported isolation level %d", opts.Isolation)
	}
	if opts.ReadOnly {
		parts = append(parts, "READ ONLY")
	}
	return strings.Join(parts, " "), nil
}

func (c *driverConn) Prepare(query string) (driver.Stmt, error) {
	return c.PrepareContext(context.Background(), query)
}

func (c *driverConn) PrepareContext(ctx context.Context, query string) (driver.Stmt, error) {
	ps, err := c.wire.prepare(ctx, query)
	if err != nil {
		if !c.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return &driverStmt{conn: c, ps: ps}, nil
}

func (c *driverConn) ExecContext(ctx context.Context, query string, args []driver.NamedValue) (driver.Result, error) {
	if len(args) == 0 {
		results, err := c.wire.simpleQuery(ctx, query)
		if err != nil {
			if !c.wire.isValid() {
				return nil, driver.ErrBadConn
			}
			return nil, err
		}
		var tag string
		if len(results) > 0 {
			tag = results[len(results)-1].Tag
		}
		return driverResult{tag: tag}, nil
	}
	values, err := namedValuesToAny(args)
	if err != nil {
		return nil, err
	}
	res, err := c.wire.extendedQuery(ctx, query, values)
	if err != nil {
		if !c.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return driverResult{tag: res.Tag}, nil
}

func (c *driverConn) QueryContext(ctx context.Context, query string, args []driver.NamedValue) (driver.Rows, error) {
	if len(args) == 0 {
		results, err := c.wire.simpleQuery(ctx, query)
		if err != nil {
			if !c.wire.isValid() {
				return nil, driver.ErrBadConn
			}
			return nil, err
		}
		if len(results) == 0 {
			return &driverRows{}, nil
		}
		// Pick the last result that has columns, or the final result.
		picked := results[len(results)-1]
		for i := len(results) - 1; i >= 0; i-- {
			if len(results[i].Columns) > 0 {
				picked = results[i]
				break
			}
		}
		return &driverRows{res: picked}, nil
	}
	values, err := namedValuesToAny(args)
	if err != nil {
		return nil, err
	}
	res, err := c.wire.extendedQuery(ctx, query, values)
	if err != nil {
		if !c.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return &driverRows{res: res}, nil
}

func namedValuesToAny(args []driver.NamedValue) ([]any, error) {
	out := make([]any, len(args))
	for _, a := range args {
		if a.Name != "" {
			return nil, fmt.Errorf("pgarbor: named parameters (%q) are not supported; use $1..$N", a.Name)
		}
		if a.Ordinal < 1 || a.Ordinal > len(args) {
			return nil, fmt.Errorf("pgarbor: invalid parameter ordinal %d", a.Ordinal)
		}
		out[a.Ordinal-1] = a.Value
	}
	return out, nil
}

func driverValuesToAny(args []driver.Value) []any {
	out := make([]any, len(args))
	for i, a := range args {
		out[i] = a
	}
	return out
}

type driverTx struct {
	conn *driverConn
	done bool
}

func (tx *driverTx) Commit() error {
	if tx.done {
		return sql.ErrTxDone
	}
	tx.done = true
	_, err := tx.conn.wire.simpleQuery(context.Background(), "COMMIT")
	if err != nil && !tx.conn.wire.isValid() {
		return driver.ErrBadConn
	}
	return err
}

func (tx *driverTx) Rollback() error {
	if tx.done {
		return sql.ErrTxDone
	}
	tx.done = true
	_, err := tx.conn.wire.simpleQuery(context.Background(), "ROLLBACK")
	if err != nil && !tx.conn.wire.isValid() {
		return driver.ErrBadConn
	}
	return err
}

type driverStmt struct {
	conn   *driverConn
	ps     *wirePrepared
	closed bool
}

var (
	_ driver.Stmt             = (*driverStmt)(nil)
	_ driver.StmtExecContext  = (*driverStmt)(nil)
	_ driver.StmtQueryContext = (*driverStmt)(nil)
)

func (s *driverStmt) Close() error {
	if s.closed {
		return nil
	}
	s.closed = true
	return s.conn.wire.closePrepared(context.Background(), s.ps.name)
}

func (s *driverStmt) NumInput() int {
	return len(s.ps.paramOIDs)
}

func (s *driverStmt) Exec(args []driver.Value) (driver.Result, error) {
	res, err := s.conn.wire.execPrepared(context.Background(), s.ps, driverValuesToAny(args))
	if err != nil {
		if !s.conn.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return driverResult{tag: res.Tag}, nil
}

func (s *driverStmt) ExecContext(ctx context.Context, args []driver.NamedValue) (driver.Result, error) {
	values, err := namedValuesToAny(args)
	if err != nil {
		return nil, err
	}
	res, err := s.conn.wire.execPrepared(ctx, s.ps, values)
	if err != nil {
		if !s.conn.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return driverResult{tag: res.Tag}, nil
}

func (s *driverStmt) Query(args []driver.Value) (driver.Rows, error) {
	res, err := s.conn.wire.execPrepared(context.Background(), s.ps, driverValuesToAny(args))
	if err != nil {
		if !s.conn.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return &driverRows{res: res}, nil
}

func (s *driverStmt) QueryContext(ctx context.Context, args []driver.NamedValue) (driver.Rows, error) {
	values, err := namedValuesToAny(args)
	if err != nil {
		return nil, err
	}
	res, err := s.conn.wire.execPrepared(ctx, s.ps, values)
	if err != nil {
		if !s.conn.wire.isValid() {
			return nil, driver.ErrBadConn
		}
		return nil, err
	}
	return &driverRows{res: res}, nil
}

type driverResult struct {
	tag string
}

func (r driverResult) LastInsertId() (int64, error) {
	return 0, errors.New("pgarbor: LastInsertId is not supported by PostgreSQL; use RETURNING")
}

func (r driverResult) RowsAffected() (int64, error) {
	if n, ok := parseCommandTagRowsAffected(r.tag); ok {
		return n, nil
	}
	return 0, nil
}

type driverRows struct {
	res wireResult
	idx int
}

func (r *driverRows) Columns() []string {
	cols := make([]string, len(r.res.Columns))
	for i, c := range r.res.Columns {
		cols[i] = c.Name
	}
	return cols
}

func (r *driverRows) Close() error {
	return nil
}

func (r *driverRows) Next(dest []driver.Value) error {
	if r.idx >= len(r.res.Rows) {
		return io.EOF
	}
	row := r.res.Rows[r.idx]
	r.idx++
	for i := range dest {
		if i >= len(row) {
			dest[i] = nil
			continue
		}
		var oid uint32
		if i < len(r.res.Columns) {
			oid = r.res.Columns[i].TypeOID
		}
		dest[i] = decodeWireValueForDriver(row[i], oid)
	}
	return nil
}

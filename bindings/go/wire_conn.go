package pgarbor

import (
	"bufio"
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/md5"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"net"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"time"
)

const pgProtocolVersion3 = 196608 // (3 << 16) | 0

// PostgreSQL backend authentication codes.
const (
	authOK                = 0
	authCleartextPassword = 3
	authMD5Password       = 5
	authSASL              = 10
	authSASLContinue      = 11
	authSASLFinal         = 12
)

// Common PostgreSQL type OIDs.
const (
	oidBool        uint32 = 16
	oidBytea       uint32 = 17
	oidInt8        uint32 = 20
	oidInt2        uint32 = 21
	oidInt4        uint32 = 23
	oidText        uint32 = 25
	oidFloat4      uint32 = 700
	oidFloat8      uint32 = 701
	oidVarchar     uint32 = 1043
	oidDate        uint32 = 1082
	oidTimestamp   uint32 = 1114
	oidTimestamptz uint32 = 1184
	oidNumeric     uint32 = 1700
)

// PGError represents a structured PostgreSQL ErrorResponse message from the wire protocol.
type PGError struct {
	Severity string
	Code     string
	Message  string
	Detail   string
	Hint     string
}

func (e *PGError) Error() string {
	if e.Code == "" {
		if e.Severity != "" {
			return e.Severity + ": " + e.Message
		}
		return e.Message
	}
	return e.Code + ": " + e.Message
}

// Unwrap exposes PGError as *Error so errors.As works with both *PGError and *Error.
func (e *PGError) Unwrap() error {
	return &Error{
		SQLState: e.Code,
		Message:  e.Message,
		Detail:   e.Detail,
		Hint:     e.Hint,
	}
}

type wireDialConfig struct {
	Host           string
	Port           string
	User           string
	Password       string
	Database       string
	SSLMode        string
	Options        string
	ConnectTimeout time.Duration
}

type wireColumn struct {
	Name    string
	TypeOID uint32
	Format  int16
}

type wireResult struct {
	Tag     string
	Columns []wireColumn
	Rows    [][][]byte // raw text values; nil element means SQL NULL
}

type wirePrepared struct {
	name      string
	paramOIDs []uint32
	columns   []wireColumn
}

type wireConn struct {
	mu       sync.Mutex
	conn     net.Conn
	br       *bufio.Reader
	txStatus byte
	params   map[string]string
	pid      int32
	secret   int32
	closed   bool
	broken   bool
	stmtSeq  atomic.Uint64
	branch   string
}

func parsePostgresURL(rawURL string) (wireDialConfig, string, error) {
	u, err := url.Parse(rawURL)
	if err != nil {
		return wireDialConfig{}, "", fmt.Errorf("pgarbor: invalid postgres URL: %w", err)
	}
	if u.Scheme != "postgres" && u.Scheme != "postgresql" {
		return wireDialConfig{}, "", fmt.Errorf("pgarbor: unsupported URL scheme %q", u.Scheme)
	}

	host := u.Hostname()
	if host == "" {
		host = "127.0.0.1"
	}
	port := u.Port()
	if port == "" {
		port = "5432"
	}

	user := "postgres"
	var password string
	if u.User != nil {
		if u.User.Username() != "" {
			user = u.User.Username()
		}
		password, _ = u.User.Password()
	}

	dbName := "postgres"
	if trimmed := strings.TrimPrefix(u.Path, "/"); trimmed != "" {
		unescaped, err := url.PathUnescape(trimmed)
		if err != nil {
			return wireDialConfig{}, "", fmt.Errorf("pgarbor: invalid database path: %w", err)
		}
		dbName = unescaped
	}

	q := u.Query()
	sslMode := strings.ToLower(q.Get("sslmode"))
	if sslMode == "" {
		sslMode = "disable"
	}
	if sslMode != "disable" && sslMode != "allow" && sslMode != "prefer" {
		return wireDialConfig{}, "", fmt.Errorf("pgarbor: unsupported sslmode %q in stdlib wire client", sslMode)
	}

	var branch string
	if at := strings.LastIndexByte(dbName, '@'); at >= 0 && at+1 < len(dbName) {
		branch = dbName[at+1:]
	}
	if qBranch := q.Get("branch"); qBranch != "" {
		baseDB := dbName
		if at := strings.LastIndexByte(dbName, '@'); at >= 0 {
			baseDB = dbName[:at]
		}
		if baseDB == "" {
			baseDB = "postgres"
		}
		dbName = baseDB + "@" + qBranch
		branch = qBranch
	}

	var connectTimeout time.Duration
	if ct := q.Get("connect_timeout"); ct != "" {
		secs, err := strconv.Atoi(ct)
		if err != nil || secs < 0 {
			return wireDialConfig{}, "", fmt.Errorf("pgarbor: invalid connect_timeout %q", ct)
		}
		connectTimeout = time.Duration(secs) * time.Second
	}

	cfg := wireDialConfig{
		Host:           host,
		Port:           port,
		User:           user,
		Password:       password,
		Database:       dbName,
		SSLMode:        sslMode,
		Options:        q.Get("options"),
		ConnectTimeout: connectTimeout,
	}
	return cfg, branch, nil
}

func dialWireConn(ctx context.Context, cfg wireDialConfig) (*wireConn, error) {
	if cfg.Host == "" {
		cfg.Host = "127.0.0.1"
	}
	if cfg.Port == "" {
		cfg.Port = "5432"
	}
	if cfg.User == "" {
		cfg.User = "postgres"
	}
	if cfg.Database == "" {
		cfg.Database = "postgres"
	}

	dialer := net.Dialer{}
	if cfg.ConnectTimeout > 0 {
		dialer.Timeout = cfg.ConnectTimeout
	}
	addr := net.JoinHostPort(cfg.Host, cfg.Port)
	nc, err := dialer.DialContext(ctx, "tcp", addr)
	if err != nil {
		return nil, fmt.Errorf("pgarbor: dial %s: %w", addr, err)
	}
	if tcp, ok := nc.(*net.TCPConn); ok {
		_ = tcp.SetNoDelay(true)
	}

	wc := &wireConn{
		conn:     nc,
		br:       bufio.NewReaderSize(nc, 32*1024),
		txStatus: 'I',
		params:   make(map[string]string),
	}
	if at := strings.LastIndexByte(cfg.Database, '@'); at >= 0 && at+1 < len(cfg.Database) {
		wc.branch = cfg.Database[at+1:]
	}

	stopCancel := wc.watchContext(ctx)
	defer stopCancel()

	if err := wc.startup(cfg); err != nil {
		_ = nc.Close()
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		return nil, err
	}
	return wc, nil
}

// watchContext sets socket deadlines for ctx and interrupts blocked reads if ctx is canceled.
// Call the returned stop function before returning.
func (wc *wireConn) watchContext(ctx context.Context) func() {
	if ctx == nil || ctx.Done() == nil {
		return func() {}
	}
	if dl, ok := ctx.Deadline(); ok {
		_ = wc.conn.SetDeadline(dl)
	}
	done := make(chan struct{})
	exited := make(chan struct{})
	go func() {
		defer close(exited)
		select {
		case <-ctx.Done():
			_ = wc.conn.SetDeadline(time.Now())
		case <-done:
		}
	}()
	return func() {
		close(done)
		<-exited
		_ = wc.conn.SetDeadline(time.Time{})
	}
}

func (wc *wireConn) startup(cfg wireDialConfig) error {
	var body bytes.Buffer
	writeInt32(&body, pgProtocolVersion3)
	writeCString(&body, "user")
	writeCString(&body, cfg.User)
	writeCString(&body, "database")
	writeCString(&body, cfg.Database)
	writeCString(&body, "client_encoding")
	writeCString(&body, "UTF8")
	if cfg.Options != "" {
		writeCString(&body, "options")
		writeCString(&body, cfg.Options)
	}
	body.WriteByte(0)

	var pkt bytes.Buffer
	writeInt32(&pkt, int32(body.Len()+4))
	pkt.Write(body.Bytes())
	if _, err := wc.conn.Write(pkt.Bytes()); err != nil {
		return fmt.Errorf("pgarbor: send startup: %w", err)
	}

	var scram *scramClient
	for {
		msgType, msgBody, err := wc.readMessage()
		if err != nil {
			return err
		}
		switch msgType {
		case 'R':
			if len(msgBody) < 4 {
				return errors.New("pgarbor: short authentication message")
			}
			code := int32(binary.BigEndian.Uint32(msgBody[:4]))
			rest := msgBody[4:]
			switch code {
			case authOK:
				// Continue reading ParameterStatus / BackendKeyData until ReadyForQuery.
			case authCleartextPassword:
				if err := wc.writeMsg('p', append([]byte(cfg.Password), 0)); err != nil {
					return err
				}
			case authMD5Password:
				if len(rest) != 4 {
					return errors.New("pgarbor: invalid md5 salt length")
				}
				resp := md5AuthPassword(cfg.User, cfg.Password, rest)
				if err := wc.writeMsg('p', append([]byte(resp), 0)); err != nil {
					return err
				}
			case authSASL:
				mechs, err := readCStringList(rest)
				if err != nil {
					return err
				}
				supported := false
				for _, m := range mechs {
					if m == "SCRAM-SHA-256" {
						supported = true
						break
					}
				}
				if !supported {
					return fmt.Errorf("pgarbor: unsupported SASL mechanisms: %v", mechs)
				}
				scram, err = newScramClient(cfg.Password)
				if err != nil {
					return err
				}
				first := scram.clientFirst()
				var p bytes.Buffer
				writeCString(&p, "SCRAM-SHA-256")
				writeInt32(&p, int32(len(first)))
				p.WriteString(first)
				if err := wc.writeMsg('p', p.Bytes()); err != nil {
					return err
				}
			case authSASLContinue:
				if scram == nil {
					return errors.New("pgarbor: unexpected SASL continuation")
				}
				finalMsg, err := scram.clientFinal(string(rest))
				if err != nil {
					return err
				}
				if err := wc.writeMsg('p', []byte(finalMsg)); err != nil {
					return err
				}
			case authSASLFinal:
				if scram == nil {
					return errors.New("pgarbor: unexpected SASL final")
				}
				if err := scram.verifyServerFinal(string(rest)); err != nil {
					return err
				}
			default:
				return fmt.Errorf("pgarbor: unsupported authentication method %d", code)
			}
		case 'S':
			k, v, ok := parseParamStatus(msgBody)
			if ok {
				wc.params[k] = v
			}
		case 'K':
			if len(msgBody) >= 8 {
				wc.pid = int32(binary.BigEndian.Uint32(msgBody[:4]))
				wc.secret = int32(binary.BigEndian.Uint32(msgBody[4:8]))
			}
		case 'N':
			// NoticeResponse ignored during startup.
		case 'E':
			return parsePGError(msgBody)
		case 'Z':
			if len(msgBody) >= 1 {
				wc.txStatus = msgBody[0]
			}
			return nil
		default:
			return fmt.Errorf("pgarbor: unexpected startup message %q", msgType)
		}
	}
}

func (wc *wireConn) readMessage() (byte, []byte, error) {
	var hdr [5]byte
	if _, err := io.ReadFull(wc.br, hdr[:]); err != nil {
		wc.broken = true
		return 0, nil, err
	}
	msgType := hdr[0]
	length := int(binary.BigEndian.Uint32(hdr[1:5]))
	if length < 4 {
		wc.broken = true
		return 0, nil, fmt.Errorf("pgarbor: invalid message length %d", length)
	}
	body := make([]byte, length-4)
	if len(body) > 0 {
		if _, err := io.ReadFull(wc.br, body); err != nil {
			wc.broken = true
			return 0, nil, err
		}
	}
	return msgType, body, nil
}

func (wc *wireConn) writeMsg(msgType byte, body []byte) error {
	var hdr [5]byte
	hdr[0] = msgType
	binary.BigEndian.PutUint32(hdr[1:5], uint32(len(body)+4))
	if _, err := wc.conn.Write(hdr[:]); err != nil {
		wc.broken = true
		return err
	}
	if len(body) > 0 {
		if _, err := wc.conn.Write(body); err != nil {
			wc.broken = true
			return err
		}
	}
	return nil
}

func (wc *wireConn) writeRaw(buf []byte) error {
	if _, err := wc.conn.Write(buf); err != nil {
		wc.broken = true
		return err
	}
	return nil
}

func appendMsg(dst *bytes.Buffer, msgType byte, body []byte) {
	dst.WriteByte(msgType)
	writeInt32(dst, int32(len(body)+4))
	dst.Write(body)
}

func (wc *wireConn) close() error {
	wc.mu.Lock()
	defer wc.mu.Unlock()
	if wc.closed {
		return nil
	}
	wc.closed = true
	if !wc.broken {
		_ = wc.conn.SetWriteDeadline(time.Now().Add(2 * time.Second))
		_ = wc.writeMsg('X', nil)
	}
	return wc.conn.Close()
}

func (wc *wireConn) isValid() bool {
	wc.mu.Lock()
	defer wc.mu.Unlock()
	return !wc.closed && !wc.broken
}

func (wc *wireConn) simpleQuery(ctx context.Context, sql string) ([]wireResult, error) {
	wc.mu.Lock()
	defer wc.mu.Unlock()
	if wc.closed {
		return nil, errors.New("pgarbor: connection is closed")
	}
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	stop := wc.watchContext(ctx)
	defer stop()

	if err := wc.writeMsg('Q', append([]byte(sql), 0)); err != nil {
		if ctx.Err() != nil {
			wc.broken = true
			return nil, ctx.Err()
		}
		return nil, err
	}

	var results []wireResult
	var cur *wireResult
	var queryErr error

	for {
		msgType, body, err := wc.readMessage()
		if err != nil {
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			return nil, err
		}
		switch msgType {
		case 'T':
			cols, err := parseRowDescription(body)
			if err != nil {
				wc.broken = true
				return nil, err
			}
			cur = &wireResult{Columns: cols}
		case 'D':
			row, err := parseDataRow(body)
			if err != nil {
				wc.broken = true
				return nil, err
			}
			if cur == nil {
				cur = &wireResult{}
			}
			cur.Rows = append(cur.Rows, row)
		case 'C':
			tag := readCStringPrefix(body)
			if cur == nil {
				results = append(results, wireResult{Tag: tag})
			} else {
				cur.Tag = tag
				results = append(results, *cur)
				cur = nil
			}
		case 'I':
			results = append(results, wireResult{})
		case 'E':
			pgErr := parsePGError(body)
			if queryErr == nil {
				queryErr = pgErr
			}
		case 'N':
			// NoticeResponse ignored.
		case 'S':
			if k, v, ok := parseParamStatus(body); ok {
				wc.params[k] = v
			}
		case 'Z':
			if len(body) >= 1 {
				wc.txStatus = body[0]
			}
			if queryErr != nil {
				return nil, queryErr
			}
			return results, nil
		}
	}
}

func (wc *wireConn) prepare(ctx context.Context, sql string) (*wirePrepared, error) {
	wc.mu.Lock()
	defer wc.mu.Unlock()
	if wc.closed {
		return nil, errors.New("pgarbor: connection is closed")
	}
	if ctx.Err() != nil {
		return nil, ctx.Err()
	}
	stop := wc.watchContext(ctx)
	defer stop()

	name := fmt.Sprintf("pgarbor_stmt_%d", wc.stmtSeq.Add(1))
	var out bytes.Buffer
	appendParse(&out, name, sql, nil)
	appendDescribe(&out, 'S', name)
	appendMsg(&out, 'S', nil) // Sync
	if err := wc.writeRaw(out.Bytes()); err != nil {
		if ctx.Err() != nil {
			wc.broken = true
			return nil, ctx.Err()
		}
		return nil, err
	}

	ps := &wirePrepared{name: name}
	var prepErr error
	for {
		msgType, body, err := wc.readMessage()
		if err != nil {
			if ctx.Err() != nil {
				return nil, ctx.Err()
			}
			return nil, err
		}
		switch msgType {
		case '1': // ParseComplete
		case 't': // ParameterDescription
			oids, err := parseParameterDescription(body)
			if err != nil {
				wc.broken = true
				return nil, err
			}
			ps.paramOIDs = oids
		case 'T': // RowDescription
			cols, err := parseRowDescription(body)
			if err != nil {
				wc.broken = true
				return nil, err
			}
			ps.columns = cols
		case 'n': // NoData
		case 'E':
			if prepErr == nil {
				prepErr = parsePGError(body)
			}
		case 'N':
		case 'S':
			if k, v, ok := parseParamStatus(body); ok {
				wc.params[k] = v
			}
		case 'Z':
			if len(body) >= 1 {
				wc.txStatus = body[0]
			}
			if prepErr != nil {
				return nil, prepErr
			}
			return ps, nil
		}
	}
}

func (wc *wireConn) closePrepared(ctx context.Context, name string) error {
	wc.mu.Lock()
	defer wc.mu.Unlock()
	if wc.closed || wc.broken {
		return nil
	}
	stop := wc.watchContext(ctx)
	defer stop()

	var closeBody bytes.Buffer
	closeBody.WriteByte('S')
	writeCString(&closeBody, name)

	var out bytes.Buffer
	appendMsg(&out, 'C', closeBody.Bytes())
	appendMsg(&out, 'S', nil) // Sync
	if err := wc.writeRaw(out.Bytes()); err != nil {
		return err
	}
	var closeErr error
	for {
		msgType, body, err := wc.readMessage()
		if err != nil {
			return err
		}
		switch msgType {
		case '3': // CloseComplete
		case 'E':
			if closeErr == nil {
				closeErr = parsePGError(body)
			}
		case 'N':
		case 'S':
			if k, v, ok := parseParamStatus(body); ok {
				wc.params[k] = v
			}
		case 'Z':
			if len(body) >= 1 {
				wc.txStatus = body[0]
			}
			return closeErr
		}
	}
}

func (wc *wireConn) execPrepared(ctx context.Context, ps *wirePrepared, args []any) (wireResult, error) {
	wc.mu.Lock()
	defer wc.mu.Unlock()
	if wc.closed {
		return wireResult{}, errors.New("pgarbor: connection is closed")
	}
	if ctx.Err() != nil {
		return wireResult{}, ctx.Err()
	}
	paramFormats, encoded, err := encodeParams(args, ps.paramOIDs)
	if err != nil {
		return wireResult{}, err
	}
	stop := wc.watchContext(ctx)
	defer stop()

	var out bytes.Buffer
	appendBind(&out, "", ps.name, paramFormats, encoded)
	appendExecute(&out, "", 0)
	appendMsg(&out, 'S', nil) // Sync
	if err := wc.writeRaw(out.Bytes()); err != nil {
		if ctx.Err() != nil {
			wc.broken = true
			return wireResult{}, ctx.Err()
		}
		return wireResult{}, err
	}

	res := wireResult{Columns: ps.columns}
	return wc.readExtendedResponse(ctx, res)
}

func (wc *wireConn) extendedQuery(ctx context.Context, sql string, args []any) (wireResult, error) {
	wc.mu.Lock()
	defer wc.mu.Unlock()
	if wc.closed {
		return wireResult{}, errors.New("pgarbor: connection is closed")
	}
	if ctx.Err() != nil {
		return wireResult{}, ctx.Err()
	}
	paramFormats, encoded, err := encodeParams(args, nil)
	if err != nil {
		return wireResult{}, err
	}
	stop := wc.watchContext(ctx)
	defer stop()

	var out bytes.Buffer
	appendParse(&out, "", sql, nil)
	appendBind(&out, "", "", paramFormats, encoded)
	appendDescribe(&out, 'P', "")
	appendExecute(&out, "", 0)
	appendMsg(&out, 'S', nil) // Sync
	if err := wc.writeRaw(out.Bytes()); err != nil {
		if ctx.Err() != nil {
			wc.broken = true
			return wireResult{}, ctx.Err()
		}
		return wireResult{}, err
	}

	return wc.readExtendedResponse(ctx, wireResult{})
}

func (wc *wireConn) readExtendedResponse(ctx context.Context, res wireResult) (wireResult, error) {
	var queryErr error
	for {
		msgType, body, err := wc.readMessage()
		if err != nil {
			if ctx.Err() != nil {
				return wireResult{}, ctx.Err()
			}
			return wireResult{}, err
		}
		switch msgType {
		case '1', '2', '3', 'n', 't', 's':
			// ParseComplete, BindComplete, CloseComplete, NoData, ParameterDescription, PortalSuspended.
		case 'T':
			cols, err := parseRowDescription(body)
			if err != nil {
				wc.broken = true
				return wireResult{}, err
			}
			res.Columns = cols
		case 'D':
			row, err := parseDataRow(body)
			if err != nil {
				wc.broken = true
				return wireResult{}, err
			}
			res.Rows = append(res.Rows, row)
		case 'C':
			res.Tag = readCStringPrefix(body)
		case 'I':
			// EmptyQueryResponse.
		case 'E':
			if queryErr == nil {
				queryErr = parsePGError(body)
			}
		case 'N':
		case 'S':
			if k, v, ok := parseParamStatus(body); ok {
				wc.params[k] = v
			}
		case 'Z':
			if len(body) >= 1 {
				wc.txStatus = body[0]
			}
			if queryErr != nil {
				return wireResult{}, queryErr
			}
			return res, nil
		}
	}
}

func appendParse(dst *bytes.Buffer, name, sql string, paramOIDs []uint32) {
	var body bytes.Buffer
	writeCString(&body, name)
	writeCString(&body, sql)
	writeInt16(&body, int16(len(paramOIDs)))
	for _, oid := range paramOIDs {
		writeInt32(&body, int32(oid))
	}
	appendMsg(dst, 'P', body.Bytes())
}

func appendBind(dst *bytes.Buffer, portal, stmt string, paramFormats []int16, params [][]byte) {
	var body bytes.Buffer
	writeCString(&body, portal)
	writeCString(&body, stmt)
	writeInt16(&body, int16(len(paramFormats)))
	for _, f := range paramFormats {
		writeInt16(&body, f)
	}
	writeInt16(&body, int16(len(params)))
	for _, p := range params {
		if p == nil {
			writeInt32(&body, -1)
		} else {
			writeInt32(&body, int32(len(p)))
			body.Write(p)
		}
	}
	// Request all result columns in text format (0).
	writeInt16(&body, 0)
	appendMsg(dst, 'B', body.Bytes())
}

func appendDescribe(dst *bytes.Buffer, kind byte, name string) {
	var body bytes.Buffer
	body.WriteByte(kind)
	writeCString(&body, name)
	appendMsg(dst, 'D', body.Bytes())
}

func appendExecute(dst *bytes.Buffer, portal string, maxRows int32) {
	var body bytes.Buffer
	writeCString(&body, portal)
	writeInt32(&body, maxRows)
	appendMsg(dst, 'E', body.Bytes())
}

func encodeParams(args []any, paramOIDs []uint32) ([]int16, [][]byte, error) {
	if len(args) == 0 {
		return nil, nil, nil
	}
	encoded := make([][]byte, len(args))
	var formats []int16
	hasBinary := false

	for i, arg := range args {
		if arg == nil {
			encoded[i] = nil
			continue
		}
		switch v := arg.(type) {
		case bool:
			if v {
				encoded[i] = []byte("t")
			} else {
				encoded[i] = []byte("f")
			}
		case int:
			encoded[i] = []byte(strconv.FormatInt(int64(v), 10))
		case int8:
			encoded[i] = []byte(strconv.FormatInt(int64(v), 10))
		case int16:
			encoded[i] = []byte(strconv.FormatInt(int64(v), 10))
		case int32:
			encoded[i] = []byte(strconv.FormatInt(int64(v), 10))
		case int64:
			encoded[i] = []byte(strconv.FormatInt(v, 10))
		case uint:
			encoded[i] = []byte(strconv.FormatUint(uint64(v), 10))
		case uint8:
			encoded[i] = []byte(strconv.FormatUint(uint64(v), 10))
		case uint16:
			encoded[i] = []byte(strconv.FormatUint(uint64(v), 10))
		case uint32:
			encoded[i] = []byte(strconv.FormatUint(uint64(v), 10))
		case uint64:
			encoded[i] = []byte(strconv.FormatUint(v, 10))
		case float32:
			encoded[i] = []byte(formatFloat(float64(v), 32))
		case float64:
			encoded[i] = []byte(formatFloat(v, 64))
		case string:
			encoded[i] = []byte(v)
		case json.Number:
			encoded[i] = []byte(v.String())
		case time.Time:
			encoded[i] = []byte(v.Format(time.RFC3339Nano))
		case []byte:
			if i < len(paramOIDs) && paramOIDs[i] == oidBytea {
				encoded[i] = []byte("\\x" + hex.EncodeToString(v))
			} else {
				// Use binary format for raw bytes when OID is unknown so both bytea and text work.
				hasBinary = true
				if formats == nil {
					formats = make([]int16, len(args))
				}
				formats[i] = 1
				encoded[i] = v
			}
		default:
			encoded[i] = []byte(fmt.Sprint(v))
		}
	}
	if !hasBinary {
		return nil, encoded, nil
	}
	return formats, encoded, nil
}

func formatFloat(v float64, bitSize int) string {
	switch {
	case math.IsNaN(v):
		return "NaN"
	case math.IsInf(v, 1):
		return "Infinity"
	case math.IsInf(v, -1):
		return "-Infinity"
	default:
		return strconv.FormatFloat(v, 'g', -1, bitSize)
	}
}

func parseParameterDescription(body []byte) ([]uint32, error) {
	if len(body) < 2 {
		return nil, errors.New("pgarbor: short ParameterDescription")
	}
	n := int(binary.BigEndian.Uint16(body[:2]))
	if len(body) < 2+n*4 {
		return nil, errors.New("pgarbor: truncated ParameterDescription")
	}
	oids := make([]uint32, n)
	for i := 0; i < n; i++ {
		oids[i] = binary.BigEndian.Uint32(body[2+i*4 : 6+i*4])
	}
	return oids, nil
}

func parseRowDescription(body []byte) ([]wireColumn, error) {
	if len(body) < 2 {
		return nil, errors.New("pgarbor: short RowDescription")
	}
	n := int(binary.BigEndian.Uint16(body[:2]))
	cols := make([]wireColumn, n)
	off := 2
	for i := 0; i < n; i++ {
		nul := bytes.IndexByte(body[off:], 0)
		if nul < 0 {
			return nil, errors.New("pgarbor: unterminated column name")
		}
		name := string(body[off : off+nul])
		off += nul + 1
		if off+18 > len(body) {
			return nil, errors.New("pgarbor: truncated column description")
		}
		// tableOID (4), attrNum (2), typeOID (4), typeSize (2), typeMod (4), format (2)
		typeOID := binary.BigEndian.Uint32(body[off+6 : off+10])
		format := int16(binary.BigEndian.Uint16(body[off+16 : off+18]))
		off += 18
		cols[i] = wireColumn{Name: name, TypeOID: typeOID, Format: format}
	}
	return cols, nil
}

func parseDataRow(body []byte) ([][]byte, error) {
	if len(body) < 2 {
		return nil, errors.New("pgarbor: short DataRow")
	}
	n := int(binary.BigEndian.Uint16(body[:2]))
	row := make([][]byte, n)
	off := 2
	for i := 0; i < n; i++ {
		if off+4 > len(body) {
			return nil, errors.New("pgarbor: truncated DataRow column length")
		}
		colLen := int32(binary.BigEndian.Uint32(body[off : off+4]))
		off += 4
		if colLen < 0 {
			row[i] = nil
			continue
		}
		if off+int(colLen) > len(body) {
			return nil, errors.New("pgarbor: truncated DataRow column data")
		}
		val := make([]byte, colLen)
		copy(val, body[off:off+int(colLen)])
		row[i] = val
		off += int(colLen)
	}
	return row, nil
}

func parsePGError(body []byte) *PGError {
	pgErr := &PGError{}
	off := 0
	for off < len(body) {
		fieldType := body[off]
		off++
		if fieldType == 0 {
			break
		}
		nul := bytes.IndexByte(body[off:], 0)
		if nul < 0 {
			break
		}
		val := string(body[off : off+nul])
		off += nul + 1
		switch fieldType {
		case 'S':
			pgErr.Severity = val
		case 'V':
			if pgErr.Severity == "" {
				pgErr.Severity = val
			}
		case 'C':
			pgErr.Code = val
		case 'M':
			pgErr.Message = val
		case 'D':
			pgErr.Detail = val
		case 'H':
			pgErr.Hint = val
		}
	}
	return pgErr
}

func parseParamStatus(body []byte) (string, string, bool) {
	nul1 := bytes.IndexByte(body, 0)
	if nul1 < 0 {
		return "", "", false
	}
	rest := body[nul1+1:]
	nul2 := bytes.IndexByte(rest, 0)
	if nul2 < 0 {
		return "", "", false
	}
	return string(body[:nul1]), string(rest[:nul2]), true
}

func readCStringPrefix(body []byte) string {
	if nul := bytes.IndexByte(body, 0); nul >= 0 {
		return string(body[:nul])
	}
	return string(body)
}

func readCStringList(body []byte) ([]string, error) {
	var out []string
	off := 0
	for off < len(body) {
		nul := bytes.IndexByte(body[off:], 0)
		if nul < 0 {
			return nil, errors.New("pgarbor: unterminated string in SASL list")
		}
		if nul == 0 {
			break
		}
		out = append(out, string(body[off:off+nul]))
		off += nul + 1
	}
	return out, nil
}

func writeCString(buf *bytes.Buffer, s string) {
	buf.WriteString(s)
	buf.WriteByte(0)
}

func writeInt16(buf *bytes.Buffer, v int16) {
	var b [2]byte
	binary.BigEndian.PutUint16(b[:], uint16(v))
	buf.Write(b[:])
}

func writeInt32(buf *bytes.Buffer, v int32) {
	var b [4]byte
	binary.BigEndian.PutUint32(b[:], uint32(v))
	buf.Write(b[:])
}

func (wr wireResult) toResult() Result {
	cols := make([]Column, len(wr.Columns))
	for i, c := range wr.Columns {
		cols[i] = Column{Name: c.Name, TypeOID: c.TypeOID}
	}
	var rows [][]any
	if len(wr.Rows) > 0 {
		rows = make([][]any, len(wr.Rows))
		for i, r := range wr.Rows {
			decoded := make([]any, len(r))
			for j, raw := range r {
				var oid uint32
				if j < len(wr.Columns) {
					oid = wr.Columns[j].TypeOID
				}
				decoded[j] = decodeWireValueForResult(raw, oid)
			}
			rows[i] = decoded
		}
	}
	return Result{
		Tag:     wr.Tag,
		Columns: cols,
		Rows:    rows,
	}
}

func decodeWireValueForResult(raw []byte, oid uint32) any {
	if raw == nil {
		return nil
	}
	s := string(raw)
	switch oid {
	case oidBool:
		return s == "t"
	case oidInt2, oidInt4, oidInt8, oidNumeric:
		return json.Number(s)
	case oidFloat4, oidFloat8:
		if s == "NaN" || s == "Infinity" || s == "-Infinity" {
			return s
		}
		return json.Number(s)
	default:
		return s
	}
}

func decodeWireValueForDriver(raw []byte, oid uint32) any {
	if raw == nil {
		return nil
	}
	s := string(raw)
	switch oid {
	case oidBool:
		return s == "t"
	case oidInt2, oidInt4, oidInt8:
		if v, err := strconv.ParseInt(s, 10, 64); err == nil {
			return v
		}
		return s
	case oidFloat4, oidFloat8:
		switch s {
		case "NaN":
			return math.NaN()
		case "Infinity":
			return math.Inf(1)
		case "-Infinity":
			return math.Inf(-1)
		}
		if v, err := strconv.ParseFloat(s, 64); err == nil {
			return v
		}
		return s
	case oidBytea:
		if strings.HasPrefix(s, "\\x") {
			if b, err := hex.DecodeString(s[2:]); err == nil {
				return b
			}
		}
		cp := make([]byte, len(raw))
		copy(cp, raw)
		return cp
	case oidDate:
		if t, err := time.Parse("2006-01-02", s); err == nil {
			return t
		}
		return s
	case oidTimestamp:
		for _, layout := range []string{
			"2006-01-02 15:04:05.999999999",
			"2006-01-02 15:04:05",
		} {
			if t, err := time.Parse(layout, s); err == nil {
				return t
			}
		}
		return s
	case oidTimestamptz:
		for _, layout := range []string{
			"2006-01-02 15:04:05.999999999-07:00",
			"2006-01-02 15:04:05.999999999-07",
			"2006-01-02 15:04:05.999999999Z07:00",
			"2006-01-02 15:04:05-07:00",
			"2006-01-02 15:04:05-07",
			"2006-01-02 15:04:05Z",
		} {
			if t, err := time.Parse(layout, s); err == nil {
				return t
			}
		}
		return s
	default:
		return s
	}
}

func parseCommandTagRowsAffected(tag string) (int64, bool) {
	if tag == "" {
		return 0, false
	}
	parts := strings.Fields(tag)
	if len(parts) < 2 {
		return 0, false
	}
	switch parts[0] {
	case "INSERT", "UPDATE", "DELETE", "SELECT", "MOVE", "FETCH", "COPY", "MERGE":
		n, err := strconv.ParseInt(parts[len(parts)-1], 10, 64)
		if err != nil {
			return 0, false
		}
		return n, true
	default:
		return 0, false
	}
}

func md5AuthPassword(user, password string, salt []byte) string {
	inner := md5.Sum([]byte(password + user))
	innerHex := hex.EncodeToString(inner[:])
	h := md5.New()
	h.Write([]byte(innerHex))
	h.Write(salt)
	return "md5" + hex.EncodeToString(h.Sum(nil))
}

// scramClient implements SCRAM-SHA-256 (RFC 5802 / RFC 7677) using stdlib only.
type scramClient struct {
	password        string
	clientNonce     string
	clientFirstBare string
	serverSignature []byte
}

func newScramClient(password string) (*scramClient, error) {
	var raw [18]byte
	if _, err := rand.Read(raw[:]); err != nil {
		return nil, fmt.Errorf("pgarbor: scram nonce: %w", err)
	}
	nonce := base64.StdEncoding.EncodeToString(raw[:])
	return &scramClient{
		password:        password,
		clientNonce:     nonce,
		clientFirstBare: "n=,r=" + nonce,
	}, nil
}

func (c *scramClient) clientFirst() string {
	return "n,," + c.clientFirstBare
}

func (c *scramClient) clientFinal(serverFirst string) (string, error) {
	attrs := parseScramAttrs(serverFirst)
	serverNonce, okR := attrs["r"]
	saltB64, okS := attrs["s"]
	iterStr, okI := attrs["i"]
	if !okR || !okS || !okI {
		return "", errors.New("pgarbor: invalid SCRAM server-first-message")
	}
	if !strings.HasPrefix(serverNonce, c.clientNonce) {
		return "", errors.New("pgarbor: SCRAM server nonce does not match client nonce")
	}
	salt, err := base64.StdEncoding.DecodeString(saltB64)
	if err != nil {
		return "", fmt.Errorf("pgarbor: invalid SCRAM salt: %w", err)
	}
	iter, err := strconv.Atoi(iterStr)
	if err != nil || iter <= 0 {
		return "", fmt.Errorf("pgarbor: invalid SCRAM iteration count %q", iterStr)
	}

	saltedPassword := pbkdf2SHA256([]byte(c.password), salt, iter, sha256.Size)
	clientKey := hmacSHA256(saltedPassword, []byte("Client Key"))
	storedKey := sha256.Sum256(clientKey)

	clientFinalWithoutProof := "c=biws,r=" + serverNonce
	authMessage := c.clientFirstBare + "," + serverFirst + "," + clientFinalWithoutProof
	clientSig := hmacSHA256(storedKey[:], []byte(authMessage))

	clientProof := make([]byte, len(clientKey))
	for i := range clientKey {
		clientProof[i] = clientKey[i] ^ clientSig[i]
	}
	serverKey := hmacSHA256(saltedPassword, []byte("Server Key"))
	c.serverSignature = hmacSHA256(serverKey, []byte(authMessage))

	return clientFinalWithoutProof + ",p=" + base64.StdEncoding.EncodeToString(clientProof), nil
}

func (c *scramClient) verifyServerFinal(serverFinal string) error {
	attrs := parseScramAttrs(serverFinal)
	if errMsg, ok := attrs["e"]; ok {
		return fmt.Errorf("pgarbor: SCRAM authentication failed: %s", errMsg)
	}
	sigB64, ok := attrs["v"]
	if !ok {
		return errors.New("pgarbor: missing SCRAM server signature")
	}
	sig, err := base64.StdEncoding.DecodeString(sigB64)
	if err != nil {
		return fmt.Errorf("pgarbor: invalid SCRAM server signature: %w", err)
	}
	if !hmac.Equal(sig, c.serverSignature) {
		return errors.New("pgarbor: SCRAM server signature mismatch")
	}
	return nil
}

func parseScramAttrs(msg string) map[string]string {
	out := make(map[string]string)
	for _, part := range strings.Split(msg, ",") {
		if len(part) >= 2 && part[1] == '=' {
			out[part[:1]] = part[2:]
		}
	}
	return out
}

func hmacSHA256(key, data []byte) []byte {
	mac := hmac.New(sha256.New, key)
	mac.Write(data)
	return mac.Sum(nil)
}

// pbkdf2SHA256 derives a key using PBKDF2-HMAC-SHA256 (RFC 2898) with stdlib only.
func pbkdf2SHA256(password, salt []byte, iter, keyLen int) []byte {
	hashLen := sha256.Size
	numBlocks := (keyLen + hashLen - 1) / hashLen
	dk := make([]byte, 0, numBlocks*hashLen)
	var blockBuf [4]byte
	for block := 1; block <= numBlocks; block++ {
		binary.BigEndian.PutUint32(blockBuf[:], uint32(block))
		mac := hmac.New(sha256.New, password)
		mac.Write(salt)
		mac.Write(blockBuf[:])
		u := mac.Sum(nil)
		t := make([]byte, len(u))
		copy(t, u)
		for i := 2; i <= iter; i++ {
			mac.Reset()
			mac.Write(u)
			u = mac.Sum(u[:0])
			for j := range t {
				t[j] ^= u[j]
			}
		}
		dk = append(dk, t...)
	}
	return dk[:keyLen]
}

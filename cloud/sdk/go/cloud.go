// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Package cloud runs SQL against PGArbor development projects over HTTPS.
package cloud

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"regexp"
	"strings"
	"time"
)

type Client struct {
	credential func(context.Context) (string, error)
	http       *http.Client
}

func (*Client) String() string   { return "PGArbor Cloud client" }
func (*Client) GoString() string { return "PGArbor Cloud client" }

type Column struct {
	Name    string `json:"name"`
	TypeOID uint32 `json:"type_oid"`
}

type Statement struct {
	Columns []Column    `json:"columns"`
	Rows    [][]*string `json:"rows"`
	Tag     string      `json:"tag"`
	Total   int         `json:"total"`
}

type Connection struct {
	ID       string  `json:"id"`
	Target   string  `json:"target"`
	Branch   *string `json:"branch"` // nil allows all branches
	Writable bool    `json:"writable"`
	Revision uint64  `json:"revision"`
	Expires  int64   `json:"expires"` // Unix seconds
}

// Connection reports grant scope without running SQL.
func (c *Client) Connection(ctx context.Context) (Connection, error) {
	var info Connection
	err := c.request(ctx, http.MethodGet, "/connection", nil, &info)
	if err != nil {
		return Connection{}, err
	}
	return info, nil
}

type Reply struct {
	Revision  uint64      `json:"revision"`
	Remaining int         `json:"remaining"`
	Results   []Statement `json:"results"`
}

type Query struct {
	SQL    string `json:"sql"`
	Branch string `json:"branch,omitempty"`
	// Nil permits a static batch. An empty slice selects single-statement binding.
	Params []*string `json:"-"`
}

func Text(s string) *string { return &s }

type CloudError struct{ Status int }

func (e *CloudError) Error() string { return fmt.Sprintf("PGArbor SQL HTTP %d", e.Status) }

var valid = regexp.MustCompile("^pgas_[0-9a-f]{64}$")

func New(token string) (*Client, error) {
	if !valid.MatchString(token) {
		return nil, errors.New("missing or invalid PGArbor SQL token")
	}
	return newClient(func(context.Context) (string, error) { return token, nil }), nil
}

var audiencePattern = regexp.MustCompile(`^https://pgarbor\.vercel\.app/api/free/sql/[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$`)
var jwtPattern = regexp.MustCompile(`^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$`)

// NewVercel calls provider with the configured audience before each request.
func NewVercel(audience string, provider func(context.Context, string) (string, error)) (*Client, error) {
	if !audiencePattern.MatchString(audience) || provider == nil {
		return nil, errors.New("invalid PGArbor audience or provider")
	}
	return newClient(func(ctx context.Context) (string, error) {
		if err := ctx.Err(); err != nil {
			return "", err
		}
		token, err := provider(ctx, audience)
		if err == nil && len(token) <= 16377 && jwtPattern.MatchString(token) {
			payload, err := base64.RawURLEncoding.DecodeString(strings.Split(token, ".")[1])
			var claims map[string]any
			if err == nil && json.Unmarshal(payload, &claims) == nil && claims["aud"] == audience {
				return token, nil
			}
		}
		return "", errors.New("PGArbor identity unavailable or wrong audience")
	}), nil
}

func newClient(credential func(context.Context) (string, error)) *Client {
	return &Client{credential: credential, http: &http.Client{Timeout: 20 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}}
}
func FromEnv() (*Client, error) { return New(os.Getenv("PGARBOR_SQL_TOKEN")) }

// Query executes on an independent copy and discards changes.
func (c *Client) Query(ctx context.Context, q Query) (Reply, error) {
	return c.execute(ctx, q, 0, false)
}

// QueryAt discards changes and rejects stale revisions.
func (c *Client) QueryAt(ctx context.Context, q Query, revision uint64) (Reply, error) {
	if revision == 0 || revision >= 1<<53 {
		return Reply{}, errors.New("expected a positive project revision")
	}
	return c.execute(ctx, q, revision, false)
}

// Save commits only when the project revision still matches.
func (c *Client) Save(ctx context.Context, q Query, revision uint64) (Reply, error) {
	if revision == 0 || revision >= 1<<53 {
		return Reply{}, errors.New("expected a positive project revision")
	}
	return c.execute(ctx, q, revision, true)
}

func (c *Client) execute(ctx context.Context, q Query, revision uint64, save bool) (Reply, error) {
	body := struct {
		Query
		Values   *[]*string `json:"params,omitempty"`
		Save     bool       `json:"save"`
		Revision uint64     `json:"revision,omitempty"`
	}{Query: q, Save: save, Revision: revision}
	if q.Params != nil {
		body.Values = &q.Params
	}
	payload, err := json.Marshal(body)
	if err != nil {
		return Reply{}, err
	}
	var result Reply
	err = c.request(ctx, http.MethodPost, "", bytes.NewReader(payload), &result)
	if err != nil {
		return Reply{}, err
	}
	return result, nil
}

func (c *Client) request(ctx context.Context, method, path string, body io.Reader, result any) error {
	req, err := http.NewRequestWithContext(ctx, method, "https://pgarbor.vercel.app/api/free/sql"+path, body)
	if err != nil {
		return err
	}
	if body != nil {
		req.Header.Set("Content-Type", "application/json")
	}
	token, err := c.credential(ctx)
	if err != nil {
		return err
	}
	req.Header.Set("Authorization", "Bearer "+token)
	res, err := c.http.Do(req)
	if err != nil {
		return err
	}
	defer res.Body.Close()
	if res.StatusCode != 200 {
		return &CloudError{res.StatusCode}
	}
	return json.NewDecoder(res.Body).Decode(result)
}

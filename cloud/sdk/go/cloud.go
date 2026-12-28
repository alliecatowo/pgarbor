// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Package cloud runs SQL against PGArbor development projects over HTTPS.
package cloud

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"net/http"
	"os"
	"regexp"
	"time"
)

type Client struct {
	token string
	http  *http.Client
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
	return &Client{token: token, http: &http.Client{Timeout: 20 * time.Second, CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse }}}, nil
}
func FromEnv() (*Client, error) { return New(os.Getenv("PGARBOR_SQL_TOKEN")) }

// Query executes on an independent copy and discards changes.
func (c *Client) Query(ctx context.Context, q Query) (Reply, error) { return c.execute(ctx, q, 0) }

// Save commits only when the project revision still matches.
func (c *Client) Save(ctx context.Context, q Query, revision uint64) (Reply, error) {
	if revision == 0 || revision >= 1<<53 {
		return Reply{}, errors.New("expected a positive project revision")
	}
	return c.execute(ctx, q, revision)
}

func (c *Client) execute(ctx context.Context, q Query, revision uint64) (Reply, error) {
	body := struct {
		Query
		Values   *[]*string `json:"params,omitempty"`
		Save     bool       `json:"save"`
		Revision uint64     `json:"revision,omitempty"`
	}{Query: q, Save: revision != 0, Revision: revision}
	if q.Params != nil {
		body.Values = &q.Params
	}
	payload, err := json.Marshal(body)
	if err != nil {
		return Reply{}, err
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, "https://pgarbor.vercel.app/api/free/sql", bytes.NewReader(payload))
	if err != nil {
		return Reply{}, err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Authorization", "Bearer "+c.token)
	res, err := c.http.Do(req)
	if err != nil {
		return Reply{}, err
	}
	defer res.Body.Close()
	if res.StatusCode != 200 {
		return Reply{}, &CloudError{res.StatusCode}
	}
	var result Reply
	if err = json.NewDecoder(res.Body).Decode(&result); err != nil {
		return Reply{}, err
	}
	return result, nil
}

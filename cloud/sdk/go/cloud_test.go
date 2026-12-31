// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
package cloud

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"net/http"
	"strconv"
	"strings"
	"testing"
)

type transport func(*http.Request) (*http.Response, error)

func (f transport) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func TestRequest(t *testing.T) {
	token := "pgas_" + strings.Repeat("a", 64)
	db, err := New(token)
	if err != nil {
		t.Fatal(err)
	}
	calls := 0
	db.http.Transport = transport(func(r *http.Request) (*http.Response, error) {
		calls++
		var input map[string]any
		if err := json.NewDecoder(r.Body).Decode(&input); err != nil {
			t.Fatal(err)
		}
		if r.Header.Get("Authorization") != "Bearer "+token || input["revision"] != float64(8) || input["save"] != true || input["branch"] != "trial" || input["params"].([]any)[1] != nil {
			t.Fatal("incorrect bound save")
		}
		return &http.Response{StatusCode: 409, Body: http.NoBody}, nil
	})
	_, err = db.Save(context.Background(), Query{SQL: "SELECT $1,$2", Branch: "trial", Params: []*string{Text("a"), nil}}, 8)
	var e *CloudError
	if !errors.As(err, &e) || e.Status != 409 || calls != 1 {
		t.Fatal("expected one conflict")
	}
}

func TestVercel(t *testing.T) {
	const audience = "https://pgarbor.vercel.app/api/free/sql/12345678-1234-4321-8123-123456789abc"
	jwt := func(a string, n int) string {
		return "test." + base64.RawURLEncoding.EncodeToString([]byte(`{"aud":"`+a+`"}`)) + "." + strconv.Itoa(n)
	}
	calls, issued := 0, 0
	db, err := NewVercel(audience, func(ctx context.Context, a string) (string, error) {
		issued++
		if issued == 3 {
			return jwt("other", issued), nil
		}
		if issued == 4 {
			return "", errors.New("sensitive")
		}
		return jwt(a, issued), nil
	})
	if err != nil {
		t.Fatal(err)
	}
	db.http.Transport = transport(func(r *http.Request) (*http.Response, error) {
		calls++
		if r.Header.Get("Authorization") != "Bearer "+jwt(audience, calls) {
			t.Fatal("wrong credential")
		}
		return &http.Response{StatusCode: 401, Body: http.NoBody}, nil
	})
	for i := 0; i < 4; i++ {
		_, err = db.Save(context.Background(), Query{SQL: "SELECT 1"}, 1)
		var ce *CloudError
		if i < 2 && (!errors.As(err, &ce) || ce.Status != 401) {
			t.Fatal("expected HTTP rejection")
		}
		if i >= 2 && (err == nil || strings.Contains(err.Error(), "sensitive")) {
			t.Fatal("expected sanitized error")
		}
	}
	if calls != 2 || issued != 4 {
		t.Fatal("unexpected retry or stale credential")
	}
}

func TestConnection(t *testing.T) {
	db, err := New("pgas_" + strings.Repeat("a", 64))
	if err != nil {
		t.Fatal(err)
	}
	db.http.Transport = transport(func(r *http.Request) (*http.Response, error) {
		if r.Method == "GET" {
			if r.URL.Path != "/api/free/sql/connection" || r.Body != nil {
				t.Fatal("unexpected connection request")
			}
			return &http.Response{StatusCode: 200, Body: io.NopCloser(strings.NewReader(`{"branch":null,"revision":7}`))}, nil
		}
		var input map[string]any
		if err := json.NewDecoder(r.Body).Decode(&input); err != nil || input["save"] != false || input["revision"] != float64(7) {
			t.Fatal("invalid pinned read", err)
		}
		return &http.Response{StatusCode: 409, Body: http.NoBody}, nil
	})
	ctx := context.Background()
	grant, err := db.Connection(ctx)
	if err != nil || grant.Branch != nil {
		t.Fatal("unexpected grant", err)
	}
	_, err = db.QueryAt(ctx, Query{SQL: "SELECT 1"}, grant.Revision)
	var conflict *CloudError
	if !errors.As(err, &conflict) || conflict.Status != 409 {
		t.Fatal("expected conflict")
	}
}

// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
package cloud

import (
	"context"
	"encoding/json"
	"errors"
	"net/http"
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

// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
package main

import (
	"context"
	"errors"
	cloud "github.com/alliecatowo/pgarbor/cloud/sdk/go"
	"log"
	"os"
)

func main() {
	db, err := cloud.FromEnv()
	if err != nil {
		log.Fatal(err)
	}
	ctx := context.Background()
	grant, err := db.Connection(ctx)
	if err != nil || grant.Target != "project" || grant.Branch == nil || *grant.Branch != "review" || !grant.Writable || grant.ID != os.Getenv("PGARBOR_GRANT_ID") {
		log.Fatal("incorrect connection", err)
	}
	first, err := db.QueryAt(ctx, cloud.Query{Branch: "review", SQL: "SELECT id, $1::text FROM cloud_test", Params: []*string{nil}}, grant.Revision)
	if err != nil || first.Results[0].Rows[0][1] != nil {
		log.Fatal("query failed", err)
	}
	write := cloud.Query{Branch: "review", SQL: "UPDATE cloud_test SET id=id+$1::int RETURNING id", Params: []*string{cloud.Text("1")}}
	next, err := db.Save(ctx, write, first.Revision)
	if err != nil || next.Revision != first.Revision+1 {
		log.Fatal("write failed", err)
	}
	var conflict *cloud.CloudError
	_, err = db.QueryAt(ctx, cloud.Query{SQL: "SELECT 1", Branch: "review"}, grant.Revision)
	if !errors.As(err, &conflict) || conflict.Status != 409 {
		log.Fatal("expected stale read conflict", err)
	}
	_, err = db.Save(ctx, write, first.Revision)
	if !errors.As(err, &conflict) || conflict.Status != 409 {
		log.Fatal("expected conflict", err)
	}
}

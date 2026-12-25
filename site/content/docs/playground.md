+++
title = "SQL playground"
weight = 12
+++

[Open the SQL workspace](@/demo.md). The festival database has four related tables. Each show links an artist to a stage, and each sale records how many tickets a channel sold for a show. The engine runs locally in a browser worker. Use disposable data.

## Try a pricing change

1. On **preview**, select **Sales by stage** and run it. Canopy projects 72,675 in ticket sales.
2. Choose **Raise ticket prices** and run it once. Two shows increase by 5 each.
3. Compare **shows** with **main** using **Show changes**. The red rows are the old values and the green rows are the new ones.
4. Rerun **Sales by stage** from History. Canopy now projects 81,550. Switch to **main** and run the same calculation to check the baseline.

## Explore your own data

Expand a table to see its columns and types. **Browse rows** loads and runs a query. Example and history selections replace the editor. Run selected text or the entire editor with Cmd/Ctrl + Enter. The current branch receives the query, even when history came from another branch.

```sql
SELECT a.genre, SUM(t.tickets) AS sold
FROM artists a
JOIN shows s ON s.artist_id = a.id
JOIN sales t ON t.show_id = s.id
GROUP BY a.genre
ORDER BY sold DESC;
```

**Fork** creates a named copy-on-write branch from your current branch and switches to it. Switching and comparing open fresh sessions. Commit or roll back first. Row comparisons require matching columns and types and at most 500 rows per table. A changed row appears as a removal and an addition. Duplicate counts matter and row order does not.

## Limits

SQL results and JSON exports include up to 100 rows per statement. The catalog refreshes outside transactions. Run `ROLLBACK` alone after a failed transaction. A query exceeding 15 seconds stops the worker. Reset restarts it and discards every branch and query. Reloading also clears the workspace. For persistent data, use the [local dashboard](@/docs/dashboard.md).

+++
title = "SQL playground"
weight = 12
+++

[Open the SQL workspace](https://pgarbor-console.vercel.app/?playground=festival). The festival database has four related tables. Each show links an artist to a stage, and each sale records how many tickets a channel sold for a show. The engine runs locally in a browser worker. Use disposable data.

## Try a pricing change

1. The workspace opens on **preview**, a branch of **main**. The first query shows 72,675 in projected ticket sales for Canopy. Choose **Chart** to compare stages.
2. Choose **Examples → Raise ticket prices** and **Run SQL** once. The two Canopy shows each increase by 5.
3. Choose **Compare**, keep **main** as the reference, select **shows** and press **Compare rows**. Each changed row appears twice, once for the old price and once for the new price.
4. Choose **Examples → Sales by stage** and run it. Canopy now projects 81,550. Switch to **main** and run the same calculation to see the original 72,675.

## Explore your own data

Choose a table in **Examples** to load a query, or paste the SQL below. **Run SQL** runs the whole editor. Cmd/Ctrl + Enter runs the highlighted text, or everything when nothing is selected. **Activity** lets you reopen an earlier query. Check the active branch before running it.

```sql
SELECT a.genre, SUM(t.tickets) AS sold
FROM artists a
JOIN shows s ON s.artist_id = a.id
JOIN sales t ON t.show_id = s.id
GROUP BY a.genre
ORDER BY sold DESC;
```

**New branch** creates a named copy-on-write branch from your current branch and switches to it. Switching and comparing open fresh sessions. Commit or roll back first. Row comparisons require matching columns and types and at most 500 rows per table. A changed row appears as a removal and an addition. Duplicate counts matter and row order does not.

## Take the database offline

Choose **Files → Save .pga copy**. The file contains every branch, including historical data. It leaves out editor text and query history. Keep it private. Choose **Files → Open a trusted .pga file** and **Replace workspace** to reopen it on main. [Verify a branch with the CLI](@/docs/platform.md).

Using the [compact site demo](@/demo.md) instead? Select **Save .pga** there, then open `festival.pga` in the full workspace using **Files**. The demo and full editor run in separate tabs. The file carries your changes between them.

## Limits

SQL results and JSON exports include up to 100 rows per statement. The catalog refreshes outside transactions. Run `ROLLBACK` alone after a failed transaction. The compact demo stops its worker after 15 seconds per query. Reset restarts it and discards every branch and query. Reloading also clears the workspace. For persistent data, use the [local dashboard](@/docs/dashboard.md).

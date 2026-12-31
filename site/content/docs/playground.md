+++
title = "SQL playground"
weight = 12
+++

[Open the SQL workspace](/demo/). The festival database has four related tables. Each show links an artist to a stage, and each sale records how many tickets a channel sold for a show. The engine runs locally in a browser worker. Use disposable data.

## Try a pricing change

1. The workspace opens on **preview**, a branch of **main**. The first query shows 72,675 in projected ticket sales for Canopy. Choose **Chart** to compare stages.
2. Choose **Examples → Raise ticket prices** and **Run SQL** once. The two Canopy shows each increase by 5.
3. Choose **Compare**, keep **main** as the reference, select **shows** and press **Compare rows**. Each changed row appears twice, once for the old price and once for the new price.
4. Choose **Examples → Sales by stage** and run it. Canopy now projects 81,550. Switch to **main** and run the same calculation to see the original 72,675.

## Import your own CSV

Choose **Files → Import CSV**. Pick a UTF-8, comma-separated file with a header, up to 256 KiB, 1,000 data rows and 32 columns. Download the sample below as `orders.csv`.

```csv
Order ID,City,Units
001,London,4
002,"Portland, OR",2
003,London,7
```

Review the first five rows. Beneath each header you’ll see its SQL name, such as `order_id` for **Order ID**. Use unique names after conversion. Source headers can be up to 256 UTF-8 bytes and converted names can be up to 63 characters. Blank lines are skipped.

Choose a new table and branch, then **Import on new branch**. The editor shows up to 100 rows and saves your previous draft in Activity. Every column stores text so codes keep leading zeros. Empty fields become empty strings. With the default table name, copy this query into the same tab and run it to total the units by city.

```sql
SELECT city, sum(CAST(units AS integer)) AS units_sold
FROM imported_data
GROUP BY city
ORDER BY units_sold DESC;
```

The import runs in this tab. Canceling or encountering an error leaves the original workspace intact. Finish any open transaction first. The database including the new branch must fit within 16 MiB. A later **Save .pga copy** or **Save online** includes all branches, even after you switch back to the original. Cloud saves have separate size limits.

## Explore the branch tree

Open **Branches** or choose **Manage branches** in the branch picker. The green marker shows where the next query runs. Search for a branch name or a snapshot label. Parent branches stay visible so you can trace a match back to its source.

Choose **Switch** to change the active branch. To stay on the current branch, choose **Compare** beside another branch and select a table. The reference rows are marked with a minus and the current rows with a plus. **Compare** in the SQL editor starts with the current branch’s parent when available. The comparison uses the parent’s present data, which may have changed since the fork. Commit or roll back an open transaction before switching or comparing.

## Recover SQL from Activity

**Activity** keeps the latest 50 entries in this tab, including failed statements, branch changes, comparisons, snapshots and drafts displaced by **Open SQL**. Search the SQL or error message, filter by branch and choose **Failed** to investigate an error. Expand an entry to read the full statement. When you ran a selection, the entry contains only the selected SQL.

**Open SQL** loads the text without running it. It clears old results and keeps the current branch, even if the statement originally ran elsewhere. To recover the previous nonempty editor text, return to **Activity** and choose **Draft**. Loading another entry can evict the oldest one.

**Download SQL** saves one statement or draft, including comments and literal values. Review it before sharing. **Clear history** removes the activity list and retained drafts. Your database and current editor stay open. Refreshing the page or replacing the workspace also drops the list.

## Preserve a version

Choose **Branches → New snapshot** to name the current committed state of the `postgres` database. After another change, choose **Restore as branch** beside that snapshot and give the recovered branch a new name. Both versions remain available for comparison. [Try a complete recovery with ticket prices](/docs/team-sql/).

Snapshots live inside the database. Download a copy before refreshing the tab.

## Save a cloud copy

Keep this tab open. **Save online** (the cloud icon on mobile) prepares a copy of the committed database in your browser and checks your account. Commit or roll back any open transaction first.

1. Check the file size and branch list. The entire database travels together, including snapshots and historical pages. Editor text and query history stay in the original tab. Only use disposable data.
2. If prompted, sign in or create an account in the new tab. Return here and choose **Check account again**. Confirm the username and destination before uploading.
3. With an empty account, choose **Upload new project**. With an existing project, choose **Upload private preview** to create a separate 24-hour copy using one of two preview slots. Preview names starting with `pr-` are reserved for pull requests.
4. Wait for **Cloud copy verified**. The browser downloads the saved file and checks that the bytes match. Use **Open Projects** to continue from the saved copy. For a preview, choose **Database previews** and look for the uploaded backup.

Further changes here stay local. If verification fails, check [Projects](/console) before retrying. For files over 1 MiB or a full account, [download a local copy](#take-the-database-offline).

## Explore your own data

Choose a table in **Examples** to load a query, or paste the SQL below. **Run SQL** runs the whole editor. Cmd/Ctrl + Enter runs the highlighted text, or everything when nothing is selected. **Activity** lets you reopen an earlier query. Check the active branch before running it.

```sql festival
SELECT a.genre, SUM(t.tickets) AS sold
FROM artists a
JOIN shows s ON s.artist_id = a.id
JOIN sales t ON t.show_id = s.id
GROUP BY a.genre
ORDER BY sold DESC;
```

**New branch** creates a named copy-on-write branch from your current branch and switches to it. Switching and comparing open fresh sessions. Commit or roll back first. Row comparisons require matching columns and types and at most 500 rows per table. A changed row appears as a removal and an addition. Duplicate counts matter and row order does not.

## Sort and export results

Select a column heading once for ascending order, again for descending order, and a third time to return to query order. Nulls stay last. Columns containing only decimal numbers and nulls sort numerically. Other columns use English text order. The chart follows the table’s sort and filter.

**Export rows** starts with the current view. Uncheck any columns you want to leave out and check the row and column counts before downloading. **All loaded in original order** ignores the filter and sort but keeps your column choices.

- **JSON** stores column names separately from row arrays so duplicate names survive. Values are strings or `null`, keeping empty strings distinct. Compare `total`, `loaded` and `exported` to see how much of the result you have.
- **CSV** leaves nulls blank and adds an apostrophe before formula-like text, including headings. Import untrusted data as text to reduce the risk of [spreadsheet formula execution](https://owasp.org/www-community/attacks/CSV_Injection).

Only the first 100 rows per statement are available. A filename containing `partial` means more rows matched the SQL. To find the ten highest sales across the full dataset, put `ORDER BY sold DESC LIMIT 10` in the query before running it.

## Share a query

Choose **Open in playground** above to review the genre query, then **Load into editor** and **Run SQL**. To share your own example, choose **Share SQL** beside the copy icon and review the entire editor before choosing **Copy link**.

Anyone with the URL can read the SQL, including comments and literal values. Remove sensitive information first. The link holds up to 4,096 UTF-8 bytes in the URL fragment. It includes no database file, results or branch history. Open it in a new tab to start from the original festival data. Include any setup statements your example needs.

## Take the database offline

Choose **Files → Save .pga copy**. The file contains every branch, including historical data. It leaves out editor text and query history. Keep it private.

Choose **Files → Open a trusted .pga file**. The playground checks a separate copy in your browser. Use **Open branch** to preview public tables and snapshots on main or another branch. **Cancel check** stops a slow check. Close the dialog to keep your current session.

**Replace workspace** opens the selected branch and clears this tab’s editor and history. The preview checks that the branch opens. For a full file check, run `pgarbor verify path/to/copy.pga`. [Verify a branch with the CLI](/docs/platform/).


## Limits

SQL results and exports include up to 100 rows per statement. The catalog refreshes outside transactions. Run `ROLLBACK` alone after a failed transaction. Reset restarts it and discards every branch and query. Reloading also clears the workspace. For persistent data, use the [local dashboard](/docs/dashboard/).

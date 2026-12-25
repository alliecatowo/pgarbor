# PGArbor local console

Open a local database, branch it before a migration, and inspect the results in your browser. The console calls the PGArbor CLI on your computer. SQL changes persist in the selected file and branch.

![PGArbor SQL editor showing the value of nursery inventory on the spring branch](console.png)

## Start

With Node.js 22.12+ and npm installed, run `pgarbor dashboard start --dir ./data` from any trusted workspace. The CLI bundles the sources and caches the built UI. See the [launch guide](https://pgarbor.vercel.app/docs/dashboard/).

## Dashboard development

Use Node.js 22.12 or newer and the repository's Rust toolchain. Run these commands from the repository root.

```sh
mise exec -- cargo build --locked -p pgarbor-cli
cd dashboard
npm ci
npm start
```

Open the **private URL printed in your terminal**. The server listens on a random loopback port. The URL contains a per-launch access key that the page moves into tab session storage. Keep the URL private. Stop the server with Ctrl+C.

Under `npm start` the console creates `dashboard/data/` and lists files directly inside it. To use another trusted local directory, run the following from `dashboard/`.

```sh
PGARBOR_DIR="$HOME/my-databases" npm start
```

File names must start with a letter, digit or underscore and use ASCII letters, digits, periods, spaces, hyphens or underscores followed by `.pga`. Use regular files without symlinks or hard links. Click Refresh after changing the directory contents. Set `PGARBOR_BIN` to use another CLI build or `PORT` to choose a port.

## Try a migration

1. Create a database with **+** beside **Databases**. Choose **Tables → Review sample SQL**, then **Run SQL** to create and populate a small table.
2. In **Branches**, take a snapshot named `seed`. Choose **New branch**, name it `trial`, and select `seed` as its starting point.
3. Check that the top bar says `trial`. In **SQL editor**, replace the starter query with the following script.

   ```sql
   CREATE TABLE inspections (seedling_id int, notes text);
   INSERT INTO inspections VALUES (2, 'Ready to transplant');
   SELECT * FROM inspections;
   ```

4. Press Cmd+Enter or Ctrl+Enter to run the selection or the whole script. In **Branches**, compare `trial` with `main` to see the added table. Schema comparison excludes row changes.
5. Switch to **Tables** and use the branch selector to verify that `inspections` exists only on `trial`. Sort a column, filter the current page, or export the filtered rows as JSON. Choose **Edit query** to change the SQL.

## Limits

- Pre-alpha. Use disposable databases and a trusted single-user machine. Anyone with local access and the key can run SQL as the CLI user. SQL text is passed to the CLI over stdin. Keep secrets out of queries. Do not publish this service, proxy it or expose it to a network.
- One operation runs at a time. Close any shell or `pgarbor serve` process holding the file first. A CLI invocation opens a fresh session for each execution. Submit complete transactions together.
- SQL is executed by `pgarbor exec`. The console accepts requests up to 64 KiB, with a 30-second execution timeout and an 8 MiB CLI output limit. Check the file before retrying writes after a failure. Use `LIMIT` for large result sets.
- Tables groups columns returned by `information_schema.columns`, including views with visible columns. It fetches 100 rows at a time. Use SQL with an explicit unique ordering for stable pagination. The editor filters and exports the full returned result. Integers outside JavaScript's safe range are displayed and exported as strings.
- Drafts and the last 30 successful queries across branches live only in the current page's memory. Refreshing the browser clears them.

## Verify

After building the CLI, run `npm test` from `dashboard/`. The tests build the UI and exercise the HTTP service against temporary databases using the real CLI.

The workspace and branch selector, SQL history, and table browsing workflows draw on the [Neon console tour](https://neon.com/docs/get-started/signing-up) and [Neon Tables editor](https://neon.com/docs/changelog/2026-12-24).

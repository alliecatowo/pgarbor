+++
title = "From local to production"
weight = 18
+++

**Use disposable development data today.** PGArbor is pre-alpha. The free preview runs short SQL batches on personal database files. Always-on connections and managed production clusters remain in development. Keep production data in a supported database with tested recovery.

## Create a free cloud project

1. [Create an account](/console) with a username and a password of at least 15 characters. Keep your password in a password manager. Add a passkey for another way to sign in. [Save a recovery code](#recover-a-forgotten-password) in case you forget your password.
2. Choose a project name and start empty or load **Canopy Festival**. Leave **Open in** set to **Browser editor** for the steps below, or choose [Cloud SQL](#run-sql-in-the-cloud) for hosted queries. Create a branch from the picker in the top left and run a change there.
3. Select **Save to cloud** before leaving. This uploads one database file with all branches, snapshots and historical pages. SQL runs locally in this tab. The editor buffer, query history and open transaction are outside the saved project.
4. Open **Projects**, sign out and sign back in. Choose a saved branch next to the project name, then select **Open database** or **Cloud SQL**. If another tab saved first, download your edits before reopening. A stale tab cannot replace the newer version.

### If registration stalls

- **Username unavailable.** Choose another name, or select **Already registered? Sign in** if the account is yours.
- **Too many attempts.** Wait for the timer to finish before submitting again. The console never resends your password automatically.
- **Interrupted signup.** Select **Check my session** to look for an active session without resubmitting the form. If the account was created but the session is missing, enable cookies and sign in with the same username. Check [service status](/status/) if the console remains unavailable.
- **Free preview full.** Existing accounts can still sign in. Choose the playground link to try your selected starter in the browser. Download your work before closing the tab.

### Import a local database

Start from a trusted PGArbor file, including one created with the [PostgreSQL importer](/docs/postgres/) or [SQLite importer](/docs/sqlite/). Convert those source databases on your machine first. Use a personal account and disposable data. Keep the original file.

1. In [Projects](/console), expand **Import a database** and choose a nonempty `.pga` file up to 1 MiB. For an encrypted backup, use [backup recovery](#restore-from-a-downloaded-backup).
2. Review the branches, snapshot counts and public table names. **Test SQL locally** opens a fresh browser copy for each run. Check an application query or compare a row count with your source. Local changes are discarded, so deleting sensitive rows here will **not** remove them from the upload.
3. Check your username and destination. The upload includes every branch, snapshot and historical page. With an empty account, name the project and choose **Upload new project**. If a project exists, choose **Upload to preview** for a separate private copy that expires after 24 hours. It uses one of two preview slots and leaves the project unchanged.
4. Wait for verification. PGArbor downloads the saved copy and compares its SHA-256 digest with the selected file. Choose **Cloud SQL** for the new project or **Open imported preview** for the temporary copy. Run your check again there.

If verification fails, refresh Projects and check Database previews before retrying. For a larger file, use the [local dashboard](/docs/dashboard/). Imports capture a single point in time. Later source changes stay local.

### Try a starter in Cloud SQL

Pick [Subscriptions, Deployments or Fulfillment](/templates/) and choose **Create free cloud project**. Confirm the name, starter and editor, then choose **Create project**. An existing personal project stays in place. You can always open a separate playground instead.

Cloud SQL opens three drafts. Run the first to read the baseline, then run the second to test a change on `preview`. **Run** discards the change after showing the results. Use **Run & save** once to keep it. The third draft reads `main` for comparison. The database and branches persist when you leave. Save any queries you want to reuse before closing the editor.

The project picker downloads the saved file and reads its branch list locally. It uses no Cloud SQL requests. Opening Cloud SQL uses one request. Returning to Projects resets the picker to `main`. The overview shows the saved file size, remaining daily requests and seven UTC days of account activity. A dash marks days before tracking began. Choose **Usage** for the full report.

**Email links are awaiting sender setup on the public pilot.** On a deployment with email enabled, sign in first, then open **Account security → Email sign-in**. Enter your private mailbox and password. Open the confirmation link in the same browser within ten minutes and confirm the address. For a GitHub account, set a password first.

On your next visit choose **Sign in with a magic link**. Enter the verified address exactly as enrolled. Open the latest email in the requesting browser and select **Continue to console**. Links work once and expire after ten minutes. Wait one minute between requests. Each personal account has ten email attempts per UTC day. Keep your password for protected actions. Email links neither reset passwords nor create accounts.

PGArbor stores the verified address until you remove it in **Account security** or delete your account. Cloudflare processes the recipient and message for delivery. Removing the address cancels pending links. Use **Sign out other sessions** if you lose mailbox access. Organization work profiles use SSO.

When GitHub sign-in is enabled, choose **Continue with GitHub** for a new account. Already have a project? Sign in with your existing method and choose **Projects → Account security → Link GitHub**. Confirm your password to keep the same project. PGArbor uses your numeric GitHub ID and requests no repository access.

If you joined through GitHub, save your PGArbor username (`gh.` followed by your GitHub ID). Add a password in **Account security** within ten minutes of signing in. You’ll need it to share a save, connect workflows, unlink GitHub or delete the account. Unlinking leaves existing sessions active.

The pilot accepts up to 100 accounts. Each account can store one project of up to 1 MiB. No card or automatic charges. Use [Back up & verify](#restore-from-a-downloaded-backup) to keep an encrypted copy outside PGArbor. For larger files, use the [local editor](/console?local=1) or [CLI](/install).

### Recover a forgotten password

**Check your sign-in options.** In **Account security**, review the registered passkey count, GitHub connection and recovery code expiry. Choose **Review sessions** to check active browsers. Before adding a passkey, choose a label such as **Password manager** or **Backup key**. A label is a reminder, not proof of which device holds a key. Synced keys may work on several devices.

**Save a recovery code before you need it.** In [Projects](/console), open **Account security → Review recovery**. Confirm your current password and choose **Create recovery code**. Save the code and your username somewhere private, separate from your password. Anyone with both can take over your account. Select **I saved my code** to hide it. PGArbor shows the code once.

- You can have one active code. It works once and expires after 180 days. Check its expiry in Account security.
- **Replace recovery code** invalidates the previous one immediately. **Revoke code** removes it without issuing a replacement. Changing your password invalidates the code too.
- If you joined with GitHub, set a password first. For an organization work profile, use your identity provider’s recovery process.

**To reset your password**, sign out, open [Sign in](/console), choose **Forgot password?** and enter your username, saved code and a new password of 15–128 characters. After five attempts in a minute from one IP, wait a minute before retrying. A successful reset ends existing browser sessions and cancels pending email links. Sign in with the new password and save a fresh recovery code.

Passkeys, linked sign-in methods, app tokens and automation credentials keep working. If you suspect someone else has access, [pause integrations](#pause-integrations-during-an-incident), review your sign-in methods, remove unfamiliar passkeys and rotate connected credentials.

**Lost the code too?** Try an enrolled passkey, linked GitHub account or another active session to download your database. A backup can be [opened locally](/console/recovery) without the password to your PGArbor account. The recovery code cannot decrypt encrypted backups. Keep the separate age key.

### Review security history

Open [Projects](/console) → **Account security → Security history** to investigate a change to your personal account. The newest event appears first. Choose **Refresh** for current records. Times are in UTC. Select a category to narrow the list.

| Category | Changes recorded |
| --- | --- |
| Identity | Password setup and changes, recovery codes, passkeys, GitHub linking and verified email sign-in |
| Sessions | Browser sessions created or removed, including rotation during password changes |
| Integrations | Pauses, resumes and changes to project or preview SQL access, Vercel grants, monitoring tokens, GitHub workflows and scheduled backup connections |
| Sharing | Changes to organizations and teams you own, invitations, editor grants, shared saves and preview review access |
| Project | Creation and deletion of your cloud project |

**Investigate an unfamiliar event.** Compare a grant’s eight-character reference with the prefix in **Integrations**. A reference identifies a grant for comparison and cannot authenticate a request. If necessary, [pause integrations](#pause-integrations-during-an-incident) before rotating credentials. Check **Active sessions**, sign out unfamiliar devices and review linked accounts. For sharing changes, inspect current membership in **Organizations & teams**. Check **Activity** separately for recent Cloud SQL outcomes.

**Export JSON** saves all matching retained events, including older entries you haven’t expanded. Select **All** first for a complete copy. Each event includes a stable random event ID, UTC timestamp, category, action and optional short reference. Use the event ID to deduplicate overlapping downloads. Keep exports private.

The rolling history retains up to 200 events per personal account starting when recording was enabled. It survives project deletion. Deleting your account clears its history. Downloaded copies remain with you. Cleanup can remove several grants at once, and removal time can differ from expiry. A project deletion can clear multiple grants with one project event.

History records successful state changes. It omits failed attempts, actor attribution, email addresses, token values, IP addresses, repository names and SQL text. It cannot establish who performed an action or serve as an immutable compliance archive. Workplace sign-in records belong with your identity provider.

### Export account records

In [Projects](/console), open **Account settings → Export account records** on a personal account. This works even without a project.

1. Enter a public age recipient beginning with `age1`, or choose **Create account export key**. The latter downloads a new private key and fills in the matching public recipient. Store the key separately from the report.
2. Choose **Download encrypted records**. The browser requests the records for your signed-in account and encrypts them locally. If any request fails, refresh Projects and retry.
3. Verify the report before deleting your account. With the age CLI installed, substitute your key filename below. This creates a sensitive plaintext file. Use a private directory and keep it out of source control.

```sh
umask 077
age --decrypt -i pgarbor-example.key -o account.json pgarbor-account.json.age
```

The JSON format `pgarbor-account-records-v1` includes your username, linked sign-in methods, verified login address if present, session device labels and dates, passkey labels and dates, recovery expiry, up to 200 security events, the current storage summary, up to 31 days of usage and any active pilot preference. The start and finish times bound separate reads. A change during download can appear in one section before another.

This is a personal report. It cannot restore an account. It excludes passwords, recovery codes, session identifiers, private keys, database contents, SQL and project grants. Keep a separate [access review](#review-project-access), [query archive](#back-up-and-restore-saved-queries) and [database backup](#restore-from-a-downloaded-backup).

### Organization sign-in

The hosted preview supports operator-configured OpenID Connect providers. **Sign in with SSO** appears when a provider has been configured. Ask your administrator for the organization sign-in code. A team invitation code serves a different purpose and expires after 15 minutes.

1. Sign out of any personal account and open [the console](/console). Choose **Sign in with SSO** and enter your organization’s code.
2. Confirm you’re at your identity provider before entering credentials. Your first successful login creates a separate work profile. A matching email address never joins it to a personal account.
3. Open **Organizations & teams → Join & review**. Generate a code and send it privately to the project owner. Verify the team and owner before accepting their invitation.
4. Download an explicitly shared save, [review a preview](#review-a-preview), or open **Shared Cloud SQL** with editor access. Work profiles have no personal project, password, GitHub login or passkeys. An editor uses their own request allowance.

Work sessions last up to an hour. Sign out of your provider separately on shared devices. **Delete work profile** is available within ten minutes of sign-in. It removes team memberships. To return, sign in again and request another invitation.

**For owners.** Find your organization ID in **Manage → Organization SSO**. Have the operator register the provider using the [hosted SSO setup guide](https://github.com/alliecatowo/pgarbor/tree/main/console/free#hosted-organization-sso). Personal accounts can join by default. You can [require SSO for teams](#require-sso-for-teams). Directory groups and offboarding do not sync automatically. Remove a departing member from all teams immediately. Deleting an organization deletes its work profiles.

### Review project access

In [Projects](/console), open **Access review** as the project owner. Check the project name, revision and capture time. The report covers your outgoing memberships and grants, including those on private previews. Access you received from another owner stays in **Organizations & teams → Join & review**.

1. Select **People** to check pending invitations, memberships, shared downloads, editors and preview reviewers. A member with a separate preview review can appear twice. Search by username to check every team. [Remove a departing teammate](#remove-someone-from-an-organization) across all teams.
2. Check **Apps** for branch scope and configured daily limits and **Automation** for repository access, monitoring and encrypted backup exports. [Pausing integrations](#pause-integrations-during-an-incident) keeps these entries visible and marked paused. It leaves team access in place.
3. Select **Save grants** to see editors and apps with save permission. Check the protected project branches at the top. Project protections do not extend to preview copies. **Within 24h** lists entries set to expire within a day of the capture time. Access can end earlier through revocation, changed revisions or provider settings.
4. **Refresh review** after changes. **Export full review** downloads the entire snapshot regardless of filters. It includes account, repository and branch names. Store it privately. Timestamps are Unix seconds.

The export omits credentials, SQL, database files and review feedback. It describes configured grants at one point in time. Check [security history](#review-security-history) for changes and **Account security** for sessions. Copies already downloaded remain outside the project.

#### Compare access reviews

Before a handoff, export a full review and keep it with your private change record. After making changes, open **Access review** again. Choose **Refresh review** if the panel is already open.

1. Expand **Compare with an earlier review** and choose the previous JSON file (up to 512 KiB). Your browser reads the file locally. Search and filter settings do not affect the comparison.
2. Check the capture time and revision. The project name must match. The earlier revision and timestamp must be at or before the current ones. New exports include a stable account fingerprint so the console can flag a different owner. For legacy files, confirm the owner yourself before comparing.
3. Read **New entries** and **No longer listed** together. A change in permission, scope, expiry or pause state puts the old row on one side and the new row on the other. An expired grant can disappear without anyone revoking it. Check for changes to the organization, team SSO, integration pause and protected branches as well.
4. For offboarding, search the current inventory for the departing username and check every team. Review independent app and workflow access. Check [security history](#review-security-history) for the actions taken. **Clear comparison** or **Refresh review** discards the imported report from the panel.

Only compare files you trust. Exports are unsigned and can be edited. Reused project names, identical labels and shortened connection IDs can hide replacements. Two matching reports cannot reveal temporary access granted and removed between captures.

### Require SSO for teams

Use this setting when every teammate must sign in through your organization’s identity provider. It covers all current and future teams in one organization. The owner keeps a separate personal login for administration and recovery. App tokens, workflow identities and downloaded copies have separate access controls.

1. Open **Projects → Organizations & teams → Manage → Organization SSO**. Test sign-in with a work profile in a separate browser. If you enable the rule before configuring a provider, new teammates cannot join until setup is complete.
2. Review **People & access**. Each person is labeled **Personal account** or **Work profile**. Invite their work profile and grant the access it needs. Save review feedback before [removing personal memberships and pending invitations](#remove-someone-from-an-organization). A personal account stays personal even if its email matches the work profile.
3. Refresh teams. Enter your owner password and select **Require SSO for teams**. If a personal invitation arrived while you were working, review it before trying again.
4. Invite teammates with codes from their work profiles. Check **Account security → Security history** for the policy change.

Removing the provider leaves the rule in place. To permit personal accounts again, confirm your password and choose **Allow personal invitations**. Previous memberships and grants stay revoked.

### Share a save with a teammate

Use **Projects → Organizations & teams** in the [free console](/console) to review a migration together. Each owner can create one organization with five teams and ten people per team, including pending invitations. Names are labels. Confirm the owner’s username with your teammate.

1. **Owner** — Open **Manage**, create an organization and add a team.
2. **Reviewer** — Open **Join & review** and generate an invitation code. Send it privately to the owner. The code reveals your username when used. It works once for 15 minutes. A new code replaces the old one.
3. **Owner** — Paste the code into the team and choose **Invite**.
4. **Reviewer** — Refresh teams, verify the owner and team, then accept. Membership alone gives no access to files.
5. **Owner** — Refresh teams and choose **Share** under the intended member. Choose **Access duration** (15 minutes, 1 hour, 4 hours or 24 hours), enter your password and select **Share this save**. The console starts at 1 hour. The file includes **all branches, snapshots and historical pages**. Only share disposable data.
6. **Reviewer** — Refresh teams and download the save or choose **Copy to my project** if your project slot is empty. Open Cloud SQL to test a change on your independent copy. Only open files from people you trust.

The grant ends at the selected deadline, when the owner replaces, restores or deletes the save, or when either side ends the membership. The owner can also select **Stop sharing**. Requests already served and independent copies stay with the recipient. Deleting an organization removes its teams and access grants while preserving personal projects.

**Check the deadline.** The timer starts when the server grants access. Both people can refresh teams to see the expiry in their own time zone. To change the deadline, stop sharing or revoke editing and issue a new grant. Other memberships, separate grants and preview reviews keep their own access rules. The 15-minute invitation code only controls joining a team.

### Remove someone from an organization

An account can belong to several teams. Removing someone inside one team leaves the other memberships active.

1. As the owner, open **Projects → Organizations & teams → Manage** and choose **Refresh teams**. Expand **People & access** to see each account once, with pending invitations, shared saves, editor access and preview reviews by team. The count includes invitees.
2. Verify the username and organization. Save any review feedback you need. Choose **Remove from all teams** and confirm. This removes the account’s current memberships and pending invitations across this organization in one operation. It ends shared access and removes the associated review decisions and notes. If the membership changed, refresh and check again.
3. Check **Account security → Security history** for the removals. Review recent edits and restore a protected save if necessary. Rotate any independent credentials the person held and disable their workplace sign-in at your identity provider if needed.

This action leaves the account, other organizations, downloaded copies and completed changes intact. A new invitation can grant membership again.

### Protect a branch from app and team saves

Keep `main` in the owner’s hands while teammates and services develop on their own branches.

1. In **Projects → Cloud SQL**, open **Branch protection** and select the branch.
2. Confirm your owner password and choose **Protect branch**. You can protect up to 32 names per project.
3. Editors can use **Run** to try a query, or **New branch** to fork the data and save changes there. **Load schema** refreshes the rules in an open tab.

Protection blocks saved SQL and new snapshots by team editors, project app tokens and Vercel workloads, including existing grants. A denied save returns HTTP 423 for editors or 403 for apps before consuming a query. A rule added during execution can cause a 409 conflict. Check the rules before retrying.

Everyone with read access can still read and copy data. Owners can save, replace or restore the entire file. The rules follow branch names through these operations. Independent database previews have separate access controls.

To allow saves again, choose **Remove protection** and confirm your password. Check existing grants first. They regain their previous write access immediately.

### Edit a shared project in Cloud SQL

For a working session, the owner can grant an accepted teammate **editor** access. Use disposable data. Editors can read all branches and snapshots and save to unprotected branches, including future saves and changes that feed connected GitHub Actions checks. They can copy query results. Only the owner can manage access, connect workflows, restore whole files or delete the project.

1. The owner opens **Organizations & teams → Manage**. Under the teammate, choose **Share** and set **Access duration** to 15 minutes, 1 hour, 4 hours or 24 hours. Enter your password, select **Grant editor access** and confirm the duration. Stop any existing review for that person first, even if it belongs to another team.
2. The editor opens **Join & review**, refreshes teams and selects **Open shared Cloud SQL**. Check the owner label, then create a branch before testing changes. An editor can work without a personal project.
3. **Run** discards changes. **Run & save** writes directly to the owner’s file. Branch and snapshot actions also save immediately. Each request counts against the editor’s own daily allowance. When another save wins, copy your SQL and reopen the project before retrying.
4. The owner can choose **Revoke editing** at any time. Removing the member or deleting the team also ends access. Grants expire at the selected deadline. An old tab cannot resume editing after a new grant.

**Recover from shared changes.** The first editor write that changes the file protects its previous contents separately from the two most recent saves. Later edits, revocation, expiry and ordinary history restores leave this checkpoint in place. Reload Projects and open **Organizations & teams → Manage**. **Restore and revoke** restores all branches to the checkpoint and ends every editor grant. This also undoes your own later changes. Download your current file first if you want both versions. **Keep changes** discards the checkpoint and leaves permissions unchanged. The next editor write that changes the file protects a new copy. Deleting the cloud project also deletes the checkpoint.

### Run SQL in the cloud

Open **Branch map** next to the Cloud SQL branch picker to trace parent branches, find named snapshots and identify protected branches. **Switch** keeps the current tab’s SQL draft and clears old results. Check the branch before running the draft. Searching and switching use the loaded branch directory without spending a SQL request.

Choose **Projects → Cloud SQL** and select a saved branch in the header. Each request runs PGArbor in a fresh WebAssembly instance on Cloudflare. Start with the festival template, save a branch and try this query.

```sql
SELECT channel, sum(tickets) AS tickets
FROM sales GROUP BY channel ORDER BY tickets DESC;
```

**Explore a branch.** Search **Public schema** by table or column name. Expand a table to see types and required columns. Choose **Preview 25 rows** to run a sample query without replacing your draft. For suggestions in the editor, press Ctrl + Space. Autocomplete covers simple lowercase names.

Opening Cloud SQL includes the saved branch schema. Switching branches hides unrelated suggestions. Choose **Load schema** if needed after switching branches or saving a change. Loading the schema and previewing rows each use one request. The explorer lists up to 512 public columns. Query `information_schema.columns` for larger catalogs.

Use **Run** to test changes on a disposable copy. Select SQL and press Ctrl or Cmd + Enter to run just that selection. **Run & save** executes the full editor after confirmation. The saved file changes only when the batch succeeds, all transactions finish and the project revision still matches. A failed statement discards the whole batch, even statements before a COMMIT. On a lost connection, reopen Projects and check the saved state before retrying. Use **Open database** for browser execution and session settings that last across queries.

#### Rewind one development branch

Use **Rewind branch** when an app needs to keep connecting to the same branch after a bad migration. A rewind restores the postgres database on that branch to a named snapshot and saves the displaced data on a new branch in the same operation. Other branches keep their current data.

1. Before changing a development branch, select it in **Cloud SQL** and choose **New snapshot**. Give it a name like `before-refund`.
2. As the owner, choose **Compare** beside the snapshot. The report shows what would change from the saved branch to that snapshot. For a queryable copy, use **Restore as branch**.
3. As the project owner, switch back to the original branch. Pause writers and check which apps use it. Under **Snapshots**, choose **Rewind branch** beside the snapshot you want. Check the commit, type the branch name and select **Rewind and keep backup**.
4. Compare the snapshot again and run a query to verify the restored data. Use the branch picker to inspect the previous state under the new `before-rewind-…` name. Editors and apps with access to all branches can access that branch too. [Protect it](#protect-a-branch-from-app-and-team-saves) to restrict saves.

**Compare** downloads the current project and opens the snapshot in a temporary browser worker. It uses no Cloud SQL requests and saves no branches. It checks public columns, indexes and constraints, and compares displayed row values across up to 32 ordinary public tables. Updates appear as one removal and one addition. Tables beyond 500 rows each or the 2,000-row budget per side can show counts only. Equal counts can hide changes. Reopen Cloud SQL if the revision has changed.

The backup shares the project’s 1 MiB limit. The rewind uses one Cloud SQL request and may expire the oldest save. If another save wins or the backup would exceed the limit, the rewind cannot overwrite the project. If the connection drops, reopen Cloud SQL and check the branch list and Activity before retrying.

Rewind is available for owner-managed development branches in the primary cloud project. The engine protects `main` from reset. Use **Restore as branch** for `main`, database previews and branches with engine reset protection. The separate owner-only save policy governs who may write.

#### Work with query tabs

Use **New tab** for a blank editor or **Duplicate tab** to copy the current SQL and branch. You can keep up to eight tabs open. To compare a migration by hand, run a query on main, duplicate the tab, choose a different branch and run again. Switch between the tabs to inspect both results. Opening and switching tabs uses no SQL requests.

- Each tab keeps its own draft, branch, undo history and last query results in this page. Changing the active tab’s branch clears its results and keeps the text. **Last run** shows the SQL behind the results if the editor text differs.
- A save that advances the database revision clears results in other tabs. Re-run those queries to refresh them. Changes in another browser may require reopening the project.
- **Run & save** applies the active tab’s full SQL to its branch. To keep a draft for later, use **Saved queries** in your own project or download a file.

**Take your tabs with you.** Before closing or reloading, choose **Tab files → Download tabs**. The plain JSON file contains all SQL text, including comments and literals, branch names and the active tab index. Keep it private. Results, credentials outside the SQL, undo history and database contents are excluded. If the file would exceed 1 MiB, use **Download SQL** on individual tabs.

To resume after signing back in, open Cloud SQL in the intended project and choose **Tab files → Open tab file**. Expand each draft to inspect it. Branch names must exist, but different projects can have matching names. Verify the project before choosing **Replace tabs**. This discards the open tabs and results. No SQL runs until you request it. **Cancel import** keeps your current workspace.

#### Export query results

Select a column heading to sort, filter the loaded rows, then choose **Export rows** to [pick columns and download JSON or CSV](/docs/playground/#sort-and-export-results). The browser creates the file from the current result without spending another SQL request. If the dialog warns that the result is partial, narrow your SQL query before downloading.

#### Save and reuse SQL

In your own project’s **Cloud SQL** editor, choose **Saved queries**, enter a title and select **Save query**. This stores the full draft, including comments and literals. Keep passwords, credentials and sensitive data out of saved SQL. For a local copy, choose **Download SQL** before leaving the editor. Unsaved drafts disappear when you leave.

- **Reuse a query.** Search by title, inspect the SQL and choose **Load query**. Confirm before replacing a different draft. Check the selected branch and choose **Run** to test. Loading leaves the branch unchanged and clears old results.
- **Update a query.** Edit the SQL in the main editor, then open **Saved queries** and select the original. Compare the saved text and current draft, edit the title if needed and confirm **Replace saved query**. Choose **New query** to save a separate copy instead. If another tab changed the query, refresh the list before replacing it.
- **Remove a query.** Select it and choose **Delete query**. Download any SQL you need first. There is no query recycle bin.

The library holds 20 named queries per project, each up to 8,192 characters. It is private to the owner and available across the project’s branches. Team editors, preview reviewers and app tokens have no access. Library actions consume no SQL requests. Only an explicit query save, replacement or restore stores SQL in the library.

Saved queries live separately from the database. Database exports, backups, previews and shared copies exclude them. Restoring a database save leaves the current library intact. Deleting the project or account deletes the library.

#### Back up and restore saved queries

Before deleting a project or closing an account, make a separate copy of the queries you need. A library backup contains every saved title and SQL statement, including literals and comments. It excludes unsaved drafts, database contents, project identifiers and query version history.

1. Open **Cloud SQL → Saved queries → Back up or restore queries**. Use **Download new library key** to create a new age identity or paste an existing public `age1…` recipient. Keep the private key file in a separate safe location. A lost key cannot be recovered.
2. Choose **Back up all queries**. The browser fetches the latest saved library, including entries hidden by search, encrypts it locally and downloads `pgarbor-queries.json.age`.
3. Test the backup before deleting anything. Select the archive and the matching key under **Restore saved queries**, then choose **Preview queries locally**. Inspect the SQL. Check the titles against the current library. Choose **Discard preview** to finish without uploading anything.
4. To restore into a project, open its own library and repeat the preview. Existing titles start unchecked. Rename a conflicting entry and check its box to add a separate copy. Choose **Add selected queries** to send only the selected titles and SQL to the cloud.

Imports create new entries together. Existing queries, editor text and database rows stay unchanged. Nothing runs. If another tab changes the project, fills the library or uses the same title, refresh the list and review again. After a connection error, check the list before retrying. Review the active database and branch before running any restored SQL.

#### Recover saved SQL without signing in

Visit [Check a backup](/console/recovery) and expand **Recover saved queries**. Choose the encrypted library and its private key, then **Open library locally**. Search titles or SQL. **Download selected SQL** saves one statement. **Download all as JSON** keeps every title and statement, even when search hides some entries. Both downloads are plaintext.

To try a query on a database backup, open the database on the same page using its own key if encrypted. Expand **Query backup locally**, pick a branch and choose **Load selected query**. Check the SQL before choosing **Run locally**. Each run starts from the original file and discards writes. **Clear backup and results** clears both files and the local editor from the page. Copies you downloaded remain on disk.

**Without the website.** Prepare a trusted PGArbor checkout and its console dependencies before going offline. From the repository root, run this once while connected.

```sh
mise install
mise exec -- pnpm --dir console install --frozen-lockfile
```

Use a new directory outside your repository for the plaintext files. Pass the path to your key file. Keep the key contents out of shell history.

```sh
mise run recover-queries -- "$HOME/backups/pgarbor-queries.json.age" "$HOME/keys/library.key" "$HOME/recovered-sql"
```

The command verifies and decrypts the library locally, then writes numbered files such as `01.sql` and an `index.json` that pairs each filename with its title. Existing directories are refused. No database connection is needed and no SQL executes.

#### Compare two branches

Which sales channels gained tickets after a change? With two saved branches, open the updated branch in Cloud SQL and paste the festival query above.

1. Choose **Compare branches** next to the branch picker. Set the baseline on the left to the original branch.
2. Check the draft and choose **Run on both**. PGArbor runs the entire editor on separate temporary copies at the same saved revision. Each branch uses one request. Even writes are discarded.
3. Under **Match by**, select `channel`. Each changed channel gets a before and after row with the changed total highlighted. The key must be unique and non-null on each side. **Entire row** counts duplicates and ignores row order.
4. For a schema check, choose **Public columns → Compare columns**. This reads the saved schemas without running the editor. It matches table and column names and checks data types and nullability. Constraints, indexes and column order are outside this comparison.

For a batch, choose a statement result. Include `RETURNING` or a final `SELECT` to see what a write did. Results compare text values, with SQL nulls distinct from strings. Use matching column names in the same order. Narrow results above 100 rows per branch or schemas above 512 public columns with a filtered query. A comparison only covers the rows your query returns.

#### Try a migration on a new branch

1. Pick your saved source branch and choose **New branch**. Name it `ticket-pricing`. The editor switches to the new branch and keeps your SQL text without executing it.
2. Choose **New snapshot** and name it `before-pricing`. PGArbor saves committed data and schema for the postgres database.
3. Use **Run & save** to apply a change on `ticket-pricing`. Replace the draft with a query and choose **Compare branches** to check the result against the source.
4. Under **Snapshots**, find `before-pricing` and choose **Restore as branch**. Enter a new name and choose **Restore and switch**. The snapshot's source branch keeps its changes even if a different branch was selected when you started recovery.

Branch creation, snapshot creation and recovery each save the project immediately and consume one request. They share the 1 MiB limit and can expire the oldest entry in save history. Use a named snapshot for branch recovery or **Projects → Save history** to replace the whole project.

Each account has 120 Cloud SQL requests per UTC day. Opening the editor loads the branch list and consumes one request. Failed executions also count. The browser editor remains available after the cap. Each batch has a 500 ms CPU budget, 8,192 characters of SQL and up to 16 statement results. The engine returns at most 100 rows per result and rejects large responses before saving. Keep the saved file under 1 MiB. This preview has no persistent Postgres network endpoint.

### Pause one SQL connection

If a deploy starts flooding your database, open **Projects → Integrations** in the [console](/console). Match the connection ID from [App connections](#find-a-noisy-app) to the project or preview. Check the branch and permissions before you act.

1. Select **Pause connection**, enter your PGArbor password and confirm. Look for **Connection paused since**. New requests using that token or Vercel grant return HTTP 401. Other apps keep running.
2. Fix the client and check [security history](#review-security-history). Pausing keeps the grant, its daily usage and its original expiration. If the credential might have leaked, revoke it and issue a replacement.
3. Choose **Resume connection** and confirm your password. The same credential works again if still valid. If the whole project is paused, resume project integrations first. Refresh access if someone changed the connection in another tab.

### Pause integrations during an incident

Open **Projects → Integrations** in the [console](/console) to review external access to your saved project. Compare token prefixes, permissions, last use and expiry. Vercel entries identify the team, project and any pinned preview deployment. GitHub entries show repository permissions and the latest confirmed backup upload. The panel never displays a bearer token.

1. **Contain access.** Select **Pause integrations**, enter your PGArbor password and choose **Confirm pause**. Look for **Paused since**. The pause persists across sign-outs and new saves. If the project changed, reload Projects and check the status before trying again.
2. **Review credentials.** Revoke suspect SQL tokens, Vercel grants and monitoring tokens in the panel. Check **GitHub Actions** and **Back up & verify** for repository and backup access. Revoking a repository deletes its linked PR previews. Download any previews you need first. You can replace grants during a pause.
3. **Review people separately.** Check [security history](#review-security-history) for unfamiliar access changes. Browser sessions and team access remain active. Check **Account security** for unfamiliar sessions and sign-in methods. Inspect **Organizations & teams** for unexpected members. If needed, [reset your password](#recover-a-forgotten-password). Password changes alone leave integrations configured.
4. **Restore access.** Choose **Refresh access**. Confirm each remaining grant, select **Resume integrations** and enter your password. A new grant added after your review requires another refresh. Unexpired grants resume together except for individually paused SQL connections. Revoked grants stay revoked.

| During a pause | What to expect |
| --- | --- |
| Project and preview SQL | App tokens and Vercel identities are rejected. You can still use Cloud SQL in the console. |
| GitHub Actions | SQL jobs, PR preview creation and cleanup, imports and preview checks are blocked. Existing previews keep their original expiry. |
| Scheduled backups | Exports and upload confirmations stop. Manual downloads still work. |
| Monitoring | Scrapes fail. External collectors may alert on missing data. |

A pause cannot recall data already delivered. Requests admitted before the pause may have used allowance. Expiration dates keep advancing. After resuming, check the latest monitoring scrape, run any missed backup workflow and confirm the artifact. Re-run needed PR jobs and clean up previews from closed PRs. PGArbor does not replay missed jobs.

### Connect an app

In Cloud SQL, choose **Use in app** to [test parameters and generate server code](/docs/cloud-sdks/#generate-code-from-cloud-sql) for the active tab and branch. Owners can test a project or preview before creating credentials.

[Install a Cloud SQL SDK](/docs/cloud-sdks/) for Node.js, TypeScript, Python, Go or Rust, or use the HTTP examples below.

Run a batch of SQL from a trusted backend against your saved project. Each HTTPS request opens an independent copy of the selected branch. You can try migrations and inspect results without changing the save. For a Vercel deployment, use [Vercel identity](#connect-vercel-without-a-stored-token). For a GitHub Actions job, use [workflow identity](#connect-github-actions) instead of storing a token.

1. In [Projects](/console), open **Connect an app**. Keep **Branch access** on `main` for these examples. Leave **Allow saves** unchecked. Confirm your PGArbor password and choose **Create SQL token**. If you joined through GitHub, first add a password in **Account security**.
2. Copy the token into your server’s secret store as `PGARBOR_SQL_TOKEN`. Keep it out of browser bundles, logs and repositories. The token can run SQL against future saves within its branch scope.
3. Try this in a Node.js module with the token in the environment. Use positional parameters for values. [Try an API request locally](/reference/) or [download the OpenAPI 3.1 description](/openapi.json) to generate a client.

```js
const token = process.env.PGARBOR_SQL_TOKEN
if (!token) throw new Error("Missing PGARBOR_SQL_TOKEN")
async function query(batch) {
  const response = await fetch("https://pgarbor.vercel.app/api/free/sql", {
    method: "POST",
    headers: {
      Authorization: "Bearer " + token,
      "Content-Type": "application/json"
    },
    redirect: "error",
    body: JSON.stringify(batch)
  })
  const id = response.headers.get("x-pgarbor-request-id")
  if (!response.ok) throw new Error("Cloud SQL HTTP " + response.status + (id ? " · " + id : ""))
  return response.json()
}
const result = await query({
  branch: "main",
  sql: "SELECT $1::int + 1 AS answer, $2::text AS guest",
  params: ["41", "O'Brien"]
})
console.log(result.results[0].rows, result.revision, result.remaining)
```

For Python with the same environment variable, use a server-side HTTP client such as Requests.

```python
import os, requests

response = requests.post(
    "https://pgarbor.vercel.app/api/free/sql",
    headers={"Authorization": "Bearer " + os.environ["PGARBOR_SQL_TOKEN"]},
    json={
        "branch": "main",
        "sql": "SELECT $1::int + 1 AS answer, $2::text AS guest",
        "params": ["41", None],
    },
    allow_redirects=False, timeout=20,
)
response.raise_for_status()
print(response.json()["results"][0]["rows"])
```

**Pass values separately.** A `params` array selects single-statement execution, even when the array is empty. Use `$1`, `$2` and so on for up to 128 values. Send text for numbers, dates and booleans, and use explicit casts such as `$1::int`. JSON `null` represents SQL NULL. Empty strings stay empty. Numbers, objects and text containing a zero byte are rejected. The JSON body can be up to 32 KiB.

Keep table and column names fixed or choose them from an allowlist. Parameters bind values only. Never interpolate untrusted data into the SQL string. Omit `params` for a batch of static statements. Each result contains text or null cells in column order.

**Save a change.** Only issue a save-enabled token to an app you trust to change or drop every table. Make a [backup](#restore-from-a-downloaded-backup) first. Run this once with the Node helper on a disposable project. The revision applies to the whole file.

```js
const { revision } = await query({ sql: "SELECT 1" })
const saved = await query({
  revision, save: true, branch: "main",
  sql: "CREATE TABLE app_check (id int); INSERT INTO app_check VALUES (1); SELECT * FROM app_check"
})
console.log(saved.revision, saved.results.at(-1).rows)
```

The default branch is `main`. Without `save: true`, changes are discarded even if the SQL commits. Saves require the latest numeric revision. Each admitted batch consumes one of the owner's 120 daily requests under project usage. Limit batches to 8,192 characters and 16 statements. Finish transactions within the request. Each result includes up to 100 rows and a `total` count. Large results can fail before truncation.

| HTTP status | What to do |
|---|---|
| 400, 413, 415 | Check JSON fields, revision, size and content type. |
| 401, 403 | Check expiry, revocation, exact branch name and save permissions. Send no browser origin, cookies or URL parameters. |
| 409 | Read the latest save and reconcile the change. A competing write or access change can invalidate a request. |
| 422 | Inspect the SQL error and branch name. |
| 429 | Check the remaining daily budget or slow down requests. |
| 5xx or timeout | Verify the latest data and **Activity** before retrying a write. |

Tokens expire after 24 hours. Keep up to two during rotation. **Activity** identifies the token by its short ID and shows the branch and outcome. Choose **Revoke** to stop further access. Restoring a save keeps the tokens active. Deleting the project removes them.

#### Limit an app to one branch

Choose **Load saved branches** under **Connect an app** or **Connect preview app**. The browser downloads the saved file to read its branch list without spending a SQL request. Choose the exact branch under **Branch access** before creating a token or authorizing Vercel. New console grants default to `main`. **All branches** explicitly includes branches added later.

For a grant limited to `review`, include `"branch": "review"` on every request. Omitting the field targets `main`. A different name, including a different case, returns HTTP 403 before SQL runs or uses the daily allowance. **Allow saves** applies only within the same scope. Even a branch-specific save advances the revision of the whole file.

Access follows the branch name across saves, restores and replacements. A branch recreated with the same name is accessible until the grant expires or you revoke it. Use a separate sanitized database for unrelated customers. Review existing grants under **Connect an app** or **Integrations**. Older grants retain access to every branch. To narrow one, issue a replacement, test it in your backend and revoke the original.

#### Set a daily connection limit

Give a CI job 20 requests a day so a retry loop can spend at most 20 of your account’s 120 requests. Other connections can use any remaining requests. The limit reserves no capacity.

1. Open **Connect an app** or **Connect preview app**, select one branch and enter a whole number from 1 to 120 in **Daily SQL request limit**. Leave it empty to share the full allowance. All-branch connections require an empty field.
2. Create the token or authorize Vercel. Every caller using that connection shares the counter, including Cloud MCP. Use separate connections for independent limits.
3. Go to **Projects → Integrations** to see today’s request count for every active project and preview connection, including connections without a cap. Choose **Refresh access** to update the counts.
4. Expand **Change daily limit** on a single-branch grant. Enter the new limit or choose **Remove limit** to return to the shared allowance. Confirm your password and select **Save daily limit**. The token or Vercel identity, expiry and permissions stay the same.

Changes apply to new requests. Lowering a limit below the current count stops further requests until midnight UTC or until you raise the limit. For example, after 12 requests, changing the limit to 15 leaves at most three more today. Changing a paused connection leaves integrations paused. Check [security history](#review-security-history) for the previous and new limits. The [access review](#review-project-access) includes configured caps and omits changing usage counts.

Each batch admitted for execution counts once, even on SQL errors or discarded changes. Inspecting a connection and requests rejected before execution cost nothing. At the limit, SQL returns HTTP 429 until midnight UTC. The response’s `remaining` tracks the account, so a connection can run out while the account still has requests left.

### Connect Vercel without a stored token

[Use a Cloud SQL SDK](/docs/cloud-sdks/#vercel-identity) or follow the HTTP example below. A Vercel Function can query PGArbor using a [Vercel-issued identity](https://vercel.com/docs/oidc/reference) scoped to one connection. Enable OIDC in the Vercel project and install `@vercel/oidc` 6.0.8 or later in your server app. Keep the exchanged JWT private. The same short-lived token can serve multiple requests until expiry.

1. In [Projects](/console), choose **Connect an app** for production or **Database previews → Connect preview app** for an isolated deployment. Check **Use Vercel identity**.
2. **For a preview**, choose **Reserve audience**. Copy the reserved URL into `PGARBOR_AUDIENCE` for that deployment only and deploy your app. For example, run `mise exec -- vercel deploy --env PGARBOR_AUDIENCE="$PGARBOR_AUDIENCE"` from your linked app with the variable set locally. Wait for the deployment ID (`dpl_…`). Call SQL at runtime after authorization. Builds and requests before authorization cannot use the reservation. If you closed the panel, reserve again to recover the same unused URL.
3. Enter the team slug, team ID (`team_…`) and project ID (`prj_…`) from Vercel settings or the linked app’s `.vercel/project.json` (`orgId` and `projectId`). For previews also enter the exact deployment ID. Leave **Allow saves** off to discard changes. Confirm your password and select **Authorize Vercel**. For previews, verify **OIDC audience** matches the reserved URL. For **production**, set `PGARBOR_AUDIENCE` to the issued URL and deploy now.
4. Run this code only inside the trusted deployment. Keep SQL under server control and bind user values. Check **Activity** for the connection ID.

Each new preview deployment needs its own reservation and authorization. Replacing an environment variable and redeploying creates another deployment ID. Revoke old connections after switching. A database preview can have two active connections and one unused reservation. Removing the preview removes all three.

```js
import { getVercelOidcToken } from "@vercel/oidc"

export async function query(sql, params = []) {
  const audience = process.env.PGARBOR_AUDIENCE
  if (!audience) throw Error("Missing PGArbor audience")
  const token = await getVercelOidcToken({ audience })
  const response = await fetch("https://pgarbor.vercel.app/api/free/sql", {
    method: "POST",
    redirect: "error",
    headers: { Authorization: "Bearer " + token, "Content-Type": "application/json" },
    body: JSON.stringify({ sql, params })
  })
  if (!response.ok) throw Error("Cloud SQL HTTP " + response.status)
  return response.json()
}
```

**Choose the trust boundary carefully.** Production grants last 30 days and trust all production deployments and builds of that Vercel project, including older deployments. A preview grant trusts only one preview deployment and expires with its database copy or after 24 hours, whichever comes first. Pass the preview audience through runtime configuration that does not require a redeploy. A redeploy creates a new deployment ID and requires a new grant. Development and custom environments are excluded. Do not authorize untrusted PR code. Each grant uses one of two app access slots. [Choose the branch scope](#limit-an-app-to-one-branch) before authorization. Use **Revoke** to stop access early.

### Database previews

Try a migration or recover missing records on a private copy of your current or previous cloud save. Each preview includes every saved branch and snapshot. A preview has its own 1 MiB limit. Only the owner can download it. The owner can also [authorize an app](#connect-a-preview-app) to save changes to this copy. The owner can invite a [team reviewer](#review-a-preview) to query a specific revision. A link selects the copy after sign-in and grants no permissions.

1. Open [Projects](/console) → **Database previews**. Choose **Source save**. Name a preview `checkout-migration` and choose **Create preview**. The prefix `pr-` is reserved for GitHub.
2. Choose **Open preview**. Check the green banner and select a branch. **Run & save** persists changes in this copy. The source and its save history stay unchanged. Preview saves have no undo.
3. Choose **Projects → Download** to keep the full file. Open it locally with the [dashboard](/docs/dashboard/). Check the branch before running queries.
4. Delete the preview when finished. You can keep two at once. Access ends after 24 hours or on project deletion. There is no automatic merge back into the source.

**Compare with project.** As the owner, open **Database previews → Compare with project**. The left side is the selected project revision. The right side is the saved preview. The original save is selected when retained. For an uploaded backup or an expired source, the comparison starts from the project revision displayed in Projects. Differences can include later edits to the project.

Select a shared branch to inspect public columns, indexes, constraints and row counts. **Download comparison** exports revision identifiers, branch names, definition changes and row impact as JSON. Definitions may contain sensitive values. This report cannot restore a database. Use **Download** for the complete saved preview. Comparison reads both files into disposable browser workers. Reopen and refresh to check newer saves. Unsaved edits and staged migrations are excluded.

**Before deleting a preview.** Use the trash button to check the saved revision, app credentials and team review decisions. The console also flags staged migrations, imported SQL and unused Vercel audience reservations. **Download saved database** keeps the saved branches and snapshots. Export the migration receipt and preserve review notes separately. Staged changes are outside the download.

Choose **Delete preview** to permanently remove this copy and end its grants. The source project, repository connection and pull request stay in place. A GitHub check pinned to the removed copy will fail. If the preview or its access changes while the dialog is open, choose **Review again**. For a newer saved revision, cancel and refresh the preview list. Expiration and automated cleanup still run on their own schedule.

**Automate it for pull requests.** [Connect GitHub Actions](#connect-github-actions) with **PR previews** selected. Leave **SQL access** off if you only need automatic copies. Copy the [PR notification](https://github.com/alliecatowo/pgarbor/blob/main/.github/workflows/pgarbor-preview-event.yml) and [preview workflow](https://github.com/alliecatowo/pgarbor/blob/main/.github/workflows/pgarbor-preview.yml) into `.github/workflows/` on main. Keep both filenames and workflow names unchanged. Open **Configure PR previews** under the repository and use **Copy command** to set the GitHub repository variable `PGARBOR_PREVIEWS` to its connection ID. The command replaces that variable if it exists. Keep the environment restricted to main. The preview workflow can create and retire copies. Only connections with **SQL access** allow the separate SQL workflow to read the source.

Opening or reopening a same-repository PR into main creates a private copy identified by repository and PR number. Follow the link in the Actions run summary. Closing the PR deletes its copy after the workflow runs. If environment approval is required, approve cleanup too. Connection expiry or revocation also ends access. Run **Sync PGArbor PR database** manually with the PR number to retry a failed job or recreate an expired preview. Repeated runs preserve an active copy and its original deadline. If both slots are full, download and remove an unused copy first.

The notification job has no token permissions. The second workflow runs from the default branch and checks current PR state through the GitHub API. It never checks out PR code, imports migrations or refreshes your changes on push. Keep untrusted code out of this [privileged workflow](https://docs.github.com/en/actions/reference/security/secure-use). Apply reviewed SQL in the preview editor. Requests share the owner's daily Cloud SQL allowance.

### Test a saved PR preview in GitHub Actions

Enable **PR previews** and **Preview SQL checks** when connecting the repository. Leave **SQL access** off to keep the source project private. Existing connections keep their original permissions. To reconnect, download any previews you need first. Revoking the connection deletes its previews.

1. Protect `main` and the `pgarbor-cloud` environment. Commit [pgarbor-check.yml](https://github.com/alliecatowo/pgarbor/blob/main/.github/workflows/pgarbor-check.yml) under `.github/workflows/` on main. Anyone who can change that workflow and run it can read the repository’s preview data.
2. Save your migration in the PR preview. Open **Database previews → Copy check command** and run the command with GitHub CLI. GitHub issues a single-use identity scoped to this connection, PR, preview and revision.
3. Check the Actions run and PGArbor Activity. The sample writes two rows and verifies their sum on an isolated copy of the preview’s `main` branch. The writes disappear after the run. Replace the SQL and assertion on trusted main to check your own schema. Keep PR code, arbitrary SQL inputs and query results out of workflow logs.

A changed revision, closed preview or expired connection fails the check. Refresh the preview list and copy a fresh command after saving changes. Each admitted check uses one request from the owner’s daily allowance.


#### Check approved migrations

Use this optional check to catch a push after review. Update [pgarbor-check.yml](https://github.com/alliecatowo/pgarbor/blob/main/.github/workflows/pgarbor-check.yml) on trusted main first. The workflow reads PR metadata and requests a single-use identity. It never checks out PR code.

1. [Import SQL files](#import-files-from-github) from one commit of the open PR. In its preview, test and save those files on the database branch `main`. Local files or files from other commits or PRs make the batch ineligible.
2. [Request a review](#review-a-preview). Share the migration receipt with at least one reviewer. All active reviewers must approve this revision.
3. In **Database previews → Team reviews**, refresh reviews and choose **Copy approval check**. Run the command in your terminal. It includes the full commit as `approved_head`. Leaving that input empty runs the ordinary SQL check without verifying approval.
4. Look for **Verified team approval** in the Actions log. The workflow checks the PR head before and after SQL. A closed PR, fork, changed head, pending decision or missing approval fails the approved check. After a push, import and test the new files on a fresh preview and request review again.

This is a point-in-time check of the last saved migration batch. Earlier changes, unimported files and later pushes fall outside its scope. Owners can end reviews, which removes those decisions from the active set. This manual run does not enforce a GitHub merge rule or a required reviewer list.

### Connect a preview app

Run a staging backend or an agent against one disposable copy. A preview token covers [one named branch or all branches](#limit-an-app-to-one-branch) in that copy, including later changes. It cannot address the source database, sibling previews, account settings or downloads. The copy starts with the source data, so use sanitized fixtures and trusted apps.

1. Open **Projects → Database previews**. Check the repository and PR number or the manual preview name. Choose **Connect preview app** inside that card.
2. Leave saves off to discard writes. To test persistent migrations, enable **Allow saves**. Confirm your password and create the token. Up to two tokens can be active per preview.
3. Set `PGARBOR_SQL_TOKEN` in the trusted staging backend's environment. Use the [same SDKs](/docs/cloud-sdks/) or [SQL endpoint](#connect-an-app). No preview ID or URL change is required. Never put tokens in PR comments, public frontend variables or jobs that execute untrusted PR code.
4. Read the preview revision before saving. Saving changes only this copy and ends reviews of the previous revision. Refresh the preview list after app writes. **Activity** shows the token ID, repository when connected, preview name and branch. Requests count toward the owner's daily preview usage.
5. Choose **Revoke** or delete the preview. Both expiry and repository disconnection end access. Closing a PR retires the database when the cleanup workflow completes. Recreating the same PR preview requires a fresh token.

For example, use this with the Node client on a preview of **Canopy Festival**. Check the result in the preview editor, then open the source and confirm the prices are unchanged.

```js
import { Client } from "@pgarbor/cloud"

const staging = new Client()
const { revision } = await staging.query("SELECT price FROM shows WHERE id = 1")
const result = await staging.save(
  "UPDATE shows SET price = $1::int WHERE id = 1 RETURNING price",
  revision, { params: ["25"] }
)
console.log(result.results[0].rows)
```

### Connect multiple repositories

One free project supports three repository connections and two active previews in total. To test an API change alongside a frontend change, connect each repository under **Projects → GitHub Actions → Add repository**. Install the preview workflows in each one and set its own connection ID.

For example, `studio/api #42` and `studio/web #42` are separate databases. Each starts from the latest project save when its PR opens. Check **From save** before comparing them. You can follow a PR link from **Database previews**, run SQL on either copy, and request a review on the exact revision you tested. Reviewers see the repository name. Closing or revoking one repository’s preview leaves the other intact.

These copies do not synchronize. To test both migrations together, apply both reviewed SQL batches to one preview. The project’s two slots also include manually created previews. If a job hits the limit, free a slot and run **Sync PGArbor PR database** again.

### Test migrations together

Want to know whether two releases work together? [Import from GitHub](#import-files-from-github) or download the reviewed UTF-8 `.sql` files from both commits. Open one preview as its owner, select a saved branch and choose **Migrations**.

1. **Add SQL files** from each checkout. Expand **Inspect SQL** to check exactly what will run. Use the arrows to put prerequisites first, such as creating a table before loading its rows.
2. Select **Test files**. Check the command tags for each file and the database size before and after. A failure identifies the file when the engine returns a SQL error. Correct the file locally, remove the old copy and add it again.
3. Choose **Save tested result** to copy the exact tested database into this preview as one new revision. Saving ends active reviews and clears their feedback. Invite reviewers again once you have verified the result in Cloud SQL.

Testing sends the SQL to hosted compute. Local file names stay in your browser. The service holds one successful test per account for up to ten minutes, or until the preview ends or changes. A successful test on another preview replaces it. Changing file order requires a fresh test. The source project and other previews stay untouched.

Each test costs one daily request. Use up to eight files, 16 statements and 8,192 characters combined within a 32 KiB JSON request. Finish transactions inside each file. Even if an earlier file commits, a later failure leaves the saved preview unchanged. The result must fit in 1 MiB.

#### Try it with three ticket sales

Use a fresh preview that has no `arbor_events` or `arbor_tickets` tables. Download [001-events.sql](https://raw.githubusercontent.com/alliecatowo/pgarbor/main/console/examples/001-events.sql) and [002-tickets.sql](https://raw.githubusercontent.com/alliecatowo/pgarbor/main/console/examples/002-tickets.sql) or copy both into a PR in your connected repository.

1. Add both files to **Migrations**. Put the tickets file first and choose **Test files**. File 1 fails because it references the events table before it exists. The preview revision stays the same.
2. Move the events file to the top, test again and save the result. This time the three tickets have a valid event.
3. In the same preview branch, run this report.

```sql
SELECT e.name, count(*) AS tickets, sum(t.price_usd) AS revenue_usd
FROM arbor_events e
JOIN arbor_tickets t ON t.event_id = e.id
GROUP BY e.name;
```

Expect one row for **Moonlight Sessions** with **3 tickets** and **$85** in revenue. Invite a reviewer to verify the total or delete the preview when you finish.

#### Review a refund migration

Start with the two ticket files above saved in a development project. Open a new PR that adds [003-refunds.sql](https://raw.githubusercontent.com/alliecatowo/pgarbor/main/console/examples/003-refunds.sql) to your repository. The file records one full refund against ticket 101 and keeps the original sale.

[Import the file](#import-files-from-github) from that PR into its preview. Test and save it on `main`, then request a team review with the receipt included. Ask the reviewer to run this reconciliation query.

```sql
SELECT count(*) AS tickets, sum(t.price_usd) AS net_usd
FROM arbor_tickets t
LEFT JOIN arbor_refunds r ON r.ticket_id = t.id
WHERE r.ticket_id IS NULL;
```

Expect **2 tickets** and **$60** after the $25 refund. The original sales table still holds all three purchases. Try inserting another refund for ticket 101. The primary key rejects a second refund. After approval, [check the reviewed commit](#check-approved-migrations) before merging. The sample GitHub check verifies the receipt, team decisions and a SQL probe. To enforce the $60 total in CI, put this query and its expected values in the trusted workflow on main.

### Import files from GitHub

With an active [PR preview](#database-previews), you can send selected migrations from a private or public repository to the project owner. GitHub Actions reads the files. PGArbor never receives your GitHub repository token.

**Set up once per repository.** Verify that the repository variable `PGARBOR_PREVIEWS` points to the intended owner’s connection before sharing private SQL. Restrict the `pgarbor-cloud` environment to main and require a trusted reviewer for sensitive repositories. Install [pgarbor-import.yml](https://github.com/alliecatowo/pgarbor/blob/main/.github/workflows/pgarbor-import.yml) under the same name in `.github/workflows/` on main. It requests read access to contents and pull requests plus an OIDC identity. The connection needs **PR previews** only.

1. Review an open PR from the same repository into main. Copy the full 40-character head commit SHA you reviewed.
2. In **Actions → Import PGArbor PR migrations → Run workflow**, select main, enter the PR number, paste the SHA and list changed files in order, for example `db/001.sql,db/002.sql`. Use simple relative paths with letters, digits, spaces, dots, dashes and underscores. For larger batches or unsupported paths, use local files instead.
3. Follow **Open preview** from the run summary. Choose **Migrations → Browse PR files**. Check the repository and commit, add the batch and expand **Inspect SQL**. Add files from a second preview or your local checkout to test changes together. Execution starts only when you choose **Test files**.

The workflow checks the [PR file list](https://docs.github.com/en/rest/pulls/pulls#list-pull-requests-files), reads [contents at the pinned commit](https://docs.github.com/en/rest/repos/contents#get-repository-content) and rechecks the head. If the PR moves, review the new commit before importing it. Previously added files stay pinned in your open editor. Remove them and refresh the picker to switch versions.

Each import replaces the previous batch for that PR preview. PGArbor stores the paths, SQL and commit alongside the preview until replacement or preview deletion. Only the owner can fetch these files. The resulting database changes can be shared with reviewers. Keep credentials and sensitive data out of migrations.

### Verify a migration receipt

After **Save tested result**, return to **Projects → Database previews** and expand **Migration receipt** on the saved copy. It describes the last batch on the named branch. Files appear in execution order. A GitHub link appears only when the submitted SQL matches that owner’s current imported path and commit at test time. If an import changes before testing, remove the old files and refresh the picker. Files without a linked import appear as **Unlinked SQL**.

1. Choose **Download** for the database and **Export receipt** for the matching JSON. Keep the two files together.
2. Select the downloaded `.pga` under **Check a downloaded .pga locally**. The browser compares its size and SHA-256 with the recorded output without uploading the file.
3. For an offline check, run `shasum -a 256 checkout.pga` with your actual filename. Compare the result with `imageSha256` in the JSON. The `inputSha256` field identifies the database before the batch. Each file digest covers the UTF-8 SQL sent for execution, after decoding any leading byte order mark.

The checksum helps detect a mismatched copy. The JSON is unsigned and describes a single revision. A later save clears or replaces the receipt. A receipt can retain commit references after the source PR closes, including when you combine files in another preview. Keep exported receipts private.

### Review a preview

Ask a teammate to verify a migration against the exact data you plan to discuss. A review covers all branches of one saved preview revision. Use disposable fixtures. Reviewers can read and copy query results, including sensitive values if you put them in the database.

1. **Owner** — [Invite a teammate](#share-a-save-with-a-teammate). After they accept, open **Database previews → Team reviews** on the relevant copy. Choose their username and team, enter your PGArbor password and choose **Request review**. Check the revision before sharing. To include [the migration receipt](#verify-a-migration-receipt), tick **Share the migration receipt**. This lets that reviewer export checksums, repository names, paths and commits across the entire batch. Leave it unchecked to keep these details private.
   Choose **Copy review link** next to the assigned reviewer and send it to them privately. The link identifies one review. Forwarding it grants no access. **Owner link** in Database previews remains private to the owner.
2. **Reviewer** — Follow the review link and sign in with your invited account. If sign-in completes in a different tab, reopen the link there. You can also open [Projects](/console) and select the pending review button, or open **Organizations & teams → Join & review**. Verify the owner, team, preview and revision. Checking the link uses no SQL requests. Choosing **Review preview** uses one.
3. Select a branch and run SQL. Each run starts from the pinned save and consumes your own daily allowance. You can test a write and query it in the same batch. PGArbor discards the write when the batch ends. Review access gives you no database download, save, or source project permissions.
4. Choose **Approve revision** or leave a note and **Request changes**. Feedback is visible to the owner and reviewer. Keep secrets and query results out of notes. Owners can [check approved migrations](#check-approved-migrations) in GitHub Actions. Your decision does not automatically block a merge.
5. **Owner** — Choose **Refresh reviews** to read the decision. **End review** revokes access and clears feedback. Saving any change to the preview, including a new branch or snapshot, ends all reviews on the prior revision. Request a new review after making changes.

Removing a member, deleting their team or retiring the preview also ends access. An expired or revoked grant cannot run another query. Results already displayed or copied remain with the reviewer. A separate project editor or file-sharing grant stays independent.

### Connect GitHub Actions

Choose what each repository can do with a short-lived GitHub Actions identity. Protect the main branch and restrict the `pgarbor-cloud` environment to main. Require reviews before deployment. Use test data only.

- **PR previews** is selected by default. The [preview workflows](#database-previews) can create or retire copies for this repository. Opening a link still requires the project owner's account.
- **SQL access** allows `pgarbor-cloud.yml` to run a disposable batch against the saved main branch. Anyone who can change and run that workflow could read project data. Enable it only for trusted repositories.

1. In [Projects](/console), open **GitHub Actions → Fill from GitHub CLI**. For a second or third repository, choose **Add repository** first.
2. In your repository, get the canonical name, repository ID and owner ID with the GitHub CLI.

```sh
gh api 'repos/{owner}/{repo}' --jq '[.full_name, .id, .owner.id] | @tsv'
```

3. Paste the output line into **Repository** to fill all three fields, or enter them manually. Verify the owner and repository IDs, select permissions and confirm with your PGArbor password. The connection ID identifies this repository and grants no access by itself.
4. Choose **Install workflows → Download Git patch** for that repository. The patch includes both preview workflows for PR previews, the check workflow for preview SQL checks and the [manual SQL workflow](https://github.com/alliecatowo/pgarbor/blob/main/.github/workflows/pgarbor-cloud.yml) for SQL access. Opt into [migration imports](#import-files-from-github) only if you want to send selected PR files to PGArbor.
5. Move the patch to the repository root on a new branch. Inspect the contents and run the displayed `git apply --check` and `git apply` commands. These patches add files under `.github/workflows/`. If files already exist, compare them manually. Commit only the workflow files, review their permissions and merge to main. No credentials or connection IDs are included in the patch.
6. For previews, [set the repository variable](#database-previews) from **Configure PR previews** after the workflows land on main.
7. For SQL access, expand **Check main at revision** on the connected repository. Review the saved project revision, then choose **Copy SQL check**. The command targets the selected repository even when your terminal is in a different checkout. Approve the environment deployment if required. Update older copies of `pgarbor-cloud.yml` before passing a revision.

```sh
gh workflow run pgarbor-cloud.yml --repo OWNER/REPO --ref main -f connection=YOUR_CONNECTION_ID -f revision=7
```

Replace `7` with the saved project revision. GitHub binds that revision and the connection ID into the token audience. If another save wins before admission, the job stops with HTTP 409 without spending a SQL request. Refresh Projects and review the change before dispatching again. A successful check describes the copy admitted at that revision. It cannot prevent a later save.

The example checks a SQL result and verifies that a second use of the token fails. To check your own migration, edit the fixed SQL and assertion together on a reviewed branch. Keep untrusted code, inputs and PR checkouts out of the job. Never print credentials or customer data. Each batch consumes one Cloud SQL request and appears under **Activity** as **GitHub Actions**. Changes are discarded, including committed transactions. The job cannot save, change branches, download a database image or administer the account.

Each connection lasts 30 days. **Revoke access** stops new requests and deletes that connection’s previews and reviews. Already admitted requests can finish. Project deletion removes all connections. To change permissions or renew, download any previews you need, revoke and reconnect. Update the repository variable with the new ID. Signing out leaves connections active.

The endpoint accepts only a JSON POST to `https://pgarbor.vercel.app/api/free/github/query` with `connection`, `sql` and a positive integer `revision` for pinned runs. Send a fresh [GitHub OIDC token](https://docs.github.com/en/actions/reference/security/oidc) as a Bearer token with audience equal to the endpoint followed by `#CONNECTION_ID/main/REVISION`. Older workflows that omit the revision use `#CONNECTION_ID` and check the latest save at dispatch processing. Each token is single-use. Custom issuers or custom subject templates outside the standard repository and environment formats are unsupported.

### Track account usage

Open **Projects → Usage** in the [console](/console). Check how many of your 120 daily Cloud SQL requests remain, switch between 7 and 31 days, and select a date to see where the requests went. Each day starts at midnight UTC. The Free plan has no overage charges. When you reach the limit, you can still work locally or use the browser editor.

- **Your allowance** covers your project and previews, migrations you test, GitHub SQL jobs on your connection and any queries you run on a teammate’s project. Opening Cloud SQL counts as one request. A rejected stale revision costs nothing. SQL errors and conflicts after admission use a request.
- **A migration test** uses one request for the entire batch. Saving the tested image uses no additional request. Preview provisioning, reading usage and downloading files also use no SQL allowance.
- **Storage now** counts the current file, previous saves, the protected editor checkpoint, previews and a staged migration result. Each file has its own 1 MiB limit. Branches and snapshots live inside the file. Separate copies each count at full size, even when identical. An expired copy counts until cleanup removes it.

**SQL compute** shows the CPU time and elapsed time for the timed requests on the selected date. CPU counts work inside the SQL Worker. Elapsed time also includes waiting there. Neither includes browser time or the entire request through the gateway. The results arrive asynchronously. Check the timed count and refresh if coverage is partial. A missing measurement leaves the request in your daily count.

**Response data** counts the body bytes PGArbor prepares for successful account requests and SQL errors (HTTP 422), before compression. The breakdown covers SQL and migrations, downloaded database files, scheduled encrypted exports, monitoring and other account API calls. Manual backup encryption runs locally, so its download counts under database files. Shared reads count toward the signed-in reader. Token and job responses count toward the owner. Results may arrive late. Requests for public pages and sign-in, headers and most rejected requests are excluded. Canceled downloads can still count. These figures do not determine your bill.

**Usage reporting ID** reveals the stable label included in your usage CSV. If you choose to participate in a cost study, use **Copy reporting ID** to provide the label privately to the PGArbor operator. This lets the operator match your account’s metering records over time. The ID cannot sign in, run queries or download your project. Keep it out of public issues and screenshots.

**Export 31 days** downloads a CSV in UTC. Columns include timed requests, SQL CPU and elapsed milliseconds, and a stable reporting ID for matching exports. Keep it private. Five response-byte columns follow the reporting ID and the `transfer_full_day` flag. Blank transfer fields predate measurement. The first measurement day and today have flag 0. Flag 1 means the measurement window spans that closed day. Individual records can still be missing. If there are no timed requests, both durations are blank. A recorded zero is possible at millisecond precision. Blank rows before metering began have no usage measurements. Earlier requests on the rollout day count toward the allowance even when their source is unknown. The storage columns show the sample count and the mean and highest observed logical sizes in bytes. Sampling runs once per hour while a cloud project exists. A blank size means there was no sample. Short-lived previews may fall between samples. These figures exclude infrastructure overhead, provider backups and metadata.

Deleting a project clears its activity. Account-level counts and sampled sizes remain in the rolling 31-day report, including when you create another project. Deleting the account removes its usage records.

#### Plan capacity from your history

Choose **Usage → Plan capacity** to compare proposed [Builder and Team plans](/pricing/) against a month of traffic. This runs in your browser. There is no checkout, subscription change or overage charge.

1. Choose **2×** to model twice the traffic. Check the busiest day and how many days would exceed the Free request limit. The multiplier resets your edits. A day with 75 requests would reach 150 at 2×, exceeding the free allowance by 30.
2. Adjust the member, project and concurrent preview counts for the whole team. The planner starts with one member and your current projects and previews. Storage starts at the higher of current retained bytes and the largest hourly sample in your report. Growth in requests does not automatically multiply stored data.
3. Check the compute and outbound estimates. Fill in missing values or replace them with your own figures. Enter the minimum number of **Backup days required**. This starts at one day. Enter zero if retention is optional. Builder proposes three days and Team proposes seven.
4. Select **Add a PR preview workload** for extra work beyond the baseline. Enter additional PRs in a 30-day month, runs per PR including retries, active seconds per run, peak concurrent copies, MB per copy and outbound MB per run. Count only work missing from your baseline. Use the same peak if you expect all these extra copies to overlap with existing previews.
5. Choose **Monthly** or **Yearly**. The smallest proposal that meets all seven requirements determines the 12-month estimate. **Download estimate** saves the baseline, additional workload, proposed limits, exceeded limits and totals as JSON. Prices are in US cents. If both plans fall short the recommendation and total are null. The file contains usage estimates, so review it before sharing.

For example, 60 PRs with three two-minute runs each add 180 runs and six compute hours. Three simultaneous 100 MB previews add 0.3 GB of peak storage. At 2 MB per run they add 0.36 GB outbound. With three existing previews, the peak of six exceeds Builder’s five. The model assumes a full copy per preview. It does not estimate storage savings from shared pages.

The planner uses up to 30 complete UTC days, excluding the first tracking date and today. It includes idle days. It scales daily averages to 30 days and applies the selected traffic multiplier. SQL uses elapsed Worker hours. If any included request lacks timing, compute stays blank. Outbound uses its own tracking dates and uncompressed response bytes. A GB is one billion bytes. New accounts can enter estimates immediately.

These are planning estimates. A daily cap can hide unmet demand, short-lived copies can fall between storage samples, and timing and transfer records can arrive late. Account data excludes requests charged to teammates. Closing or refreshing usage clears your edits.

### Export usage to Databricks

Compare daily SQL activity, response bytes and sampled storage with your own operational data. This is a manual export. PGArbor never receives your Databricks credentials. Your workspace may charge for storage and SQL compute.

1. In the [console](/console), open **Projects → Usage → Export 31 days**. Use the original CSV. If today is your first measured day, export again after midnight UTC.
2. From a PGArbor checkout with mise installed, replace the date in the filename and prepare a private copy locally.

```bash
csv="$HOME/Downloads/pgarbor-usage-YYYY-MM-DD.csv"
output=$(mktemp -d)
mise run cloud-databricks prepare "$output" "$csv"
cat "$output"/pgarbor-usage-*.json
```

Review the JSON Lines before sharing it. Each row contains a closed UTC day, usage counters, a format version and a stable account pseudonym. Keep it private. The export excludes SQL text, database contents, names and the original reporting ID. Missing measurements stay null. The export day and blank days before measurement began are skipped.

You can supply up to 31 CSVs from one account. Identical days count once. If two reports disagree, check for late measurements and choose the corrected report before retrying.

3. Choose a dedicated private Unity Catalog volume directory where you can read and write files. Replace the workspace host and volume path below. Run the local check to install the pinned CLI and test against a loopback server. Then [sign in with a named profile](https://docs.databricks.com/aws/en/dev-tools/cli/reference/auth-commands) and confirm the workspace before uploading.

```bash
mise run cloud-databricks check
mise exec databricks-cli@1.33.0 -- databricks auth login --host https://YOUR-WORKSPACE --profile pgarbor
mise exec databricks-cli@1.33.0 -- databricks auth describe --profile pgarbor
mise run cloud-databricks upload pgarbor dbfs:/Volumes/main/usage/pgarbor "$csv"
```

Upload rebuilds the file from the same CSV inputs. Keep them unchanged. Use letters, digits, underscores and hyphens for path components. The [CLI](https://docs.databricks.com/aws/en/dev-tools/cli/reference/fs-commands) writes a content-addressed file without overwriting and reads it back for a byte comparison. A matching file makes a retry safe. If verification fails, check the profile, permissions and existing file before retrying.

4. Edit the volume path in the [SQL template](https://github.com/alliecatowo/pgarbor/blob/main/console/ops/hosted/usage.sql) and run its statements in order in one Databricks SQL session. The [read_files function](https://docs.databricks.com/aws/en/sql/language-manual/functions/read_files) reads every matching batch. Inspect the exceptions before using the summary. Conflicting versions of an account day are excluded. Compare reported days with your expected dates, timed requests with total requests and full transfer days with reported days. Gaps can understate totals. These measurements are for analysis only.

Deleting your PGArbor account leaves copies in your downloads, local output directory and warehouse. Manage their retention separately.

### Check Cloud SQL activity

Choose **Activity** in Projects or Cloud SQL. The daily request meter follows your account across project deletion and resets at midnight UTC. The file meter covers the current project including its branches and snapshots. A warning appears at 108 of 120 requests. Checking or exporting activity uses no Cloud SQL quota.

Choose **Chart metric** to plot request volume, error rate, compute p95 or total measured CPU. **UTC intervals** switches between twelve five-minute intervals, 24 hours and seven days. The newest interval is partial. The chart uses retained events, so older gaps can reflect the retention limit. Error rate divides errors by completed requests. Pending outcomes stay out of the denominator. Missing timings leave a gap.

Select a bar or choose **Inspect peak** to list the requests from that interval. Ties select the most recent peak. **Errors only** shows failed commands, conflicting writes and unavailable compute. **Refresh** fetches the latest data. **Export JSON** downloads all retained events, including those hidden by your filters. Times in the export are Unix seconds and elapsed durations are milliseconds.

**Project warnings** checks the last 15 minutes of retained events when you open or refresh Activity. Select a warning to isolate failed, conflicting, interrupted or slow requests. The slow request list includes calls above two seconds. Warnings use the full project sample even when you filter the chart. To receive notifications while the editor is closed, [install the health workflow](#monitor-with-github-actions) or [run Alertmanager](#send-alerts-to-slack-or-a-webhook).

The log keeps up to 240 events for the current project, starting when activity tracking was enabled. It records operation type, outcome, timing and result row count. For GitHub checks and PR previews it includes the repository name. Preview names remain in activity after the copy expires. For team edits and preview reviews it also records the username, team and source branch. SQL text, returned values and error messages are excluded. A request that started but has no recorded outcome after one minute appears as **Unconfirmed**. Check your saved state before repeating a write. Early rejections such as invalid requests or an already stale revision do not consume compute and stay out of the log. Deleting the project clears its activity.

#### Find a GitHub Actions run

In **Activity → Request ID or run URL**, paste the GitHub Actions run URL or type `run:123456789` with the full run ID. A run URL covers all attempts. Paste an attempt URL ending in `/attempts/2` to narrow the results to that attempt. Filtering happens in this tab.

For new GitHub SQL requests, follow the run link to open the exact attempt in GitHub. The revision beside it identifies the database copy used at admission. For a PR check this is the preview’s revision. For a project check it is the project revision. Both execute on the database branch `main`. A later save can move the current revision.

**Export JSON** retains the repository, run, attempt and revision. **Download report** omits those fields. Earlier activity has no run link. A job rejected before admission, including a stale revision, has no SQL event. Check the workflow log in GitHub.

#### Find a noisy app

Open **Activity → App connections** after an app or agent runs Cloud SQL. Connections with errors appear first. Match the beginning of the ID with **Projects → Integrations**. Select a connection to reset other filters and scope the chart, request list and incident report to its full ID. Select **Errors only** to narrow the report. **All apps** keeps the other filters. **Reset filters** brings back all sources.

The breakdown covers the retained log, including activity from revoked connections. Pending requests count toward volume and stay out of error counts. The incident report omits connection IDs. **Export JSON** still includes the entire retained log. A rejected request at a daily limit never reaches SQL execution, so check **Integrations** for current counters and limits.

#### Investigate a slow or failed request

For a query you just ran in the project’s Cloud SQL editor, choose **Activity → Find this tab’s last run**. The shortcut follows the last run in that tab, even if another app has queried the database since then.

1. In your backend, capture the `X-PGArbor-Request-ID` response header alongside the HTTP status in your application logs. This opaque value also works as a Sentry event attribute. Keep tokens, parameters, SQL and result data out of logs. Avoid using a unique request ID as a metrics label.
2. In **Activity**, paste the ID or its first few characters into **Request ID or run URL**. The search runs locally. Use the full ID if several requests match. An early rejection, proxy timeout or older request can lack an ID. A missing ID cannot tell you whether a save succeeded.
3. Clear the search to investigate related requests. Filter by **Source** and **Operation**, select a UTC interval and choose **Slowest first** or **Highest CPU**. The chart follows the ID, operation and source filters. The summary covers the matching list, including requests outside the chart when no interval is selected. **Reset filters** restores the full list.
4. **Compute p95** uses the nearest rank among matching timed requests. **Total CPU** sums measured worker CPU milliseconds. Measurements arrive asynchronously. Choose **Refresh** to check again. Missing measurements stay unknown. Team editor and reviewer CPU belongs to the teammate and stays out of the project owner’s log.

Choose **Download report** for a JSON file of just the matching requests. It includes request IDs, UTC timestamps, source categories, operations, outcomes and timings. It omits usernames, team, branch, repository and preview names, token references and row counts. Review the report before sharing. **Export JSON** still includes all retained events regardless of filters. If a write timed out, check its outcome and the saved data before deciding whether to retry it.

### Connect monitoring

Open **Projects → Activity → Connect monitoring** on your own cloud save. Confirm your PGArbor password and copy the token once. GitHub users can set a password in Account security. A collector can see current, retained, preview and staged database sizes, editor count, recovery coverage, recent request outcomes and your account’s daily SQL usage. It cannot read rows, names, SQL or account identifiers.

**Run Grafana locally** with Docker Compose and mise from the repository root. Store the token alone in a private file outside the checkout. In Bash, use hidden prompts to keep both secrets out of shell history.

```bash
mkdir -p "$HOME/.config/pgarbor"
export PGARBOR_METRICS_FILE="$HOME/.config/pgarbor/metrics-token"
read -rs -p 'Metrics token: ' token && echo
(umask 077 && printf '%s' "$token" > "$PGARBOR_METRICS_FILE")
unset token
read -rs -p 'New local Grafana password: ' GF_SECURITY_ADMIN_PASSWORD && echo
export GF_SECURITY_ADMIN_PASSWORD
mise run cloud-monitor
```

Open [project health](http://127.0.0.1:3002/d/pgarbor-cloud) as **admin** with that Grafana password. Allow a minute for the first scrape. Run Cloud SQL to populate compute p95. **Retained database images** shows the total alongside the current database, preview copies and staged migration. History and protected checkpoints contribute to the total. The chart uses timed requests over the last 15 minutes. Counts cover the latest 240 events and can undercount at high volume. Editor requests count toward the editor’s daily allowance. The account meter resets at midnight UTC.

**Rotate every 30 days.** Create a second token, replace the file, run `mise run cloud-monitor` again and refresh the token list to verify a new scrape before revoking the first. Revocation and project deletion stop future reads. The starter keeps samples in memory. Recreating containers or running `mise run cloud-monitor down` clears that history.

**Watch connection limits.** Grafana plots two counts. `pgarbor_cloud_capped_apps` counts unexpired single-branch connections with individual caps across the project and live previews. Both counts exclude individually paused apps. `pgarbor_cloud_exhausted_apps` counts those at or above their limit today in UTC. An app can be out of requests even when the account still has capacity. These metrics omit connection IDs and branch names. Check [App connections](#find-a-noisy-app) to investigate. Refresh the local monitor configuration or replace an older downloaded health workflow to receive the new alert.

**Use your own infrastructure.** Copy the [Prometheus job, Grafana dashboard and alert rules](https://github.com/alliecatowo/pgarbor/tree/main/console/ops/hosted) or use the OpenTelemetry Collector Contrib configuration with `PGARBOR_OTLP_ENDPOINT` set to your TLS OTLP gRPC destination. Mount a readable token at `/run/secrets/metrics_token`. Use a separate token for each collector. Send a bearer header over HTTPS to `https://pgarbor.vercel.app/api/free/metrics` without browser cookies, origin or query parameters. A 401 means the token is missing or invalid. A 429 means slow down. Allow at least 15 seconds between reads and prefer one minute.

### Send metrics to Datadog

Run a dedicated OpenTelemetry Collector on a machine you control. Once per minute it reads your hosted metrics and forwards up to 27 gauges to the [Datadog US1 OTLP intake](https://docs.datadoghq.com/opentelemetry/setup/otlp_ingest/metrics/). It runs independently of Grafana. Check your Datadog plan for custom metrics charges before enabling it.

The [relay configuration](https://github.com/alliecatowo/pgarbor/blob/main/console/ops/hosted/datadog.yaml) allows project health, backup and token timing, storage, and account usage. It strips metric labels and sets the service name to `pgarbor-cloud`. Pick a unique, opaque alias for each project. Avoid customer names and personal data. SQL, row values, branch names and repository names stay out of this feed.

1. Install Docker Compose and mise. Run `mise run cloud-monitor datadog-check` from the checkout to exercise the collector with disposable credentials on an isolated Docker network.
2. Create a dedicated token in **Projects → Activity → Connect monitoring**. Use a separate token from any other collector. Obtain a dedicated Datadog API key for your US1 organization.
3. In Bash, choose a new alias and save the credentials outside the checkout. Keep both files private. The relay reads them through read-only mounts. PGArbor never receives your Datadog API key.

```bash
export PGARBOR_DD_SITE=datadoghq.com
export PGARBOR_DD_ALIAS=project-01
private="$HOME/.config/pgarbor/$PGARBOR_DD_ALIAS"
mkdir -p -m 700 "$private"
export PGARBOR_METRICS_FILE="$private/metrics-token"
export PGARBOR_DD_API_KEY_FILE="$private/datadog-key"
read -rs -p 'New PGArbor metrics token: ' token && echo
(umask 077 && printf '%s' "$token" > "$PGARBOR_METRICS_FILE")
unset token
read -rs -p 'Datadog US1 API key: ' key && echo
(umask 077 && printf '%s' "$key" > "$PGARBOR_DD_API_KEY_FILE")
unset key
mise run cloud-monitor datadog
```

Check the token’s last read in the console, then find `pgarbor_cloud_requests_today` in Datadog Metrics Explorer. Compare it with **Usage**. A successful scrape alone cannot confirm delivery. Configure a missing-data alert on a gauge that is always present, such as `pgarbor_cloud_daily_limit`. The relay retries transient failures for up to 30 seconds with a 12-batch memory queue. Restarts and prolonged outages can lose samples.

**Stop or rotate.** Keep the same alias and run `mise run cloud-monitor datadog-stop`. The Grafana stack’s `down` command leaves this independent relay running. Replace the files and restart before the 30-day metrics token expires. Revoke old credentials at both services. The two-token limit includes other collectors, so you may need to stop one during rotation.

### Monitor with GitHub Actions

Check PGArbor without running a collector. The workflow fails when it cannot verify the sample or a threshold is reached. Its summary shows what to check next. Anyone with access to Actions logs can see the alert categories. It omits the token, raw samples, SQL and project names.

1. Open **Projects → Activity → Connect monitoring**. Create a dedicated monitoring token. In a trusted private GitHub repository with a protected default branch named `main`, restrict a `pgarbor-monitor` environment to that branch. Store the token there as the Actions secret `PGARBOR_METRICS_TOKEN`. Protect workflow edits and avoid required manual approvals for unattended runs.
2. Choose **Install GitHub health checks → Download Git patch**. Inspect and apply the patch on a new branch. Merge the workflow after review. No checkout or repository permissions are required. The schedule stays disabled until you opt in.
3. Under **Actions → PGArbor health**, run the workflow on `main`. Check the summary and the token’s last read. Set the repository variable `PGARBOR_REQUIRE_BACKUP` to `true` to alert if the backup connection is missing, including after a disconnection. By default only configured schedules are checked.
4. Enable [GitHub Actions failure notifications](https://docs.github.com/en/actions/concepts/workflows-and-actions/notifications-for-workflow-runs). Run again with **Fail deliberately** selected. The drill fails without requesting metrics. Confirm you receive the notification. Scheduled notifications go to the workflow creator or the last person who changed the cron schedule. The manual drill tests your own notification settings.
5. Set repository variable `PGARBOR_HEALTH_ENABLED` to `true` to request a run every ten minutes, up to 144 runs per day. Check your Actions allowance first. Verify a scheduled run actually finishes. GitHub can delay or skip runs, and a missing run cannot report its own failure.

The check flags unconfirmed or overdue backups, credentials with less than three days left, file or daily SQL usage at 90%, interrupted compute, five failures, three conflicts or compute p95 above two seconds across at least five timed calls in 15 minutes. The minimum sample applies to latency only. Update previously installed workflows from the console to get the new checks. One sample is enough to fail a run. Short incidents can fall between samples. Repeated failures can generate repeated notifications. For sustained alerts and recovery notices use [Alertmanager](#send-alerts-to-slack-or-a-webhook).

To rotate, replace the secret with a new token and verify a successful read before revoking the old token. To stop, disable the workflow in Actions, revoke the token in PGArbor and delete the secret.

### Send alerts to Slack or a webhook

The local monitor evaluates eleven rules. Delivery is off by default. Run the monitor on a machine that stays online. For a production on-call rotation, monitor that machine independently.

| Alert | When it fires | First check |
|---|---|---|
| Scrape failed | Two minutes without a successful scrape | Check network access and token revocation. |
| Token expiring | Less than three days left | Rotate the token and verify the new scrape. |
| Daily budget | At least 90% used | Check **Usage** before launching more jobs. |
| App budget | At least one active connection has reached its daily SQL limit | Check retries and [adjust its limit](#set-a-daily-connection-limit) if appropriate. |
| Compute interrupted | An unavailable or unconfirmed request in the last 15 minutes persists in the metrics for a minute | Check the latest save before retrying a write. |
| Repeated failures | At least five failed requests in 15 minutes for a full minute | Open **Activity → Errors only** and inspect recent changes. |
| Slow compute | Compute p95 above two seconds across at least five timed calls in 15 minutes, sustained for a minute | Inspect slow requests in **Activity**. Timings cover compute only. |
| Write conflicts | At least three conflicts in 15 minutes for a full minute | Refresh the saved revision and check concurrent writers. |
| File capacity | Current project file at least 90% full | Download a backup before saving more data. |
| Backup missing | An attempt has gone 15 minutes without confirmation, or a configured schedule has gone 36 hours without a confirmed upload | Check the [workflow](#schedule-daily-backups), download the artifact if present and test a restore. Check for a failed confirmation step before retrying. |
| Backup access expiring | The backup grant has expired or has fewer than three days left | Reauthorize in **Back up & verify** and replace the repository variable. |

With the metrics file and Grafana password still set, store a dedicated Slack incoming webhook or Alertmanager-compatible HTTPS destination outside the checkout. Treat that URL as a secret. Use a private channel. The generic payload includes alert labels, timestamps, annotations and internal source links. Slack receives the rule name, status, summary and a console link. Neither includes SQL or row data.

```bash
export PGARBOR_ALERT_WEBHOOK_FILE="$HOME/.config/pgarbor/alert-url"
read -rs -p 'Webhook URL: ' url && echo
(umask 077 && printf '%s' "$url" > "$PGARBOR_ALERT_WEBHOOK_FILE")
unset url
mise run cloud-monitor slack
```

For an Alertmanager JSON receiver, use `mise run cloud-monitor webhook` instead. Use the same mode when updating a token. Running `mise run cloud-monitor up` disables delivery. Restarting clears local samples and notification state, so ongoing incidents may alert again.

Alertmanager groups by rule, waits five seconds before sending, repeats active alerts every four hours and sends a resolution when the rule clears. A resolution can also mean that a metric disappeared. Check scrape health before closing an incident. Redirects are disabled. Restrict outbound network access to trusted destinations.

Run `mise run cloud-monitor check` to simulate failures and verify retries and resolutions for both formats on isolated Docker networks. It uses disposable receivers and does not contact your channel.

### Send alerts to Sentry

Get an issue when Cloud SQL repeatedly fails, a backup stalls or another [monitoring rule](#send-alerts-to-slack-or-a-webhook) fires. The relay runs alongside your local Grafana stack. It sends one fixed error message per firing rule group and repeats every four hours while active. Review Sentry event quotas and notification settings first.

1. Follow [Connect monitoring](#connect-monitoring) to set your metrics file and Grafana password. Create a dedicated Sentry SaaS project for this monitored project. Events group by rule, so sharing a destination combines incidents from different projects.
2. In Bash, store the project DSN outside the checkout. Use a new file owned by you with mode 600. The relay accepts HTTPS public-key DSNs on Sentry's standard, US and DE ingest hosts.

```bash
export PGARBOR_SENTRY_DSN_FILE="$HOME/.config/pgarbor/sentry-dsn"
read -rs -p 'Sentry project DSN: ' dsn && echo
(umask 077 && printf '%s' "$dsn" > "$PGARBOR_SENTRY_DSN_FILE")
unset dsn
mise run cloud-monitor check
```

3. The check uses isolated receivers. When ready to send a real test event, run `mise run cloud-monitor sentry-test`. Find the printed event ID in Sentry and verify your alert notification. The test runs from your shell. Check container network access separately.
4. Run `mise run cloud-monitor sentry` to enable delivery. This selects Sentry for the local stack and replaces any Slack or webhook route. For container delivery logs, use `docker logs pgarbor-cloud-sentry-1`. Look for the rule and accepted event ID.

The relay builds a fresh [Sentry envelope](https://develop.sentry.dev/sdk/foundations/envelopes/) with an event ID, time, platform, severity, fixed message, fingerprint and rule tag. It omits SQL, project identifiers, metric values, raw labels and annotation text. Your DSN stays on your machine. Sentry sees the sending IP. Alertmanager retries unconfirmed deliveries. Retries can duplicate events and a prolonged outage or restart can lose them.

**Close the issue manually.** Check Grafana, confirm scrapes still work and verify recovery in **Projects → Activity** or **Backup**. A missing signal can silence alerts. The relay sends firing events only. Re-run the Sentry mode after replacing either credential. Use `mise run cloud-monitor up` to disable delivery or `mise run cloud-monitor down` to stop the stack. Both clear local samples and notification state.

### Restore from a downloaded backup

**Check a backup without signing in.** Open [local recovery](/console/recovery) and select a trusted `.pga` or `.pga.age` file. For an encrypted backup, select the matching age key. Compare **Encrypted file SHA-256** with the digest from a scheduled export. **Database SHA-256** identifies the decrypted contents. Use **Export decrypted database** to take a plain copy to the CLI. Keep that file private.

**Check a GitHub artifact.** Extract the downloaded ZIP. In one file picker, select both `project.pga.age` and `manifest.json`. PGArbor checks the encrypted bytes against the manifest before asking for the key. A mismatch stops the check. Download the original artifact again and keep files from different runs separate. Both files stay in the browser.

For an independent comparison, open **Projects → Back up & verify → Daily backups with GitHub** and choose **Refresh backup status**. Select the same pair in **Check backup locally**. **Matches confirmed GitHub upload** compares the checksum and revision with the last upload the workflow confirmed. A manual or older backup can differ. If the checksum matches but the revision conflicts, verify the original run before restoring. The manifest is unsigned. The **Matches this cloud save** check compares the decrypted database with the current project, which may have changed since the export.

**Verify records before restoring.** Choose **Query backup locally** and select a branch. Run the suggested query or check a known record, order total or migration version. Each run uses a fresh copy and discards changes. Only the last result is shown, up to 100 rows. The page loads the SQL engine from PGArbor. The file, key and queries stay in your browser. Choose **Clear backup and results** when finished.

**Restore to your account.**

1. Save pending edits, then open [Projects](/console) → **Back up & verify**. Choose **Download new recovery key** or paste your existing public age recipient beginning with `age1`. A new key fills in the public recipient automatically. Move the private `.key` file to a separate secure location before downloading the backup. PGArbor cannot replace a lost key.
2. Choose **Download encrypted backup**. Store the `.pga.age` file on another device. Its filename includes your project name and revision. For a plain database file, expand **Unencrypted export** instead.
3. Under **Check backup locally**, select the backup, then select its key if prompted. The browser unlocks the file, opens every branch and counts tables and snapshots. It fetches the current cloud save for comparison. Look for **Matches this cloud save** and record the database SHA-256 hash separately.
4. To recover after deletion, sign in with an empty project slot and choose **Restore from backup**. Repeat the local check and query an important record on each branch. Confirm the branch list and hash, then choose **Upload and restore**. The browser sends the decrypted database to PGArbor. The recovery key stays on your device. A project created in another tab blocks the restore.
5. Wait for **Restored and verified against your backup**. PGArbor reads the restored file back and compares its hash. Open **Cloud SQL** and query known records on each important branch before resuming work.

#### Automate an offline backup check

An upload confirmation records a delivery. To find out whether you can still decrypt the file and read the records you care about, run the verifier on a trusted machine that holds your recovery key. Keep the key outside the project repository and GitHub Actions.

**Prepare once while online.** In the PGArbor checkout, install the console dependencies and build the local engine. Repeat after updating the checkout.

```sh
mise exec -- pnpm --dir console install --frozen-lockfile
mise run wasm
```

**Check the download.** Extract the [scheduled backup](#schedule-daily-backups) into a fresh directory. Supply the directory containing `manifest.json` and `project.pga.age`, then the path to your single age identity. With the dependencies and engine installed, verification works without a PGArbor account session or network connection.

```sh
mise run verify-backup -- "$HOME/backups/latest" "$HOME/keys/recovery.key"
```

For the latest confirmed upload, open **Daily backups with GitHub → Refresh backup status → Verify this download offline**. Use that command with your paths to check the revision and encrypted SHA-256 against the separate confirmation. Without those flags the verifier relies on the included unsigned manifest. Only use artifacts from a trusted workflow. The default freshness limit is 36 hours from the manifest receipt time. For an older archive, set an explicit limit such as `--max-age-hours 168`.

**Test known data.** Keep a trusted JSON file outside the archive. For example, these checks fit the [subscriptions starter](/templates/) after raising the Team price on the preview branch.

```json
[
  {"branch":"main","sql":"SELECT monthly_usd = 12 FROM plans WHERE name = 'Team'"},
  {"branch":"preview","sql":"SELECT monthly_usd = 16 FROM plans WHERE name = 'Team'"}
]
```

```sh
mise run verify-backup -- "$HOME/backups/latest" "$HOME/keys/recovery.key" \
  --checks "$HOME/checks/subscriptions.json"
```

The verifier opens every branch and queries the public column catalog. Each optional check runs in a fresh in-memory copy and must return exactly one row with one Boolean true. A missing branch, empty result, null or extra result fails the drill. Use up to 16 checks, 8,192 characters each, in a file up to 64 KiB. The verifier discards writes and creates no plaintext database file. It does not scan every stored page or restore the hosted project. Also practice a [restore to a private preview](#restore-a-backup-to-a-private-preview).

**Monitor the result.** Have your scheduler run the command after your own artifact download job. The verifier reads local files only. Alert on a nonzero exit and on missed runs. Default JSON reports the failing stage and, for a failed SQL check, its one-based index. The verifier omits SQL, row values, names and key contents. Keep shell logs private because paths and arguments may appear there.

Add `--prometheus` to emit metrics on standard output. If using a textfile collector, publish the output by atomic rename even on verification failure. Keep the original exit status. Alert on `pgarbor_backup_verify_success == 0`, an absent sample, or `time() - pgarbor_backup_verify_timestamp_seconds > 129600` for a daily job. Successful checks also report the manifest receipt time and the number of SQL checks. The 60-second worker deadline covers decryption and branch checks. Set an outer job timeout for installation, downloads and filesystem stalls.

#### Restore a backup to a private preview

Use this to recover a few missing records after the original save leaves history. Your current project and its save history stay intact while you inspect the copy.

1. In **Projects → Back up & verify**, choose **Check backup locally**. Select a trusted backup up to 1 MiB after decryption. Supply its recovery key if prompted. You can stop here and use **Query backup locally** without uploading the file.
2. Choose **Restore to preview**, give the copy a name and select **Upload to preview**. PGArbor receives the decrypted database, including every branch and snapshot. The key stays on your device. The copy uses one of two [database preview](#database-previews) slots for up to 24 hours.
3. Wait for **Preview verified against your backup**. The browser downloads the copy and checks its SHA-256 against the local database. If verification fails, check **Database previews** before uploading again.
4. Select **Open restored preview**, pick a branch and run a query. Use [Recover rows](#recover-a-cloud-save) to insert selected results into a fresh branch of your current project. Only **Save to project** writes those rows to your project.
5. Verify the recovered rows in Cloud SQL. Delete the copy under **Database previews** when finished. Keep your original backup.

#### Replace an existing project from a backup

Use this when a change has already fallen out of the two previous saves. Keep the original backup until you verify the result.

1. Download a separate copy of your current database and any history entries you need. Check active editors and [connected integrations](#pause-integrations-during-an-incident) before restoring records they could access.
2. In **Projects → Back up & verify**, use **Check backup locally** with a trusted backup and its key if encrypted. When the bytes differ, choose **Preview backup restore**. A matching file needs no restore.
3. Review the branches and snapshot names that would disappear or return. Select each shared branch to check row changes and the public schema. The preview runs locally and compares snapshot names only. Use **Query backup locally** to check important records.
4. Type the exact project name and choose **Replace all branches**. This uploads the decrypted database. The key stays in the browser. If another save intervenes, refresh Projects and repeat the comparison.
5. Wait for **Restored and verified against your backup**. This confirms the downloaded bytes match. Check the restored data with Cloud SQL. If verification fails, refresh Projects and check the current revision before retrying. The upload may have succeeded.

To undo immediately, open **Save history** and restore the displaced revision. Another write can move it down the list or push it out of history.

**Offline recovery.** To keep your key entirely outside the browser, use [age](https://github.com/FiloSottile/age) 1.4.0 to decrypt the download on a trusted computer. The output is unencrypted. Choose a new filename in a private directory.

```sh
age -d -i recovery.key -o recovered.pga project-7.pga.age
```

The file includes all branches and named snapshots up to the downloaded save, within the 1 MiB limit. Later writes, save history, editor checkpoints, previews, permissions and integrations are outside the backup. Opening the catalog does not validate every row or establish who created the file. Only open trusted files. For an existing project, preview the replacement above or inspect your backup in the [local editor](/console?local=1).

### Schedule daily backups

Keep a second copy outside PGArbor with GitHub Actions. Use a private repository with `main` as its default branch. This grant only delivers encrypted copies. It is separate from the GitHub connection for previews and SQL.

1. Verify a manual encrypted backup and store the recovery key separately. Use the same public recipient for the schedule. Never add the private key to GitHub.
2. Protect `main` and restrict the `pgarbor-cloud` environment to main. Use **Fill from GitHub CLI** in the backup form to get the repository details. Paste the output line into **Backup repository**.
3. Open **Projects → Back up & verify**. Enter the public recipient if needed. Expand **Daily backups with GitHub**, fill in the repository details and confirm your PGArbor password. Choose **Authorize encrypted backups → Install workflows**. Apply the patch on a new branch and review [pgarbor-backup.yml](https://github.com/alliecatowo/pgarbor/blob/main/.github/workflows/pgarbor-backup.yml) before merging to main. Run **Copy setup command** in your terminal. This sets or replaces the repository variable `PGARBOR_BACKUP`. One repository variable serves one project.
4. In GitHub Actions, run **Archive encrypted PGArbor backup** manually on main. Open the completed run, download the artifact and extract it. Under **Check backup locally**, select the extracted `project.pga.age` and `manifest.json` together. Wait for **File matches manifest** before selecting your key. The manifest records the backup connection ID, encrypted file digest, revision and receipt time. Its metadata and file size are visible to anyone with artifact access. A matching digest alone cannot authenticate the sender.
5. Check Actions regularly for failed, delayed or missed runs. The workflow requests [seven days of artifact retention](https://docs.github.com/en/actions/tutorials/store-and-share-data) and runs daily at 03:37 UTC. GitHub scheduling, storage limits, environment approvals and Actions charges depend on the repository. Open **Refresh backup status**. **Upload confirmed** links to the artifact and shows the encrypted file digest for comparison. A workflow confirmation records the upload at that time. Later deletion, early expiry and restore failures are invisible to PGArbor. Allow 15 minutes between attempts.

**Upgrading an existing schedule.** Replace the workflow file with the current version to enable confirmations. An older workflow can still store an artifact while reporting no confirmation. The confirmation step uses a separate GitHub identity bound to the original run and attempt. [Connect monitoring](#connect-monitoring) for missed upload and expiry alerts. Monitoring tokens disclose backup timing, expiry and health without repository names, file hashes or artifact IDs.

#### Check the latest GitHub backup

A successful upload can still leave an expired artifact or a file you cannot decrypt. Run the download and verification job on a trusted computer that holds your recovery key. It contacts GitHub, checks the ZIP and passes the encrypted file and manifest to the [offline verifier](#automate-an-offline-backup-check). It creates no plaintext database on disk. Keep a separate recovery copy because the temporary download is deleted after each run.

1. Prepare the checkout and SQL assertions from the offline guide. Install the pinned tools with `mise install gh python`. Give GitHub CLI [Actions read access](https://docs.github.com/en/rest/actions/artifacts) to the backup repository under the same operating system account that runs the job. Keep credentials out of the command line.
2. Reinstall the current backup workflow if it predates the `connection` field in the manifest. Run it manually once, then open **Daily backups with GitHub → Refresh backup status → Check backups on your machine**.
3. Try **Last confirmed upload** first. Replace `KEY_FILE` with a quoted local path. The command checks that run against the separately confirmed revision and encrypted file digest. Use all three flags together. The workflow might still be finishing when the confirmation arrives.
4. After a successful scheduled run, use **Latest scheduled run** for recurring verification. It selects the newest scheduled run on `main`, even if a newer manual run exists. It requires a successful conclusion and the matching attempt, GitHub artifact digest and backup connection ID. A failed, skipped or incomplete schedule produces a failure even if older files are available. Both the run start and manifest receipt must be within 36 hours by default.

```sh
mise run verify-github-backup -- OWNER/REPO CONNECTION_ID "$HOME/keys/recovery.key" \
  --checks "$HOME/checks/subscriptions.json"
```

For a daily check, save the following as a private Bash script outside the repository. Substitute your checkout, repository, connection ID, checks and collector directory. Run it once as the scheduler account. It publishes a complete metrics file by rename even if verification fails. Use a dedicated collector directory with write access limited to that account.

```bash
#!/usr/bin/env bash
set -eu
cd "$HOME/pgarbor"
metrics="$HOME/metrics/pgarbor-backup.prom"
tmp=$(mktemp "$metrics.XXXXXX")
trap 'rm -f "$tmp"' EXIT
status=0
mise run verify-github-backup -- OWNER/REPO CONNECTION_ID "$HOME/keys/recovery.key" \
  --checks "$HOME/checks/subscriptions.json" --prometheus > "$tmp" || status=$?
test -s "$tmp"
mv "$tmp" "$metrics"
exit "$status"
```

For example, on a UTC host with cron, use `15 7 * * * /bin/bash "$HOME/bin/check-pgarbor.sh"` and make sure `mise` is on the scheduler’s PATH. This gives the 03:37 UTC backup time to finish. Set an outer timeout of at least three minutes. Alert on nonzero exit, absent or stale metrics and a failed verification. The scheduler and collector must stay online.

**Diagnose a failure.** Check repository access and the latest workflow result for `github-run`. For `github-artifact`, inspect retention, digest and run attempt. For `archive`, verify the connection ID and workflow version. Older artifacts without the ID can still be [checked offline](#automate-an-offline-backup-check). Reconnecting a backup changes its ID, so update the recurring command. The scheduled check trusts your repository and workflow. It cannot detect a compromised producer or establish the origin of an unsigned manifest.


Access expires after 30 days. Revoke and authorize again to renew or rotate the recipient, then update the variable. Revoking or deleting the project stops future exports. Remove the variable to stop scheduled attempts. Previously delivered files remain in GitHub until deleted or expired. Retain older keys while their backups exist.

### Recover a cloud save

Open **Projects → Save history** to download or restore either of the two previous saves. History starts with the next change to your cloud file. Saving identical bytes leaves history unchanged. Each version contains the whole database, including all branches and snapshots. A dropped table or deleted row can still exist in an earlier save.

**Recover records without rolling back.** Choose **Copy to preview** beside a previous save. Confirm the source revision and choose **Create preview → Open preview**. Switch to the branch you need, then query the missing records. You can save changes to this copy or download the full database.

**Insert selected rows into the project.** As the owner, run a query in the preview with one uniquely named result column per destination column. For example, use `SELECT id, customer AS customer_name FROM orders WHERE id = 42` to match `id` and `customer_name` in the destination. Review the actual results, especially after running a query that changes data temporarily.

1. Choose **Recover rows**. Pick the destination branch and enter the exact table name without the `public.` prefix. Keep **Create a new branch first** selected to test on a new branch of the current project. Clear it only to insert directly into the selected branch.
2. Select rows in query order. The picker uses the first 100 returned rows regardless of table filters. Select up to 128 cells per insert. Choose **Check insert locally** to try the insert on a disposable copy. It sends no writes to the server.
3. Review the destination and returned values. **Save to project** uploads the checked file only if the project revision is still current. This can expire the oldest save. You remain in the preview. Open the destination in Cloud SQL to verify the records.

Recovery inserts into ordinary public tables. It does not merge or update matching records. Unique constraints can reject the batch. Without them, repeated inserts can create duplicates. Values are bound as text or SQL null. If the returned values differ, the check stops. Check omitted defaults, sequences and triggers before saving. The comparison covers the selected columns only.

The copy uses one of your two [database preview](#database-previews) slots. It includes every branch and snapshot from that save, including data deleted since then. It stays available for up to 24 hours even after the source leaves history. Delete it when finished. If the project changes before creation, refresh Projects and recheck the revision.

Choose **Compare** beside a save to preview a rollback. PGArbor downloads the current and saved files, then compares them in your browser. The arrow points from the current revision to the version you would restore. Check which branches and snapshot names would disappear. Select each shared branch to inspect public columns, indexes, constraints and row changes. Close the preview and check the revision number before restoring.

Row comparison covers up to 32 ordinary public tables per branch. It compares displayed values for up to 500 rows per table and 2,000 rows per branch. An update counts as a removal and an addition. **Counts only** means the columns differ or a row limit was reached. Equal counts can hide changes. The preview skips snapshot contents and objects outside that scope.

**Restore** replaces the entire cloud database and puts the displaced version first in history. Restore that first entry to undo the change. The oldest entry can expire during a restore. Download any version you want to keep first. Reopen the database in other tabs before editing again. Stale tabs cannot overwrite the restored version.

History shares storage with your project. Keep a separate local backup for longer retention or recovery after deletion.

**Account security.** Return to **Projects** after saving. Open **Account security** to add or remove a passkey, review session start and expiry times, or sign out other sessions. Choose **Refresh sessions**, then **Sign out device** to end one login and keep the rest connected. New sessions show the browser and operating system when available. These labels come from the browser and can be inaccurate. If you cannot identify a lost device, choose **Sign out other sessions**. Changing your password requires the current password and signs out other sessions. Registered passkeys still work after a password change. Remove any you no longer control. Signing out cannot erase a database already loaded in another browser.

## Review account deletion

From **Projects → Account settings → Delete account**, choose **Review deletion**. The review shows the current project and revision, earlier saves, protected checkpoint, stored previews, saved queries and any organization you own. It includes team memberships and invitations. A person on two teams counts twice. Stored previews can include expired copies awaiting cleanup.

Verify the username and every affected group. If you own an organization, closing your personal account removes the organization, its teams and the associated work profiles. Other personal accounts remain. To remove only the database, use **Delete cloud copy** instead. [Back up and verify the data first](/trust/deletion/).

Enter your PGArbor password and confirm the permanent deletion. If another tab changed accounts or the reviewed resources changed, refresh Projects and review again. After an interrupted request check your sign-in before retrying.

**Data and deletion.** Requests pass through Vercel to a Cloudflare Worker. Cloudflare D1 stores account details, password hashes, passkey registrations, session information, team memberships, invitations, sharing permissions and the saved database. Do not upload sensitive or production data. **Delete cloud copy** removes the active database and its save history. **Delete account** requires your password and removes the account, associated project, memberships and any organization you own. Provider backups and logs can outlive deletion. Previously downloaded copies remain on your devices.

## One change, four environments

| Environment | Workflow | Status |
|---|---|---|
| Local | Test a change on an isolated branch, query both versions and keep a file for debugging. | Available |
| Review | Group related app, worker and API pull requests around one disposable database. Keep each revision independent. | Private pilot |
| Staging | Replay migrations against sanitized data, record query regressions and test recovery. | Planned |
| Production | Run approved migrations under monitored conditions, with an independent restore path. | Blocked |

The useful handoff is a reproducible fixture. A reviewer should be able to download the exact database that failed CI, open it offline and hand a minimal case to an agent. Keep sensitive information out of fixtures. A branch contains its parent's data.

## Try the web console

Open the [PGArbor console](/console?local=1). Create a branch called `ticket-price`. Under **Examples**, choose **Raise one ticket price**, then run the SQL. Choose **Compare**, select `main` and the `shows` table. The two rows show the old and new prices. The SQL runs in your browser. Refreshing clears the session.

Choose **Files → Save .pga copy** before reloading to keep both branches. Verify the download and query it with the CLI.

```sh
pgarbor verify pgarbor-copy.pga
pgarbor exec pgarbor-copy.pga -b main -c 'SELECT price FROM shows WHERE id = 1'
pgarbor exec pgarbor-copy.pga -b ticket-price -c 'SELECT price FROM shows WHERE id = 1'
```

Expect 20 on main and 25 on ticket-price after one update. To continue, open **Files**, choose the saved file and select **ticket-price** under **Open branch**. Check the table list and select **Replace workspace** to return directly to your change. You can also open a verified project download from the private pilot.

Use trusted development files up to 16 MiB with a main branch and the default postgres login and database. The console works on a local copy. It leaves the original alone. A saved file includes all branches, roles, snapshots and potentially old data. Keep it private. SQL editor text and query history stay behind.

Run `mise run platform` from a checkout for the Next.js app on loopback. Hosted sign-in and shared databases are unavailable in the public sandbox.

For a shared project, [choose where SQL runs, check remaining team runs and verify backup coverage](/docs/team-sql/).

## Sign in without losing your queries

Open **Teams** in your private workspace and check the displayed hostname. Choose your configured provider, then **Sign in separately**. Finish in the new tab. Return to the original tab and choose **Check sign-in** if Teams still shows the sign-in screen. The original tab keeps its branches, SQL and results. Signing in does not upload them.

If your browser blocks new tabs, save a database copy and copy out any SQL text before choosing **Leave and sign in**. The public playground has no account requirement. Operators can configure [Vercel sign-in with workload identity](https://github.com/alliecatowo/pgarbor/tree/main/console#sign-in-with-vercel) for a single directory or [workplace identity](https://github.com/alliecatowo/pgarbor/tree/main/console#workplace-sign-in-with-openid-connect) for separate customer domains.

## Sign out other browsers

On a private deployment, open **Teams → Sessions**. Check **This session** before continuing. The list covers your account across all organizations on this host. Browser names are estimates. Sign-in and expiry times use your local time zone.

Choose **Sign out other sessions → Confirm sign-out** to keep this browser signed in and end the others. Choose **Refresh** to check the result. If the list requires a fresh login, save your work and sign in again.

Other sessions lose access on their next authenticated request. This cannot remove downloaded files or data already open in a browser. If you lost a device, also sign it out at your identity provider so it cannot immediately sign back in.

## Join an invitation-only workspace

Ask your administrator for the private console URL and confirm which email they invited. Open **Teams** on that host and sign in with the matching verified email. PGArbor shows pending invitations in the console. No invitation email is sent.

Choose **Review invitation**, check the organization and inviter, then **Accept invitation**. If the invitation expired after 48 hours or was canceled, request a new one. Joining a team lets you work in that organization. Creating a separate organization requires [approval from the operator](https://github.com/alliecatowo/pgarbor/tree/main/console#invitation-only-registration) on restricted directories.

## Pause GitHub downloads for one project

If a workflow needs investigation, stop it from fetching another database copy while the rest of the team keeps working. This control is available in a private console to organization owners and admins who belong to the project team.

1. In **Teams**, find a ready blank or orchard project. Select **CI access** to review the repository, workflow, environment and trigger configured by the operator.
2. Choose **Pause CI downloads**. New GitHub requests for that project receive a 404. A download already admitted can finish. Files on runners, human downloads and review links are unaffected.
3. Check **Activity log → Event type → CI access** for the change. Use **Exports** to see previously prepared files and GitHub run IDs.
4. After reviewing the workflow, choose **CI paused → Resume CI downloads**. Start a fresh run. Identities issued before the change are refused.

Resuming removes only the project pause. The [operator's GitHub Actions rule](https://github.com/alliecatowo/pgarbor/tree/main/.github/actions/fixture) and the project creator's team permissions are still required. **Copy CI URL** gives you the endpoint without any credentials.

## Review a migration before sharing

Open the [SQL console](/console?local=1) in a fresh tab and choose **Preview SQL**. Replace the example with this script to test a festival pricing change.

```sql
ALTER TABLE shows ALTER COLUMN price SET DEFAULT 17;
ALTER TABLE shows ALTER COLUMN price SET NOT NULL;
ALTER TABLE shows ADD CONSTRAINT positive_price CHECK (price > 0);
CREATE INDEX shows_price ON shows(price);
SELECT id, price FROM shows ORDER BY id;
```

Choose **Test on copy** or press Cmd/Ctrl+Enter. Both run the entire script, including unselected statements. The preview starts on a disposable branch of your current workspace.

1. Review the change to `shows.price`. New rows now default to 17 and the column requires a value. The final query shows the existing prices.
2. Choose **Constraints** to inspect the positive price check. Switch to **Indexes** to see the new index. Search by table or object name to narrow the list.
3. Choose **Save report** for a local JSON file with all changes, even those hidden by filters. It includes SHA-256 checksums for the exact source workspace image and tested SQL. It excludes result rows and the full script. Inspect definitions for sensitive literals before sharing. The report is unsigned.
4. Choose **Discard preview** to return to the unchanged workspace or **Keep branch** to continue on the tested copy. Save a .pga file before closing the tab to keep that branch.

The schema comparison covers columns, constraints and indexes in the public schema. Renames appear as removals and additions. Review permissions, view bodies and other schemas separately.

## Catch row loss before keeping a branch

On a fresh festival workspace, open **Preview SQL** and leave **Compare rows in public tables** checked. Try this script on the copy.

```sql
DELETE FROM sales WHERE id = 1;
UPDATE shows SET price = price + 5 WHERE id = 1;
```

The schema stays the same, yet `sales` falls from 10 rows to 9. The six rows in `shows` include a price change. Look for one removal and one addition. The comparison uses displayed values, counts duplicates and ignores row order. It cannot distinguish an update from a delete followed by an insert. Choose **Discard preview** to leave both tables intact.

The report includes table names and counts without the row values. **Counts only** means that columns differ or the value comparison exceeded 500 rows per table or 2,000 rows per branch. Equal totals can hide edits. With more than 32 ordinary public tables on either branch, the preview skips row comparison. You can also turn it off for a faster schema check.

## Review two pull requests together

Suppose the API changes how it stores ticket prices and the web app changes how it displays them. Give both reviewers the same starting data and pin both revisions in one link. This workflow needs a [private Next.js deployment](https://github.com/alliecatowo/pgarbor/tree/main/console#identity-setup-for-a-private-deployment) with a worker and approved repositories.

1. **Enable a team.** An operator [allocates team slots](https://github.com/alliecatowo/pgarbor/tree/main/console#activate-projects-for-a-team) to the organization. As an organization owner, join the team, select **Enable projects**, then **New project**. Wait for the worker to verify the snapshot. Only empty teams can release a slot.
2. **Pin the change.** Under **Teams → PR reviews**, choose the snapshot and paste up to five GitHub PR links, one per line. You can mix links with short references like `studio/api#42 studio/ui#88`. Check the repository and number on each tag. Remove any unrelated PR before creating the link. Use **Attach migration SQL** to include a script for inspection. If your team has enabled file matching, select the source under **Verify SQL against**.
3. **Share the link.** Choose **Copy link** for the private URL or **Copy Markdown** for a PR comment with the pinned commits, expiration and SQL verification status. The comment omits the script. Share it only where everyone may see all linked repositories. Both people need team membership and an owner or admin role in the active organization. Open the link in a fresh tab. Check the commit IDs before choosing **Open private branch**, which replaces the workspace in that tab.
4. **Test the migration.** Inspect the SQL, then choose **Preview SQL → Test on copy**. Compare the results with the original branch. Choose **Save report** to record the schema changes. Download a copy before closing the tab if you want to keep your work.

A link expires after 24 hours. Opening it checks the PRs again. A changed head or closed PR retires the link. Already downloaded files remain with the reviewer. [Configure repository access and automatic cleanup](https://github.com/alliecatowo/pgarbor/tree/main/console#multi-repository-review-links).

## Match SQL to a pinned commit

A reviewer needs to know which migration was tested. Ask your operator to [enable the exact SQL path](https://github.com/alliecatowo/pgarbor/tree/main/console#verify-an-uploaded-migration). Enter the PR, attach the file and choose a source such as `studio/api#42:db/season.sql`. Use UTF-8 without a byte order mark. Even a different line ending will prevent a match.

**SQL matched at creation** links to the file at the pinned commit. PGArbor compared the upload byte for byte with the file GitHub served. Read the SQL before testing it. A match tells you nothing about whether the change is safe or whether this PR introduced it. **Uploaded SQL · Unverified** means there was no comparison.

In **Preview SQL**, expand **Original review** to inspect each pull request and its pinned commit. **Matches pinned SQL** means the editor still contains the matched file. If you change the SQL, even its line endings, check the difference before testing. Matching an unverified upload only confirms that the attachment is unchanged.

After **Test on copy**, choose **Save report**. Repository details stay out of the JSON by default. Choose **Include original review sources** to share the repositories, PR numbers, commits, migration path and checksums with someone who has access. The report is unsigned. It cannot prove approval or tell you whether the PR has moved.

Compare `reviewOrigin.snapshotSha256` with the original download and `sourceImageSha256` with the workspace used for testing. Creating a branch changes the workspace image. For SQL, `reviewOrigin.testedSqlMatchesAttachment` compares the tested script with the original attachment. It is `null` when there was no attachment.

## Test the private workflow on your machine

With Docker running, Chrome and OpenSSL installed, run the automated browser test from a trusted checkout. It starts disposable PostgreSQL and Keycloak instances, uses test accounts and simulates GitHub responses. The last command rebuilds the console with normal settings.

```sh
mise install
mise run platform projects browser
mise run platform build
```

The test checks that two people with the same email at different organizations on separate customer domains see separate directories. It also checks team access, project creation and a downloaded file against the native CLI.

## What has to be true before production?

- **Compatibility.** Run your application's SQL and drivers against PostgreSQL and PGArbor. [Review known differences](/docs/compatibility/).
- **Recovery.** Store independent backups outside the failure domain. Restore into a fresh project, check the application and measure both downtime and data loss. A snapshot on the same disk cannot cover a lost volume.
- **Isolation.** Require encrypted connections, scoped identities, tenant isolation, resource budgets and audited access. The [wire listener supports required TLS](/docs/cli#require-tls). You can [require client certificates](/docs/cli#require-client-certificates) across a listener. Per-branch network policies remain open.
- **Operations.** Monitor errors, latency, disk growth, backup age and restore success. Page the team on sustained failures. Publish incident history and measured recovery targets before promising service levels.

## Bring your tools

Use [workplace sign-in](https://github.com/alliecatowo/pgarbor/tree/main/console#workplace-sign-in-with-openid-connect) and [GitHub Actions workload identity](https://github.com/alliecatowo/pgarbor/tree/main/.github/actions/fixture) for people and CI. [Monitor the worker](https://github.com/alliecatowo/pgarbor/tree/main/console#monitor-the-private-pilot) with Prometheus, Grafana and OpenTelemetry. These are separate from database query instrumentation. The [free hosted preview](#create-a-free-cloud-project) runs separately from this private stack. Both are for development data.

[Compare proposed plans](/pricing/) · [Read the launch checklist](https://github.com/alliecatowo/pgarbor/blob/main/docs/COMMERCIAL.md)

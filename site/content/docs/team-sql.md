+++
title = "Team SQL and recovery"
weight = 19
+++

Use a private team project when several people need the same starting data. Everyone can try a different change without overwriting another person's work. Use disposable fixtures during the pilot.

You need a [private workspace](https://github.com/alliecatowo/pgarbor/blob/main/console/STACK.md), membership in the selected team and an owner or admin role in the active organization. The [public playground](/demo/) runs in your browser and has no access to private projects.

## Choose where SQL runs

| Action | Where it runs | What survives |
| --- | --- | --- |
| Open in SQL | A copy downloads into your browser | Changes stay in the tab. Choose **Files → Save .pga copy** to keep them. |
| Run on server | A disposable container on the private host | Each request starts from the team's saved snapshot. Changes disappear after each run. |

If **Run on server** is missing, ask the operator whether the [private runner](https://github.com/alliecatowo/pgarbor/blob/main/console/STACK.md#run-sql-on-the-private-server) is enabled. Treat SQL and result data as sensitive. The request sends your SQL to the private host.

## Recover a snapshot on a new branch

Try this in the [festival playground](/demo/). You can also use snapshots after **Open in SQL** on a private project. These steps affect your local copy.

1. On `preview`, choose **Branches → New snapshot**. Name it `before-prices` and choose **Save snapshot**.
2. Return to **SQL editor**. Run **Examples → Raise ticket prices**, then run **Sales by stage**. Canopy’s projected sales rise from 72,675 to 81,550.
3. Under **Branches**, find `before-prices` and choose **Restore as branch**. Enter `recovered` and choose **Restore and switch**.
4. Run **Sales by stage** again. Canopy returns to 72,675. Choose **Compare**, select `preview` and `shows`, then **Compare rows**. The 17:00 show costs 35 on `recovered` and 40 on `preview`.

Commit or roll back any open transaction first. A named snapshot pins committed data and schema for the `postgres` database. Other logical databases come from the source branch at recovery time. Choose **Files → Save .pga copy** before refreshing. Reopening the file on `main` also brings back the snapshots on other branches. Anyone with the file may be able to recover old data.

A snapshot inside a file cannot protect against losing that file. Keep independent backups for shared projects.

## Verify a clean start

In **Teams → Database projects**, open **Run on server** for a fresh orchard project. Paste both statements and choose **Run SQL**.

```sql
UPDATE varieties SET stock = 0;
SELECT sum(stock) AS total FROM varieties;
```

The last statement returns **0**. Highlight just the SELECT and press Cmd/Ctrl+Enter. The next run returns **269** from the original snapshot. Each request has an eight-second engine limit. The console shows up to 100 rows of the final result.

## Investigate SQL trends

Open **Teams → Trends** and choose a project and a 7, 14 or 30 day window. Today includes only events recorded so far.

1. Choose **SQL outcomes**. Green shows successes, red shows failures and blue shows client disconnects. Choose **Runner busy** in the outcome menu to isolate requests that reached a busy runner. A cap rejection never starts a run and adds no outcome.
2. Select a day to open its matching events. Check the project and timestamps. Use **Back to trends** to keep your filters. If you see many **Statement error** events instead, check the SQL before adding runner capacity.
3. Choose **SQL p95** to see how long successful server requests took. If the chart shows 840 ms, at least 95% of timed successes took 840 ms or less. Select a day to inspect the successful requests behind its value. Failures and disconnects have separate outcomes. **No data** means there were no timed successes.

Trends use the UTC finish date. A request that starts just before midnight and finishes just after counts toward the earlier day's allowance and the later day's chart. Runs without an outcome stay out of the chart. Owners can check **Monthly usage** for unmeasured runs.

## Diagnose a failed server run

Open **Activity log → Event type → Failures**. Match the project and UTC time to your request. For recent failures the event includes a reason.

| Reason | What to do |
| --- | --- |
| Statement error | Check the editor’s error, schema and supported SQL before editing the query. |
| Runner busy | Another request was using the runner. Wait for it to finish before trying again. |
| Run stopped | Try a smaller result or shorter query. Ask the operator to check container errors and limits if the problem persists. |
| Runner unavailable | Ask the operator to check the service and its response. Avoid repeated retries while it is unavailable. |

Each accepted attempt consumes a slot. A team already at its cap can receive the same HTTP 429 status as a busy runner. Check the message and the allowance. A cap rejection creates no run. Older failure records may have no reason. Activity excludes SQL, result rows and raw error messages.

## Stop a server query

Choose **Stop query** while the query is running. The editor keeps your SQL. Closing the dialog also requests a stop. Check **Activity log → Server SQL** if you need to know whether the run finished first.

An accepted attempt still uses one team slot. Open **Activity log → Event type → SQL disconnects** to find interrupted requests and their elapsed time. The server also records closed tabs and lost connections here. A disconnect alone cannot confirm when the container stopped. A proxy can delay the disconnect, so the runner may stay busy until the query ends or times out. Wait for the runner to clear before submitting more work.

## Read the team allowance

Each team shares 30 attempts across its projects in a rolling hour. An attempt becomes available again one hour after it started. The meter warns after 24 attempts. At 30, the editor pauses submission and shows the next opening in UTC. Refresh the allowance to check for changes from teammates.

An accepted run counts even when the SQL fails or the runner is busy. A request rejected because the team is already at its limit consumes no slot. If a response is interrupted, check **Activity log → Server SQL** before retrying. The pilot has no usage charges.

## Pause an organization during an incident

As an organization owner, open **Teams → Project access**. Check the organization name, choose **Pause projects** and confirm. This covers every team, including teams you don’t belong to. Your role alone gives you no access to their data.

The pause stops new project builds, copies, retries, team slot changes, server runs, cap edits, review access and GitHub fixture downloads. Work already admitted can finish. Team owners and admins with existing access can still download ready snapshots. You can inspect those copies locally. If someone should lose access to exports, revoke their membership as well.

Review the last ten decisions under **Recent owner changes**. Refresh project access before choosing **Resume projects**. A stack or operator restriction must be cleared separately. Team caps and individual fixture pauses survive a resume. Request fresh GitHub credentials for CI after reopening.

## Set a monthly team cap

For a team running a migration trial, you might allow 100 server runs each month across all its projects. An organization owner who belongs to the team can open **Run on server → Manage monthly cap**, enter `100` and choose **Save cap**. Admins on the team can see the limit. The console warns at 80 runs and stops new submissions at 100. The separate 30-per-hour limit still applies.

- Usage resets on the first day of each month at midnight UTC. The cap repeats until changed. Lowering it takes effect immediately and keeps this month’s usage.
- Enter `0` and choose **Pause runs** to stop new requests until an owner changes the setting. Accepted runs can finish. You can still download a snapshot and run SQL locally.
- Choose **Remove cap** to return to the default hourly limit alone. Refresh the allowance after another owner makes a change.

This setting counts admitted server requests. It does not limit project builds, storage, downloads or browser SQL. The private pilot has no checkout or overage charges.

## Review team caps and changes

Open **Teams → Monthly usage → Team run limits** as an organization owner. Paused teams appear first, followed by teams at or above their cap, then those at 80% or more. Only enabled teams you belong to with a verified snapshot at the cutoff appear. A team can have more runs than its limit if someone lowered the cap after the runs started.

Expand a team to see its ID and change history. Each revision shows the previous and new limits, the time in UTC and the actor’s account ID. Use **Older changes** to page back. Select **Last month** to see the limit recorded at month end. Later edits stay out of that view.

To adjust a current limit, open **Manage monthly cap** in the team row. The change applies to all its projects. A team pause leaves local work available. During an operator’s export-only window you can review recorded changes, but you cannot edit caps.

## Plan the rest of the month

Expand a team under **Monthly usage → Team run limits** for this month and choose **Plan remaining runs**. Enter the extra runs you expect today and the daily volume you expect after today. The starting daily value is the average for up to seven complete UTC days this month, rounded up. It includes idle days. On the first day, enter your own estimate.

For example, with 60 runs used, 4 more today and 5 days left after today at 8 runs per day, the team would need 104 runs. A cap of 100 would leave 4 requests uncovered. The chart shows when the planned total crosses the saved cap. Expand **Daily totals** for the counts behind each point.

**Preview 104 as cap** copies the total into the editor. Review how many runs would remain, then choose **Save cap** to apply the new limit. The preview itself changes nothing. The scenario estimates demand before enforcement, so check hourly limits separately. A saved cap repeats monthly even when next month has more days.

## Find the projects using your runs

Organization owners can open **Teams → Monthly usage → Server SQL** after a run. Pick this month or last month, then select an active UTC day to compare projects. Each bar shows the project's share of accepted requests across enabled teams you belong to. The hourly allowance applies separately to each team.

A run that crosses midnight belongs to the day it started. Failed runs and time before a disconnect count toward elapsed time. Blue segments show disconnects separately from failures in red. An unmeasured run may still be in progress. Refresh after it finishes. If an outcome stays missing, ask your operator to check the runner. The console withholds the plan recommendation when timings are incomplete.

**Usage JSON** downloads the whole selected month even when the chart shows one day. It includes daily counts and elapsed milliseconds for each project, plus the cap and revision for each team at the cutoff. It excludes SQL text, results and actor IDs. Keep the file private because it identifies teams and projects.

## Keep working during a pause

When **Export-only mode** appears, check the banner under **Database projects**. An [organization pause](https://github.com/alliecatowo/pgarbor/blob/main/console/STACK.md#pause-one-organization) stops new builds and server SQL across that organization. Work already accepted can finish. A stack-wide pause also stops the worker, so queued jobs wait. Choose **Refresh projects** after a change.

Organization owners and admins who belong to the team can still choose **Open in SQL** to work on a browser copy of a ready project. Use **Files → Save .pga copy** before closing the tab to keep your edits.

For an unchanged snapshot, choose **Download** beside the project. Run `pgarbor --json verify FILE.pga` with a matching local CLI. Contact your operator for [resume instructions](https://github.com/alliecatowo/pgarbor/blob/main/console/STACK.md#pause-project-operations).

## Check which files can be recovered

Expand the backup summary above the projects. The console matches the project, generation, team and organization to the backup. If a team changes organizations, take a fresh backup before requesting recovery from the new organization. Older coverage records without organization IDs show **Backup coverage unavailable** until the next backup.

- **Backup verified** means the stored ciphertext passed a checksum check within the backup policy window.
- **Restore tested** means an operator recorded a successful recovery drill for the included files. The duration covers the whole archive.
- **Outside archive** means this version needs a new backup. An earlier restore test does not cover it.

If the summary says the backup is overdue or failed, ask the operator to [check the archive and repeat the drill](https://github.com/alliecatowo/pgarbor/blob/main/console/STACK.md#test-recovery-on-a-separate-host). A project archive excludes sign-in sessions, grants and queued jobs. It cannot recover unsaved browser edits or provide a production failover.

## Check storage on the private host

An operator can run `mise run stack storage-health` under the stack account, even when PostgreSQL is down. The Recovery dashboard shows available bytes and percentages for the stack home, database and write-ahead log. These directories often share a volume.

A backup can pass verification while the host is running out of space. The monitor warns at 10% or 5 GiB remaining and raises a critical alert at 2% or 1 GiB. An unknown reading needs investigation. Follow the [operator runbook](https://github.com/alliecatowo/pgarbor/blob/main/console/STACK.md#check-storage-before-a-recovery-incident) to check the affected filesystem. Alerts never pause work automatically.

## Request one project from backup

Under **Teams → Database projects**, expand the backup summary and choose **Save recovery request** beside an included project. This option appears for team members with owner or admin rights when the latest archive check is current and successful. If a new build is outside the archive, ask your operator for another backup.

Send the JSON file privately to your operator. It identifies the workspace, team, project version, size and archive time. The download starts no background job. Your operator must check your current permissions and confirm a separate public delivery key with you before [recovering the project](https://github.com/alliecatowo/pgarbor/blob/main/console/STACK.md#recover-one-team-project). Keep your private key on your own machine.

The result is an encrypted copy of one archived database. After verifying and decrypting the file, choose **Files → Open a trusted .pga file** in the console. Save any work in the current tab before replacing it. The shared project stays unchanged.

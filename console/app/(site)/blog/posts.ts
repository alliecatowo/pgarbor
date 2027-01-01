// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const source =
  "https://github.com/alliecatowo/pgarbor/blob/da46288cedfaf4cec7ee5f18248e4d4e5d92360c/console/";
export const posts = [
  {
    slug: "reopen-the-file",
    date: "2027-01-01",
    category: "Branching",
    title: "The branch test starts after the download",
    summary:
      "A green result in the editor can hide a broken export. Change a seat price, close the database and ask a fresh engine what survived.",
    cells: [
      ["main", "$12", "per seat"],
      ["preview", "$15", "per seat"],
      ["reopen", "$12 / $15", "both prices"],
    ],
    caption: "Expected prices with the slider at $15.",
    sections: [
      {
        heading: "What a screenshot misses",
        body: [
          "Imagine a reviewer opens a bug report with two screenshots. In one, Team brings in $180 a month. In the other, it brings in $225. Did the author change the price, count another customer, or accidentally include paused seats?",
          "Give the reviewer both versions of the rows. Our fixture has two active Team accounts with ten and five seats. Another eight seats belong to a paused account. A fourth account pays for Solo. Changing the Team price by $3 should move Team revenue by exactly $45. Solo should stay at $8.",
        ],
      },
      {
        heading: "Make the second read earn its place",
        body: [
          "The browser starts a WebAssembly worker, loads the fixture on main and forks preview. It changes the price on preview and runs a grouped revenue query. Then it switches back to main and runs the query again. That second read matters. Showing a cached $180 would hide an update that leaked into the original branch.",
          "Keep the price at $15, run both branches and download the file. Each run starts from the same synthetic rows. The SQL downloads let you inspect the join and the active-seat filter.",
        ],
      },
      {
        heading: "Throw the first engine away",
        body: [
          "The browser test reads the downloaded bytes into a new worker. It selects the Team price directly on each branch. This time it checks $12 and $15, independently of the revenue calculation. An export that saved only the visible branch would fail here.",
          "Use the same pattern for a migration test. Choose a row that must change and one that must survive. Reopen the artifact with a fresh process and query both versions. Use synthetic data for a shared file because the recipient can inspect every branch.",
        ],
        code: "SELECT monthly_usd FROM plans WHERE name = 'Team';",
      },
    ],
    action: "Try the full playground",
    href: "/demo?template=subscriptions",
    test: source + "scripts/starters.mjs#L108-L168",
  },
  {
    slug: "last-sql-request",
    date: "2027-01-01",
    category: "Cloud SQL",
    title: "Two requests, one slot left",
    summary:
      "A retry and a CI job arrive together. Follow the admission decision that keeps a single app inside its daily SQL limit.",
    cells: [
      ["SQL error", "422", "1 of 2 used"],
      ["winner", "200", "2 of 2 used"],
      ["other request", "429", "2 of 2 used"],
    ],
    caption:
      "One possible order in the test. Either concurrent request can win.",
    sections: [
      {
        heading: "Start with a nearly empty allowance",
        body: [
          "Give a connection two requests for the UTC day. Inspect its settings and send a query with a stale database revision. Inspection succeeds and the query returns 409. Both leave the counter at zero. Now let a valid request reach the engine and fail there. That 422 spends one request because the engine did the work.",
          "With one slot left, start two calls together. If each caller reads the counter and later writes back its own answer, both could see room. Even a final count of two could conceal three executions.",
        ],
      },
      {
        heading: "Make the decision in the database",
        body: [
          "The gateway uses the same UTC date and expected revision for a batch of D1 statements. It checks the connection limit when inserting the activity event and when reserving account capacity. The account reservation records a fresh trace value for this request.",
          "The connection counter advances only if the account reservation carries that exact trace. An older successful request cannot satisfy the check for the next one. If the account is already out of capacity, the connection keeps its remaining slot.",
        ],
      },
      {
        heading: "Check what the losing request left behind",
        body: [
          "The test runs the competing calls against a local database with a controlled compute response. It checks for one 200 and one 429, then counts events and account usage. Both should have advanced by two since the start, including the earlier engine error. A separate connection can still run while the account has room.",
          "That distinction matters for clients. The remaining field reports account capacity. When it is positive and a request returns 429, check the individual connection and the burst limit before retrying. Giving two jobs the same token also gives them the same counter.",
        ],
      },
    ],
    action: "Set a daily connection limit",
    href: "/docs/platform/#set-a-daily-connection-limit",
    test: source + "scripts/sql-token-check.mjs#L230-L276",
  },
  {
    slug: "restore-two-branches",
    date: "2027-01-01",
    category: "Recovery",
    title: "A restore drill with two different answers",
    summary:
      "A matching checksum is a good first step. A one-row database can also tell you whether a backup kept the right branches.",
    cells: [
      ["main", "41", "original row"],
      ["review", "42", "edited row"],
      ["main again", "41", "original intact"],
    ],
    caption:
      "Expected values for a manual drill. Run the same SELECT after every branch switch.",
    sections: [
      {
        heading: "Pick a difference you can recognize",
        body: [
          "Our browser recovery test starts with a table called recovery_test. It inserts one row with id 41 on main, forks review and updates the row to 42 there. Both values are intentional. If a restore silently points every branch at the latest data, a row count of one still passes.",
          "For a drill of your own, use a disposable project and record the expected answers outside the database. Export an encrypted backup and keep the recovery key separate from the artifact.",
        ],
      },
      {
        heading: "Test the failure path first",
        body: [
          "The test pairs the encrypted file with a manifest carrying the wrong digest. The recovery page rejects that pair before it asks for a key. A matching manifest establishes that the bytes match the supplied record. You still need to trust the source of that record.",
          "Next, the test supplies a different generated key and expects the unlock to fail. With the correct key it checks the digest of the recovered database against the bytes saved before encryption. This catches a different class of mistake from checking only the encrypted file.",
        ],
      },
      {
        heading: "Run the same query twice",
        body: [
          "Open Query backup locally and run the query on main. Expect 41. Switch to review. The results should clear before the next run so the old answer cannot be mistaken for a new one. Run again and expect 42.",
          "For a manual drill, switch back to main and check 41 once more. Record the revision and elapsed time. This exercise checks one artifact and its contents. A service recovery exercise also needs to account for restoring access, reconnecting clients and verifying the application.",
        ],
        code: "SELECT id FROM recovery_test;",
      },
    ],
    action: "Follow the backup recovery guide",
    href: "/docs/platform/#restore-from-a-downloaded-backup",
    test: source + "scripts/local-recovery.mjs#L23-L146",
  },
];
export type Post = (typeof posts)[number];
export const feed = "/blog/feed.xml";
export const dateLabel = (post: Post) =>
  new Date(post.date).toLocaleDateString("en-US", {
    dateStyle: "long",
    timeZone: "UTC",
  });

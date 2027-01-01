// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const comparisons = [
  {
    slug: "neon",
    name: "Neon",
    label: "Hosted Postgres",
    heading: "Where will your branch run?",
    intro:
      "Your pull request changes how seats are priced. Does the test need the real Postgres driver and server, or a reproducible set of rows that a reviewer can open offline?",
    other:
      "Neon creates an isolated copy-on-write branch from the current database or an earlier point in time. Pick a branch and get a connection string for the application. This lets you exercise the Postgres client you deploy.",
    local:
      "Fork the fixture inside one .pga file and hand it to a reviewer. They can inspect both prices locally. PGArbor uses its own engine, so verify migrations, extensions and driver behavior against the actual Postgres target.",
    test: "Load the fixture into a disposable Neon parent. Create a child, connect your application to that branch and apply the change there. Run the report against both connection strings. Confirm only the child shows the new revenue, then retire the child.",
    source: "https://neon.com/docs/introduction/branching",
    sourceTitle: "Neon branch isolation",
    guide: "https://neon.com/docs/connect/connect-from-any-app",
    guideTitle: "Connect an application",
  },
  {
    slug: "supabase",
    name: "Supabase",
    label: "Full project previews",
    heading: "Does the change reach beyond SQL?",
    intro:
      "A pricing change can touch a revenue query, an API and an Edge Function. Pick the smallest environment that can catch the failure you care about.",
    other:
      "Supabase gives each branch its own environment and API credentials. GitHub previews build the schema from migrations and deploy project functions. Base rows and storage objects stay out by default. Use a seed file for the rows your test needs.",
    local:
      "Carry a populated baseline and its changed branch in one file. Run the revenue query before opening a pull request. Test your API permissions, functions and storage behavior in a Supabase preview separately.",
    test: "In a disposable project, put the CREATE statements in a migration and the INSERT statements in the seed file. Check the baseline in the preview, apply the price change and query through the app with preview credentials. Verify the response for an authorized test user.",
    source: "https://supabase.com/docs/guides/deployment/branching",
    sourceTitle: "Supabase preview lifecycle",
  },
  {
    slug: "sqlite",
    name: "SQLite",
    label: "Embedded storage",
    heading: "One app file or two histories?",
    intro:
      "A desktop quoting tool needs local storage. A reviewer needs to see the old and new quotes side by side. Those jobs start from the same rows but lead to different files.",
    other:
      "SQLite stores application data locally with no separate database server. For a second editable version of a live database, the Online Backup API can copy its contents to another database file.",
    local:
      "Use named branches when you want the baseline and the proposed price to travel together. A .pga file has its own format. Keep the application on SQLite when it must read SQLite files or depend on SQLite-specific behavior.",
    test: "Run the fixture in a scratch SQLite database. Make a second database with the backup API, then run the change only on the copy. Compare both reports. If your app uses SQLite, test its real schema and constraints there before shipping.",
    source: "https://www.sqlite.org/whentouse.html",
    sourceTitle: "SQLite use cases",
    guide: "https://www.sqlite.org/backup.html",
    guideTitle: "Online Backup API",
  },
  {
    slug: "turso",
    name: "Turso",
    label: "Cloud database copies",
    heading: "Who needs to open the copy?",
    intro:
      "A CI runner may need a database it can reach from another machine. A teammate reviewing a bug may prefer a file they can open on a train.",
    other:
      "Turso Cloud can create a separate database from an existing database or a point-in-time snapshot. A workflow can provision one database per pull request and send the test application to that copy.",
    local:
      "Create a branch without provisioning a remote database. Both versions travel in one file, so anyone receiving the file receives both datasets. Use synthetic rows. Validate the final application with its Turso client.",
    test: "Load the fixture into a disposable Turso database. Create a branch from it and run the change against the new database. Verify the original report still shows the old price. Remove the branch when the test ends.",
    source: "https://docs.turso.tech/features/branching",
    sourceTitle: "Turso database branching",
  },
];

import { sandboxFixture, exerciseBilling } from "./sandbox-check.mjs";
import { capacity } from "./capacity.mjs";
import { bindAndCheck } from "./tenant-check.mjs";
import { keycloak } from "./keycloak.mjs";
import { onboarding } from "./onboarding.mjs";
import { generateKeyPairSync, randomBytes, randomUUID } from "node:crypto";
import { sign } from "@octokit/webhooks-methods";
import { config, pull } from "./reviews.mjs";
import { chromium, expect } from "@playwright/test";
import { createServer } from "node:https";
import { execFileSync } from "node:child_process";
import { readFile } from "node:fs/promises";
import { once } from "node:events";
import { join } from "node:path";
import { testUtils } from "better-auth/plugins";
import { betterAuth } from "better-auth";
import next from "next";

export async function check({
  opts,
  admin,
  dir,
  connectionString,
  migration: migrationURL,
  userId,
  organizationId,
  team,
  worker,
}) {
  const file = (name) => join(dir, name);
  execFileSync(
    "openssl",
    [
      "req",
      "-newkey",
      "rsa:2048",
      "-nodes",
      "-x509",
      "-days",
      "1",
      "-subj",
      "/CN=localhost",
      "-keyout",
      file("key.pem"),
      "-out",
      file("cert.pem"),
    ],
    { stdio: "ignore" },
  );
  const server = createServer({
    key: await readFile(file("key.pem")),
    cert: await readFile(file("cert.pem")),
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const port = server.address().port;
  const origin = "https://127.0.0.1:" + port;
  const rules = JSON.parse(config(team.id, organizationId));
  rules[0].installation_id = "51";
  rules[0].migration_paths = ["db/season.sql"];
  const migration = "CREATE TABLE seasonal (name text); SELECT 321 AS result;";
  const secondOrigin = "https://localhost:" + port;
  const provider = await keycloak(file, origin, secondOrigin);
  const env = {
    PGARBOR_STRIPE_SANDBOX: sandboxFixture(organizationId),
    PGARBOR_REVIEW_APP_ID: "87",
    PGARBOR_REVIEW_PRIVATE_KEY: generateKeyPairSync("rsa", {
      modulusLength: 2048,
    }).privateKey.export({ format: "pem", type: "pkcs8" }),
    PGARBOR_REVIEW_WEBHOOK_SECRET: randomBytes(32).toString("hex"),
    DATABASE_URL: connectionString + "?application_name=pgarbor-browser-check",
    BETTER_AUTH_SECRET: opts.secret,
    BETTER_AUTH_URL: origin,
    ...provider.env,
    PGARBOR_ORGANIZATION_CREATORS: "owner@example.org",

    PGARBOR_REVIEW_REPOS: JSON.stringify(rules),
  };
  process.env.PGARBOR_TENANTS = JSON.stringify([
    env,
    {
      ...provider.second,
      PGARBOR_ORGANIZATION_CREATORS: "Lee@Example.org",
      BETTER_AUTH_SECRET: randomBytes(32).toString("hex"),
      BETTER_AUTH_URL: secondOrigin,
      DATABASE_URL:
        connectionString.replace(/\/postgres$/, "/forest") +
        "?application_name=pgarbor-browser-check",
    },
  ]);
  const original = globalThis.fetch;
  let browser, app;
  try {
    await bindAndCheck(migrationURL, origin, secondOrigin);
    delete process.env.PGARBOR_PROJECT_TEAMS;
    expect(capacity(migrationURL, organizationId, 1)).toContain("0 / 1");
    const auth = betterAuth({
      ...opts,
      baseURL: origin,
      plugins: [...opts.plugins, testUtils()],
    });
    const { test } = await auth.$context;
    let closed = false;
    globalThis.fetch = (input, init) => {
      const url =
        typeof input === "string" ? input : input.url || String(input);
      if (url === "https://api.github.com/app/installations/51/access_tokens")
        return Promise.resolve(
          Response.json({
            token: randomUUID(),
            expires_at: new Date(Date.now() + 3600000).toISOString(),
            repositories: [{ id: 1 }],
            permissions: JSON.parse(init.body).permissions,
          }),
        );
      if (
        url ===
        "https://api.github.com/repos/studio/api/contents/db/season.sql?ref=" +
          "a".repeat(40)
      )
        return Promise.resolve(new Response(migration));
      if (url?.startsWith("https://api.github.com/repos/studio/"))
        return Promise.resolve(
          Response.json({ ...pull(url), state: closed ? "closed" : "open" }),
        );
      return original(input, init);
    };
    app = next({ dev: false, hostname: "127.0.0.1", port });
    execFileSync("pnpm", ["build"], { stdio: "inherit" });
    const handle = app.getRequestHandler();
    await app.prepare();
    server.on("request", (req, res) => handle(req, res));
    browser = await chromium.launch({ channel: "chrome" });
    const context = await browser.newContext({ ignoreHTTPSErrors: true });
    await exerciseBilling(
      context.request,
      origin,
      secondOrigin,
      env.PGARBOR_STRIPE_SANDBOX,
      admin,
    );
    await context.addCookies(
      await test.getCookies({
        userId,
        session: { activeOrganizationId: organizationId },
        domain: "127.0.0.1",
      }),
    );
    const page = await context.newPage();
    const errors = [];
    page.on("pageerror", (e) => errors.push(e.message));
    page.setDefaultTimeout(9000);
    await page.goto(origin);
    await page.getByRole("button", { name: "Teams" }).click();
    await page.setViewportSize({ width: 390, height: 900 });
    const research = page.getByRole("group", {
      name: "Research team",
      exact: true,
    });
    const enable = research.getByRole("button", { name: "Enable projects" });
    await enable.click();
    await expect(research.getByText("1 / 1 team slots")).toBeVisible();
    await expect(
      page.getByRole("button", { name: "Refresh capacity" }).first(),
    ).toBeVisible();
    expect(
      await research.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await research.getByRole("button", { name: "Release empty slot" }).click();
    await enable.click();
    await page.setViewportSize({ width: 1280, height: 900 });
    await page.getByRole("button", { name: "New project" }).click();
    await page.getByLabel("Project name").fill("Browser check");
    await page.getByRole("button", { name: "Queue project" }).click();
    await expect(
      page.getByText("Browser check", { exact: true }).first(),
    ).toBeVisible();
    const release = await context.request.delete(
      origin + "/api/teams/" + team.id + "/projects/activation",
      { headers: { origin, "content-type": "application/json" } },
    );
    expect(release.status()).toBe(409);
    await expect(
      page.getByRole("button", { name: "Release empty slot" }),
    ).toHaveCount(0);
    console.log(
      "Mobile slot activation, release and protection of queued projects passed",
    );
    const health = page.getByLabel("Team project health");
    await expect(health.locator("dd")).toHaveText(["0", "1", "0", "0 KiB"]);
    await admin.query(
      "UPDATE pga_projects SET created_at=now()-interval '3 minutes' WHERE team=$1 AND status='queued'",
      [team.id],
    );
    await page.getByRole("button", { name: "Refresh projects" }).click();
    await expect(page.getByText(/has waited over two minutes/)).toBeVisible();
    await admin.query(
      `UPDATE member SET role='member' WHERE "userId"=$1 AND "organizationId"=$2`,
      [userId, organizationId],
    );
    expect(
      (
        await context.request.get(
          origin + "/api/organizations/" + organizationId + "/usage",
        )
      ).status(),
    ).toBe(404);
    worker("once");
    await admin.query(
      `UPDATE member SET role='owner' WHERE "userId"=$1 AND "organizationId"=$2`,
      [userId, organizationId],
    );
    await page.getByRole("button", { name: "Refresh projects" }).click();
    await page.setViewportSize({ width: 390, height: 900 });
    await research
      .getByRole("button", { name: "Retry build (2 left)" })
      .click();
    await expect(health.locator("dd")).toHaveText(["0", "1", "0", "0 KiB"]);
    await expect(research.getByText(/has waited over two minutes/)).toHaveCount(
      0,
    );
    await page.setViewportSize({ width: 1280, height: 900 });
    worker("once");
    await expect(page.getByText("ready", { exact: true }).first()).toBeVisible({
      timeout: 15000,
    });
    await expect(health.locator("dd")).toHaveText([
      "1",
      "0",
      "0",
      /[1-9].* KiB/,
    ]);
    await expect(page.getByText(/has waited over two minutes/)).toHaveCount(0);
    await page.setViewportSize({ width: 320, height: 850 });
    await research.getByRole("button", { name: "Trends", exact: true }).click();
    const trends = page.getByRole("dialog", { name: "Team trends" });
    await expect(
      trends.getByRole("button", { name: /Build outcomes/ }),
    ).toContainText("1 / 1");
    await trends
      .getByLabel("Trend project")
      .selectOption({ label: "Browser check" });
    await trends.getByLabel("Trend period").selectOption("30");
    await expect(trends.getByRole("listitem")).toHaveCount(30);
    expect(
      await trends.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await trends
      .getByRole("button", { name: /Worker p95/ })
      .first()
      .click();
    await expect(trends.getByText(/1 measured attempt/)).toBeVisible();
    const point = trends
      .getByRole("listitem")
      .getByRole("button", { name: / ms$/ })
      .first();
    const date = (await point.getAttribute("aria-label")).slice(0, 10);
    await point.click();
    const drill = page.getByRole("dialog", { name: "Team activity" });
    await expect(
      drill
        .getByRole("combobox", { name: "Project", exact: true })
        .locator("option:checked"),
    ).toHaveText("Browser check");
    await expect(drill.getByLabel("UTC date")).toHaveValue(date);
    await expect(drill.getByLabel("Event type")).toHaveValue("builds");
    await expect(drill.getByText("Worker finished building")).toBeVisible();
    await drill.getByRole("button", { name: "Back to trends" }).click();
    await expect(trends.getByLabel("Trend period")).toHaveValue("30");
    await page.keyboard.press("Escape");
    console.log("Mobile team trends and filtered event drill passed");
    await research.getByRole("button", { name: "Activity log" }).click();
    const log = page.getByRole("dialog", { name: "Team activity" });
    await expect(log.getByText("Snapshot ready")).toBeVisible();
    await expect(log.getByText("Retry queued")).toBeVisible();
    await log.getByLabel("Event type").selectOption("failures");
    await expect(log.getByRole("listitem")).toHaveCount(1);
    await expect(log.getByText("Build failed")).toBeVisible();
    expect(await log.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
      true,
    );
    const eventDownload = page.waitForEvent("download");
    await log.getByRole("button", { name: "Save page .jsonl" }).click();
    const eventFile = await readFile(
      await (await eventDownload).path(),
      "utf8",
    );
    const failure = JSON.parse(eventFile);
    expect(failure.action).toBe("failed");
    expect(failure.name).toBe("Browser check");
    expect(failure.actor).toBeUndefined();
    expect(failure.id).toBeTruthy();
    await log.getByLabel("GitHub run ID").fill("900");
    await expect(log.getByText("No events match these filters.")).toBeVisible();
    await log.getByRole("button", { name: "Clear filters" }).click();
    await expect(log.getByText("Snapshot ready")).toBeVisible();
    await page.keyboard.press("Escape");
    await page.setViewportSize({ width: 1280, height: 900 });
    console.log("Mobile team activity, failed build and retry timeline passed");
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    await research
      .getByRole("button", { name: "CI access", exact: true })
      .click();
    const ci = page.getByRole("dialog", { name: "GitHub Actions access" });
    await expect(ci.getByText("No matching rule")).toBeVisible();
    await ci.getByRole("button", { name: "Copy CI URL" }).click();
    const endpoint = await page.evaluate(() => navigator.clipboard.readText());
    expect(
      endpoint.startsWith(origin + "/api/teams/" + team.id + "/fixtures/"),
    ).toBe(true);
    expect((await context.request.post(endpoint)).status()).toBe(404);
    await page.setViewportSize({ width: 390, height: 900 });
    expect(await ci.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
      true,
    );
    await ci.getByRole("button", { name: "Pause CI downloads" }).click();
    await expect(ci).toBeHidden();
    await research.getByRole("button", { name: "CI paused" }).click();
    await ci.getByRole("button", { name: "Resume CI downloads" }).click();
    await expect(ci).toBeHidden();
    await research.getByRole("button", { name: "Activity log" }).click();
    await log.getByLabel("Event type").selectOption("access");
    await expect(log.getByText("CI downloads paused")).toBeVisible();
    await expect(log.getByText("CI downloads resumed")).toBeVisible();
    await page.keyboard.press("Escape");
    await page.setViewportSize({ width: 1280, height: 900 });
    console.log("Mobile fixture controls and CI access history passed");
    const downloaded = page.waitForEvent("download");
    await page.getByText("Download", { exact: true }).first().click();
    const path = await (await downloaded).path();
    execFileSync(process.env.PGARBOR_BIN, ["--json", "verify", path]);
    const usage = page.getByRole("region", { name: "Monthly usage" });
    await usage.getByRole("button", { name: "Refresh usage" }).click();
    await expect(usage.getByText("1 of 1 measured")).toBeVisible();
    const sandbox = usage.getByRole("region", { name: "Test subscriptions" });
    await expect(sandbox.getByRole("listitem")).toHaveCount(3);
    await expect(sandbox.getByRole("listitem").first()).toContainText(
      "deleted · canceled",
    );
    await expect(sandbox.getByRole("listitem").last()).toContainText(
      "created · trialing",
    );
    await usage.getByText("Usage by project").click();
    await expect(usage.getByText("Research / Browser check")).toBeVisible();
    await page.setViewportSize({ width: 390, height: 900 });
    await expect(usage.getByText("Usage JSON")).toBeVisible();
    expect(await usage.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
      true,
    );
    const statement = page.waitForEvent("download");
    await usage.getByText("Usage JSON").click();
    const report = JSON.parse(
      await readFile(await (await statement).path(), "utf8"),
    );
    expect(report.sandbox).toBeUndefined();
    expect(report.capacity.members).toBeGreaterThan(0);
    expect(report.capacity.previews).toBe(0);
    await expect(usage.getByText("Capacity today")).toBeVisible();
    expect(report.organizationId).toBe(organizationId);
    expect(report.lines).toHaveLength(1);
    expect(report.lines[0].teamId).toBe(team.id);
    expect(report.lines[0].exportBytes).toBe(
      String((await readFile(path)).length),
    );
    const open = page.getByRole("link", { name: "Open in SQL" });
    const snapshotPath = await open.getAttribute("href");
    const projectId = snapshotPath.split("/").pop();
    const work = "work-" + projectId.slice(0, 8);
    const tab = context.waitForEvent("page");
    await open.click();
    const snapshot = await tab;
    snapshot.on("pageerror", (e) => errors.push(e.message));
    await snapshot.setViewportSize({ width: 390, height: 900 });
    const launch = snapshot.getByRole("button", {
      name: "Open private branch",
    });
    await expect(
      snapshot.getByText(/Opening counts as one export/),
    ).toBeVisible();
    await snapshot.route(
      "**/projects?download=*",
      (route) => route.fulfill({ body: "truncated" }),
      { times: 1 },
    );
    await launch.click();
    await expect(
      snapshot.getByRole("alert").filter({ hasText: /Snapshot size changed/ }),
    ).toBeVisible();
    await launch.click();
    await expect(
      snapshot.getByRole("heading", { name: "Browser check.pga" }),
    ).toBeVisible({ timeout: 20000 });
    await expect(
      snapshot.getByText(work, { exact: true }).first(),
    ).toBeVisible();
    expect(new URL(snapshot.url()).hash).toBe("");
    await expect(open).toBeVisible();
    const editor = snapshot.locator(".cm-content");
    await editor.click();
    await snapshot.keyboard.press("ControlOrMeta+a");
    await snapshot.keyboard.insertText(
      "CREATE TABLE local_changes (id int); INSERT INTO local_changes VALUES (42); SELECT id FROM local_changes;",
    );
    await snapshot.getByRole("button", { name: "Run SQL" }).click();
    await expect(snapshot.locator(".results td").first()).toHaveText("42");
    await snapshot.getByRole("button", { name: "Files" }).click();
    const copy = snapshot.waitForEvent("download");
    await snapshot.getByRole("button", { name: "Save .pga copy" }).click();
    const saved = await (await copy).path();
    const count = (branch) =>
      JSON.parse(
        execFileSync(
          process.env.PGARBOR_BIN,
          [
            "--json",
            "exec",
            saved,
            "-b",
            branch,
            "-c",
            "SELECT count(*) FROM information_schema.tables WHERE table_name='local_changes'",
          ],
          { encoding: "utf8" },
        ),
      ).statements[0].rows;
    expect(count(work)).toEqual([[1]]);
    expect(count("main")).toEqual([[0]]);
    await snapshot.goto(origin + snapshotPath);
    await launch.click();
    await expect(
      snapshot.getByRole("heading", { name: "Browser check.pga" }),
    ).toBeVisible();
    await snapshot.getByRole("button", { name: "Examples" }).click();
    await expect(snapshot.getByText("Browse varieties")).toBeVisible();
    await expect(snapshot.getByText("Browse local_changes")).toHaveCount(0);
    await snapshot.close();
    const exports = await admin.query(
      "SELECT count(*)::int AS total FROM pga_events WHERE project=$1 AND action='export'",
      [projectId],
    );
    expect(exports.rows[0].total).toBe(3);
    console.log(
      "Mobile snapshot retry, local writes, independent main, fresh reopen and export audit passed",
    );
    await usage.getByLabel("Usage period").selectOption("previous");
    await expect(
      usage.getByText("No verified snapshots in this period."),
    ).toBeVisible();
    await expect(usage.getByText("Capacity today")).toHaveCount(0);
    await expect(sandbox).toHaveCount(0);
    await page.setViewportSize({ width: 1280, height: 900 });
    const pullInput = page.getByLabel("Pull requests", { exact: true });
    const createReview = page.getByRole("button", {
      name: "Create review link",
    });
    for (const [input, message] of [
      [
        "https://github.com.example/studio/api/pull/42",
        "needs a GitHub PR link",
      ],
      [
        "https://github.com/studio/private/pull/42",
        "outside your team's approved",
      ],
      [
        "studio/api#42, https://github.com/Studio/API/pull/42",
        "Remove the duplicate",
      ],
      [
        "studio/api#1 studio/api#2 studio/api#3 studio/api#4 studio/api#5 studio/api#6",
        "at most five",
      ],
    ]) {
      await pullInput.fill(input);
      await expect(createReview).toBeDisabled();
      await expect(page.getByText(message)).toBeVisible();
    }
    const links =
      "https://github.com/Studio/API/pull/42/files?view=private#diff-abc\nstudio/ui#88";
    await pullInput.fill(links);
    await expect(
      page.getByLabel("Selected pull requests").getByRole("listitem"),
    ).toHaveCount(2);
    await page.getByText("Attach migration SQL").click();
    await page.getByLabel("Attach SQL file").setInputFiles({
      name: "season.sql",
      mimeType: "text/plain",
      buffer: Buffer.from(migration),
    });
    await page
      .getByLabel("Verify SQL against")
      .selectOption("studio/api#42:db/season.sql");
    await page.getByRole("button", { name: "Remove studio/api#42" }).click();
    await expect(pullInput).toHaveValue("studio/ui#88");
    await expect(
      page.getByRole("button", { name: "Create review link" }),
    ).toBeDisabled();
    await pullInput.fill(links);
    await page.getByRole("button", { name: "Create review link" }).click();
    await expect(page.getByText(/SQL matched at creation/)).toBeVisible();
    await expect(
      page.getByRole("link", { name: "studio/ui#88", exact: true }),
    ).toBeVisible();
    await page.getByRole("button", { name: "Copy link", exact: true }).click();
    const link = await page.evaluate(() => navigator.clipboard.readText());
    expect(link.startsWith(origin + "/#review=" + team.id + "/")).toBe(true);
    await usage.getByLabel("Usage period").selectOption("current");
    await expect(
      usage
        .locator("dt")
        .filter({ hasText: "Concurrent previews" })
        .first()
        .locator("..")
        .locator("dd"),
    ).toHaveText("1 / 5");
    await page
      .getByRole("button", { name: "Copy Markdown", exact: true })
      .click();
    const markdown = await page.evaluate(() => navigator.clipboard.readText());
    expect(markdown).toContain("](" + link + ")");
    expect(markdown).toContain("Expires ");
    for (const repo of ["studio/api", "studio/ui"]) {
      expect(markdown).toContain(
        "https://github.com/" + repo + "/commit/" + "a".repeat(40),
      );
    }
    expect(markdown).toContain("SQL matched a pinned file at creation.");
    for (const privateValue of [
      "view=private",
      "season.sql",
      migration,
      projectId,
    ])
      expect(markdown).not.toContain(privateValue);
    const review = await context.newPage();
    review.on("pageerror", (e) => errors.push(e.message));
    await review.setViewportSize({ width: 390, height: 850 });
    await review.goto(link);
    await expect(review.getByText(/SQL matched at creation/)).toBeVisible();
    await expect(
      review.getByRole("link", { name: /db\/season.sql/ }),
    ).toHaveAttribute(
      "href",
      "https://github.com/studio/api/blob/" + "a".repeat(40) + "/db/season.sql",
    );
    await review.getByText("SQL checksum").click();
    const checksum = await review
      .getByText(/^SHA-256 [0-9a-f]{64}$/)
      .innerText();
    expect(
      await review
        .getByRole("dialog")
        .evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await review.setViewportSize({ width: 1280, height: 850 });
    await review
      .getByRole("button", { name: "Open private branch" })
      .click({ timeout: 15000 });
    await expect(
      review.getByRole("heading", { name: "Browser check.pga" }),
    ).toBeVisible({ timeout: 15000 });
    await expect(
      review
        .getByText("review-" + link.split("/").pop().slice(0, 8), {
          exact: true,
        })
        .first(),
    ).toBeVisible();
    await expect(review.locator(".cm-content")).toHaveText(migration);
    await expect(review.locator(".results td")).toHaveCount(0);
    await review.getByRole("button", { name: "Examples" }).click();
    await expect(review.getByText("Browse varieties")).toBeVisible();
    await expect(review.getByText("Browse seasonal")).toHaveCount(0);
    await review.keyboard.press("Escape");
    await review.getByRole("button", { name: "Preview SQL" }).click();
    await expect(review.getByLabel("Migration SQL")).toHaveText(migration);
    await expect(review.getByText("Matches pinned SQL")).toBeVisible();
    await review.setViewportSize({ width: 390, height: 850 });
    await review.getByText("Original review · 2 pull requests").click();
    await expect(review.getByText("studio/ui#88")).toBeVisible();
    expect(
      await review
        .getByRole("dialog")
        .evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await review.setViewportSize({ width: 1280, height: 850 });
    await review.getByRole("button", { name: "Test on copy" }).click();
    await expect(review.getByText("seasonal.name")).toBeVisible();
    const saving = review.waitForEvent("download");
    await review.getByRole("button", { name: "Save report" }).click();
    const savedReport = JSON.parse(
      await readFile(await (await saving).path(), "utf8"),
    );
    expect(checksum).toBe("SHA-256 " + savedReport.sqlSha256);
    expect(savedReport.reviewOrigin).toBeUndefined();
    expect(JSON.stringify(savedReport)).not.toContain("studio/");
    const include = review.getByLabel(/Include original review sources/);
    async function withSources() {
      await expect(include).not.toBeChecked();
      await include.check();
      const file = review.waitForEvent("download");
      await review.getByRole("button", { name: "Save report" }).click();
      const contents = await readFile(await (await file).path(), "utf8");
      expect(contents).not.toContain("CREATE TABLE seasonal");
      return JSON.parse(contents).reviewOrigin;
    }
    const originalReport = await withSources();
    expect(originalReport.attachmentSha256).toBe(savedReport.sqlSha256);
    expect(originalReport.testedSqlMatchesAttachment).toBe(true);
    expect(originalReport.snapshotSha256).toMatch(/^[a-f0-9]{64}$/);
    expect(originalReport.snapshotSha256).not.toBe(
      savedReport.sourceImageSha256,
    );
    expect(originalReport.pins).toHaveLength(2);
    expect(originalReport.pins).toContainEqual({
      repository: "studio/api",
      number: 42,
      sha: "a".repeat(40),
      migration: { path: "db/season.sql", sqlSha256: savedReport.sqlSha256 },
    });
    await review.getByRole("button", { name: "Edit SQL" }).click();
    await review.getByLabel("Migration SQL").fill(migration + " -- edited");
    await expect(
      review.getByText("SQL differs from pinned file"),
    ).toBeVisible();
    await review.getByRole("button", { name: "Test on copy" }).click();
    expect(await withSources()).toEqual({
      ...originalReport,
      testedSqlMatchesAttachment: false,
    });
    await review.getByRole("button", { name: "Keep branch" }).click();
    await expect(review.locator("td").first()).toHaveText("321");
    await review.getByRole("button", { name: "Examples" }).click();
    await review.getByText("Browse varieties").click();
    await review.getByRole("button", { name: "Run SQL" }).click();
    await expect(review.getByText("Honeycrisp")).toBeVisible();
    await page.getByRole("button", { name: "Retire", exact: true }).click();
    await expect(
      page.getByRole("link", { name: "studio/ui#88", exact: true }),
    ).toHaveCount(0);
    await review.setViewportSize({ width: 390, height: 850 });
    await review.goto(link);
    await expect(review.getByText(/Link unavailable/)).toBeVisible();
    await review.close();
    await expect(page.getByText("GitHub App", { exact: true })).toBeVisible();
    await page
      .getByLabel("Pull requests", { exact: true })
      .fill("studio/api#42");
    await page.getByRole("button", { name: "Create review link" }).click();
    await expect(
      page.getByRole("link", { name: "studio/api#42", exact: true }),
    ).toBeVisible();
    closed = true;
    const pr = pull("https://api.github.com/repos/studio/api/pulls/42");
    const body = JSON.stringify({
      action: "closed",
      number: 42,
      repository: pr.base.repo,
      installation: { id: 51 },
      pull_request: { ...pr, state: "closed" },
    });
    const hook = origin + "/api/github/reviews";
    const delivery = await context.request.post(hook, {
      headers: {
        "content-type": "application/json",
        "x-hub-signature-256": await sign(
          env.PGARBOR_REVIEW_WEBHOOK_SECRET,
          body,
        ),
        "x-github-event": "pull_request",
        "x-github-delivery": randomUUID(),
      },
      data: body,
    });
    expect(delivery.status()).toBe(204);
    const list = await context.request.get(
      origin + "/api/teams/" + team.id + "/reviews",
    );
    expect((await list.json()).reviews).toHaveLength(0);
    const reconcile = (host) =>
      execFileSync(
        process.execPath,
        ["scripts/reconcile-reviews.mjs", new URL(host).host, team.id],
        {
          env: {
            PATH: process.env.PATH,
            PGARBOR_TENANTS: process.env.PGARBOR_TENANTS,
          },
          stdio: "pipe",
          encoding: "utf8",
        },
      );
    expect(JSON.parse(reconcile(origin))).toEqual({
      apply: false,
      reviews: 0,
      pulls: 0,
      stale: 0,
      unresolved: 0,
      retired: 0,
    });
    expect(() => reconcile(secondOrigin)).toThrow();
    console.log("Next GitHub App review and signed closure passed");
    await onboarding({
      browser,
      page,
      login: provider.login,
      origin,
      team,
      errors,
    });
    const accounts = await admin.query(`
      SELECT count(*) AS n,
        bool_and("accessToken" IS NULL AND "refreshToken" IS NULL AND "idToken" IS NULL) AS discarded
      FROM account WHERE "providerId"='workforce'`);
    expect(accounts.rows).toEqual([{ n: "1", discarded: true }]);
    console.log("Repeat login retained one account without provider tokens");
    const forest = await browser.newContext({ ignoreHTTPSErrors: true });
    try {
      const view = await forest.newPage();
      const login = await provider.login(view, "lee", secondOrigin);
      expect(login.user.email).toBe("lee@example.org");
      const first = (
        await admin.query(
          `SELECT "userId" FROM account WHERE "providerId"='workforce'`,
        )
      ).rows[0];
      expect(login.user.id).not.toBe(first.userId);
      await view.getByLabel("Organization name").fill("Forest");
      await view.getByRole("button", { name: "Create", exact: true }).click();
      await expect(
        view.getByRole("button", { name: "Forest", exact: true }),
      ).toBeVisible();
      expect(
        (
          await forest.request.get(
            secondOrigin + "/api/teams/" + team.id + "/projects",
          )
        ).status(),
      ).toBe(404);
      expect(
        (
          await forest.request.get(
            secondOrigin + "/api/organizations/" + organizationId + "/usage",
          )
        ).status(),
      ).toBe(404);
      expect(
        (
          await forest.request.get(
            secondOrigin + "/api/teams/" + team.id + "/activity",
          )
        ).status(),
      ).toBe(404);
      const [mapleList, forestList] = await Promise.all([
        context.request.get(origin + "/api/auth/organization/list"),
        forest.request.get(secondOrigin + "/api/auth/organization/list"),
      ]);
      expect((await mapleList.json()).map((o) => o.name)).toEqual(["Maple"]);
      expect((await forestList.json()).map((o) => o.name)).toEqual(["Forest"]);
      console.log(
        "Two hostnames, realm-specific login, same-email isolation and separate directories passed",
      );
    } finally {
      await forest.close();
    }
    await page.getByRole("button", { name: "Files" }).click();
    await page.getByLabel("Open a trusted .pga file").setInputFiles({
      name: "orchard.pga",
      mimeType: "application/octet-stream",
      buffer: await readFile(path),
    });
    await page
      .getByRole("button", { name: "Replace workspace" })
      .click({ timeout: 35000 });
    await expect(
      page.getByRole("heading", { name: "orchard.pga" }),
    ).toBeVisible({ timeout: 20000 });
    await page.getByRole("button", { name: "Examples" }).click();
    await page.getByText("Browse varieties").click();
    await page.getByRole("button", { name: "Run SQL" }).click();
    await expect(page.getByText("Honeycrisp")).toBeVisible();
    expect(errors).toEqual([]);
    console.log(
      "Real Next app, test identity, queued project and download passed",
    );
  } finally {
    provider.stop();
    globalThis.fetch = original;
    await browser?.close();
    server.closeAllConnections();
    server.close();
    await app?.close();
    // Next's production bundle owns an independent pool. Let it drain before stopping Postgres.
    await expect
      .poll(
        async () =>
          (
            await admin.query(
              "SELECT 1 FROM pg_stat_activity WHERE application_name='pgarbor-browser-check'",
            )
          ).rowCount,
        { timeout: 15000 },
      )
      .toBe(0);
  }
}

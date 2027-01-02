// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { checkMonitors } from "./monitor-check.mjs";
import { checkAcademy } from "./academy-check.mjs";
import { checkBlog } from "./blog-check.mjs";
import { checkPicker } from "./column-picker-check.mjs";
import { checkBenchmark } from "./benchmark-check.mjs";
import { checkHub } from "./hub-check.mjs";
import { checkMigrationLab } from "./migration-lab.mjs";
import { checkReference } from "./reference-check.mjs";
import { checkStarters } from "./starters.mjs";
import { checkStatusHistory } from "./status-history.mjs";
import { checkArchitecture } from "./architecture-check.mjs";
import { chromium, expect } from "@playwright/test";
import { readFileSync } from "node:fs";
const base = new URL(process.argv[2] || "http://127.0.0.1:8149");
const docs = JSON.parse(readFileSync("docs.json", "utf8"));
function checkGuide(href) {
  const [url, anchor] = href.split("#");
  const guide = docs.find((d) => d.path === url || d.path === url + "/");
  expect(guide?.title, href).toBeTruthy();
  if (anchor)
    expect(
      guide.headings.some((h) => h.id === anchor),
      href,
    ).toBe(true);
}
const release = JSON.parse(
  readFileSync("app/(site)/install/release.json", "utf8"),
);
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
try {
  for (const width of [320, 1360]) {
    const page = await browser.newPage({
      baseURL: base.href,
      viewport: { width, height: 920 },
    });
    const errors = [];
    page.on("pageerror", (error) => errors.push(error.message));
    const layout = async () =>
      expect(
        await page.evaluate(() => document.documentElement.scrollWidth),
      ).toBe(width);
    await page.goto("/");
    await expect(page.locator("h1")).toContainText("Branch your");
    await layout();
    expect(
      await page.evaluate(() =>
        performance
          .getEntriesByType("resource")
          .some(({ name }) => name.includes(".wasm")),
      ),
    ).toBe(false);
    await page.getByRole("button", { name: "Product", exact: true }).click();
    await page.getByRole("menuitem", { name: "What is PGArbor?" }).click();
    await expect(page.locator(".price-model")).toContainText("$81,550");
    await page.getByRole("slider").press("ArrowRight");
    await expect(page.locator(".price-model")).toContainText("$83,325");
    await layout();
    await page.getByRole("link", { name: "Check the math in SQL" }).click();
    await expect(page.getByRole("dialog").locator("pre")).toContainText(
      "price + 6",
    );
    await page
      .getByRole("button", { name: "Load into editor" })
      .click({ timeout: 60000 });
    await page.getByRole("button", { name: "Run SQL" }).click();
    await expect(page.locator(".results td").first()).toHaveText("83325", {
      timeout: 15000,
    });
    await checkStarters(page);
    await checkBlog(page, layout);
    await checkArchitecture(page);
    for (const path of [
      "cloud",
      "previews",
      "teams",
      "enterprise",
      "developers",
      "benchmarks",
      "reference",
      "features",
      "use-cases",
      "integrations",
      "agents",
      "limits",
      "procurement",
      "privacy",
      "security",
      "trust",
      "trust/data",
      "trust/deletion",
      "status",
      "support",
      "about",
      "contribute",
      "brand",
      "faq",
      "learn",
      "migrate",
      "migration-check",
      "why",
      "roadmap",
      "changelog",
    ]) {
      const response = await page.goto("/" + path);
      expect(response.status(), path).toBe(200);
      await layout();
      for (const href of await page
        .locator('main a[href^="/docs/"]')
        .evaluateAll((nodes) => nodes.map((n) => n.getAttribute("href")))) {
        checkGuide(href);
      }
      if (path === "learn") await checkAcademy(page, layout);
      if (path === "migrate") {
        const plan = page.getByRole("region", { name: "Snapshot planner" });
        const commands = plan.locator("pre");
        await expect(commands).toContainText(
          "import-postgres -- shop_dev --schema public customers orders",
        );
        const tables = plan.getByLabel("Tables, separated by commas");
        for (const value of [
          "orders,orders",
          "orders;echo",
          "--output",
          "a,b,c,d,e,f,g,h,i",
        ]) {
          await tables.fill(value);
          await expect(commands).toHaveCount(0);
        }
        await tables.fill("orders");
        const load = async (table) =>
          plan.locator("input[type=file]").setInputFiles({
            name: "columns.json",
            mimeType: "application/json",
            buffer: Buffer.from(
              JSON.stringify([
                {
                  table,
                  columns: [
                    { name: "id", type: "integer", key: true },
                    { name: "email", type: "text", key: false },
                  ],
                },
              ]),
            ),
          });
        await load("other");
        await expect(plan.getByRole("alert")).toBeVisible();
        await load("orders");
        await expect(commands.last()).toHaveText(
          "mise run import-postgres -- shop_dev --schema public orders --columns orders=id --output target/snapshot.pga",
        );
        await plan.getByLabel("orders.email").check();
        await expect(commands.nth(1)).toContainText(
          "--columns orders=id,email",
        );
        await layout();
        await plan.getByRole("button", { name: "SQLite" }).click();
        await expect(commands).toHaveCount(1);
        await expect(commands).toContainText(
          "import-sqlite -- target/shop.sqlite orders",
        );
        await load("orders");
        await expect(commands.last()).toHaveText(
          "mise run import-sqlite -- target/shop.sqlite orders --columns orders=id --output target/snapshot.pga",
        );
        await layout();
        await plan.getByLabel("SQLite file path").fill("$(echo x)");
        await expect(commands).toHaveCount(0);
      }
      if (path === "migration-check") await checkMigrationLab(page, layout);
      if (path === "procurement") {
        const review = page.getByRole("region", {
          name: "Security questionnaire",
        });
        const articles = review.getByRole("article");
        await expect(articles).toHaveCount(14);
        await review.getByRole("button", { name: "Unconfirmed" }).click();
        await expect(articles).toHaveCount(3);
        const search = review.getByRole("searchbox");
        await search.fill("dpa");
        await expect(articles).toHaveCount(1);
        const download = review.getByRole("link", {
          name: "Download visible answers",
        });
        const [file] = await Promise.all([
          page.waitForEvent("download"),
          download.click(),
        ]);
        expect(file.suggestedFilename()).toBe("pgarbor-vendor-review.csv");
        const text = readFileSync(await file.path(), "utf8");
        expect(text.trim().split("\r\n")).toHaveLength(2);
        expect(text).toContain('"Contracts","Unconfirmed"');
        expect(text).toContain("https://pgarbor.vercel.app/privacy/");
        await search.fill("SSO");
        await expect(download).toHaveCount(0);
        await review.getByRole("button", { name: "Clear filters" }).click();
        await expect(articles).toHaveCount(14);
        await layout();
      }
      if (path === "privacy") {
        const features = page.getByRole("group", { name: "Optional features" });
        const flows = page.getByRole("region", { name: "Selected data flows" });
        const download = page.getByRole("link", {
          name: "Download selected flows",
        });
        await expect(flows.locator("article")).toHaveCount(2);
        const options = features.getByRole("button");
        await expect(options).toHaveCount(6);
        for (const button of await options.all()) await button.click();
        await expect(flows.locator("article")).toHaveCount(8);
        for (const href of await flows
          .locator('a[href^="/docs/"]')
          .evaluateAll((nodes) => nodes.map((n) => n.getAttribute("href"))))
          checkGuide(href);
        await layout();
        await features.getByRole("button", { name: "GitHub backups" }).click();
        await expect(flows.locator("article")).toHaveCount(7);
        const [file] = await Promise.all([
          page.waitForEvent("download"),
          download.click(),
        ]);
        expect(file.suggestedFilename()).toBe("pgarbor-data-flows.md");
        const text = readFileSync(await file.path(), "utf8");
        expect(text).toContain("Cloudflare");
        expect(text).toContain("GitHub sign-in");
        expect(text).not.toContain("GitHub backups");
      }
      if (path === "limits") {
        const planner = page.getByRole("region", {
          name: "Daily request planner",
        });
        await expect(planner).toContainText("52 requests left");
        const app = planner.getByRole("slider", { name: /App and CI/ });
        await app.press("End");
        await expect(planner).toContainText("44 over the daily limit");
        for (const slider of ["Cloud SQL opens", "Console batches"]) {
          await planner
            .getByRole("slider", { name: new RegExp(slider) })
            .press("Home");
        }
        await expect(planner).toContainText("At the daily limit");
        const file = page.getByLabel("Check a .pga file");
        for (const [size, message] of [
          [0, "Empty file"],
          [1048575, "1 byte below"],
          [1048576, "Exactly at the limit"],
          [1048577, "1 byte over"],
        ]) {
          await file.setInputFiles({
            name: "sample.pga",
            mimeType: "application/octet-stream",
            buffer: Buffer.alloc(size),
          });
          await expect(page.locator("#size")).toContainText(message);
          await layout();
        }
      }
      if (path === "agents") {
        const downloads = page.locator("#downloads");
        for (const [label, asset] of [
          ["VS Code", "pgarbor.vsix"],
          ["Agent plugin", "pgarbor-agents.zip"],
          ["Linux x64", "pgarbor-tools-linux-x64.tar.gz"],
          ["Apple Silicon", "pgarbor-tools-darwin-arm64.tar.gz"],
        ]) {
          await downloads
            .getByRole("button", { name: label, exact: true })
            .click();
          await expect(
            downloads.getByRole("link", { name: "Download " + asset }),
          ).toHaveAttribute(
            "href",
            "https://github.com/alliecatowo/pgarbor/releases/download/tools-v0.1.0-pre-alpha.5.1/" +
              asset,
          );
          await expect(downloads.getByRole("status")).toBeEmpty();
          await downloads
            .getByLabel("Verify your download")
            .setInputFiles({
              name: asset,
              mimeType: "application/octet-stream",
              buffer: Buffer.from("wrong"),
            });
          await expect(downloads.getByRole("status")).toContainText(
            "File mismatch",
          );
          await layout();
        }
        const clients = page.getByRole("group", { name: "MCP client" });
        for (const [name, key, config] of [
          ["Claude Code", "claude", ".mcp.json"],
          ["Cursor", "cursor", ".cursor/mcp.json"],
          ["VS Code", "vscode", ".vscode/mcp.json"],
          ["Windsurf", "windsurf", "windsurf/mcp_config.json"],
          ["Codex", "codex", ".codex/config.toml"],
        ]) {
          await clients.getByRole("button", { name, exact: true }).click();
          await expect(page.locator("#connect pre")).toHaveText(
            "pgarbor mcp review.pga --read-only --setup " + key,
          );
          await expect(page.locator("#connect")).toContainText(config);
          await layout();
        }
        await page.getByText("Check your agent’s answer").click();
        await expect(page.getByText(/Tree 1 went/)).toBeVisible();
      }
      if (path === "security") {
        await expect(
          page.getByRole("link", { name: /Start a private report/ }),
        ).toHaveAttribute(
          "href",
          "https://github.com/alliecatowo/pgarbor/security/advisories/new",
        );
      }
      if (path === "faq") {
        for (const question of await page.locator("main summary").all())
          await question.click();
        await expect(page.locator("main details[open]")).toHaveCount(8);
        await layout();
      }
      if (path === "brand") {
        for (const link of await page.locator("main a[download]").all()) {
          const [file] = await Promise.all([
            page.waitForEvent("download"),
            link.click(),
          ]);
          expect(file.suggestedFilename()).toBe(
            await link.getAttribute("download"),
          );
          expect(await file.failure()).toBeNull();
        }
      }
      if (path === "why") {
        const panel = page.locator(".choice-panel");
        for (const [name, href] of [
          ["Stay offline", "/install"],
          ["Share a PR preview", "/docs/branching"],
          ["Stay offline", "/previews"],
          ["Match PostgreSQL exactly", "/compatibility"],
          ["Serve production traffic", "/trust"],
        ]) {
          await panel.getByRole("button", { name }).click();
          await expect(panel.getByRole("link")).toHaveAttribute("href", href);
          await layout();
        }
      }
      if (path === "roadmap") {
        await expect(page.locator("main h3")).toHaveCount(8);
        await page.getByRole("link", { name: "Suggest a feature" }).click();
        await expect(page.locator("#feedback")).toBeInViewport();
      }
      if (path.startsWith("trust/")) {
        const panel = page.locator(".choice-panel");
        const titles =
          path === "trust/data"
            ? ["Terminal", "Browser tab", "Vercel"]
            : [
                "Delete cloud copy",
                "Delete account permanently",
                "Delete work profile",
              ];
        await expect(panel.getByRole("button")).toHaveCount(titles.length);
        for (const [index, title] of titles.entries()) {
          await panel.getByRole("button").nth(index).click();
          await expect(panel.locator("strong")).toContainText(title);
          await layout();
          const href = await panel.getByRole("link").getAttribute("href");
          if (href.startsWith("#"))
            await expect(page.locator(href)).toBeVisible();
          else checkGuide(href);
        }
      }
      if (["cloud", "previews", "teams"].includes(path)) {
        const panel = page.locator(".choice-panel");
        const buttons = panel.getByRole("button");
        await expect(buttons).toHaveCount(3);
        for (const button of await buttons.all()) {
          await button.click();
          await expect(button).toHaveAttribute("aria-pressed", "true");
          await layout();
        }
        if (path === "cloud")
          await expect(panel.getByRole("link").first()).toHaveAttribute(
            "href",
            "/console?template=fulfillment",
          );
        if (path === "teams")
          await expect(panel).toContainText("unprotected branches");
        if (path === "previews")
          await expect(panel.locator('a[href$=".yml"]')).toHaveCount(3);
      }
      if (path === "developers") await checkHub(page, layout);
      if (path === "benchmarks") await checkBenchmark(page, layout);
      if (path === "reference") await checkReference(page, layout);
      if (path === "status") {
        await checkStatusHistory(page, layout);
      }
      if (path === "integrations") {
        await page
          .getByRole("button", { name: "Monitoring", exact: true })
          .click();
        await expect(page.locator(".directory>a")).toHaveCount(5);
        await expect(page.locator(".directory")).toContainText("Sentry");
        await checkMonitors(page, layout, checkGuide);
      }
    }
    await page.goto("/");
    await page.getByRole("link", { name: "Install locally" }).click();
    const packages = page.getByRole("navigation", { name: "Choose a package" });
    const picker = page.getByLabel("Verify your download");
    const snippet = page.locator(".snippet code");
    for (const [name, asset] of [
      ["CLI", "linux"],
      ["Node.js", "linuxNode"],
      ["Python", "linuxPython"],
      ["Docker", "docker"],
      ["Go", null],
      ["Rust", null],
    ]) {
      await packages.getByRole("link", { name, exact: true }).click();
      await expect(
        packages.getByRole("link", { name, exact: true }),
      ).toHaveAttribute("aria-current", "page");
      if (asset) {
        const check = async (key) => {
          const file = release.assets[key];
          await expect(
            page.getByRole("link", { name: /^Download / }),
          ).toHaveAttribute(
            "href",
            "https://github.com/alliecatowo/pgarbor/releases/download/" +
              release.tag +
              "/" +
              file.name,
          );
          await expect(snippet).toContainText(file.sha256 + "  " + file.name);
          await layout();
        };
        await check(asset);
        if (name !== "Docker") {
          await page.getByRole("link", { name: /Apple Silicon/ }).click();
          await check(asset.replace("linux", "mac"));
          if (name === "CLI") {
            await picker.setInputFiles({
              name: "wrong.tgz",
              mimeType: "application/octet-stream",
              buffer: Buffer.alloc(release.assets.mac.bytes),
            });
            await expect(page.getByRole("status")).toContainText(
              "File mismatch",
            );
          }
          await page.getByRole("link", { name: /Linux · x64/ }).click();
          await check(asset);
          await expect(page.getByRole("status")).toBeEmpty();
        }
      } else {
        await expect(picker).toHaveCount(0);
        await expect(snippet).toContainText(release.tag);
        if (name === "Rust") {
          await expect(snippet).toContainText("cargo add pgarbor --git");
          await page
            .getByRole("link", { name: "Build CLI", exact: true })
            .click();
          const source = release.assets.rust;
          await expect(
            page.getByRole("link", { name: /^Download source/ }),
          ).toHaveAttribute(
            "href",
            "https://github.com/alliecatowo/pgarbor/releases/download/" +
              release.tag +
              "/" +
              source.name,
          );
          await expect(snippet).toContainText(
            source.sha256 + "  " + source.name,
          );
          await expect(snippet).toContainText(
            "cargo install --locked --path pgarbor-" +
              release.tag.slice(1) +
              "/crates/pgarbor-cli",
          );
          await expect(picker).toBeVisible();
          await layout();
          await page
            .getByRole("link", { name: "Embed engine", exact: true })
            .click();
          await expect(picker).toHaveCount(0);
        }
      }
      await layout();
    }
    await page.getByRole("button", { name: "Search docs" }).click();
    await page.getByLabel("Search the guides").fill("Keycloak");
    await page.getByRole("dialog").getByRole("link").first().click();
    await expect(page.locator("article h1")).toBeVisible();
    for (const { title, path, headings, snippets } of docs) {
      const response = await page.goto(path);
      expect(response.status(), path).toBe(200);
      await expect(page.locator("article h1")).toHaveText(title);
      expect(
        await page
          .locator("article :is(h2,h3,h4,h5,h6)")
          .evaluateAll((nodes) => nodes.map((n) => n.id)),
        path,
      ).toEqual(headings.map((h) => h.id));
      await expect(
        page.locator(".snippet pre code[class^=language-]"),
      ).toHaveCount(snippets.length);
      if (path === "/docs/sqlite/" || path === "/docs/postgres/")
        await checkPicker(page, layout);
      if (path === "/docs/platform/") {
        await page
          .locator("#connect-monitoring")
          .evaluate((n) => n.scrollIntoView());
        if (width < 1001)
          await page.getByRole("button", { name: "On this page" }).click();
        const outline = page.getByRole("navigation", { name: "On this page" });
        await expect(outline.locator('[aria-current="location"]')).toHaveText(
          "Connect monitoring",
        );
        await expect(
          outline.locator('[aria-current="location"]'),
        ).toBeInViewport();
        if (width < 1001) await page.keyboard.press("Escape");
      }
      if (path === "/docs/quickstart/") {
        await expect(page.locator("pre .hljs-built_in").first()).toHaveText(
          "cargo",
        );
        const code = await page.locator("pre code").first().innerText();
        await page.evaluate(() =>
          Object.defineProperty(navigator, "clipboard", {
            value: {
              writeText: async (value) => {
                window.copiedExample = value;
              },
            },
          }),
        );
        await page.getByRole("button", { name: "Copy code" }).first().click();
        await expect
          .poll(() => page.evaluate(() => window.copiedExample))
          .toBe(code);
        const mobile = width < 1001;
        if (mobile)
          await page.getByRole("button", { name: "All docs" }).click();
        const tree = page.getByRole("navigation", { name: "Documentation" });
        await expect(tree.locator(".chapter-line a")).toHaveCount(docs.length);
        if (mobile) await expect(tree).toBeInViewport({ ratio: 0.95 });
        await tree.getByRole("button", { name: "Branching sections" }).click();
        await expect(
          tree.getByRole("link", { name: "Snapshots and reset" }),
        ).toBeVisible();
        if (mobile) {
          await page.keyboard.press("Escape");
          await page.getByRole("button", { name: "On this page" }).click();
        }
        const outline = page.getByRole("navigation", { name: "On this page" });
        await outline.getByRole("link", { name: "Create a database" }).click();
        await expect(page).toHaveURL(/#create-a-database$/);
        await expect(page.locator("#create-a-database")).toBeInViewport();
        if (!mobile)
          await expect(outline.locator("[aria-current=location]")).toHaveText(
            "Create a database",
          );
        else await expect(page.getByRole("dialog")).toHaveCount(0);
      }
      await layout();
    }
    expect((await page.goto("/docs/missing-guide")).status()).toBe(404);
    await page.goto("/compatibility");
    await expect(
      page.getByRole("heading", { name: "Compatibility report" }),
    ).toBeVisible();
    await layout();
    const filters = page.getByRole("navigation", { name: "Filter cases" });
    expect(
      await filters.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    await page.getByRole("link", { name: "Next →", exact: true }).click();
    await expect(page).toHaveURL(/page=2/);
    await page.getByLabel("Search cases").fill("jsonb");
    await page.getByRole("button", { name: "Search", exact: true }).click();
    await expect(page).toHaveURL(/q=jsonb/);
    await expect(page.locator("#results li").first()).toContainText(/jsonb/i);
    await page.getByLabel("Search cases").fill("no-such-case-9f9df7");
    await page.getByRole("button", { name: "Search", exact: true }).click();
    await expect(page.getByText(/No matching tests/)).toBeVisible();
    await page.getByRole("link", { name: "Clear filters" }).click();
    await expect(page.getByLabel("Search cases")).toHaveValue("");
    await expect(page.getByRole("link", { name: "Clear filters" })).toHaveCount(
      0,
    );
    await page.getByRole("link", { name: /^Open\s*\d/ }).click();
    await expect(page).toHaveURL(/mode=open/);
    await expect(page.locator("#results li").first()).toContainText("Open");
    await layout();
    await page.goto("/pricing");
    await expect(
      page.getByText(/PGArbor Cloud · Paid plans coming soon/),
    ).toBeVisible();
    const plans = page.getByRole("region", { name: "Plan comparison" });
    const days = plans.getByLabel("Backup days required");
    const workload = plans.getByRole("checkbox", {
      name: "Add a PR preview workload",
    });
    const status = plans.getByRole("status");
    const estimate = plans.getByRole("button", { name: "Download estimate" });
    await days.fill("3");
    await expect(status).toContainText("Builder fits");
    await days.fill("4");
    await expect(status).toContainText("Team fits");
    await expect(plans).toContainText("Above Builder limits · Backup days");
    await days.fill("8");
    await expect(status).toContainText("more capacity");
    const readEstimate = async () => {
      const [file] = await Promise.all([
        page.waitForEvent("download"),
        estimate.click(),
      ]);
      const report = JSON.parse(readFileSync(await file.path(), "utf8"));
      await file.delete();
      return report;
    };
    const overCapacity = await readEstimate();
    expect(overCapacity).toMatchObject({
      recommended: null,
      twelveMonthCents: null,
    });
    await days.fill("1");
    await workload.check();
    await expect(plans).toContainText(
      "Above Builder limits · Concurrent previews",
    );
    await expect(plans).toContainText("$348 for 12 months");
    await plans.getByRole("button", { name: "Yearly" }).click();
    const annualEstimate = await readEstimate();
    expect(annualEstimate).toMatchObject({
      proposed: true,
      term: "year",
      recommended: "team",
      twelveMonthCents: 29000,
      baseline: { previews: 3 },
      additionalPreviews: {
        totals: {
          runs: 180,
          compute_hours: 6,
          storage_gb: 0.3,
          egress_gb: 0.36,
        },
      },
      requirements: {
        previews: 6,
        compute_hours: 18,
        storage_gb: 1.3,
        egress_gb: 1.36,
        retention_days: 1,
      },
    });
    await layout();
    await plans.getByLabel("Extra previews at peak").fill("61");
    await expect(estimate).toHaveCount(0);
    await plans.getByLabel("Extra previews at peak").fill("2");
    await expect(status).toContainText("Builder fits");
    await plans.getByRole("button", { name: "Reset example" }).click();
    await expect(workload).not.toBeChecked();
    await expect(plans).toContainText("$144 for 12 months");
    await page.getByRole("link", { name: "Plan an evaluation →" }).click();
    const planner = page.getByRole("region", { name: "Evaluation planner" });
    const upload = (value) =>
      planner.getByLabel("Load estimate JSON").setInputFiles({
        name: "pgarbor-estimate.json",
        mimeType: "application/json",
        buffer: Buffer.from(JSON.stringify(value)),
      });
    await upload({
      ...annualEstimate,
      recommended: "builder",
      twelveMonthCents: 1,
      notes: "private-canary",
    });
    await expect(planner).toContainText("Team proposal · $290 for 12 months");
    await planner.getByLabel("Organization SSO").check();
    await expect(planner.getByRole("status")).toHaveText(
      "Resolve open questions",
    );
    await planner.getByLabel("Production workloads").check();
    await expect(planner.getByRole("status")).toHaveText("Hold rollout");
    await layout();
    const [brief] = await Promise.all([
      page.waitForEvent("download"),
      planner.getByRole("button", { name: "Download brief" }).click(),
    ]);
    const content = readFileSync(await brief.path(), "utf8");
    await brief.delete();
    expect(content).toContain("Organization SSO · Needs setup");
    expect(content).toContain("Production workloads · Blocked");
    expect(content).toContain("Team proposal · $290");
    expect(content).not.toContain("private-canary");
    await upload(overCapacity);
    await expect(planner).toContainText(
      "Backup days · 8 requested, 7 proposed",
    );
    await upload({
      ...annualEstimate,
      requirements: { ...annualEstimate.requirements, members: -1 },
    });
    await expect(planner.getByRole("alert")).toContainText(
      "valid PGArbor estimate",
    );
    await expect(planner).not.toContainText("Backup days · 8");
    await planner.getByRole("button", { name: "Reset" }).click();
    await expect(planner.getByRole("status")).toHaveText(
      "Plan a development trial",
    );
    console.log(
      width,
      "Enterprise requirements, capacity recalculation, malformed import and private brief passed",
    );
    console.log(
      width,
      "Retention, peak concurrency, projected usage, annual estimate export and reset passed",
    );
    await layout();
    await page.getByRole("link", { name: "Console", exact: true }).click();
    const cloud = await page
      .getByRole("heading", { name: "Create your account" })
      .or(page.locator(".cm-content"))
      .first();
    await expect(cloud).toBeVisible();
    if (base.hostname === "pgarbor.vercel.app")
      await expect(
        page.getByRole("button", { name: "Create free account" }),
      ).toBeEnabled();
    await layout();
    await expect(page.getByRole("button", { name: "Share SQL" })).toHaveCount(
      0,
    );
    await page.goto("/docs/playground");
    const [csv] = await Promise.all([
      page.waitForEvent("download"),
      page.getByRole("link", { name: "Download CSV" }).click(),
    ]);
    expect(csv.suggestedFilename()).toBe("orders.csv");
    const example = page
      .locator(".snippet")
      .filter({ hasText: "FROM imported_data" });
    await expect(example.getByRole("link")).toHaveCount(0);
    const query = await example.locator("code").innerText();
    await page.getByRole("link", { name: "Open in playground" }).click();
    await expect(page.getByRole("dialog").locator("pre")).toContainText(
      "GROUP BY a.genre",
    );
    await page
      .getByRole("button", { name: "Load into editor" })
      .click({ timeout: 60000 });
    await page.getByRole("button", { name: "Run SQL" }).click();
    await expect(page.locator(".results th").first()).toContainText("genre");
    await page.getByRole("button", { name: "Files" }).click();
    await page.getByRole("button", { name: "Import CSV" }).click();
    await page.getByLabel("CSV file").setInputFiles(await csv.path());
    await page.getByRole("button", { name: "Import on new branch" }).click();
    await expect(
      page.getByRole("button", { name: "Switch branch, current branch csv-1" }),
    ).toBeEnabled({ timeout: 35000 });
    await page.locator(".cm-content").fill(query);
    await page.getByRole("button", { name: "Run SQL" }).click();
    await expect(page.locator(".results td")).toHaveText([
      "London",
      "11",
      "Portland, OR",
      "2",
    ]);
    expect(errors).toEqual([]);
    await page.close();
    console.log(
      width,
      "product pages, interactive pricing example, docs tree, scroll tracking, highlighted snippets, search, install and console passed",
    );
  }
} finally {
  await browser.close();
}

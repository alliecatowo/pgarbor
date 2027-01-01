// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
export async function checkBlog(page, layout) {
  await page.goto("/blog/");
  await layout();
  await expect(
    page.getByRole("link", { name: "Subscribe via RSS" }),
  ).toHaveAttribute("href", "/blog/feed.xml");
  const articles = await page
    .locator('main a[href^="/blog/"]')
    .evaluateAll((nodes) =>
      nodes
        .map((a) => a.getAttribute("href"))
        .filter((h) => !h.endsWith(".xml"))
        .map((h) => (h.endsWith("/") ? h : h + "/")),
    );
  expect(articles.length).toBeGreaterThanOrEqual(3);
  const feed = await page.request.get("/blog/feed.xml");
  expect(feed.headers()["content-type"]).toContain("application/rss+xml");
  const urls = await page.evaluate(
    (source) => {
      const xml = new DOMParser().parseFromString(source, "application/xml");
      if (xml.querySelector("parsererror")) throw Error("Invalid feed");
      return Array.from(
        xml.querySelectorAll("item"),
        (item) => item.querySelector("guid").textContent,
      );
    },
    await feed.text(),
  );
  expect(urls).toEqual(articles.map((h) => "https://pgarbor.vercel.app" + h));
  for (const path of articles) {
    const response = await page.goto(path);
    expect(response.status()).toBe(200);
    await expect(
      page.locator('link[rel="alternate"][type="application/rss+xml"]'),
    ).toHaveCount(1);
    await expect(
      page.getByRole("link", { name: /Read the test on GitHub/ }),
    ).toHaveAttribute("href", /\/blob\/[a-f0-9]{40}\/console\/scripts\//);
    for (const anchor of await page
      .locator("article aside a[href^='#']")
      .all()) {
      const id = await anchor.getAttribute("href");
      await expect(page.locator(id)).toHaveCount(1);
    }
    if (path === "/blog/reopen-the-file/") {
      await page.getByRole("button", { name: "Run both branches" }).click();
      await expect(page.getByLabel("preview revenue")).toHaveText("$225", {
        timeout: 35000,
      });
    }
    await layout();
  }
  console.log(
    page.viewportSize().width,
    "Engineering articles, RSS entries, test links and embedded SQL passed",
  );
}

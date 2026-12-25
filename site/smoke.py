"""Run with Playwright and Chromium against the assembled site."""
import sys
from playwright.sync_api import expect, sync_playwright

base = sys.argv[1].rstrip("/") + "/"
with sync_playwright() as playwright:
    browser = playwright.chromium.launch(channel=sys.argv[2] if len(sys.argv) > 2 else None)
    page = browser.new_page(permissions=["clipboard-read", "clipboard-write"])
    page.goto(base)
    page.locator('a[href="#playground"]').click()
    output = page.locator("#output")
    expect(output).to_contain_text("Velvet Circuit", timeout=60000)
    run = page.locator("#run")
    for index, text in [(1, "UPDATE 2"), (2, "81550"), (3, "1055"), (4, "ROLLBACK")]:
        page.select_option("#sample", index=index)
        run.click()
        expect(output).to_contain_text(text)
    page.locator("#diff").click()
    expect(output).to_contain_text("2 removed · 2 added")
    page.locator("#fork").click()
    page.locator("#name").fill("weekend")
    page.get_by_role("button", name="Create branch").click()
    expect(page.locator("#status")).to_contain_text("weekend")
    page.select_option("#branch", "main")
    expect(page.locator("#status")).to_contain_text("main")
    page.select_option("#sample", index=2)
    run.click()
    expect(output).to_contain_text("72675")
    page.select_option("#sample", index=5)
    page.locator(".cm-content").click()
    page.keyboard.insert_text("SELECT 1/0")
    run.click()
    expect(output).to_contain_text("22012")
    page.once("dialog", lambda d: d.accept())
    page.locator("#reset").click()
    expect(output).to_contain_text("Velvet Circuit", timeout=60000)
    page.goto(base + "docs/dashboard/")
    page.get_by_role("searchbox").fill("atomic exclusive")
    expect(page.locator(".sidebar a:visible")).to_have_text(["Branching"])
    page.locator(".snippet button").first.click()
    expect(page.locator(".snippet button").first).to_have_text("Copied")
    assert "pgarbor dashboard start" in page.evaluate("navigator.clipboard.readText()")
    page.set_viewport_size({"width": 375, "height": 812})
    for path in ["", "demo/", "docs/", "docs/dashboard/", "docs/quickstart/", "docs/cli/",
                 "docs/branching/", "docs/embedding/", "docs/playground/", "docs/compatibility/"]:
        assert page.goto(base + path).ok, path
        assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), path
    browser.close()
    print("Playground, docs and mobile layout passed")

"""Run with Playwright and Chromium against the assembled site."""
import sys
import json
from pathlib import Path
from playwright.sync_api import expect, sync_playwright

base = sys.argv[1].rstrip("/") + "/"
with sync_playwright() as playwright:
    browser = playwright.chromium.launch(channel=sys.argv[2] if len(sys.argv) > 2 else None)
    page = browser.new_page(permissions=["clipboard-read", "clipboard-write"])
    page.goto(base)
    page.locator(".hero, .sidebar").first.wait_for()
    if page.locator(".hero").count():
        page.get_by_label("Worker PR").fill("invalid")
        expect(page.locator(".change button")).to_be_hidden()
        page.get_by_role("checkbox", name="Worker").uncheck()
        page.locator(".change button").click()
        expect(page.locator(".change button")).to_have_text("Copied")
        assert page.evaluate("navigator.clipboard.readText()") == "festival/web#42 festival/api#17"
        expect(page.get_by_role("link", name="Try live SQL")).to_have_attribute("href", "https://pgarbor-console.vercel.app/?playground=festival")
    page.goto(base + "demo/")
    output = page.locator("#output")
    expect(output).to_contain_text("Velvet Circuit", timeout=60000)
    run = page.locator("#run")
    for index, text in [(1, "UPDATE 2"), (2, "81550"), (3, "1055"), (4, "ROLLBACK")]:
        page.select_option("#sample", index=index+1)
        run.click()
        expect(output).to_contain_text(text)
    page.locator("#diff").click()
    expect(output).to_contain_text("2 removed · 2 added")
    with page.expect_download() as saved:
        page.locator("#save").click()
    assert saved.value.suggested_filename == "festival.pga"
    assert saved.value.path().stat().st_size > 0
    expect(output).to_contain_text("2 removed · 2 added")
    page.locator("#fork").click()
    page.locator("#name").fill("not valid")
    assert not page.locator("#name").evaluate("input => input.checkValidity()")
    page.locator("#name").fill("feature/weekend")
    page.get_by_role("button", name="Create branch").click()
    expect(page.locator("#status")).to_contain_text("feature/weekend")
    page.select_option("#branch", "main")
    expect(page.locator("#status")).to_contain_text("main")
    page.select_option("#sample", index=3)
    run.click()
    expect(output).to_contain_text("72675")
    page.select_option("#sample", index=6)
    page.locator(".cm-content").click()
    page.keyboard.insert_text("BEGIN;")
    page.keyboard.press("Control+Enter")
    expect(page.locator("#status")).to_contain_text("In transaction")
    expect(page.locator("#save")).to_be_disabled()
    page.select_option("#sample",index=6)
    page.locator(".cm-content").click()
    page.keyboard.insert_text("ROLLBACK;")
    page.keyboard.press("Control+Enter")
    expect(page.locator("#save")).to_be_enabled()
    page.select_option("#sample",index=6)
    page.locator(".cm-content").click()
    page.keyboard.insert_text("SELECT 1/0")
    page.keyboard.press("Control+Enter")
    expect(output).to_contain_text("22012")
    for _ in range(2):
        page.select_option("#sample", label="Explore lineup")
        expect(page.locator(".cm-content")).to_contain_text("artist")
        expect(page.locator("#sample")).to_have_value("Examples")
    page.once("dialog", lambda d: d.accept())
    page.locator("#reset").click()
    expect(output).to_contain_text("Velvet Circuit", timeout=60000)
    page.goto(base + "docs/dashboard/")
    page.get_by_role("searchbox").fill("atomic exclusive")
    expect(page.locator(".sidebar a:visible")).to_have_text(["Branching"])
    page.locator(".snippet button").first.click()
    expect(page.locator(".snippet button").first).to_have_text("Copied")
    assert "pgarbor dashboard start" in page.evaluate("navigator.clipboard.readText()")
    page.goto(base + "pricing/")
    expect(page.locator(".plans")).to_contain_text("Coming soon")
    expect(page.locator(".monthly:visible strong")).to_have_text(["$12", "$29"])
    page.locator("#annual").check()
    expect(page.locator(".yearly:visible strong")).to_have_text(["$120", "$290"])
    expect(page.locator(".monthly:visible")).to_have_count(0)
    catalog = json.loads((Path(__file__).resolve().parents[1] / "cloud/plans.json").read_text())
    for index, key in enumerate(["builder", "team"]):
        limits = [catalog[key][field] for field in ["members","projects","previews","compute_hours","storage_gb","egress_gb"]]
        expect(page.locator("[data-limits]").nth(index)).to_have_attribute("data-limits", ",".join(map(str,limits)))
    estimate = page.locator(".estimate output")
    expect(estimate).to_contain_text("Team · $290")
    page.get_by_label("Members", exact=True).fill("1")
    expect(estimate).to_contain_text("Builder · $120")
    page.get_by_label("Members", exact=True).fill("6")
    expect(estimate).to_contain_text("exceeds both")
    page.set_viewport_size({"width": 375, "height": 812})
    for path in ["", "pricing/", "docs/agents/", "docs/platform/", "demo/", "docs/", "docs/dashboard/", "docs/quickstart/", "docs/cli/",
                 "docs/branching/", "docs/embedding/", "docs/playground/", "docs/compatibility/"]:
        assert page.goto(base + path).ok, path
        if not path:
            page.locator(".hero, .sidebar").first.wait_for()
        assert page.evaluate("document.documentElement.scrollWidth <= innerWidth"), path
    browser.close()
    print("Playground, docs and mobile layout passed")

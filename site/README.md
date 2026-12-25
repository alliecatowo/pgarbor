# Publishing PGArbor

Zola generates the [product site](https://pgarbor.vercel.app/) and the [GitHub Pages docs](https://alliecatowo.github.io/pgarbor/docs/) from the same Markdown. Pages opens the guide by default and preserves the old demo URL. Vercel serves the landing page at the root. The local console stays on the user's machine. Only its example screenshot is published.

## Preview

Run from the repository root. [mise](https://mise.jdx.dev/) selects the pinned Zola, Rust, Node, Python and wasm-bindgen versions.

```sh
mise install
mise run site -- --base-url http://127.0.0.1:8149
mise exec -- python3 -m http.server -b 127.0.0.1 -d site/public 8149
```

The build checks links, runs the WebAssembly smoke test and copies browser assets into the generated site. Zola alone omits the engine and console screenshot. Open the preview and check that raising festival ticket prices on preview leaves prices unchanged on main. Check mobile layout, docs search and code copying.

## Publish

The Pages workflow builds on relevant changes to main. Vercel production is a separate explicit static deployment. Confirm the project and team before deploying. Only upload the generated directory.

```sh
mise exec -- vercel project inspect pgarbor --scope allie-juan-studios --non-interactive
mise run site -- --base-url https://pgarbor.vercel.app
mise exec -- vercel deploy site/public --project pgarbor --scope allie-juan-studios --prod --yes
```

Keep measured results in sync with [the parity tracker](../docs/PARITY.md). Preserve the revision and distinguish the recorded corpus from upstream test files. Geist is distributed under the [SIL Open Font License](static/geist-LICENSE.txt).

## Browser regression check

With Google Chrome installed, run `mise run site-smoke http://127.0.0.1:8149 chrome`. For Playwright Chromium run `mise exec -- uv run --no-project --with playwright==1.66.0 playwright install chromium` and omit the final `chrome` argument. The test creates only temporary in-browser data.

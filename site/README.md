# Publishing PGArbor

Zola generates the [product site](https://pgarbor.vercel.app/) and the [GitHub Pages docs](https://alliecatowo.github.io/pgarbor/docs/) from the same Markdown. Pages opens the guide by default and preserves the old demo URL. Vercel serves the landing page at the root. The local console stays on the user's machine. Only its example screenshot is published.

## Preview

Run from the repository root with Zola 0.23.6, mise, the pinned Rust toolchain, Node 22.12+ and wasm-bindgen-cli 0.2.129.

```sh
mise exec -- rustup target add wasm32-unknown-unknown
mise exec -- cargo install wasm-bindgen-cli --version 0.2.129 --locked
site/build.sh --base-url http://127.0.0.1:8149
python3 -m http.server -b 127.0.0.1 -d site/public 8149
```

The build checks links, runs the WebAssembly smoke test and copies browser assets into the generated site. Zola alone omits the engine and console screenshot. Open the preview and check that raising festival ticket prices on preview leaves prices unchanged on main. Check mobile layout, docs search and code copying.

## Publish

The Pages workflow builds on relevant changes to main. Vercel production is a separate explicit static deployment. Confirm the project and team before deploying. Only upload the generated directory.

```sh
vercel project inspect pgarbor --scope allie-juan-studios --non-interactive
site/build.sh --base-url https://pgarbor.vercel.app
vercel deploy site/public --project pgarbor --scope allie-juan-studios --prod --yes
```

Keep measured results in sync with [the parity tracker](../docs/PARITY.md). Preserve the revision and distinguish the recorded corpus from upstream test files. Geist is distributed under the [SIL Open Font License](static/geist-LICENSE.txt).

## Browser regression check

With Playwright and Chromium installed, run `python3 site/smoke.py http://127.0.0.1:8149` against the assembled marketing site. Append `chrome` to use a local Google Chrome installation. The test creates only temporary in-browser data.

# PGArbor web platform

The [Next.js app](../console/) owns the homepage, documentation, search, proposed pricing, browser SQL and private workspaces. Edit guides under [content/docs](content/docs). Keep each guide's title and weight, use root-relative links and run the browser checks. GitHub Pages preserves old links with redirects.

## Develop

Run `mise install` and `mise run site dev`. Open [the product site](http://127.0.0.1:8149/) or [the workspace](http://127.0.0.1:8149/console). Restart after changing Markdown to regenerate the search index. Run `mise run site-smoke` in another terminal with Chrome installed.

Use `mise run platform` for a workspace at the root and `mise run stack check` to exercise the private deployment with disposable accounts. Keep tenant configuration out of the public deployment. The public playground uses a browser worker.

## Deploy

From a clean checkout of the reviewed commit, build and package the app. The package includes tracked source, the generated documentation index, dashboard image and browser runtime. The site environment selects the product homepage. The dedicated preview project builds the same inputs in isolation. See [preview cleanup](../docs/SITE-PREVIEWS.md).

```sh
mise run site
source_dir="$(mise run site-package)"
printf '%s\n' '{"framework":"nextjs","build":{"env":{"PGARBOR_SURFACE":"site"}},"env":{"PGARBOR_SURFACE":"site"}}' > "$source_dir/vercel.json"
mise exec -- vercel deploy "$source_dir" --archive=tgz --project pgarbor --scope allie-juan-studios --prod --yes
mise run site-smoke https://pgarbor.vercel.app
```

Keep compatibility claims aligned with [the parity tracker](../docs/PARITY.md). The [migration plan](../docs/WEB-PLATFORM.md) covers release gates and rollback.

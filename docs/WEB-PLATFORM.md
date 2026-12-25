# One web app, one SQL workspace

## Decisions before implementation

Use the existing Next.js App Router project in `console/` for the public site
and the private console. Keep one lockfile, one shadcn component tree and one
owner for SQL execution. Retire Zola and the standalone browser lab. Discard
the draft second Next.js app that copies the console into its build directory.
Keep the CLI dashboard usable offline.

| Entry | Job | Boundary |
| --- | --- | --- |
| Public / | Explain file-backed branches, show the current release and offer a direct path to SQL or installation | Server-rendered, no database or editor bundle |
| /docs and /docs/[slug] | Render existing guides, searchable from the header | Server loads approved Markdown by slug, unknown pages return 404 |
| /pricing | Show proposed plans and limits from the shared catalog | Coming soon, no checkout |
| /demo | Open the festival workspace directly | Browser worker only, no uploads or tenant credentials |
| Public /console and private / | Open local files or a configured private workspace | Resolve identity per request, keep server execution explicitly opt-in |

## Removal order

1. Remove the copy step, second dependency tree and homepage SQL controls.
   Keep the artwork and guides. Use a direct link to the workspace.
2. Separate editing from execution. Give one editor surface a labeled query
   buffer, schema completion, Run selection or Run all, keyboard shortcuts
   and accessible errors. Preserve history and selection across schema updates.
   Make the target and branch visible before execution. Never silently send
   browser SQL to a server.
3. Move public routes into the existing app. Keep navigation and search
   usable by keyboard. Scope marketing styles to avoid console collisions.
   Keep WASM, sample data and file operations off the homepage.
4. Replace the static build and smoke test in mise. Package a clean source
   tree for Vercel with generated runtime assets only. Keep PR code out of
   credentialed publishing steps. Filter previews to web changes and retire
   them on close. Redirect legacy Pages links after production verification.

## Release gates

- Build from a clean checkout. Verify server responses, docs deep links,
  search, unknown slugs, release lookup fallback and pricing without billing.
- Test desktop and mobile. Run a selection and a full query, recover from
  invalid SQL, change a branch, verify main and reopen the exported file.
- Confirm the public demo works without auth or server compute. Run the
  private stack checks separately with identity and tenant isolation enabled.
- Smoke test the preview and both production domains. Keep the previous
  Vercel deployment available for rollback until the new routes pass.

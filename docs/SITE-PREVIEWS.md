# Site preview lifecycle

Only owner-authored, same-repository pull requests against main that change public web inputs listed in the preview workflows can publish. The unprivileged build produces allowlisted Next.js sources and browser assets with a one-day artifact lifetime. A separate main-branch job checks the PR revision again, authenticates to Vercel with short-lived GitHub OIDC, and publishes only to the protected pgarbor-previews project. Its URL appears in the job summary. The production project is separate.

## Retirement

Vercel accepts OIDC for deploy and list. It rejects the remove command and returned HTTP 403 for deployment deletion with the deployment permission. Keep those permissions narrow. The trusted main job can use a separate project-scoped VERCEL_PREVIEW_RETIRE_TOKEN secret in the site-preview GitHub environment for immediate deletion. Do not place a personal login or a team-wide token there.

Without that optional secret the job identifies obsolete previews and relies on [Vercel deployment retention](https://vercel.com/docs/deployment-retention). The preview project uses one day for pre-production, canceled and errored deployments. Recent deployments and aliases can remain exempt. The production site is a different project. No local scheduled job is required. From a trusted checkout with authenticated gh and vercel on PATH, run

```sh
python3 .github/scripts/test-retire.py
python3 .github/scripts/retire-previews.py
python3 .github/scripts/retire-previews.py --apply
```

The first run tests selection on fixtures. The second lists candidates and the last applies changes. The reconciler scopes to the preview project, requires PGArbor PR and revision metadata, consults the GitHub PR state and preserves production. Open PRs retain the last successful preview until their current head is ready. A closed PR retires all its tagged previews. The project landing page remains.

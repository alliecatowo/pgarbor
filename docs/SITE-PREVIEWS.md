# Site preview lifecycle

Only owner-authored, same-repository pull requests against main that touch `site/**` can publish. The unprivileged build produces static files with a one-day artifact lifetime. A separate main-branch job checks the PR revision again, authenticates to Vercel with short-lived GitHub OIDC, and publishes only to the protected pgarbor-previews project. Its URL appears in the job summary. The production project is separate.

## Retirement

Vercel accepts OIDC for deploy and list. It rejects the remove command and returned HTTP 403 for deployment deletion with the deployment permission. Keep those permissions narrow. The trusted main job can use a separate project-scoped VERCEL_PREVIEW_RETIRE_TOKEN secret in the site-preview GitHub environment for immediate deletion. Do not place a personal login or a team-wide token there.

Without that optional secret the job identifies obsolete previews and leaves deletion to the operator reconciler. From a trusted checkout with authenticated gh and vercel on PATH, run

```sh
python3 .github/scripts/test-retire.py
python3 .github/scripts/retire-previews.py
python3 .github/scripts/retire-previews.py --apply
```

The first run tests selection on fixtures. The second lists candidates and the last applies changes. The reconciler scopes to the preview project, requires PGArbor PR and revision metadata, consults the GitHub PR state and preserves production. Open PRs retain the last successful preview until their current head is ready. A closed PR retires all its tagged previews. The project landing page remains.

An hourly operator job must run from a trusted copy of the script outside the PR checkout. It requires authenticated local CLIs. A sleeping or disconnected host delays cleanup until the next successful run. Check command failures after login changes and refresh the trusted copy after reviewing any changes.

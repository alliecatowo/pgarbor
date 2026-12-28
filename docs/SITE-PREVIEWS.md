# Site preview lifecycle

Only owner-authored, same-repository pull requests against main that change public web inputs listed in the preview workflows can publish. The unprivileged build produces allowlisted Next.js sources and browser assets with a one-day artifact lifetime. A separate main-branch job checks the PR revision again, authenticates to Vercel with short-lived GitHub OIDC, and publishes only to the protected pgarbor-previews project. One bot comment on the PR tracks the protected preview URL, branch and exact revision. Closing the PR replaces that link with a closure notice. The publisher runs trusted code from main with environment credentials and suppresses GitHub’s automatic main deployment record. A push to main cannot trigger a preview. The production project is separate.

## Retirement

Vercel accepts OIDC for deploy and list. It rejects the remove command and returned HTTP 403 for deployment deletion with the deployment permission. Keep those permissions narrow. The trusted main job can use a separate project-scoped VERCEL_PREVIEW_RETIRE_TOKEN secret in the site-preview GitHub environment for immediate deletion. Do not place a personal login or a team-wide token there.

Read **Preview retirement** in the publish job summary after a replacement or close. A warning means cleanup was deferred. The job can succeed with previews still online when the secret is missing or the pull request changed during cleanup. For immediate deletion the job checks the current deployment identity, project, target, PR and revision, rechecks the PR state and requires a [deletion receipt](https://vercel.com/docs/rest-api/deployments/delete-a-deployment) for that deployment.

The dedicated preview project has [Vercel retention](https://vercel.com/docs/deployment-retention) set to one day for pre-production, canceled and errored deployments. It also keeps ten recent deployments. Aliases and other exceptions can extend retention. Do not rely on a 24-hour deletion deadline.

### Reconcile pending previews

Use a trusted checkout of main with authenticated GitHub and Vercel CLIs. The first command runs offline checks and lists eligible deployment IDs. Review the list before using the second command, which recomputes the inventory and removes **all** eligible deployments.

```sh
mise run preview-cleanup
mise run preview-cleanup -- --apply
```

The reconciler scopes to the preview project and requires PGArbor PR and revision metadata. Open PRs retain the last successful preview until their current head is ready. A closed PR retires all its tagged previews. The production landing page stays in place. If the PR or deployment changes during cleanup, rerun the inventory. Check the final list again after applying.

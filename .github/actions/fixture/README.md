# A disposable database for a reviewed revision

Start a trusted CI job with a verified database from a [private PGArbor pilot](../../../console/README.md). This action creates a local branch named `ci-<full SHA>`. Your checks can change rows on that branch, compare with main and discard the whole file after the job. There is no shared SQL endpoint or long-lived database credential.

## Operator setup

1. Configure a dedicated, HTTPS Next.js pilot and a private worker. The project creator must remain a team member and organization owner or admin. In **Teams**, prepare a blank or orchard project. Select **CI access → Copy CI URL**. Copies and arbitrary user files are ineligible.
2. Protect main and the GitHub environment. Limit it to the intended workflow and require approval where appropriate. Only trusted code should run in a job with `id-token: write`. Never check out a PR head, execute PR artifacts or interpolate PR text into that job. Use a fresh runner with a pinned PGArbor CLI on PATH.
3. Get the repository and owner IDs with `gh api repos/OWNER/REPO --jq '[.id,.owner.id]'`. Match the exact [GitHub OIDC subject](https://docs.github.com/en/actions/reference/security/oidc) for your organization, including immutable IDs when enabled. Do not log tokens. Add one server-only `PGARBOR_CI_FIXTURES` rule per project and redeploy. For multi-host deployments, set this variable as a JSON string inside the matching `PGARBOR_TENANTS` entry. The local stack launcher leaves GitHub downloads disabled. Replace every example value. The team must have project access through an active team slot or `PGARBOR_PROJECT_TEAMS`.

```json
[{
  "organization": "organizationId",
  "team": "teamId",
  "project": "00000000-0000-4000-8000-000000000001",
  "repository": "sample/checkout",
  "repository_id": "123456",
  "repository_owner_id": "1234",
  "workflow": "review-db.yml",
  "environment": "review-db",
  "event": "workflow_run",
  "sub": "repo:sample@1234/checkout@123456:environment:review-db"
}]
```

Use the organization ID in the owner usage JSON. Team and project IDs are in the CI URL. Removing the rule and redeploying revokes future requests. It cannot recall copies already downloaded.

For an immediate project pause, a team member with the organization owner or admin role can use [CI access](../../../console/README.md#pause-project-ci-downloads). Paused requests return 404. After resume, use a fresh identity issued after the change. An existing file on a runner is unaffected.

## Workflow

Save this example as `.github/workflows/review-db.yml` on main. Set the environment variable in GitHub Actions **Variables** as `PGARBOR_FIXTURE_URL`, using the copied HTTPS URL. Substitute a reviewed, immutable PGArbor commit for `FULL_COMMIT_SHA`. This example expects an ephemeral Linux runner with the CLI preinstalled and a PR workflow named Tests.

```yaml
name: Review database
on:
  workflow_run:
    workflows: [Tests]
    types: [completed]
permissions: {}
jobs:
  check:
    if: github.event.workflow_run.event == 'pull_request' && github.event.workflow_run.conclusion == 'success' && github.event.workflow_run.head_repository.full_name == github.repository
    runs-on: [self-hosted, linux, pgarbor-ephemeral]
    environment: review-db
    permissions:
      id-token: write
    steps:
      - uses: alliecatowo/pgarbor/.github/actions/fixture@FULL_COMMIT_SHA
        id: fixture
        with:
          endpoint: ${{ vars.PGARBOR_FIXTURE_URL }}
      - name: Check the orchard on the revision branch
        env:
          FILE: ${{ steps.fixture.outputs.database }}
          BRANCH: ${{ steps.fixture.outputs.branch }}
        run: pgarbor exec "$FILE" -b "$BRANCH" -c 'SELECT sum(stock) FROM varieties'
```

Expect 269 from the orchard. The action reads the upstream head SHA from the [workflow run event](https://docs.github.com/en/actions/reference/workflows-and-actions/events-that-trigger-workflows#workflow_run). GitHub authenticates the trusted workflow. The upstream SHA names the local branch and is available as `revision`. The action does not run migrations or load code from that SHA. For manual use select `workflow_dispatch` in both policy and workflow and run from main. The action uses the dispatch commit.

## Delivery and cleanup

The console verifies GitHub signatures with jose and requires an exact audience equal to the fixture URL. The project creator's current grants and the policy organization are checked before delivery. Each repository run attempt may prepare one export per project, even with concurrent jobs. HTTP 409 means the attempt already used its grant. Rerun the job for a new attempt after an interrupted transfer. An unavailable grant returns 404. The fixture stays in the runner's temporary directory until the post step removes it. Use disposable runners to cover host failures.

Run `mise run platform projects` to test signed local identities, delivery, duplicate handling, revocation, branching and cleanup with disposable PostgreSQL. PGArbor maintainers can dispatch **Verify GitHub workload identity** from main. It supplies a real GitHub identity to the same handler in process against a temporary database. No pilot deployment, external fixture host or production secret is needed.

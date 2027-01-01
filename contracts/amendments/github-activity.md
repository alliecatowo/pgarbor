# GitHub SQL activity context

The owner-scoped `GET /api/free/activity` response and full project activity export may include an additional `github` object on a GitHub SQL event. Its `run` and `attempt` fields are decimal strings from the verified GitHub Actions identity. Its numeric `revision` identifies the admitted database image on main, scoped to the named preview for preview checks and the project otherwise.

Historical events, browser operations on a PR preview and application queries have no such object. No workflow credential is retained in this context. The separate `pgarbor-incident-v1` export continues to omit the GitHub object and repository.

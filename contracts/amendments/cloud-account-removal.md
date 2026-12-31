# Personal account removal review

The Cloud console and its first-party test clients use a two-step deletion protocol. The browser sends the account ID displayed in Projects as `x-workspace-owner` on both requests. A personal session is required. Work profiles retain the separate leave-workplace flow.

1. `GET /api/free/security/removal` returns a private, uncached review with an opaque guard, the project name and revision or null, earlier save count, checkpoint presence, stored preview and query counts, owned organization name or null, team count, outbound membership and invitation count, work profile count and the account's own membership and invitation count. Counts include retained records, including expired previews awaiting collection. No SQL, file contents, member identities or passwords are returned.
2. `POST /api/free/delete-user` requires a JSON object containing the guard and the current password. A successful response is HTTP 200 with `success` set to true. A stale review or mismatched owner yields 409. Missing sessions yield 401, rejected credentials yield 403 and throttled attempts yield 429. A client must obtain a fresh review and renewed user confirmation after a conflict. A transport error leaves the outcome unknown.

The guard detects changes in the reviewed database revision, history, checkpoint, saved query versions, preview revisions, organization, teams, work profiles and memberships. It does not attest to every row in account history or every grant. Account deletion removes those records too. The conditional delete verifies the reviewed snapshot, password hash and live session in one database statement. Existing foreign keys and triggers remove dependent data. Downloaded copies remain outside this operation.

Deploy the gateway before the console. A stale client without the guard or owner cannot delete an account. Reload the console after deployment. No schema migration is required.

# Timed project downloads and editor grants

The owner can POST to `/api/free/teams` with `action` set to `share-timed` or `edit-timed`. Include the same membership `target`, project `revision` and owner `password` as for `share` or `edit`. The required `minutes` field accepts JSON numbers 15, 60, 240 and 1440. Other values return 400. Legacy actions without `minutes` keep their 24-hour term. Distinct actions prevent older servers from issuing longer grants.

A successful request returns 204. The database calculates the deadline at issuance. The team directory exposes `expires` for shared saves and `editorExpires` for editors in Unix seconds. Access requires the deadline to be strictly in the future. Existing membership, revision, revocation, branch protection and authorization checks still apply. Previously downloaded data and independent copies remain with the recipient. Preview reviews and invitation codes have separate lifetimes.

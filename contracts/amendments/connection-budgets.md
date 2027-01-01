# Daily limits for Cloud SQL connections

Project and preview app issuance accepts optional `access.daily_limit` alongside `branch` and `writable` for a single named branch. Supply a JSON integer from 1 through 120 or omit it for account limits alone. Invalid limits return 400. Static and Vercel grants follow the same rules. App lists include nullable `daily_limit` and integer `used_today` for the current UTC date.

One admitted SQL batch spends one account request and one connection request atomically. Rejected admission spends neither. Execution errors count. The last admitted save can complete. Reaching either limit returns 429 on subsequent eligible requests until midnight UTC. SQL response usage remains account-wide. Revocation deletes the grant counter and leaves account usage intact.

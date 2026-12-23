# Sessions remember the role that logged in

`SessionRequest` and `SessionShared` gain `authenticated_role: Oid`. `ALTER ROLE ... RENAME` changes a role's name but not its OID, so a check against another backend's role uses the OID, as PostgreSQL's `PGPROC.roleId` does.

`Txn::other_database_session_users` becomes `other_database_session_roles` and returns these OIDs.

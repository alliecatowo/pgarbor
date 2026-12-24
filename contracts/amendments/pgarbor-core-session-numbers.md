# pgarbor-core: choosing a session's number

`Engine::attach_session_avoiding(&self, req, avoid_numbers)` is `Engine::attach_session` that hands out a
session number in `avoid_numbers` only when no other number is free. `attach_session` calls it with an empty list.

Why: a session's number names its temporary schema. When a process dies, or a branch is made while a session has
temporary tables, the schema stays behind, and the next session with that number has to drop it. PostgreSQL does
that at the first temporary table, so connecting never waits for another session's schema change. Here the new
session would see the old objects, so it drops them while connecting, but only if the catalog lock is free. If it
is not, the session takes another number and leaves the schema to a later one.

It waits for the lock only when every free number has such a schema.

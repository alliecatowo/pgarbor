# pgarbor-exec: role of queued AFTER triggers

`AfterEvent::Trigger` gains `role: Oid`, the current role when the event was queued. The trigger fires
as that role (PG `ats_rolid`). Referential actions change rows as the referencing table's owner.

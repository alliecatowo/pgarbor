# pgarbor-exec: schema changes take PostgreSQL's table locks

A schema change that reads stored rows, or changes what a write must obey, holds on every table concerned a
lock at least as strong as PostgreSQL 18.7's, to the end of its transaction. Tables are locked before the
catalog is changed, drops by dependency included (`exec-table-locks-before-catalog-lock.md`), so a writer that is waited for may still change the catalog.

`ALTER DOMAIN ... ADD CONSTRAINT` (not `NOT VALID`), `SET NOT NULL` and `VALIDATE CONSTRAINT` lock as PG
`get_rels_with_domain` does (`domain_check_locks`) and read the latest committed rows at every isolation level.

Catalog: `ddl::typedef::{DomainCheck, domain_check_locks}`; `domain_columns` also refuses a domain held by the
row type of a table or view that is used as a column type. Core: `Txn::note_sequence_rewritten`: what an attempt
draws from a sequence it wrote is not handed to the next attempt.

| Statement | PostgreSQL | PGArbor |
|---|---|---|
| ALTER DOMAIN, forms above | SHARE on tables and matviews holding the domain (partitioned tables, views: momentary) | same |
| ALTER DOMAIN, other forms | none | same |
| ALTER TABLE (`AlterTableGetLockLevel`, recursion) | by command | same |
| ADD FOREIGN KEY | SHARE ROW EXCLUSIVE on both | same |
| VALIDATE CONSTRAINT of a foreign key | SHARE UPDATE EXCLUSIVE; ROW SHARE on the referenced table | same |
| DROP of a foreign key (constraint, table) | ACCESS EXCLUSIVE on both | branch `fix/cascades-beside-schema-changes` |
| ATTACH / DETACH PARTITION | by form, default partition too | same |
| CREATE INDEX [CONCURRENTLY] | SHARE [SHARE UPDATE EXCLUSIVE], on every partition unless ONLY | same |
| CREATE TRIGGER | SHARE ROW EXCLUSIVE, row triggers on partitions too | same |
| ALTER / DROP TRIGGER | ACCESS EXCLUSIVE, on partitions with a clone too | same |
| CREATE, ALTER, RENAME, DROP POLICY; rules | ACCESS EXCLUSIVE | same |
| RENAME, OWNER, SET SCHEMA of a relation or column | ACCESS EXCLUSIVE (index: SHARE UPDATE EXCLUSIVE) | same |
| CREATE OR REPLACE VIEW | ACCESS EXCLUSIVE | same |
| DROP ... CASCADE removing a column, default, constraint, trigger or policy | ACCESS EXCLUSIVE | same |
| CREATE / DROP STATISTICS; publication tables | SHARE UPDATE EXCLUSIVE | same |
| TRUNCATE ... RESTART IDENTITY | ACCESS EXCLUSIVE on the sequences too | same |
| ALTER SEQUENCE | SHARE ROW EXCLUSIVE on the sequence | same |
| ALTER TYPE ... ATTRIBUTE | the type, typed tables with CASCADE | same |
| ALTER TYPE ... ADD VALUE | none | same |
| ALTER TYPE ... RENAME VALUE | none | SHARE ROW EXCLUSIVE (labels are stored in rows) |
| CREATE OR REPLACE FUNCTION | none | same |
| COMMENT | SHARE UPDATE EXCLUSIVE | same |
| ALTER INDEX ... ATTACH PARTITION | ACCESS EXCLUSIVE on the child index | none on the child index |

Known difference: PGArbor lets one transaction at a time change the catalog, so a schema change also waits for
a transaction that has changed something else. TRUNCATE of tables with no index and no recorded
size does not wait: while another transaction has changed the catalog, the tables keep their `relfilenode`.

Known difference: in a REPEATABLE READ or SERIALIZABLE transaction whose snapshot lacks committed rows, ALTER
TABLE and CREATE INDEX that have to read them fail with 40001. PostgreSQL reads the latest rows.

A row routed to a partition obeys the constraints, indexes and triggers the partition has when it is locked. A
domain constraint is applied before routing, so, as in PostgreSQL, a writer that holds only the partitioned
table when the constraint commits can still store a value it rejects.

A statement that has committed rows (COMMIT, a procedure) does not fail when an advisory lock that an abandoned
attempt released cannot be taken back; the lock stays owed.

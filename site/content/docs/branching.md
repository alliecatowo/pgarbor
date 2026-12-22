+++
title = "Branching"
weight = 40
+++

A branch is a copy-on-write fork inside the database file. Writes on one branch are not visible on
another. A new database starts with `main`.

## Create and compare

```sh
pgarbor branch create feature --from main --db dev.pga
pgarbor branch list --db dev.pga
pgarbor branch compare main feature --db dev.pga
```

`branch diff` lists the schema changes a branch made since its fork point. Use `--against BRANCH` or
`--snapshot LABEL` to compare with something else. Table rows, policies, triggers and rules are not compared.

```sh
pgarbor branch diff feature --db dev.pga
```

`compare` reports which relations and pages differ.

## Apply a branch to its parent

```sh
pgarbor branch apply feature --dry-run --db dev.pga
pgarbor branch apply feature --db dev.pga
```

`branch apply` carries the rows and sequence values a branch changed since its fork point to the branch it
was forked from, in one transaction. If anything conflicts, it lists every conflict and writes nothing.
These are conflicts:

- the same row, by primary key, changed on both sides
- a schema change on the branch: apply it to the parent yourself
- row changes in a table that has no primary key, that the parent redefined, or that has triggers or rules on
  the parent

A constraint that the combined rows would violate is reported as an error, and nothing is written either.
The fork point does not move, so a branch can be applied once; fork a new branch to continue.

## Snapshots and reset

```sh
pgarbor branch snapshot create main before --db dev.pga
pgarbor exec dev.pga -c "DELETE FROM notes"
pgarbor branch reset main --to-snapshot before --yes --db dev.pga
```

`reset` also accepts `--to-branch` and `--to-parent`. The old head becomes garbage at the next
compaction.

## Delete and restore

```sh
pgarbor branch delete feature --yes --db dev.pga
pgarbor branch restore feature --db dev.pga
```

Deleted branches are retained until `branch purge` (or `delete --purge`).

## Handles

A `.pgabranch` file binds a workspace to a branch.

```sh
pgarbor branch link feature feature.pgabranch --db dev.pga
pgarbor exec --handle feature.pgabranch -c "SELECT count(*) FROM notes"
```

## Export or detach

Turn a branch into its own standalone database file:

```sh
pgarbor branch export feature --out feature.pga --db dev.pga
```

`branch detach` does the same and can use a reflink where the filesystem supports it. Publishing
without overwrite needs a filesystem with atomic exclusive rename.

## Point a client at a branch

`branch exec` runs a command with `DATABASE_URL` set to a listener for that branch:

```sh
pgarbor branch exec feature --db dev.pga -- sh -c 'psql "$DATABASE_URL" -c "SELECT count(*) FROM notes"'
```

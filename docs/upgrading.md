# Upgrading PGArbor files

This page says which database files an older PGArbor build cannot open, and what to do after an upgrade.
Each rule comes from the code or from an amendment in `contracts/amendments/`.

## Files that older builds cannot open

A file keeps feature bits in its superblock. Bits 32 to 63 are required. A build that does not know a
required bit refuses to open the file. It reports unsupported features and changes nothing.

| Bit | Name | Set when |
|-----|------|----------|
| 32 | row placement | every file this build creates or commits to |
| 33 | long values | the first commit after a heap row with long values is written |
| 34 | long keys | the first index key is stored under a stand-in |
| 35 | prepared transactions | the first `PREPARE TRANSACTION` |
| 36 | page room | the first VACUUM that records room on heap pages |
| 37 | composite versions | the first stored composite value that carries the version of its row type |
| 38 | built-in family members | the first `ALTER OPERATOR FAMILY ... ADD` on a built-in operator family |

Bit 32 matters most. This build sets it on every file it writes. Builds that predate bit 32 therefore
refuse every file this build writes.

Bits 33 to 38 are set only when a file uses the feature. A file that does not use it stays open in older builds.
Bit 38 is needed because an older build would list the stored copy of a built-in family next to the
compiled-in one, and show duplicate rows.

Files that hold `inet`, `cidr`, `macaddr` or `macaddr8` values have no feature bit. An older build does not
refuse them. It reports corruption when it reads those values.

## Files that new builds open

This build opens files written by older builds. A test opens a file written before row placement and
checks that it returns the same rows as the older build did.

## After an upgrade

### Indexes over citext

citext folds case by the database's LC_CTYPE. Older builds folded it as `C.UTF-8` does. In a database
whose ctype is not `C.UTF-8`, an index that an older build made over citext keys is stale.

- The planner does not scan a stale index.
- Writes to it and searches of it fail with SQLSTATE 55000: `index "x" holds citext keys of an older PGArbor and has to be rebuilt`.
- Run `REINDEX INDEX x` to fix it.

Databases in `C.UTF-8` are not affected.

### Indexes over bpchar and text

Older builds encoded these keys by the column's type. This build keys them by the operator class.
You do not need to do anything for most indexes. The first client that opens the file for writing rebuilds
them before it runs a statement.

A unique index can be left over from the old keys. For example, the old keys may have let in two rows
that the new keys see as equal. Such an index is not rebuilt. It is not read, and writes to it fail until
you rebuild it by hand.

### Partitioned tables under an ICU collation

Newer builds place rows of a range or list partition in the order of the key's collation. Older builds
compared all text in byte order.

- A partitioned table made by an older build keeps byte order. No rows move.
- The planner does not prune such a table by comparisons under a non-byte collation. It does not join or
  aggregate such a table partition by partition.
- Keys in `C`, `POSIX` and other byte-ordered collations behave the same in both builds.
- A composite key type whose attribute has an ICU collation is not covered by this rule.

Tables made by this build place rows in collation order.

### Undo history

This build keeps no undo history on by default, and it has no 24-hour or 1 GB limit. To go back, use an
explicit reset with `pgarbor branch reset`. It can go to a named snapshot (`--to-snapshot`), to the parent
branch (`--to-parent`), to another branch's head (`--to-branch`), or to the state the branch was forked
from (`--to-fork`). Save the current head first with `--recovery-snapshot` if you may need it.

The list of amendments that changed file formats is in [`contracts/amendments/`](../contracts/amendments/).

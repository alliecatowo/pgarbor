# pgarbor-core: branch apply revokes session sequence reservations

`CACHE n` lets a session hold values it has not handed out yet. A branch forked before the
reservation can hand out the same values, and apply brings its rows into the parent.

- `sequence::state::SessionSequences` gains `cached_at`: the revocation count of each sequence at
  the time its cached values were reserved.
- `SequenceStore` keeps that count per (branch, database, sequence). A branch apply raises it for
  every sequence the branch moved, while holding `entries`.
- `nextval` discards cached values whose count is out of date and reserves afresh. The skipped
  values are a gap, which sequences always permit.
- Lock order: the count's lock is a leaf; it may be taken under `entries` or the session lock.

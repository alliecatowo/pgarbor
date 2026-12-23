# Amendment: FollowUp::Refuse replaces RequireEmptyTable

`FollowUp::RequireEmptyTable { .. }` is gone. PostgreSQL's `find_composite_type_dependencies` refuses a change
that rewrites the rows of a table while any column stores that row type, whether or not that column's table
has rows, so the catalog can decide it alone.

- ALTER TYPE (composite) raises the error at once.
- ALTER TABLE queues `FollowUp::Refuse(error)`, because PostgreSQL raises it in its pass over the data, after
  every catalog check of the command. The executor returns the error.

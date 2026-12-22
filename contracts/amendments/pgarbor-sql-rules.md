# Rewrite rules (rules-views lane)

Additive changes to CONTRACT items:

- `pgarbor_catalog::model::Rule` gains `exec_qual` and `exec_actions`: the condition and actions deparsed
  with fully qualified names, which the rewriter binds under an empty search_path. `ddl::rule` adds the
  catalog writes; `ObjClass::Rewrite` addresses of user rules are commentable and owned by the relation's
  owner.
- `BoundStatement` gains `Rule(RuleStmt)` and `Rewritten(BoundRewritten)`. `bind_statement` rewrites a
  data-modifying statement by its target's rules; the executor runs the resulting queries in order.
- A view reference expanded at bind time deparses as the view's name, not as its definition.

Known gaps (all 0A000 unless noted): renaming an object that rule text spells; EXPLAIN and
data-modifying WITH on a relation with rules; NOTIFY actions; whole-row OLD/NEW. Rule actions run with
the current user's privileges, where PostgreSQL uses the rule owner's (a stricter check, 42501).
MERGE is refused on a relation with rules, and COPY FROM does not consult them, as in PostgreSQL.

A statement on an updatable view is bound once per relation it reaches (`rule_rewrite::Levels`) when a
view on the way has rules, and the rules of each apply in turn. CREATE RULE stores an action with the view
it names. The base table's privileges are still checked as the current user, not as the view's owner.

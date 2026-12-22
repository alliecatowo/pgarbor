# Branch rename notification

`Database` gains `on_branch_renamed(hook)`: the hook runs after every branch rename made through
this database (SQL or API), before the rename returns, and stays registered while it returns `true`.

`pgarbor serve` uses it to keep the branch names in `<db>.serve.json` current. Without it, a branch
renamed through SQL kept its old name there, which a newly created branch could then take.

# pgarbor-branches amendment 05: reset to and compare with the fork point

## Behavior
- `ResetTarget::ForkPoint` (`pgarbor branch reset NAME --to-fork`) restores the state the branch was
  forked from, undoing only its own changes. The fork point is kept. `--recovery-snapshot` and the
  busy-branch check apply as for every reset.
- `Database::compare_branches_since_fork` (`pgarbor branch compare A B --since-fork`): one of A and B
  must have been forked from the other (the later fork if each was at some time). Reports added,
  removed and changed keys per space for each side against that fork point, and how many keys both
  sides touched. This is not a merge or a conflict check.
- `Database::release_branch_fork` (`pgarbor branch release-fork NAME`) exposes amendment 04's
  `release_fork`.
- 55000 when there is no fork point to use: root branch, unrelated branches, released, or not recorded.

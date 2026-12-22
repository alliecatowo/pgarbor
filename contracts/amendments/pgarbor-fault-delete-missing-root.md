# pgarbor-fault: `RefModel::delete` on a missing root

`RefModel::delete` on a root that does not exist now creates it empty (it used to do nothing).
This matches the executor contract (`Executor::step`: a missing root resolves to `NONE`, the key
is deleted and the new root is written back to the directory) and `RefModel::put`.
No storage or file format change. State comparison stays exact.

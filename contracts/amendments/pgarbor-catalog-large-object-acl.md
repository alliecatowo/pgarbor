# Large object privileges

`GrantTarget::LargeObject(oid)` and `AclObject::LargeObject` are added. A large object's ACL is stored
under its own key (tag 2) in the large object key space, absent while the privileges are the default.
`catalog_rows` of the executor takes the catalog snapshot to print `lomacl`.

# Cross-branch session identity

`BranchTable` carries the caller's session authorization role and current role by name and OID. The branch reader attaches as the session role and applies the current role with the destination branch's SET ROLE checks, so policies on that branch observe both caller identities.

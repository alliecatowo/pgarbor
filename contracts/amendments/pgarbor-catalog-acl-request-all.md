# pgarbor-catalog: `AclRequest::all`

`AclRequest` gains `all: bool`, true when the statement said `ALL [PRIVILEGES]`. PostgreSQL leaves out the
privileges the grantor cannot pass on without a WARNING only then: `GRANT USAGE, CREATE ON SCHEMA s` names every
schema privilege and still warns `not all privileges were granted for "s"`. A column decides it by the bits.

# Amendment: authorization provenance for role and database settings

Role and database catalog rows, and the `RoleSetting` of a role in one database (or of all roles),
carry a serde-defaulted `superuser_config` list. The list contains exact configuration entries whose
setter had the right to set them: a superuser, or a role holding `SET` on that parameter when it
stored the entry. As in PostgreSQL, revoking the grant later does not change that. Each entry's
provenance is replaced or removed whenever that setting is changed or reset.
Older rows have an empty provenance list. Startup applies their settings with
ordinary privileges; elevated settings require a matching authorized entry.

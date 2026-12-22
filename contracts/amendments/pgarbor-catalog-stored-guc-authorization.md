# Amendment: authorization provenance for role and database settings

Role and database catalog rows carry a serde-defaulted `superuser_config` list.
The list contains exact configuration entries written by a superuser, with each
entry's provenance replaced or removed whenever that setting is changed or reset.
Older rows have an empty provenance list. Startup applies their settings with
ordinary privileges; elevated settings require a matching authorized entry.

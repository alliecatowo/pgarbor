# Amendment pgarbor-catalog-seclabel: security labels

Status: accepted with p17-seclabel.

## What changes

- `model::SecLabelKey { target: DescriptionKey, provider: String }` is the key of a `pg_seclabel`
  (or `pg_shseclabel`) row. The value is the label text (`String`).
- `ObjKind::SecLabel`, kind byte `b'L'`, is a new space-1 row kind (not OID-keyed, excluded from
  `OID_KINDS`). Key layout: `[00 00 00 01] b'L' classoid objoid objsubid^0x8000_0000 provider-utf8`.
  The value codec is the description codec (`[0x01] + serde_json`, with row versions).
- `CatalogData::seclabels` and `CatalogVersions::seclabels` mirror `descriptions` and `comments`.
- `CatalogTxn::set_seclabel(key, Option<label>)` stores or removes one provider's label. Dropping an
  object (`clear_descriptions`) removes its labels too.
- `shared_keys::SECLABEL_KIND` puts label rows of shared classes into the shared tree.
- `crate::seclabel`: the process-wide list of label providers (`register_label_provider`, PG
  `seclabel.c`), and `find_provider`, which gives PG's provider errors. No provider is registered by
  PGArbor itself.
- Views: `pg_seclabel` and `pg_shseclabel` are row producers over the stored labels; `pg_seclabels`
  is a producer for relations and schemas. The three leave the correctly-empty list.

## Scope

Supported targets: tables, views, materialized views, sequences, foreign tables and schemas.
Other kinds are `0A000` after the provider check. Column labels are not yet supported.

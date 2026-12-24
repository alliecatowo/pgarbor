# Amendment pgarbor-types-08: embedded tzdata 2026f

Updates the release named in amendment 07 from 2026c to 2026f, the tzdata of the PostgreSQL 18.7
reference image.

- `pgarbor-types/src/datetime/zoneinfo/` is regenerated from the `pgarbor-oracle-187` image with
  `crates/pgarbor-types/tools/gen_tzdata.py` (no change to the generator). `TZDATA_VERSION` is `2026f`.
- Zone names are unchanged (487 names, same as `pg_timezone_names` on 18.7). Offsets changed for
  historical and future moments in several zones, including America/Havana, America/Inuvik,
  America/Winnipeg, Asia/Tehran, America/Bogota, America/Sao_Paulo and Europe/Dublin.
- Checked against 18.7: local times at 40 moments between 1900 and 2095 for every zone name, the
  current `utc_offset`, `abbrev` and `is_dst` of every zone name, and the zone name list. No
  differences remain. The EST5EDT-style names resolve on both servers.

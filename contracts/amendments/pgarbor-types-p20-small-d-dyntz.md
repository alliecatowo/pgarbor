# pgarbor-types: dynamic time zone abbreviations in to_timestamp, US DST zone links

Status: implemented with p20-small-d (PostgreSQL's horology regression file).

## Change

1. `to_timestamp` / `to_date` TZ fields resolve a time zone abbreviation the way PostgreSQL's
   `DecodeTimezoneAbbrevPrefix` does: the session zone is consulted first (`tz::session_abbrev`: a fixed
   offset when every type of the zone that carries the abbreviation agrees, else dynamic), then the
   abbreviation tables. A dynamic abbreviation (`MSK`, which follows Europe/Moscow) takes its offset at the
   local time of the fields (`tz::dyn_abbrev_offset_at_local`, PG `DetermineTimeZoneAbbrevOffset`).
   Previously a history-dependent abbreviation was 0A000 (TYP-25); that case is now supported.
2. `zone::LINKS` gains `EST5EDT`, `CST6CDT`, `MST7MDT`, `PST8PDT` as links to their city zones, as
   tzdata 2024b made them, so a session on `PST8PDT` has the history of Los Angeles.

## Known gap

`jsonpath` `.datetime(template)` has no session zone in its walker, so it consults the UTC zone for TZ
names. Abbreviations known only to the session zone are not resolved there.

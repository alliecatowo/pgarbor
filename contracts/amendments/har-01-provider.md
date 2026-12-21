# HAR-01 container selection

Only runtime discovery changes. An explicit PGARBOR_CONTAINER_RUNTIME must pass info.
Otherwise try Docker then Podman. Cache the first usable executable for the process.
The pinned image, oracle flags, comparison rules and recorded outputs stay unchanged.

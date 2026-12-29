"""Zero-dependency ``pgarbor://`` URL parser and lightweight SQLAlchemy dialect helpers.

Supports embedded URLs such as:
    pgarbor:///absolute/path/to/dev.pga
    pgarbor://./relative/dev.pga?branch=feat%2Flogin&readonly=true
    pgarbor://:memory:?branch=main
    pgarbor+psycopg:///path/to/dev.pga?create=false
    postgresql+pgarbor:///path/to/dev.pga

No dependency on ``sqlalchemy`` is required; ``create_dbapi_creator`` returns a zero-argument
factory usable with ``sqlalchemy.create_engine("postgresql://", creator=...)``.
"""
from __future__ import annotations

from dataclasses import dataclass, field
from typing import Any, Callable
from urllib.parse import parse_qsl, quote, unquote, urlencode

SUPPORTED_SCHEMES = frozenset({
    "pgarbor",
    "pgarbor+ctypes",
    "pgarbor+psycopg",
    "postgresql+pgarbor",
})
_TRUE_VALUES = frozenset({"1", "true", "yes", "on"})
_FALSE_VALUES = frozenset({"0", "false", "no", "off"})


@dataclass(frozen=True)
class PgarborDialectSpec:
    """Lightweight SQLAlchemy dialect metadata for PGArbor's DB-API 2.0 interface."""

    name: str = "pgarbor"
    driver: str = "pgarbor"
    default_schema_name: str = "public"
    paramstyle: str = "numeric"
    supports_native_boolean: bool = True
    supports_statement_cache: bool = False
    supports_multivalues_insert: bool = True


DIALECT_SPEC = PgarborDialectSpec()


@dataclass(frozen=True)
class PgarborURL:
    """Parsed representation of a ``pgarbor://`` embedded database URL."""

    scheme: str
    path: str
    branch: str = "main"
    create: bool = True
    read_only: bool = False
    memory: bool = False
    query: dict[str, str] = field(default_factory=dict)

    def to_connect_kwargs(self) -> dict[str, Any]:
        """Return keyword arguments suitable for :func:`pgarbor.connect`."""
        return {
            "path": "" if self.memory else self.path,
            "create": self.create,
            "read_only": self.read_only,
            "memory": self.memory,
            "branch": self.branch,
        }

    def to_url(self) -> str:
        """Render this parsed URL back into canonical ``pgarbor://`` form."""
        params: dict[str, str] = dict(self.query)
        if self.branch != "main":
            params["branch"] = self.branch
        if not self.create:
            params["create"] = "false"
        if self.read_only:
            params["readonly"] = "true"
        qs = f"?{urlencode(params)}" if params else ""
        if self.memory:
            return f"{self.scheme}://:memory:{qs}"
        if self.path.startswith("/"):
            return f"{self.scheme}://{quote(self.path, safe='/')}{qs}"
        return f"{self.scheme}://{quote(self.path, safe='./')}{qs}"


def _parse_bool(value: str, key: str) -> bool:
    norm = value.strip().lower()
    if norm in _TRUE_VALUES:
        return True
    if norm in _FALSE_VALUES:
        return False
    raise ValueError(f"invalid boolean value for {key!r}: {value!r}")


def parse_pgarbor_url(url: str) -> PgarborURL:
    """Parse a ``pgarbor://`` URL into a :class:`PgarborURL`.

    Raises ``ValueError`` for invalid schemes, missing paths, NUL bytes, or bad booleans.
    """
    if not isinstance(url, str) or not url:
        raise ValueError("pgarbor URL must be a non-empty string")
    if "\0" in url:
        raise ValueError("pgarbor URL must not contain NUL bytes")

    without_hash, _, _ = url.partition("#")
    scheme_sep = without_hash.find("://")
    if scheme_sep < 0:
        raise ValueError(f"invalid pgarbor URL (missing '://'): {url!r}")
    scheme = without_hash[:scheme_sep].lower()
    if scheme not in SUPPORTED_SCHEMES:
        raise ValueError(f"unsupported pgarbor URL scheme: {scheme!r}")

    remainder = without_hash[scheme_sep + 3:]
    raw_path, _, raw_query = remainder.partition("?")
    decoded_path = unquote(raw_path)

    if not decoded_path:
        raise ValueError(f"pgarbor URL is missing a database path: {url!r}")

    memory = decoded_path in (":memory:", "memory")
    if memory:
        path = ":memory:"
    else:
        path = decoded_path

    branch = "main"
    create = not memory
    read_only = False
    extra: dict[str, str] = {}

    for key, val in parse_qsl(raw_query, keep_blank_values=True):
        lower = key.lower()
        if lower == "branch":
            if not val:
                raise ValueError("branch query parameter must be non-empty")
            branch = val
        elif lower in ("readonly", "read_only"):
            read_only = _parse_bool(val, key)
        elif lower == "create":
            create = _parse_bool(val, key)
        elif lower == "memory":
            memory = _parse_bool(val, key)
            if memory:
                path = ":memory:"
        else:
            extra[key] = val

    if memory and read_only:
        raise ValueError("in-memory database cannot be opened read_only=True")

    return PgarborURL(
        scheme=scheme,
        path=path,
        branch=branch,
        create=create if not memory else True,
        read_only=read_only,
        memory=memory,
        query=extra,
    )


def sqlalchemy_url(
    path: str,
    *,
    branch: str = "main",
    create: bool = True,
    read_only: bool = False,
    memory: bool = False,
    driver: str = "pgarbor",
) -> str:
    """Build a ``postgresql+pgarbor://`` (or ``pgarbor://``) URL string for SQLAlchemy."""
    scheme = "pgarbor" if not driver else f"postgresql+{driver}"
    target = ":memory:" if memory else path
    return PgarborURL(
        scheme=scheme if scheme in SUPPORTED_SCHEMES else "postgresql+pgarbor",
        path=target,
        branch=branch,
        create=create,
        read_only=read_only,
        memory=memory,
    ).to_url()


def create_dbapi_creator(url: str) -> Callable[[], Any]:
    """Return a zero-arg callable for ``sqlalchemy.create_engine(..., creator=...)``."""
    parsed = parse_pgarbor_url(url)

    def _creator():
        from . import connect

        return connect(**parsed.to_connect_kwargs())

    return _creator

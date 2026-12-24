#!/usr/bin/env python3
"""Generate src/text/encoding_mb_data.rs from a run of mb_probe.sql.

Run on a PostgreSQL 18.6 server (a throwaway database, never the shared oracle):

    psql -At -F $'\t' -f mb_probe.sql > probe.tsv
    python3 gen_mb_tables.py probe.tsv ../src/text/encoding_mb_data.rs

Rows: `F  enc  input-bytes-hex  utf8-hex` (client bytes to UTF-8) and
`R  enc  code-point  bytes-hex` (UTF-8 code point to the bytes PostgreSQL chooses).
"""
import sys
from collections import defaultdict

ENCODING_IDS = {"EUC_JP": 1, "EUC_CN": 2, "EUC_KR": 3, "EUC_TW": 4, "SJIS": 35,
                "BIG5": 36, "GBK": 37, "UHC": 38, "JOHAB": 40}


def main(probe, out):
    forward = defaultdict(list)
    reverse = defaultdict(list)
    with open(probe, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) != 4 or parts[0] not in ("F", "R"):
                continue
            kind, enc, a, b = parts
            if kind == "F":
                # The output is UTF-8; an input that gives other than one character has no table entry.
                text = bytes.fromhex(b).decode("utf-8")
                if len(text) == 1:
                    forward[enc].append((int(a, 16), ord(text)))
            else:
                reverse[enc].append((int(a), int(b, 16)))
    lines = [
        "//! Multibyte conversion tables for the East Asian encodings, recorded from PostgreSQL 18.6 `convert()`",
        "//! (see `gen/mb_probe.sql` and `gen/gen_mb_tables.py`). Generated data.",
        "",
        "/// `(encoding id, pairs)`: client bytes as a big-endian number, then its code point, sorted by the bytes.",
        "pub(super) static MB_TO_UNICODE: &[(i32, &[u32])] = &[",
    ]
    for name, pairs in forward.items():
        pairs.sort()
        lines.append(f"    ({ENCODING_IDS[name]}, &[")
        flat = [f"0x{x:x}, 0x{y:x}," for x, y in pairs]
        lines += ["        " + " ".join(flat[i:i + 8]) for i in range(0, len(flat), 8)]
        lines.append("    ]),")
    lines += ["];", "",
              "/// `(encoding id, pairs)`: code point, then the client bytes PostgreSQL chooses, sorted by the code point.",
              "pub(super) static MB_FROM_UNICODE: &[(i32, &[u32])] = &["]
    for name, pairs in reverse.items():
        pairs.sort()
        lines.append(f"    ({ENCODING_IDS[name]}, &[")
        flat = [f"0x{x:x}, 0x{y:x}," for x, y in pairs]
        lines += ["        " + " ".join(flat[i:i + 8]) for i in range(0, len(flat), 8)]
        lines.append("    ]),")
    lines.append("];")
    with open(out, "w", encoding="utf-8") as f:
        f.write("\n".join(lines) + "\n")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])

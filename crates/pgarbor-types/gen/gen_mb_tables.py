#!/usr/bin/env python3
"""Generate src/text/encoding_mb_data.bin, the conversion tables of the East Asian encodings, from a run of mb_probe.sql.

Run on a PostgreSQL 18.6 server (a throwaway database, never the shared oracle):

    psql -At -F $'\t' -f mb_probe.sql > probe.tsv
    python3 gen_mb_tables.py probe.tsv ../src/text/encoding_mb_data.bin

Rows: `F  enc  input-bytes-hex  utf8-hex` (client bytes to UTF-8) and
`R  enc  code-point  bytes-hex` (UTF-8 code point to the bytes PostgreSQL chooses).

Format (all integers are LEB128 varints unless noted; `zz` is a zigzag varint):

    "PGMB" version:u8 count:u8
    count x (encoding id:u8, payload offset:u32 LE, payload length:u32 LE)
    payloads, one per encoding:
        runs:  count, then per run: key gap, value gap (zz), length-1
               where a run maps key+i to value+i for i < length, and the gaps are from the end of the previous run
        upserts: runs in the same form, mapping code point to bytes, from code point gaps
        removals: count, then per removal: code point gap

The unicode-to-client direction is not stored in full. It is the inverse of the forward pairs (for each code point
the smallest client key that maps to it), and the exceptions list the code points where PostgreSQL's recorded
choice differs from that inverse.
"""
import sys
from collections import defaultdict

ENCODING_IDS = {"EUC_JP": 1, "EUC_CN": 2, "EUC_KR": 3, "EUC_TW": 4, "SJIS": 35,
                "BIG5": 36, "GBK": 37, "UHC": 38, "JOHAB": 40}
MAGIC = b"PGMB"
VERSION = 1


def varint(n, out):
    if n < 0:
        raise ValueError("varint of a negative number")
    while True:
        byte = n & 0x7F
        n >>= 7
        if n:
            out.append(byte | 0x80)
        else:
            out.append(byte)
            return


def zigzag(n):
    return n * 2 if n >= 0 else -n * 2 - 1


def read_probe(path):
    forward = defaultdict(dict)  # encoding -> {client key: code point}
    reverse = defaultdict(dict)  # encoding -> {code point: client key}
    with open(path, encoding="utf-8") as f:
        for line in f:
            parts = line.rstrip("\n").split("\t")
            if len(parts) != 4 or parts[0] not in ("F", "R"):
                continue
            kind, enc, a, b = parts
            if kind == "F":
                # The output is UTF-8; an input that gives other than one character has no table entry.
                text = bytes.fromhex(b).decode("utf-8")
                if len(text) == 1:
                    key, code = int(a, 16), ord(text)
                    if forward[enc].setdefault(key, code) != code:
                        raise SystemExit(f"{enc}: client key {a} maps to two code points")
            else:
                code, key = int(a), int(b, 16)
                if reverse[enc].setdefault(code, key) != key:
                    raise SystemExit(f"{enc}: code point {a} has two recorded encodings")
    return forward, reverse


def runs(pairs):
    """Maximal runs [key, value, length] of consecutive keys whose values are consecutive too."""
    out = []
    for key, value in pairs:
        last = out[-1] if out else None
        if last and key == last[0] + last[2] and value == last[1] + last[2]:
            last[2] += 1
        else:
            out.append([key, value, 1])
    return out


def encode_encoding(forward, reverse):
    pairs = sorted(forward.items())
    inverse = {}
    for key, code in pairs:
        inverse.setdefault(code, key)
    upserts, removals = [], []
    for code in sorted(set(inverse) | set(reverse)):
        want, have = reverse.get(code), inverse.get(code)
        if want is None:
            removals.append(code)
        elif want != have:
            upserts.append((code, want))
    out = bytearray()
    table = runs(pairs)
    upsert_runs = runs(upserts)
    for group in (table, upsert_runs):
        varint(len(group), out)
        next_key = next_value = 0
        for key, value, length in group:
            varint(key - next_key, out)
            varint(zigzag(value - next_value), out)
            varint(length - 1, out)
            next_key, next_value = key + length, value + length
    varint(len(removals), out)
    next_code = 0
    for code in removals:
        varint(code - next_code, out)
        next_code = code
    return bytes(out), len(table), len(upserts), len(removals)


def main(probe, out_path):
    forward, reverse = read_probe(probe)
    names = sorted(ENCODING_IDS, key=ENCODING_IDS.get)
    payloads = []
    for name in names:
        if name not in forward:
            raise SystemExit(f"{name}: no forward pairs in {probe}")
        payload, runs_count, upserts, removals = encode_encoding(forward[name], reverse.get(name, {}))
        print(f"{name}: {len(forward[name])} pairs in {runs_count} runs, {upserts} upserts, {removals} removals, "
              f"{len(payload)} bytes", file=sys.stderr)
        payloads.append((ENCODING_IDS[name], payload))
    header = bytearray(MAGIC)
    header.append(VERSION)
    header.append(len(payloads))
    offset = len(header) + 9 * len(payloads)
    for ident, payload in payloads:
        header.append(ident)
        header += offset.to_bytes(4, "little") + len(payload).to_bytes(4, "little")
        offset += len(payload)
    with open(out_path, "wb") as f:
        f.write(bytes(header))
        for _, payload in payloads:
            f.write(payload)


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])

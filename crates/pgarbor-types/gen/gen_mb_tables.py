#!/usr/bin/env python3
"""Generate the conversion tables of the multibyte encodings from PostgreSQL's own sources.

    python3 gen_mb_tables.py <postgresql-18.x source tree> ../src/text

writes `encoding_mb_data.bin` from src/backend/utils/mb/Unicode/*.map and `encoding_cjk_data.rs` from the
tables of the EUC_TW/BIG5 and EUC_JP/SJIS conversions.

Layout of the blob, little endian: "PGMB", version 2, the number of tables, then per table its encoding (u8)
and length (u32), then the tables. A table is six counted (u32) lists:

    runs      of codes with consecutive numbers: first code u32, count u16, count x u16 code point (0: none)
    wide      (code u32, code point u32) for code points above U+FFFF
    dropped   code points u32 that the inverse of the above has and PostgreSQL's map from Unicode has not
    changed   (code point u32, code u32) where PostgreSQL's map differs from the inverse (lowest code wins)
    pairs out (code u32, code point u32, code point u32): a code that stands for two characters
    pairs in  (code point u32, code point u32, code u32): two characters that have one code

A code is the bytes of a character as a big endian number.
"""
import re
import struct
import sys
from pathlib import Path

# encoding number, name of the map files
MAPS = [(1, "euc_jp"), (2, "euc_cn"), (3, "euc_kr"), (4, "euc_tw"), (5, "euc_jis_2004"), (35, "sjis"),
        (36, "big5"), (37, "gbk"), (38, "uhc"), (39, "gb18030"), (40, "johab"), (41, "shift_jis_2004")]


def strip_comments(text):
    return re.sub(r"/\*.*?\*/", "", text, flags=re.S)


def numbers(text):
    return [int(n, 0) for n in re.findall(r"\b0x[0-9a-fA-F]+\b|\b\d+\b", text)]


def radix_entries(text):
    """Every (input, output) of the radix tree of a map file (`pg_mb_radix_conv`)."""
    table = numbers(re.search(r"_tree_table\[\d+\] =\s*\{(.*?)\};", text, re.S).group(1))
    head = re.search(r"static const pg_mb_radix_tree \w+ =\s*\{(.*?)\};", text, re.S).group(1)
    fields = [f.strip() for f in head.split(",") if f.strip()]
    values = [int(f, 0) for f in fields[2:]]
    trees = [values[0:3], values[3:8], values[8:15], values[15:24]]
    for length, (root, *bounds) in enumerate(trees, start=1):
        ranges = list(zip(bounds[0::2], bounds[1::2]))

        def walk(level, index, code):
            low, high = ranges[level]
            for byte in range(low, high + 1):
                entry = table[index + byte - low]
                whole = code << 8 | byte
                if level + 1 == length:
                    if entry:
                        yield whole, entry
                elif entry:
                    # Offset 0 is the dummy table of zeros.
                    yield from walk(level + 1, entry, whole)

        yield from walk(0, root, 0)


def combined(text):
    found = re.search(r"_combined\[\d+\] = \{(.*?)\n\};", text, re.S)
    if not found:
        return []
    return [numbers(row) for row in re.findall(r"\{([^{}]*)\}", found.group(1))]


def code_point(word):
    """The character of a UTF-8 sequence given as a number."""
    text = word.to_bytes((word.bit_length() + 7) // 8 or 1, "big").decode("utf-8")
    assert len(text) == 1
    return ord(text)


def runs(pairs):
    """Splits (code, value) into runs, bridging gaps that cost less than a new run."""
    out = []
    for code, value in pairs:
        if out and 0 < code - (out[-1][0] + len(out[-1][1])) + 1 <= 4 and len(out[-1][1]) < 0xFFF0:
            out[-1][1].extend([0] * (code - out[-1][0] - len(out[-1][1])) + [value])
        else:
            out.append((code, [value]))
    return out


def table(source, name):
    unicode_dir = source / "src/backend/utils/mb/Unicode"
    to_text = strip_comments((unicode_dir / f"{name}_to_utf8.map").read_text())
    from_text = strip_comments((unicode_dir / f"utf8_to_{name}.map").read_text())
    to_unicode = {code: code_point(word) for code, word in radix_entries(to_text)}
    from_unicode = {code_point(word): code for word, code in radix_entries(from_text)}
    inverse = {}
    for code, point in sorted(to_unicode.items()):
        inverse.setdefault(point, code)
    narrow = [(c, p) for c, p in sorted(to_unicode.items()) if p <= 0xFFFF]
    wide = [(c, p) for c, p in sorted(to_unicode.items()) if p > 0xFFFF]
    dropped = sorted(p for p in inverse if p not in from_unicode)
    changed = sorted((p, c) for p, c in from_unicode.items() if inverse.get(p) != c)
    # Rows of the combined maps: (code, utf1, utf2) out, (utf1, utf2, code) in.
    pairs_out = sorted((c, code_point(a), code_point(b)) for c, a, b in combined(to_text))
    pairs_in = sorted((code_point(a), code_point(b), c) for a, b, c in combined(from_text))
    groups = runs(narrow)
    blob = struct.pack("<I", len(groups))
    for first, values in groups:
        blob += struct.pack(f"<IH{len(values)}H", first, len(values), *values)
    for rows, form in ((wide, "<II"), (dropped, "<I"), (changed, "<II"), (pairs_out, "<III"), (pairs_in, "<III")):
        blob += struct.pack("<I", len(rows))
        blob += b"".join(struct.pack(form, *(row if isinstance(row, tuple) else (row,))) for row in rows)
    return blob


def rust_rows(rows, width, per_line=6):
    cells = ["(" + ", ".join(f"0x{v:0{width}x}" for v in row) + ")" for row in rows]
    return "".join("    " + ", ".join(cells[i:i + per_line]) + ",\n" for i in range(0, len(cells), per_line))


def cjk_source(source):
    procs = source / "src/backend/utils/mb/conversion_procs"
    big5 = strip_comments((procs / "euc_tw_and_big5/big5.c").read_text())
    sjis = strip_comments((procs / "euc_jp_and_sjis/sjis.map").read_text())

    def rows(text, name, width):
        body = re.search(r"\b" + name + r"\[\w*\](?:\[2\])? = \{(.*?)\};", text, re.S).group(1)
        found = [numbers(row) for row in re.findall(r"\{([^{}]*)\}", body)]
        assert found and all(len(row) == width for row in found), name
        return found

    out = ["//! Tables of the EUC_TW/BIG5 and EUC_JP/SJIS conversions, written by `gen/gen_mb_tables.py` from\n",
           "//! `big5.c` and `sjis.map` of PostgreSQL. Generated data.\n"]
    for ours, theirs, doc in [
        ("BIG5_1_TO_CNS_1", "big5Level1ToCnsPlane1", "Ranges of BIG5 level 1: first code and the CNS code it maps to."),
        ("CNS_1_TO_BIG5_1", "cnsPlane1ToBig5Level1", "Ranges of CNS 11643 plane 1."),
        ("BIG5_2_TO_CNS_2", "big5Level2ToCnsPlane2", "Ranges of BIG5 level 2."),
        ("CNS_2_TO_BIG5_2", "cnsPlane2ToBig5Level2", "Ranges of CNS 11643 plane 2."),
        ("BIG5_CNS_4", "b1c4", "BIG5 codes that are in CNS plane 4."),
        ("BIG5_CNS_3", "b2c3", "BIG5 codes that are in CNS plane 3."),
    ]:
        found = rows(big5, theirs, 2)
        out.append(f"\n/// {doc}\n#[rustfmt::skip]\npub(super) static {ours}: &[(u16, u16)] = &[\n{rust_rows(found, 4)}];\n")
    kanji = [row for row in rows(sjis, "ibmkanji", 3) if row[0] != 0xFFFF]
    out.append("\n/// IBM's kanji: (NEC code, SJIS code, EUC_JP code).\n#[rustfmt::skip]\n"
               f"pub(super) static IBM_KANJI: &[(u32, u32, u32)] = &[\n{rust_rows(kanji, 4, 4)}];\n")
    return "".join(out)


def main():
    source, target = Path(sys.argv[1]), Path(sys.argv[2])
    tables = [(encoding, table(source, name)) for encoding, name in MAPS]
    blob = b"PGMB" + bytes([2, len(tables)])
    blob += b"".join(struct.pack("<BI", encoding, len(t)) for encoding, t in tables)
    blob += b"".join(t for _, t in tables)
    (target / "encoding_mb_data.bin").write_bytes(blob)
    (target / "encoding_cjk_data.rs").write_text(cjk_source(source))
    for (encoding, t), (_, name) in zip(tables, MAPS):
        print(f"{name}: {len(t)} bytes")
    print(f"total: {len(blob)} bytes")


if __name__ == "__main__":
    main()

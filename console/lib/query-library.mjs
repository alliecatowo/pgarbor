// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const validText = (s, max) =>
  typeof s === "string" &&
  s.trim() !== "" &&
  s.length <= max &&
  s.isWellFormed() &&
  !s.includes("\0");

export function validQuery(entry) {
  return (
    validText(entry?.title, 64) &&
    !/[\p{Cc}\p{Cf}]/u.test(entry.title) &&
    validText(entry.statement, 8192)
  );
}

// Match SQLite NOCASE, which folds only ASCII letters.
export function titleKey(title) {
  return title.trim().replace(/[A-Z]/g, (letter) => letter.toLowerCase());
}

export function validLibrary(queries) {
  return (
    Array.isArray(queries) &&
    queries.length > 0 &&
    queries.length <= 20 &&
    queries.every(validQuery) &&
    new Set(queries.map(({ title }) => titleKey(title))).size === queries.length
  );
}

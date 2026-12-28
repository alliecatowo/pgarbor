// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const validParameters = (values) =>
  Array.isArray(values) &&
  values.length <= 128 &&
  values.every(
    (v) =>
      v === null ||
      (typeof v === "string" && !v.includes("\0") && v.isWellFormed()),
  );

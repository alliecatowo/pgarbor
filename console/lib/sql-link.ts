// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
const prefix = "#sql=v1.";
const limit = 4096;
export function sqlPath(sql: string, template?: string) {
  if (!sql.trim() || sql.length > limit) return "";
  const bytes = new TextEncoder().encode(sql);
  if (bytes.length > limit) return "";
  const encoded = btoa(String.fromCharCode(...bytes))
    .replaceAll("+", "-")
    .replaceAll("/", "_")
    .replace(/=+$/, "");
  const search = template ? "?template=" + encodeURIComponent(template) : "";
  return "/demo" + search + prefix + encoded;
}
export function readSql(hash: string) {
  if (
    !hash.startsWith(prefix) ||
    hash.length > prefix.length + Math.ceil((limit * 4) / 3)
  )
    return "";
  const encoded = hash.slice(prefix.length);
  if (!/^[A-Za-z0-9_-]+$/.test(encoded)) return "";
  try {
    const binary = atob(encoded.replaceAll("-", "+").replaceAll("_", "/"));
    const bytes = Uint8Array.from(binary, (c) => c.charCodeAt(0));
    const sql = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    return sql.trim() ? sql : "";
  } catch {
    return "";
  }
}

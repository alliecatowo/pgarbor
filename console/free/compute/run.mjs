// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { instance } from "../.wrangler/engine/instance.mjs";
export function run(module, bytes, branch, sql, save, change) {
  try {
    const db = instance(module);
    const branches = db.open_image(new Uint8Array(bytes));
    if (!sql && !change)
      return { branches, directory: JSON.parse(db.branch_directory()) };
    if (!branches.includes(branch))
      return { error: "Save the branch before querying it." };
    if (change) {
      if (sql || !save)
        return { error: "Send branch changes separately from SQL." };
      let raw;
      switch (change.kind) {
        case "fork":
          raw = db.fork_branch(change.name, branch);
          break;
        case "snapshot":
          raw = db.create_snapshot(branch, change.name);
          break;
        case "restore":
          raw = db.fork_snapshot(change.name, branch, change.label);
          break;
        default:
          return { error: "Unknown branch action." };
      }
      const result = JSON.parse(raw);
      if (!result.ok)
        return { error: result.error.sqlstate + " · " + result.error.message };
      const directory = JSON.parse(db.branch_directory());
      const image = db.save_image();
      if (image.byteLength > 1048576)
        return { error: "This change exceeds the 1 MiB project limit." };
      return { image, directory, branches: directory.map((b) => b.name) };
    }
    if (branch !== "main" && !JSON.parse(db.switch_branch(branch)).ok)
      return { error: "Could not open this branch." };
    const raw = db.exec(sql);
    if (raw.length > 262144)
      return {
        error: "Result too large. Select fewer columns or add LIMIT.",
      };
    const response = JSON.parse(raw);
    if (!response.ok)
      return {
        error: response.error.sqlstate + " · " + response.error.message,
      };
    if (db.transaction_status() !== "I")
      return { error: "Finish the transaction within one request." };
    if (response.results.length > 16)
      return { error: "Run up to 16 statements at a time." };
    for (const result of response.results) {
      result.total = result.rows.length;
      result.rows = result.rows.slice(0, 100);
    }
    const image = save ? db.save_image() : null;
    if (image && image.byteLength > 1048576)
      return { error: "This change exceeds the 1 MiB project limit." };
    return { results: response.results, image };
  } catch {
    return {
      error: "The engine could not complete the query. No changes saved.",
    };
  }
}

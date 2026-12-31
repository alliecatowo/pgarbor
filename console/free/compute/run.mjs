// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { instance } from "../.wrangler/engine/instance.mjs";
export function probe(module) {
  const result = JSON.parse(instance(module).exec("SELECT 6 * 7"));
  return result.ok && result.results[0].rows[0][0] === "42";
}
// Opening the editor should still work if the catalog is too large or
// unsupported. Never inspect a different branch as a fallback.
function readCatalog(db, branch) {
  try {
    if (!JSON.parse(db.switch_branch(branch)).ok) return undefined;
    const raw = db.exec(`SELECT table_name,column_name,data_type,is_nullable
      FROM information_schema.columns WHERE table_schema='public'
      ORDER BY table_name,ordinal_position LIMIT 513`);
    if (raw.length > 131072) return undefined;
    const reply = JSON.parse(raw);
    if (!reply.ok) return undefined;
    const entries = reply.results[0].rows;
    return {
      branch,
      entries: entries.slice(0, 512),
      limited: entries.length > 512,
    };
  } catch {
    return undefined;
  }
}

export function run(module, bytes, branch, sql, save, change, files, params) {
  try {
    const db = instance(module);
    const branches = db.open_image(new Uint8Array(bytes));
    if (params !== undefined && (change || files || !sql))
      return { error: "Send one SQL statement with parameters." };
    if (!sql && !change && !files)
      return {
        branches,
        directory: JSON.parse(db.branch_directory()),
        catalog: branches.includes(branch)
          ? readCatalog(db, branch)
          : undefined,
      };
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
        case "rewind": {
          // branch_undo also accepts branch names, timestamps and LSNs.
          // Only an exact local snapshot may be the target here.
          const source = JSON.parse(db.branch_directory()).find(
            (b) => b.name === branch,
          );
          if (
            branch === "main" ||
            !/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(change.label) ||
            !source?.snapshots.some(
              (p) => p.label === change.label && p.sequence === change.sequence,
            )
          )
            return {
              error:
                "Snapshot unavailable. Reopen Cloud SQL and check the branch.",
            };
          raw = db.branch_undo(branch, change.label, change.name);
          break;
        }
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
      if (
        change.kind === "rewind" &&
        (result.backup !== change.name ||
          !directory.some((b) => b.name === change.name))
      )
        return {
          error: "Could not verify the backup branch. No changes saved.",
        };
      const image = db.save_image();
      if (image.byteLength > 1048576)
        return { error: "This change exceeds the 1 MiB project limit." };
      return {
        image,
        directory,
        branches: directory.map((b) => b.name),
        catalog: readCatalog(
          db,
          change.kind === "snapshot" || change.kind === "rewind"
            ? branch
            : change.name,
        ),
      };
    }
    if (branch !== "main" && !JSON.parse(db.switch_branch(branch)).ok)
      return { error: "Could not open this branch." };
    const steps = [];
    let count = 0,
      response;
    for (const [index, script] of (files ?? [sql]).entries()) {
      const fail = (message) => ({
        error: (files ? "File " + (index + 1) + " · " : "") + message,
      });
      const raw =
        params === undefined ? db.exec(script) : db.exec_params(script, params);
      if (raw.length > 262144)
        return fail("Result too large. Select fewer columns or add LIMIT.");
      response = JSON.parse(raw);
      if (!response.ok)
        return fail(response.error.sqlstate + " · " + response.error.message);
      if (db.transaction_status() !== "I")
        return fail(
          "Finish the transaction within " +
            (files ? "this file." : "one request."),
        );
      count += response.results.length;
      if (count > 16) return fail("Run up to 16 statements at a time.");
      if (files) {
        if (!response.results.some((r) => r.tag))
          return fail("No statements found.");
        steps.push(response.results.map((r) => r.tag));
      }
    }
    for (const result of response.results) {
      result.total = result.rows.length;
      result.rows = result.rows.slice(0, 100);
    }
    const image = save ? db.save_image() : null;
    if (image && image.byteLength > 1048576)
      return { error: "This change exceeds the 1 MiB project limit." };
    return files ? { steps, image } : { results: response.results, image };
  } catch {
    return {
      error: "The engine could not complete the query. No changes saved.",
    };
  }
}

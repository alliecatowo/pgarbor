// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { unlock } from "./age-files.ts";
import { validLibrary } from "./query-library.mjs";

export const format = "pgarbor-saved-queries-v1";
export type Entry = { title: string; statement: string };
export async function readArchive(backup: File, key: File): Promise<Entry[]> {
  if (!backup.size || backup.size > 1048576)
    throw Error("Choose an encrypted query library up to 1 MiB.");
  const file = await unlock(backup, key);
  try {
    const value = JSON.parse(
      new TextDecoder("utf-8", { fatal: true }).decode(
        await file.arrayBuffer(),
      ),
    );
    if (value?.format !== format || !validLibrary(value.queries)) throw Error();
    return value.queries.map(({ title, statement }: Entry) => ({
      title: title.trim(),
      statement,
    }));
  } catch {
    throw Error(
      "Choose a valid PGArbor query library. Database backups open separately.",
    );
  }
}

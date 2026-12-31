// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export type Manifest = { revision: string; received: string; sha256: string };
export type Confirmation = {
  revision: number;
  digest: string;
  checked: number;
};
export async function readManifest(file: File): Promise<Manifest> {
  if (!file.size || file.size > 4096)
    throw Error("Choose a nonempty manifest.json up to 4 KiB.");
  try {
    const value = JSON.parse(await file.text());
    if (
      value.version !== 1 ||
      value.file !== "project.pga.age" ||
      typeof value.revision !== "string" ||
      !/^[1-9]\d*$/.test(value.revision) ||
      !Number.isSafeInteger(Number(value.revision)) ||
      typeof value.received !== "string" ||
      new Date(value.received).toISOString() !== value.received ||
      typeof value.sha256 !== "string" ||
      !/^[a-f0-9]{64}$/.test(value.sha256)
    )
      throw Error();
    return {
      revision: value.revision,
      received: value.received,
      sha256: value.sha256,
    };
  } catch {
    throw Error(
      "Invalid backup manifest. Extract manifest.json from the same GitHub artifact.",
    );
  }
}

// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export function download(name: string, blob: Blob) {
  const a = document.createElement("a");
  a.href = URL.createObjectURL(blob);
  a.download = name;
  a.click();
  setTimeout(() => URL.revokeObjectURL(a.href), 5000);
}

export async function unlock(file: File, key: File) {
  if (!key.size || key.size > 16384)
    throw Error("Choose a single age identity file up to 16 KiB.");
  const { Decrypter } = await import("age-encryption");
  try {
    const identities = (await key.text())
      .split(/\r?\n/)
      .map((line) => line.trim())
      .filter((line) => line && !line.startsWith("#"));
    if (identities.length !== 1 || !identities[0].startsWith("AGE-SECRET-KEY-"))
      throw Error();
    const reader = new Decrypter();
    reader.addIdentity(identities[0]);
    const bytes = await reader.decrypt(
      new Uint8Array(await file.arrayBuffer()),
    );
    return new File([new Uint8Array(bytes)], file.name);
  } catch {
    throw Error("Cannot unlock backup. Check the age key and file integrity.");
  }
}

export async function newKey() {
  const age = await import("age-encryption");
  const key = await age.generateIdentity();
  const address = await age.identityToRecipient(key);
  download(
    "pgarbor-" + crypto.randomUUID().slice(0, 8) + ".key",
    new Blob(["# public key: " + address + "\n" + key + "\n"], {
      type: "text/plain",
    }),
  );
  return address;
}
export async function encryptor(recipient: string) {
  const { Encrypter } = await import("age-encryption");
  const writer = new Encrypter();
  try {
    if (!recipient.startsWith("age1")) throw Error();
    writer.addRecipient(recipient);
  } catch {
    throw Error("Enter a valid public age recipient beginning with age1.");
  }
  return writer;
}

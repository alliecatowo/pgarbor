// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export type ReviewOrigin = {
  pins: {
    repository: string;
    number: number;
    sha: string;
    migration?: { path: string; sqlSha256: string };
  }[];

  snapshotSha256: string;
  attachmentSha256: string | null;
  migration?: string;
};
export async function digest(input: ArrayBuffer) {
  const bytes = await crypto.subtle.digest("SHA-256", input);
  return Array.from(new Uint8Array(bytes), (v) =>
    v.toString(16).padStart(2, "0"),
  ).join("");
}

export function PinLinks({ pins }: { pins: ReviewOrigin["pins"] }) {
  return (
    <>
      {pins.map(({ repository, number, sha }) => (
        <div
          key={repository + "#" + number}
          className="flex flex-wrap items-center gap-2"
        >
          <a
            className="break-all underline"
            href={"https://github.com/" + repository + "/pull/" + number}
            target="_blank"
            rel="noreferrer"
          >
            {repository}#{number}
          </a>
          <a
            className="font-mono text-xs bg-muted px-2 rounded"
            href={"https://github.com/" + repository + "/commit/" + sha}
            title={sha}
            target="_blank"
            rel="noreferrer"
          >
            {sha.slice(0, 8)}
          </a>
        </div>
      ))}
    </>
  );
}
export function reportOrigin(origin: ReviewOrigin, sqlSha256: string) {
  const { snapshotSha256, attachmentSha256 } = origin;
  return {
    pins: origin.pins.map(({ repository, number, sha, migration }) => ({
      repository,
      number,
      sha,
      migration: migration && {
        path: migration.path,
        sqlSha256: migration.sqlSha256,
      },
    })),
    snapshotSha256,
    attachmentSha256,
    testedSqlMatchesAttachment:
      attachmentSha256 === null ? null : attachmentSha256 === sqlSha256,
  };
}

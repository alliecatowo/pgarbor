// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { ReviewOrigin } from "./review-origin";

// Never fetch or forward a pasted URL. Only send approved repo#number pairs.
export function parsePulls(text: string, repositories: string[]) {
  const pulls: string[] = [];
  if (text.length > 8192)
    return { pulls, error: "Use shorter PR links or owner/repo#number." };
  const tokens = text.split(/[\s,]+/).filter(Boolean);
  if (tokens.length > 5)
    return { pulls, error: "Choose at most five pull requests." };
  for (const token of tokens) {
    const match =
      /^https:\/\/github\.com\/([-a-z0-9]+\/[a-z0-9_.-]+)\/pull\/([1-9]\d{0,8})(?:\/(?:files|commits|checks)?)?(?:[?#].*)?$/i.exec(
        token,
      ) ?? /^([-a-z0-9]+\/[a-z0-9_.-]+)#([1-9]\d{0,8})$/i.exec(token);
    const item = "Entry " + (pulls.length + 1);
    if (!match)
      return {
        pulls,
        error: item + " needs a GitHub PR link or owner/repo#number.",
      };
    const repo = match[1].toLowerCase();
    if (!repositories.includes(repo))
      return {
        pulls,
        error: item + " is outside your team's approved repositories.",
      };
    const ref = repo + "#" + match[2];
    if (pulls.includes(ref))
      return { pulls, error: "Remove the duplicate " + ref + "." };
    pulls.push(ref);
  }
  return { pulls, error: "" };
}

export function reviewMarkdown(
  url: string,
  review: {
    pins: ReviewOrigin["pins"];
    expires: string;
    scriptBytes: number | null;
  },
) {
  return [
    "[Open private PGArbor review](" +
      url +
      ") · Expires " +
      new Date(review.expires).toISOString(),
    "",
    ...review.pins.map(({ repository, number, sha }) => {
      const base = "https://github.com/" + repository;
      return (
        "- [" +
        repository +
        "#" +
        number +
        "](" +
        base +
        "/pull/" +
        number +
        ") · [" +
        sha.slice(0, 8) +
        "](" +
        base +
        "/commit/" +
        sha +
        ")"
      );
    }),
    "",
    "Requires team export access. Changed or closed PRs invalidate the link.",
    ...(review.scriptBytes
      ? [
          review.pins.some((pin) => pin.migration)
            ? "SQL matched a pinned file at creation."
            : "Attached SQL is unverified.",
          "Inspect the SQL before testing on a copy.",
        ]
      : []),
  ].join("\n");
}

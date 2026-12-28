// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Preview } from "../components/cloud-previews";
import type { Review } from "../components/preview-reviews";

export function checkCommand(p: Preview) {
  return `gh workflow run pgarbor-check.yml --repo ${p.repository} --ref main -f connection=${p.check_connection} -f number=${p.name.slice(3)} -f preview=${p.id} -f revision=${p.revision}`;
}

// Display guidance only. The gateway checks the receipt and active decisions again.
export function approvalCheck(p: Preview, reviews: Review[]) {
  if (!p.check_connection || !p.repository) return;
  const receipt = p.receipt;
  const first = receipt?.files[0];
  if (
    !receipt ||
    receipt.branch !== "main" ||
    !first?.repository ||
    !/^[a-f0-9]{40}$/.test(first.commit) ||
    receipt.files.some(
      (f) =>
        !f.repository ||
        f.repository !== p.repository ||
        "pr-" + f.pr !== p.name ||
        f.commit !== first.commit,
    )
  )
    return {
      message:
        "Save a migration on main using only files imported from one commit of this PR.",
    };
  const active = reviews.filter(
    (r) => r.preview === p.id && r.revision === p.revision,
  );
  const count = active.filter((r) => r.decision === "approved").length;
  if (!active.some((r) => r.receipt))
    return {
      message: "Share the migration receipt with at least one reviewer.",
    };
  if (count !== active.length)
    return {
      message:
        count +
        " of " +
        active.length +
        " approved. Resolve all active reviews and refresh.",
    };
  return {
    message: count + " approved · main · " + first.commit.slice(0, 10),
    command: checkCommand(p) + " -f approved_head=" + first.commit,
  };
}

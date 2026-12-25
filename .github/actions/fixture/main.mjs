import { appendFile, readFile } from "node:fs/promises";
import { checkout, revision } from "./client.mjs";

const env = process.env;
try {
  if (env.GITHUB_REF !== "refs/heads/main") throw Error("Expected main");
  const sha = revision(
    env.GITHUB_EVENT_NAME,
    JSON.parse(await readFile(env.GITHUB_EVENT_PATH, "utf8")),
    env.GITHUB_REPOSITORY,
    env.GITHUB_SHA,
  );
  const { database, branch, folder } = await checkout(
    env.INPUT_ENDPOINT,
    sha,
    env.RUNNER_TEMP,
  );
  await appendFile(env.GITHUB_STATE, "folder=" + folder + "\n");
  await appendFile(
    env.GITHUB_OUTPUT,
    "database=" + database + "\nbranch=" + branch + "\nrevision=" + sha + "\n",
  );
} catch {
  console.error(
    "Could not prepare PGArbor fixture. Check workflow eligibility, CLI installation and the team grant. Rerun the job for a new attempt.",
  );
  process.exitCode = 1;
}

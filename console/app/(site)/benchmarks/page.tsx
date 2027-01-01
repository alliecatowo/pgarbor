// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
import { Snippet } from "../interactions";
import { Bench } from "./bench";

export const metadata = {
  title: "Browser and native benchmarks",
  description:
    "Run six verified SQL measurements with PGArbor WebAssembly, export the raw samples and reproduce a native startup benchmark.",
  alternates: { canonical: "/benchmarks/" },
};
export default function Benchmarks() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Benchmarks</p>
        <h1>
          How fast is a query <em>on your device?</em>
        </h1>
        <p className="lede">
          Grow an orders table from 100 to 1,000 rows. See how a single lookup,
          a sum and a filtered count respond to ten times the data. Everything
          runs in a fresh browser worker using PGArbor WebAssembly.
        </p>
        <Bench />
        <section className="chapter-copy">
          <h2>How to read the numbers</h2>
          <div>
            <p>
              Each sample is the elapsed time for five consecutive SQL calls
              divided by five. We warm up with four batches, then record 30
              batches per query at each size. The median averages the two middle
              samples. P95 is the 29th fastest of 30. Both describe batch
              averages.
            </p>
            <p>
              Timing includes SQL parsing, execution and returning result text.
              Engine download, setup, JSON parsing and correctness checks happen
              outside the timer. We check all 1,020 answers. A mismatch discards
              the run.
            </p>
            <p>
              The smaller table runs first. Browser scheduling, timer precision,
              caching and WebAssembly optimization can all affect results. Keep
              the tab visible, repeat runs and compare the same browser and
              device. A zero can mean the timer could not resolve the interval.
            </p>
            <p>
              The report includes SQL, samples and a SHA-256 fingerprint of the
              engine. It stays on your device. These measurements cover local
              reads only. Cloud latency, disk durability and concurrent
              workloads require separate tests.
            </p>
            <a href="/runtime/benchmark.js">Inspect the benchmark source ↗</a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Measure native startup</h2>
          <div>
            <p>
              From a PGArbor checkout with the{" "}
              <Link href="/contribute/">development tools</Link> and harness
              dependencies installed, build the release CLI and time three fresh
              databases from initialization through the first successful
              connection check.
            </p>
            <Snippet
              language="bash"
              text={
                'mise run bench -- --only init_and_ready --runs 3 --json "$PWD/startup.json"'
              }
            />
            <p>
              The JSON includes machine details. Review it before sharing.
              Compare startup times across native builds separately from the
              browser query timings.
            </p>
            <a href={repo + "/blob/main/scripts/bench_vs_pg.py"}>
              Explore the native suite ↗
            </a>
          </div>
        </section>
      </div>
    </Frame>
  );
}

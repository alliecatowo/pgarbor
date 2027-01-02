// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { Frame } from "../frame";
import { Course } from "./course";

export const metadata = {
  title: "SQL academy · Interactive PGArbor lessons",
  description:
    "Practice filters, joins, revenue reports and a price change on disposable database branches in your browser.",
  alternates: { canonical: "/learn/" },
};
export default function Learn() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">SQL academy · Festival box office</p>
        <h1>
          Learn SQL on <em>a branch.</em>
        </h1>
        <p className="lede">
          Find the busiest shows, tally ticket revenue and test a price change.
          Every run gets a fresh copy of the festival database in your browser.
        </p>
        <Course />
      </div>
    </Frame>
  );
}

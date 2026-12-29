// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { GitBranch, ArrowUpRight } from "lucide-react";
import { sqlPath } from "@/lib/sql-link";
const dollars = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  maximumFractionDigits: 0,
});
export function Prices() {
  const [delta, change] = useState(5);
  const total = (d: number) => 720 * (35 + d) + 1055 * (45 + d);
  const sql =
    "SELECT SUM(s.tickets * (sh.price + " +
    delta +
    ")) AS projected_sales\nFROM shows sh JOIN sales s ON sh.id = s.show_id\nWHERE sh.stage_id = 1;";
  return (
    <div className="price-model">
      <div className="model-title">
        Canopy stage <span>1,775 tickets</span>
      </div>
      <div className="model-row">
        <span>
          <GitBranch size={16} />
          main
        </span>
        <strong>{dollars.format(total(0))}</strong>
      </div>
      <div className="model-row">
        <span>
          <GitBranch size={16} />
          preview
        </span>
        <strong>{dollars.format(total(delta))}</strong>
      </div>
      <label>
        Ticket price change{" "}
        <output>
          {delta > 0 ? "+" : ""}
          {dollars.format(delta)}
        </output>
        <input
          type="range"
          min={-10}
          max={15}
          value={delta}
          aria-label="Ticket price change"
          onChange={(e) => change(Number(e.target.value))}
        />
      </label>
      <p>
        Assuming the same sales volume, the preview projects{" "}
        <b>
          {dollars.format(Math.abs(total(delta) - total(0)))}{" "}
          {delta < 0 ? "less" : delta === 0 ? "difference" : "more"}
        </b>{" "}
        in ticket revenue.
      </p>
      <a href={sqlPath(sql)}>
        Check the math in SQL <ArrowUpRight size={17} />
      </a>
    </div>
  );
}

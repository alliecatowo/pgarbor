// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import Link from "next/link";
import { useState } from "react";
import {
  ArrowUpRight,
  Terminal,
  GitBranch,
  Cloud,
  Users,
  Database,
  ShieldCheck,
  Activity,
  Code,
  Workflow,
  Boxes,
  Webhook,
  ChartLine,
} from "lucide-react";
const symbols = {
  Terminal,
  GitBranch,
  Cloud,
  Users,
  Database,
  ShieldCheck,
  Activity,
  Code,
  Workflow,
  Boxes,
  Webhook,
  ChartLine,
};
type Item = readonly [string, keyof typeof symbols, string, string, string];
export default function Directory({
  items,
  label,
}: {
  items: Item[];
  label: string;
}) {
  const [selected, select] = useState("All");
  return (
    <>
      <div className="directory-controls" role="group" aria-label={label}>
        {["All", ...new Set(items.map((i) => i[0]))].map((group) => (
          <button
            key={group}
            aria-pressed={group === selected}
            onClick={() => select(group)}
          >
            {group}
          </button>
        ))}
      </div>
      <div className="directory">
        {items
          .filter((i) => selected === "All" || i[0] === selected)
          .map(([group, symbol, name, desc, path]) => {
            const Icon = symbols[symbol];
            return (
              <Link key={name} href={path} prefetch={false}>
                <span>
                  <Icon size={22} />
                  {group}
                  <ArrowUpRight size={17} />
                </span>
                <h2>{name}</h2>
                <p>{desc}</p>
              </Link>
            );
          })}
      </div>
    </>
  );
}

// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import Link from "next/link";
import {
  Compass,
  Map,
  ChevronDown,
  CodeXml,
  Cloud,
  Building2,
  GitPullRequest,
  Users,
  Trees,
  Layers,
  Database,
  Workflow,
  Cable,
  ShieldCheck,
  LifeBuoy,
  History,
} from "lucide-react";
import {
  DropdownMenu,
  DropdownMenuContent,
  DropdownMenuItem,
  DropdownMenuTrigger,
} from "@/components/ui/dropdown-menu";
export function ProductMenu() {
  return (
    <DropdownMenu>
      <DropdownMenuTrigger className="flex items-center gap-1">
        Product <ChevronDown size={13} />
      </DropdownMenuTrigger>
      <DropdownMenuContent className="w-60 p-2" sideOffset={10}>
        {(
          [
            [Trees, "What is PGArbor?", "what-is-pgarbor"],
            [Compass, "Why PGArbor?", "why"],
            [Layers, "Features", "features"],
            [Cloud, "Cloud", "cloud"],
            [GitPullRequest, "Database previews", "previews"],
            [Users, "Teams", "teams"],
            [Building2, "Enterprise", "enterprise"],
            [Database, "Starter databases", "templates"],
            [Workflow, "Use cases", "use-cases"],
            [Cable, "Integrations", "integrations"],
            [Compass, "SQL academy", "learn"],
            [CodeXml, "Developer hub", "developers"],
            [CodeXml, "API reference", "reference"],
            [ShieldCheck, "Trust center", "trust"],
            [History, "Changelog", "changelog"],
            [Map, "Roadmap", "roadmap"],
            [LifeBuoy, "Support", "support"],
          ] as const
        ).map(([Icon, title, slug]) => (
          <DropdownMenuItem
            key={slug}
            className="cursor-pointer gap-3 px-3 py-2.5 text-emerald-950"
            render={<Link href={"/" + slug + "/"} prefetch={false} />}
          >
            <Icon className="text-emerald-700" />
            {title}
          </DropdownMenuItem>
        ))}
      </DropdownMenuContent>
    </DropdownMenu>
  );
}

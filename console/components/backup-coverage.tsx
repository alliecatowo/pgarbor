// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import {
  ChevronDown,
  ShieldCheck,
  ShieldAlert,
  ShieldQuestion,
} from "lucide-react";
import type { Coverage } from "@/lib/coverage";
import type { Project } from "./projects";

function timestamp(ms: number) {
  return new Date(ms).toISOString().slice(0, 16).replace("T", " ") + " UTC";
}
export function BackupCoverage({
  report,
  ready,
}: {
  report: Coverage;
  ready: Project[];
}) {
  if (!ready.length) return null;
  if (report.state === "unknown")
    return (
      <div
        role="status"
        className="mb-3 flex items-center gap-2 rounded-lg border p-3 text-xs text-muted-foreground"
      >
        <ShieldQuestion size={16} className="shrink-0" />
        Backup coverage unavailable. Ask your operator for a verified archive.
      </div>
    );
  const failed = report.state === "failed";
  const complete =
    report.included.length === ready.length && report.state === "verified";
  const Icon = complete ? ShieldCheck : ShieldAlert;
  const label = failed
    ? "Backup check failed"
    : report.state === "overdue"
      ? "Backup overdue"
      : complete
        ? "Backup verified"
        : "Partial backup";
  return (
    <details className="group/backup mb-3 rounded-xl border bg-muted/20 text-xs">
      <summary className="flex cursor-pointer list-none flex-wrap items-center gap-2 p-3 [&::-webkit-details-marker]:hidden">
        <Icon
          size={17}
          className={complete ? "text-emerald-600" : "text-amber-600"}
        />
        <span className="font-semibold">{label}</span>
        <span className="ml-auto text-muted-foreground tabular-nums">
          {report.included.length} of {ready.length} included
        </span>
        <ChevronDown size={14} className="group-open/backup:rotate-180" />
      </summary>
      <div className="space-y-3 px-3 pb-3">
        <dl className="grid gap-2 border-t pt-3 sm:grid-cols-2">
          <div>
            <dt className="text-muted-foreground">Archive started</dt>
            <dd>{timestamp(report.started)}</dd>
          </div>
          <div>
            <dt className="text-muted-foreground">Last check</dt>
            <dd>{timestamp(report.checked)}</dd>
          </div>
        </dl>
        {report.restore && (
          <div className="rounded-lg border bg-background p-3">
            <div className="font-medium">Restore tested</div>
            <p className="mt-1 text-muted-foreground">
              Operator recorded a successful restore of the included files.
              Started {timestamp(report.restore.started)} ·{" "}
              {(report.restore.elapsedMs / 1000).toFixed(1)} seconds for the
              archive.
            </p>
          </div>
        )}
        <ul className="space-y-1">
          {ready.map((project) => {
            const included = report.included.includes(project.id);
            return (
              <li
                key={project.id}
                className="flex items-center justify-between gap-2"
              >
                <span className="min-w-0 break-all font-medium">
                  {project.name}
                </span>
                <span className="shrink-0 text-muted-foreground">
                  {!included
                    ? "Outside archive"
                    : failed
                      ? "Check failed"
                      : "Included"}
                </span>
              </li>
            );
          })}
        </ul>
        <p className="leading-relaxed text-muted-foreground">
          {failed
            ? "Ask your operator to check the stored archive before relying on it."
            : report.state === "overdue"
              ? "This archive is older than the backup policy allows. Ask your operator to run a new backup."
              : report.restore
                ? "The archive matched its checksum. Recovery covers project files. Sign-in and permissions require separate recovery."
                : "The encrypted archive matched its upload checksum. Recovery requires a separate restore test."}
        </p>
      </div>
    </details>
  );
}

// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Recovery from "@/components/local-recovery";
export const metadata = { title: "Check a backup" };
export default function RecoveryPage() {
  return (
    <main className="mx-auto grid max-w-2xl gap-6 px-4 py-12">
      <a href="/console" className="text-sm font-semibold">
        ← PGArbor Console
      </a>
      <header>
        <h1 className="text-3xl font-semibold tracking-tight">
          Check a backup
        </h1>
        <p className="mt-3 text-sm text-muted-foreground">
          Recover saved SQL, inspect a database or use both together. Open
          trusted backups up to 1 MiB each. Files and keys stay in this tab
          unless you download a copy. No account required.
        </p>
      </header>
      <Recovery />
      <p className="text-sm text-muted-foreground">
        To restore a database to the cloud,{" "}
        <a className="underline" href="/console">
          sign in
        </a>{" "}
        with an empty project slot and choose <b>Restore from backup</b>. You’ll
        select the file again. For saved queries, use Cloud SQL → Saved queries
        → Back up or restore queries.
      </p>
    </main>
  );
}

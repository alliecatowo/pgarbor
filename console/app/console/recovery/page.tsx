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
          Open a trusted PGArbor backup up to 1 MiB, inspect its branches and
          query your data. Your file, recovery key and SQL stay in this tab. No
          account required.
        </p>
      </header>
      <Recovery />
      <p className="text-sm text-muted-foreground">
        To restore to the cloud,{" "}
        <a className="underline" href="/console">
          sign in
        </a>{" "}
        with an empty project slot and choose <b>Restore from backup</b>. You’ll
        select the file again.
      </p>
    </main>
  );
}

"use client";
import { useEffect, useState } from "react";
import Link from "next/link";
import { Search, Copy, Check } from "lucide-react";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogTitle,
  DialogTrigger,
  DialogDescription,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
type Hit = { title: string; path: string; excerpt: string };
export function SearchDocs() {
  const [open, setOpen] = useState(false);
  const [term, setTerm] = useState("");
  const [data, show] = useState<{
    term: string;
    hits: Hit[];
    failed?: boolean;
  }>();
  useEffect(() => {
    function onKey(e: KeyboardEvent) {
      if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === "k") {
        e.preventDefault();
        setOpen(true);
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);
  useEffect(() => {
    if (!open) return;
    const controller = new AbortController();
    const timer = setTimeout(
      () =>
        fetch("/api/search?q=" + encodeURIComponent(term), {
          signal: controller.signal,
        })
          .then((r) => r.json())
          .then((hits) => show({ hits, term }))
          .catch(() => {
            if (!controller.signal.aborted)
              show({ term, hits: [], failed: true });
          }),
      120,
    );
    return () => {
      clearTimeout(timer);
      controller.abort();
    };
  }, [term, open]);
  return (
    <Dialog open={open} onOpenChange={setOpen}>
      <DialogTrigger
        render={
          <Button
            variant="outline"
            aria-label="Search docs"
            className="finder"
          />
        }
      >
        <Search />
        <span>Search docs</span>
        <kbd>⌘K</kbd>
      </DialogTrigger>
      <DialogContent className="sm:max-w-xl">
        <DialogTitle>Search docs</DialogTitle>
        <DialogDescription>
          Find a command, workflow or integration.
        </DialogDescription>
        <Input
          autoFocus
          aria-label="Search the guides"
          placeholder="Try branching or Keycloak"
          value={term}
          onChange={(e) => setTerm(e.target.value)}
        />
        <div className="max-h-[50dvh] overflow-auto" aria-live="polite">
          {data?.term !== term
            ? "Searching…"
            : data.failed
              ? "Search unavailable."
              : data.hits.length
                ? data.hits.map((h) => (
                    <Link
                      onClick={() => setOpen(false)}
                      className="block rounded-lg p-3 hover:bg-muted focus:bg-muted"
                      key={h.path}
                      href={h.path}
                    >
                      <b>{h.title}</b>
                      <p className="mt-1 text-xs text-muted-foreground">
                        {h.excerpt}
                      </p>
                    </Link>
                  ))
                : "No guides found."}
        </div>
      </DialogContent>
    </Dialog>
  );
}
export function Snippet({
  text,
  demo,
  language,
  highlighted,
}: {
  text: string;
  demo?: string;
  language?: string;
  highlighted?: string;
}) {
  const [label, setLabel] = useState("Copy");
  return (
    <div className="snippet">
      {language === "csv" ? (
        <a
          download="orders.csv"
          href={
            "data:text/csv;charset=utf-8," + encodeURIComponent(text + "\n")
          }
        >
          Download CSV
        </a>
      ) : demo ? (
        <a href={demo}>Open in playground</a>
      ) : (
        language && (
          <span className="code-lang">
            {language === "sh"
              ? "Shell"
              : language === "text"
                ? "Output"
                : language}
          </span>
        )
      )}
      <pre>
        {highlighted ? (
          <code
            className={"language-" + language}
            dangerouslySetInnerHTML={{ __html: highlighted }}
          />
        ) : (
          <code>{text}</code>
        )}
      </pre>
      <Button
        aria-label="Copy code"
        variant="ghost"
        size="sm"
        onClick={async () => {
          try {
            await navigator.clipboard.writeText(text);
            setLabel("Copied");
          } catch {
            setLabel("Select text");
          }
          setTimeout(() => setLabel("Copy"), 2000);
        }}
      >
        {label === "Copied" ? <Check /> : <Copy />}
        {label}
      </Button>
    </div>
  );
}

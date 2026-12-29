// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import Link from "next/link";
import { useEffect, useRef, useState } from "react";
import {
  ChevronRight,
  ListTree,
  List,
  BookOpen,
  Terminal,
  Cloud,
  Library,
  ArrowUp,
} from "lucide-react";
import { Dialog, DialogContent, DialogTitle } from "@/components/ui/dialog";

type Heading = { title: string; id: string; level: number };
type Page = { slug: string; title: string; path: string; headings: Heading[] };
const icons = [BookOpen, Terminal, Cloud, Library];

function Chapter({
  page,
  current,
  active,
}: {
  page: Page;
  current: boolean;
  active: string;
}) {
  const [expanded, set] = useState(current);
  return (
    <div className="chapter">
      <div className="chapter-line">
        <Link
          prefetch={false}
          href={page.path}
          aria-current={current ? "page" : undefined}
        >
          {page.title}
        </Link>
        {page.headings.length > 0 && (
          <button
            type="button"
            aria-label={page.title + " sections"}
            aria-expanded={expanded}
            onClick={() => set(!expanded)}
          >
            <ChevronRight size={15} />
          </button>
        )}
      </div>
      {expanded && (
        <div className="chapter-sections">
          {page.headings.map((h) => (
            <a
              key={h.id}
              href={(current ? "" : page.path) + "#" + h.id}
              style={{ paddingLeft: 12 + Math.min(3, h.level - 2) * 12 }}
              aria-current={current && active === h.id ? "location" : undefined}
            >
              {h.title}
            </a>
          ))}
        </div>
      )}
    </div>
  );
}

function Rail({
  outline,
  children,
}: {
  outline: boolean;
  children: React.ReactNode;
}) {
  const rail = useRef<HTMLElement>(null);
  useEffect(() => {
    const node = rail.current;
    if (!node) return;
    function follow() {
      if (
        !node ||
        (!node.closest(".guide-menu") && node.matches(":hover, :focus-within"))
      )
        return;
      const target = node.querySelector(
        outline ? '[aria-current="location"]' : '[aria-current="page"]',
      );
      if (!target) return;
      const box = target.getBoundingClientRect(),
        bounds = node.getBoundingClientRect();
      if (box.top < bounds.top + 8 || box.bottom > bounds.bottom - 8)
        node.scrollTop += box.top - bounds.top - node.clientHeight / 3;
    }
    follow();
    const observer = new MutationObserver(follow);
    observer.observe(node, {
      subtree: true,
      attributes: true,
      attributeFilter: ["aria-current"],
    });
    return () => observer.disconnect();
  }, [outline]);
  return (
    <nav
      ref={rail}
      aria-label={outline ? "On this page" : "Documentation"}
      className={outline ? "guide-outline" : "guide-tree"}
    >
      {children}
    </nav>
  );
}

export default function Navigation({
  groups,
  slug,
}: {
  groups: { name: string; pages: Page[] }[];
  slug: string;
}) {
  const [panel, show] = useState<"tree" | "outline" | null>(null);
  const [active, mark] = useState("");
  const current = groups.flatMap((g) => g.pages).find((p) => p.slug === slug)!;
  useEffect(() => {
    const nodes = current.headings
      .map((h) => document.getElementById(h.id))
      .filter((n) => n !== null);
    let frame = 0;
    function observe() {
      frame = 0;
      const edge = window.innerWidth > 1000 ? 140 : 85;
      const last =
        window.innerHeight + window.scrollY >=
        document.documentElement.scrollHeight - 2;
      const heading = last
        ? nodes.at(-1)
        : nodes.filter((n) => n.getBoundingClientRect().top <= edge).at(-1);
      mark(heading?.id ?? "");
    }
    function schedule() {
      if (!frame) frame = requestAnimationFrame(observe);
    }
    observe();
    window.addEventListener("scroll", schedule, { passive: true });
    window.addEventListener("resize", schedule);
    window.addEventListener("hashchange", schedule);
    return () => {
      cancelAnimationFrame(frame);
      window.removeEventListener("scroll", schedule);
      window.removeEventListener("resize", schedule);
      window.removeEventListener("hashchange", schedule);
    };
  }, [current]);
  const tree = (
    <Rail outline={false}>
      {groups.map(({ name, pages }, i) => {
        const Icon = icons[i] ?? Library;
        return (
          <section key={name}>
            <h2>
              <Icon size={16} />
              {name}
            </h2>
            {pages.map((p) => (
              <Chapter
                key={p.slug}
                page={p}
                current={p.slug === slug}
                active={active}
              />
            ))}
          </section>
        );
      })}
    </Rail>
  );
  const outline = (
    <Rail outline>
      <div className="outline-label">
        <List size={16} />
        On this page
      </div>
      {current.headings.map((h) => (
        <a
          href={"#" + h.id}
          key={h.id}
          style={{ paddingLeft: 13 + Math.min(3, h.level - 2) * 12 }}
          aria-current={active === h.id ? "location" : undefined}
        >
          {h.title}
        </a>
      ))}
      <a className="guide-top" href="#guide-top">
        <ArrowUp size={14} />
        Back to top
      </a>
    </Rail>
  );
  return (
    <>
      <div className="guide-bar">
        <button type="button" onClick={() => show("tree")}>
          <ListTree size={17} />
          All docs
        </button>
        <button type="button" onClick={() => show("outline")}>
          <List size={17} />
          On this page
        </button>
      </div>
      <aside className="guide-left">{tree}</aside>
      <aside className="guide-right">{outline}</aside>
      <Dialog
        open={!!panel}
        onOpenChange={(v) => {
          if (!v) show(null);
        }}
      >
        <DialogContent
          className="guide-menu"
          style={{ translate: "none" }}
          initialFocus={() =>
            document.querySelector<HTMLElement>(
              ".guide-menu a[aria-current]",
            ) ?? true
          }
          finalFocus={false}
        >
          <DialogTitle>
            {panel === "tree" ? "Documentation" : "On this page"}
          </DialogTitle>
          <div
            onClick={(e) => {
              if ((e.target as Element).closest("a")) show(null);
            }}
          >
            {panel === "tree" ? tree : outline}
          </div>
        </DialogContent>
      </Dialog>
    </>
  );
}

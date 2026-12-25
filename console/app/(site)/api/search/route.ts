import docs from "@/docs.json";
export function GET(request: Request) {
  const term = (new URL(request.url).searchParams.get("q") || "")
    .trim()
    .toLowerCase()
    .slice(0, 80);
  const matches = docs.flatMap(({ title, path, body }) => {
    const text = body
      .replace(/\]\([^)]+\)/g, "]")
      .replace(/[`#*\[\]]/g, "")
      .replace(/\s+/g, " ");
    const index = text.toLowerCase().indexOf(term);
    const titleHit = title.toLowerCase().includes(term);
    if (index < 0 && !titleHit) return [];
    const start = Math.max(0, index - 42);
    return [
      {
        path,
        title,
        rank: titleHit ? 0 : 1,
        excerpt: (start ? "…" : "") + text.slice(start, start + 145) + "…",
      },
    ];
  });
  return Response.json(
    matches.sort((a, b) => a.rank - b.rank),
    { headers: { "Cache-Control": "private, no-store" } },
  );
}

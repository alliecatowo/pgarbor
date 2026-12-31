import docs from "@/docs.json";
export default function sitemap() {
  return [
    "/",
    "/what-is-pgarbor/",
    "/why/",
    "/features/",
    "/cloud/",
    "/previews/",
    "/teams/",
    "/enterprise/",
    "/templates/",
    "/use-cases/",
    "/integrations/",
    "/trust/",
    "/trust/data/",
    "/trust/deletion/",
    "/changelog/",
    "/roadmap/",
    "/reference/",
    "/status/",
    "/support/",
    "/install/",
    "/compatibility",
    "/pricing/",
    "/demo/",
    ...docs.map((d) => d.path),
  ].map((path) => ({ url: "https://pgarbor.vercel.app" + path }));
}

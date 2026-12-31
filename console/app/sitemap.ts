import docs from "@/docs.json";
export default function sitemap() {
  return [
    "/",
    "/what-is-pgarbor/",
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

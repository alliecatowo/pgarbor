import docs from "@/docs.json";
export default function sitemap() {
  return [
    "/",
    "/install/",
    "/compatibility",
    "/pricing/",
    "/demo/",
    ...docs.map((d) => d.path),
  ].map((path) => ({ url: "https://pgarbor.vercel.app" + path }));
}

export default function robots() {
  return {
    rules: {
      userAgent: "*",
      disallow: process.env.VERCEL_ENV === "preview" ? "/" : "/api/",
    },
    sitemap: "https://pgarbor.vercel.app/sitemap.xml",
  };
}

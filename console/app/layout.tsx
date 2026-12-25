import type { Metadata } from "next";
import { GeistSans } from "geist/font/sans";
import { GeistMono } from "geist/font/mono";
import "./globals.css";
export const metadata: Metadata = {
  metadataBase: new URL("https://pgarbor.vercel.app"),
  title: {
    default:
      process.env.PGARBOR_SURFACE === "site"
        ? "PGArbor · Branch your database"
        : "PGArbor Console",
    template: "%s · PGArbor",
  },
  description:
    "Branch a database, test a change, and inspect the result right here in your browser.",
};
export default function RootLayout({
  children,
}: Readonly<{ children: React.ReactNode }>) {
  return (
    <html lang="en" className={GeistSans.variable + " " + GeistMono.variable}>
      <body>{children}</body>
    </html>
  );
}

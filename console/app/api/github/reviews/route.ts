// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { authReady, controlPool } from "@/lib/auth";
import { webhook } from "@/lib/review-webhook";

export async function POST(request: Request) {
  if (
    !authReady() ||
    !process.env.PGARBOR_REVIEW_REPOS ||
    !process.env.PGARBOR_REVIEW_WEBHOOK_SECRET
  )
    return new Response(null, { status: 404 });
  return webhook(controlPool(), request);
}

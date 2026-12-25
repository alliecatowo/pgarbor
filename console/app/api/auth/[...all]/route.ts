import { authReady, getAuth } from "@/lib/auth";
import { toNextJsHandler } from "better-auth/next-js";
export async function GET(request: Request) {
  if (!authReady())
    return Response.json({ message: "Identity is disabled." }, { status: 503 });
  return toNextJsHandler(getAuth()).GET(request);
}
export const POST = GET;

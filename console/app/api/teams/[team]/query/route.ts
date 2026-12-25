// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { teamRoute } from "@/lib/project-route";
import { serverSql } from "@/lib/server-sql";
export const POST = teamRoute(serverSql);
export const GET = teamRoute(serverSql);
export const PUT = teamRoute(serverSql);

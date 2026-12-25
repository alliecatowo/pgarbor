// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { teamRoute } from "@/lib/project-route";
import { limitHistory } from "@/lib/limit-history";
export const GET = teamRoute(limitHistory);

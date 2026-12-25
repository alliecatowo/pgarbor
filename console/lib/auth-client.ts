// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { createAuthClient } from "better-auth/react";
import { organizationClient } from "better-auth/client/plugins";
export const client = createAuthClient({
  plugins: [organizationClient({ teams: { enabled: true } })],
});

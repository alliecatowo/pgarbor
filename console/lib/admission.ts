// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import type { Pool } from "pg";

type Person = { email: string; emailVerified: boolean };
export type Creators = ReadonlySet<string> | null;

// An absent setting keeps existing private directories self-service. An
// explicit empty string seals registration except for active invitations.
export function creators(raw: string | undefined, provider: string): Creators {
  if (raw === undefined && provider !== "vercel") return null;
  if (!raw?.trim()) return new Set();
  const entries = raw.split(",").map((s) => s.trim().toLowerCase());
  if (
    entries.length > 100 ||
    entries.some(
      (email) =>
        email.length > 254 ||
        !/^[a-z0-9._+-]+@[a-z0-9-]+(?:\.[a-z0-9-]+)+$/.test(email),
    )
  )
    throw Error("Invalid organization creator address list");
  return new Set(entries);
}

export function canCreate(allowed: Creators, person: Person) {
  return (
    allowed === null ||
    (person.emailVerified === true && allowed.has(person.email.toLowerCase()))
  );
}

export async function canRegister(allowed: Creators, person: Person, db: Pool) {
  if (canCreate(allowed, person)) return true;
  if (person.emailVerified !== true) return false;
  // Admission never consumes an invitation. Better Auth checks it again
  // when the person explicitly accepts the organization and team assignment.
  const result = await db.query(
    `SELECT 1 FROM public.invitation
     WHERE email = $1 AND status = 'pending' AND "expiresAt" > CURRENT_TIMESTAMP
     LIMIT 1`,
    [person.email.toLowerCase()],
  );
  return result.rows.length === 1;
}

// Print a reviewable SQL plan. Schema changes are never applied at startup.
import { getMigrations } from "better-auth/db/migration";
import { getAuth } from "../lib/auth.ts";
const plan = await getMigrations(getAuth().options);
console.log(await plan.compileMigrations());

import { organization } from "better-auth/plugins";
export const directory = () =>
  organization({ teams: { enabled: true }, membershipLimit: 5 });

import { organization } from "better-auth/plugins";
/** @param {import("better-auth/plugins").OrganizationOptions["allowUserToCreateOrganization"]} [allowUserToCreateOrganization] */
export const directory = (allowUserToCreateOrganization = true) =>
  organization({
    allowUserToCreateOrganization,
    teams: { enabled: true },
    membershipLimit: 5,
    requireEmailVerificationOnInvitation: true,
    invitationExpiresIn: 172800,
  });

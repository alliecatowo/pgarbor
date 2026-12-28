-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE UNIQUE INDEX github_subject ON account(accountId) WHERE providerId='github';
CREATE UNIQUE INDEX github_per_user ON account(userId) WHERE providerId='github';
CREATE UNIQUE INDEX password_per_user ON account(userId) WHERE providerId='credential';

// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Dynamic per-role and per-branch PII masking engine.
//!
//! Reuses shared FIPS 180-4 SHA-256 and RFC 2104 HMAC-SHA256 primitives from
//! `pgarbor_common::crypto` for [`MaskRule::Sha256Hash`] and the keyed/salted rules
//! ([`MaskRule::SaltedEmail`], [`MaskRule::SaltedPhone`], [`MaskRule::SaltedHash`],
//! [`MaskRule::FakeName`]).
use std::collections::BTreeSet;

use pgarbor_common::{PgError, Result, SqlState};
use serde::{Deserialize, Serialize};

pub use pgarbor_common::crypto::{hmac_sha256, hmac_sha256_hex};
use pgarbor_common::crypto::{hex_encode, hmac_sha256_parts, sha256};

/// Transformation applied to a column value when masking is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MaskRule {
    /// Leave non-NULL values unchanged.
    Keep,
    /// Replace non-NULL values with `"[REDACTED]"`.
    Redact,
    /// Replace values with SQL `NULL` (`None`).
    Nullify,
    /// Keep the first character of the local part and full domain (e.g. `a***@example.com`).
    Email,
    /// Preserve non-digit formatting and the last 4 digits; mask preceding digits with `*`.
    Phone,
    /// Mask every character except the last 4 with `*` (masking all if length `<= 4`).
    Last4,
    /// Replace non-NULL values with their lowercase hex SHA-256 digest.
    Sha256Hash,
    /// Deterministically replace non-NULL values with `user_<16 hex>@example.invalid` via HMAC-SHA256 (64-bit).
    SaltedEmail,
    /// Deterministically replace non-NULL values with `+1-555-010-XXXX` via HMAC-SHA256.
    SaltedPhone,
    /// Deterministically replace non-NULL values with a 16-hex-char HMAC-SHA256 digest prefix.
    SaltedHash,
    /// Deterministically replace non-NULL values with `User <12 hex>` via HMAC-SHA256 (48-bit).
    FakeName,
}

impl MaskRule {
    /// Return `true` when this rule requires a non-empty HMAC salt in checked APIs.
    pub const fn is_keyed(self) -> bool {
        matches!(
            self,
            Self::SaltedEmail | Self::SaltedPhone | Self::SaltedHash | Self::FakeName
        )
    }
}

/// Role, branch, and HMAC salt context for evaluating dynamic masking policies.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MaskContext<'a> {
    pub role: &'a str,
    pub branch: &'a str,
    pub salt: &'a [u8],
}

impl<'a> MaskContext<'a> {
    /// Construct a masking context for `(role, branch)` with an HMAC `salt`.
    pub const fn new(role: &'a str, branch: &'a str, salt: &'a [u8]) -> Self {
        Self { role, branch, salt }
    }
}

/// Masking policy scoped to a `(schema, table, column)` with role and branch exemptions.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaskPolicy {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub rule: MaskRule,
    pub exempt_roles: BTreeSet<String>,
    pub exempt_branches: BTreeSet<String>,
}

impl MaskPolicy {
    /// Create a policy targeting `(schema, table, column)` with no exemptions.
    pub fn new(
        schema: impl Into<String>,
        table: impl Into<String>,
        column: impl Into<String>,
        rule: MaskRule,
    ) -> Self {
        Self {
            schema: schema.into(),
            table: table.into(),
            column: column.into(),
            rule,
            exempt_roles: BTreeSet::new(),
            exempt_branches: BTreeSet::new(),
        }
    }

    /// Add a single role exempt from masking.
    pub fn with_exempt_role(mut self, role: impl Into<String>) -> Self {
        self.exempt_roles.insert(role.into());
        self
    }

    /// Add multiple roles exempt from masking.
    pub fn with_exempt_roles<I, S>(mut self, roles: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exempt_roles.extend(roles.into_iter().map(Into::into));
        self
    }

    /// Add a single branch exempt from masking.
    pub fn with_exempt_branch(mut self, branch: impl Into<String>) -> Self {
        self.exempt_branches.insert(branch.into());
        self
    }

    /// Add multiple branches exempt from masking.
    pub fn with_exempt_branches<I, S>(mut self, branches: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.exempt_branches.extend(branches.into_iter().map(Into::into));
        self
    }

    /// Return `true` when this policy targets `(schema, table, column)`.
    pub fn matches_target(&self, schema: &str, table: &str, column: &str) -> bool {
        self.schema == schema && self.table == table && self.column == column
    }

    /// Return `true` when masking must be applied for `(role, branch)`.
    pub fn should_mask(&self, role: &str, branch: &str) -> bool {
        !self.exempt_roles.contains(role) && !self.exempt_branches.contains(branch)
    }

    /// Evaluate the policy for `(role, branch)` and mask `value` when not exempt.
    ///
    /// Prefer [`Self::apply_checked`] or [`Self::apply_salted_checked`] so keyed rules
    /// reject empty salts with `22023`.
    pub fn apply(&self, role: &str, branch: &str, value: Option<&str>) -> Option<String> {
        self.apply_salted(role, branch, value, &[])
    }

    /// Evaluate the policy for `(role, branch)` and mask `value` when not exempt,
    /// rejecting an empty salt for keyed rules with `SqlState::INVALID_PARAMETER_VALUE`.
    pub fn apply_checked(
        &self,
        role: &str,
        branch: &str,
        value: Option<&str>,
    ) -> Result<Option<String>> {
        self.apply_salted_checked(role, branch, value, &[])
    }

    /// Evaluate the policy for `(role, branch)` with an HMAC salt for keyed rules.
    ///
    /// Prefer [`Self::apply_salted_checked`] to reject empty salts on keyed rules.
    pub fn apply_salted(
        &self,
        role: &str,
        branch: &str,
        value: Option<&str>,
        salt: &[u8],
    ) -> Option<String> {
        if self.should_mask(role, branch) {
            apply_mask_salted_scoped(self.rule, &self.schema, &self.table, &self.column, value, salt)
        } else {
            value.map(str::to_owned)
        }
    }

    /// Evaluate the policy for `(role, branch)` with an HMAC salt for keyed rules,
    /// returning `Err(22023)` if masking applies and `salt` is empty for a keyed rule.
    pub fn apply_salted_checked(
        &self,
        role: &str,
        branch: &str,
        value: Option<&str>,
        salt: &[u8],
    ) -> Result<Option<String>> {
        if self.should_mask(role, branch) {
            apply_mask_salted_checked(self.rule, &self.schema, &self.table, &self.column, value, salt)
        } else {
            Ok(value.map(str::to_owned))
        }
    }
}

/// In-memory registry of dynamic masking policies evaluated by `(schema, table, column)`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaskRegistry {
    policies: Vec<MaskPolicy>,
}

impl MaskRegistry {
    /// Create an empty registry.
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert or replace the policy for the same `(schema, table, column)`.
    pub fn register(&mut self, policy: MaskPolicy) {
        if let Some(existing) = self
            .policies
            .iter_mut()
            .find(|p| p.matches_target(&policy.schema, &policy.table, &policy.column))
        {
            *existing = policy;
        } else {
            self.policies.push(policy);
        }
    }

    /// Look up the policy targeting `(schema, table, column)`.
    pub fn policy_for(&self, schema: &str, table: &str, column: &str) -> Option<&MaskPolicy> {
        self.policies
            .iter()
            .find(|p| p.matches_target(schema, table, column))
    }

    /// Apply any matching policy for `(schema, table, column, role, branch)`.
    ///
    /// Prefer [`Self::apply_column_checked`] so keyed rules reject empty salts with `22023`.
    pub fn apply_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
        role: &str,
        branch: &str,
        value: Option<&str>,
    ) -> Option<String> {
        self.apply_column_salted(schema, table, column, MaskContext::new(role, branch, &[]), value)
    }

    /// Apply any matching policy for `(schema, table, column, role, branch)`,
    /// rejecting an empty salt for keyed rules with `SqlState::INVALID_PARAMETER_VALUE`.
    pub fn apply_column_checked(
        &self,
        schema: &str,
        table: &str,
        column: &str,
        role: &str,
        branch: &str,
        value: Option<&str>,
    ) -> Result<Option<String>> {
        self.apply_column_salted_checked(
            schema,
            table,
            column,
            MaskContext::new(role, branch, &[]),
            value,
        )
    }

    /// Apply any matching policy for `(schema, table, column)` using `ctx`.
    pub fn apply_column_salted(
        &self,
        schema: &str,
        table: &str,
        column: &str,
        ctx: MaskContext<'_>,
        value: Option<&str>,
    ) -> Option<String> {
        match self.policy_for(schema, table, column) {
            Some(policy) => policy.apply_salted(ctx.role, ctx.branch, value, ctx.salt),
            None => value.map(str::to_owned),
        }
    }

    /// Apply any matching policy for `(schema, table, column)` using `ctx`,
    /// rejecting an empty salt for keyed rules with `SqlState::INVALID_PARAMETER_VALUE`.
    pub fn apply_column_salted_checked(
        &self,
        schema: &str,
        table: &str,
        column: &str,
        ctx: MaskContext<'_>,
        value: Option<&str>,
    ) -> Result<Option<String>> {
        match self.policy_for(schema, table, column) {
            Some(policy) => policy.apply_salted_checked(ctx.role, ctx.branch, value, ctx.salt),
            None => Ok(value.map(str::to_owned)),
        }
    }

    /// Apply masking policies across a full projected row, preserving SQL `NULL`s and
    /// unmasked columns.
    ///
    /// Prefer [`Self::mask_row_values_checked`] so keyed rules reject empty salts with `22023`.
    pub fn mask_row_values(
        &self,
        schema: &str,
        table: &str,
        columns: &[&str],
        ctx: MaskContext<'_>,
        row: &[Option<&str>],
    ) -> Vec<Option<String>> {
        mask_row_values(self, schema, table, columns, ctx, row)
    }

    /// Apply masking policies across a full projected row, preserving SQL `NULL`s and
    /// unmasked columns, rejecting an empty salt for keyed rules with
    /// `SqlState::INVALID_PARAMETER_VALUE`.
    pub fn mask_row_values_checked(
        &self,
        schema: &str,
        table: &str,
        columns: &[&str],
        ctx: MaskContext<'_>,
        row: &[Option<&str>],
    ) -> Result<Vec<Option<String>>> {
        mask_row_values_checked(self, schema, table, columns, ctx, row)
    }

    /// Return all registered policies.
    pub fn policies(&self) -> &[MaskPolicy] {
        &self.policies
    }
}

/// Apply masking policies from `registry` across a projected row.
///
/// Prefer [`mask_row_values_checked`] so keyed rules reject empty salts with `22023`.
pub fn mask_row_values(
    registry: &MaskRegistry,
    schema: &str,
    table: &str,
    columns: &[&str],
    ctx: MaskContext<'_>,
    row: &[Option<&str>],
) -> Vec<Option<String>> {
    row.iter()
        .enumerate()
        .map(|(idx, val)| match columns.get(idx) {
            Some(&col) => registry.apply_column_salted(schema, table, col, ctx, *val),
            None => val.map(str::to_owned),
        })
        .collect()
}

/// Apply masking policies from `registry` across a projected row, rejecting an empty salt for
/// keyed rules with `SqlState::INVALID_PARAMETER_VALUE`.
pub fn mask_row_values_checked(
    registry: &MaskRegistry,
    schema: &str,
    table: &str,
    columns: &[&str],
    ctx: MaskContext<'_>,
    row: &[Option<&str>],
) -> Result<Vec<Option<String>>> {
    row.iter()
        .enumerate()
        .map(|(idx, val)| match columns.get(idx) {
            Some(&col) => registry.apply_column_salted_checked(schema, table, col, ctx, *val),
            None => Ok(val.map(str::to_owned)),
        })
        .collect()
}

/// Apply `rule` to `value`, always preserving SQL `NULL` (`None`).
pub fn apply_mask(rule: MaskRule, value: Option<&str>) -> Option<String> {
    apply_mask_salted(rule, "", "", value, &[])
}

/// Apply `rule` to `value` with table/column domain separation and an HMAC-SHA256 `salt`.
/// Always preserves SQL `NULL` (`None`).
///
/// Prefer [`apply_mask_salted_checked`], which includes `schema` domain separation and rejects
/// empty salts for keyed rules.
pub fn apply_mask_salted(
    rule: MaskRule,
    table: &str,
    column: &str,
    value: Option<&str>,
    salt: &[u8],
) -> Option<String> {
    apply_mask_salted_scoped(rule, "", table, column, value, salt)
}

/// Apply `rule` to `value` with schema/table/column domain separation and an HMAC-SHA256 `salt`,
/// rejecting empty salts for keyed rules with `SqlState::INVALID_PARAMETER_VALUE`.
/// Always preserves SQL `NULL` (`None`).
pub fn apply_mask_salted_checked(
    rule: MaskRule,
    schema: &str,
    table: &str,
    column: &str,
    value: Option<&str>,
    salt: &[u8],
) -> Result<Option<String>> {
    if rule.is_keyed() && salt.is_empty() {
        return Err(PgError::new(
            SqlState::INVALID_PARAMETER_VALUE,
            format!("masking rule {rule:?} requires a non-empty HMAC salt"),
        ));
    }
    Ok(apply_mask_salted_scoped(rule, schema, table, column, value, salt))
}

fn apply_mask_salted_scoped(
    rule: MaskRule,
    schema: &str,
    table: &str,
    column: &str,
    value: Option<&str>,
    salt: &[u8],
) -> Option<String> {
    let val = value?;
    match rule {
        MaskRule::Keep => Some(val.to_owned()),
        MaskRule::Redact => Some("[REDACTED]".to_owned()),
        MaskRule::Nullify => None,
        MaskRule::Email => Some(mask_email(val)),
        MaskRule::Phone => Some(mask_phone(val)),
        MaskRule::Last4 => Some(mask_last4(val)),
        MaskRule::Sha256Hash => Some(hex_encode(&sha256(val.as_bytes()))),
        MaskRule::SaltedEmail => {
            let d = digest_cell(schema, table, column, val, salt);
            Some(format!("user_{}@example.invalid", hex_encode(&d[..8])))
        }
        MaskRule::SaltedPhone => {
            let d = digest_cell(schema, table, column, val, salt);
            let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 10_000;
            Some(format!("+1-555-010-{n:04}"))
        }
        MaskRule::SaltedHash => {
            let d = digest_cell(schema, table, column, val, salt);
            Some(hex_encode(&d[..8]))
        }
        MaskRule::FakeName => {
            let d = digest_cell(schema, table, column, val, salt);
            Some(format!("User {}", hex_encode(&d[..6])))
        }
    }
}

/// Compute length-prefixed, domain-separated
/// `HMAC-SHA256(salt, len(s)||lower(schema) || len(t)||lower(table) || len(c)||lower(column) || len(v)||value)`.
pub fn digest_cell(schema: &str, table: &str, column: &str, value: &str, salt: &[u8]) -> [u8; 32] {
    let schema_lc = schema.to_ascii_lowercase();
    let table_lc = table.to_ascii_lowercase();
    let column_lc = column.to_ascii_lowercase();
    let slen = (schema_lc.len() as u64).to_be_bytes();
    let tlen = (table_lc.len() as u64).to_be_bytes();
    let clen = (column_lc.len() as u64).to_be_bytes();
    let vlen = (value.len() as u64).to_be_bytes();
    hmac_sha256_parts(
        salt,
        &[
            &slen,
            schema_lc.as_bytes(),
            &tlen,
            table_lc.as_bytes(),
            &clen,
            column_lc.as_bytes(),
            &vlen,
            value.as_bytes(),
        ],
    )
}

fn mask_email(val: &str) -> String {
    let Some((local, domain)) = val.split_once('@') else {
        return "***".to_owned();
    };
    if domain.is_empty() || domain.contains('@') {
        return "***".to_owned();
    }
    match local.chars().next() {
        Some(first) => format!("{first}***@{domain}"),
        None => format!("***@{domain}"),
    }
}

fn mask_phone(val: &str) -> String {
    let total_digits = val.chars().filter(|c| c.is_ascii_digit()).count();
    let mask_count = if total_digits <= 4 {
        total_digits
    } else {
        total_digits - 4
    };
    let mut masked = 0usize;
    let mut out = String::with_capacity(val.len());
    for ch in val.chars() {
        if ch.is_ascii_digit() && masked < mask_count {
            out.push('*');
            masked += 1;
        } else {
            out.push(ch);
        }
    }
    out
}

fn mask_last4(val: &str) -> String {
    let chars: Vec<char> = val.chars().collect();
    if chars.len() <= 4 {
        return "*".repeat(chars.len());
    }
    let split = chars.len() - 4;
    let mut out = String::with_capacity(val.len());
    for _ in 0..split {
        out.push('*');
    }
    for ch in &chars[split..] {
        out.push(*ch);
    }
    out
}

#[cfg(test)]
#[path = "masking_tests.rs"]
mod tests;

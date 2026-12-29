// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Dynamic per-role and per-branch PII masking engine.
//!
//! Zero extra dependencies: includes a pure-Rust FIPS 180-4 SHA-256 implementation
//! for [`MaskRule::Sha256Hash`].
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// Transformation applied to a column value when masking is active.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MaskRule {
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
    pub fn apply(&self, role: &str, branch: &str, value: Option<&str>) -> Option<String> {
        if self.should_mask(role, branch) {
            apply_mask(self.rule, value)
        } else {
            value.map(str::to_owned)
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
    pub fn apply_column(
        &self,
        schema: &str,
        table: &str,
        column: &str,
        role: &str,
        branch: &str,
        value: Option<&str>,
    ) -> Option<String> {
        match self.policy_for(schema, table, column) {
            Some(policy) => policy.apply(role, branch, value),
            None => value.map(str::to_owned),
        }
    }

    /// Return all registered policies.
    pub fn policies(&self) -> &[MaskPolicy] {
        &self.policies
    }
}

/// Apply `rule` to `value`, always preserving SQL `NULL` (`None`).
pub fn apply_mask(rule: MaskRule, value: Option<&str>) -> Option<String> {
    let val = value?;
    match rule {
        MaskRule::Redact => Some("[REDACTED]".to_owned()),
        MaskRule::Nullify => None,
        MaskRule::Email => Some(mask_email(val)),
        MaskRule::Phone => Some(mask_phone(val)),
        MaskRule::Last4 => Some(mask_last4(val)),
        MaskRule::Sha256Hash => Some(sha256_hex(val.as_bytes())),
    }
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

// Pure-Rust FIPS 180-4 SHA-256 (lowercase hex output).
fn sha256_hex(data: &[u8]) -> String {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut state: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9).next_multiple_of(64));
    msg.extend_from_slice(data);
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in msg.chunks_exact(64) {
        for (i, slot) in w.iter_mut().take(16).enumerate() {
            let j = i * 4;
            *slot = u32::from_be_bytes([chunk[j], chunk[j + 1], chunk[j + 2], chunk[j + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = h.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        state[0] = state[0].wrapping_add(a);
        state[1] = state[1].wrapping_add(b);
        state[2] = state[2].wrapping_add(c);
        state[3] = state[3].wrapping_add(d);
        state[4] = state[4].wrapping_add(e);
        state[5] = state[5].wrapping_add(f);
        state[6] = state[6].wrapping_add(g);
        state[7] = state[7].wrapping_add(h);
    }

    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for word in state {
        for byte in word.to_be_bytes() {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_values_are_preserved_for_every_rule() {
        for rule in [
            MaskRule::Redact,
            MaskRule::Nullify,
            MaskRule::Email,
            MaskRule::Phone,
            MaskRule::Last4,
            MaskRule::Sha256Hash,
        ] {
            assert_eq!(apply_mask(rule, None), None, "rule={rule:?}");
        }
    }

    #[test]
    fn applies_each_mask_rule_correctly() {
        assert_eq!(apply_mask(MaskRule::Redact, Some("secret")).as_deref(), Some("[REDACTED]"));
        assert_eq!(apply_mask(MaskRule::Nullify, Some("secret")), None);

        assert_eq!(apply_mask(MaskRule::Email, Some("alice@example.com")).as_deref(), Some("a***@example.com"));
        assert_eq!(apply_mask(MaskRule::Email, Some("a@b.io")).as_deref(), Some("a***@b.io"));
        assert_eq!(apply_mask(MaskRule::Email, Some("@example.com")).as_deref(), Some("***@example.com"));
        assert_eq!(apply_mask(MaskRule::Email, Some("not-an-email")).as_deref(), Some("***"));
        assert_eq!(apply_mask(MaskRule::Email, Some("a@b@c.com")).as_deref(), Some("***"));
        assert_eq!(apply_mask(MaskRule::Email, Some("éva@example.com")).as_deref(), Some("é***@example.com"));

        assert_eq!(apply_mask(MaskRule::Phone, Some("+1 (555) 123-4567")).as_deref(), Some("+* (***) ***-4567"));
        assert_eq!(apply_mask(MaskRule::Phone, Some("555-123-4567")).as_deref(), Some("***-***-4567"));
        assert_eq!(apply_mask(MaskRule::Phone, Some("1234")).as_deref(), Some("****"));
        assert_eq!(apply_mask(MaskRule::Phone, Some("12-3")).as_deref(), Some("**-*"));

        assert_eq!(apply_mask(MaskRule::Last4, Some("4111111111111234")).as_deref(), Some("************1234"));
        assert_eq!(apply_mask(MaskRule::Last4, Some("1234")).as_deref(), Some("****"));
        assert_eq!(apply_mask(MaskRule::Last4, Some("ab")).as_deref(), Some("**"));
        assert_eq!(apply_mask(MaskRule::Last4, Some("αβγδεζη")).as_deref(), Some("***δεζη"));
    }

    #[test]
    fn sha256_matches_nist_test_vectors() {
        assert_eq!(
            apply_mask(MaskRule::Sha256Hash, Some("")).as_deref(),
            Some("e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855")
        );
        assert_eq!(
            apply_mask(MaskRule::Sha256Hash, Some("abc")).as_deref(),
            Some("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        );
        assert_eq!(
            apply_mask(
                MaskRule::Sha256Hash,
                Some("abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")
            )
            .as_deref(),
            Some("248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1")
        );
    }

    #[test]
    fn policy_scoping_and_role_branch_exemptions() {
        let policy = MaskPolicy::new("public", "users", "email", MaskRule::Email)
            .with_exempt_role("compliance_officer")
            .with_exempt_roles(["postgres", "admin"])
            .with_exempt_branch("dev_sandbox")
            .with_exempt_branches(["staging"]);

        assert!(policy.matches_target("public", "users", "email"));
        assert!(!policy.matches_target("public", "users", "phone"));
        assert!(!policy.matches_target("other", "users", "email"));

        assert!(policy.should_mask("analyst", "main"));
        assert!(!policy.should_mask("compliance_officer", "main"));
        assert!(!policy.should_mask("admin", "main"));
        assert!(!policy.should_mask("analyst", "dev_sandbox"));
        assert!(!policy.should_mask("analyst", "staging"));

        assert_eq!(
            policy.apply("analyst", "main", Some("alice@example.com")).as_deref(),
            Some("a***@example.com")
        );
        assert_eq!(
            policy.apply("admin", "main", Some("alice@example.com")).as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(
            policy.apply("analyst", "dev_sandbox", Some("alice@example.com")).as_deref(),
            Some("alice@example.com")
        );
        assert_eq!(policy.apply("analyst", "main", None), None);
        assert_eq!(policy.apply("admin", "main", None), None);
    }

    #[test]
    fn registry_replaces_target_and_leaves_unmasked_columns_unchanged() {
        let mut reg = MaskRegistry::new();
        reg.register(MaskPolicy::new("public", "customers", "ssn", MaskRule::Redact));
        assert_eq!(
            reg.apply_column("public", "customers", "ssn", "reader", "main", Some("123-45-6789")).as_deref(),
            Some("[REDACTED]")
        );
        assert_eq!(
            reg.apply_column("public", "customers", "name", "reader", "main", Some("Alice")).as_deref(),
            Some("Alice")
        );
        // Updating the same target replaces the rule cleanly.
        reg.register(
            MaskPolicy::new("public", "customers", "ssn", MaskRule::Last4)
                .with_exempt_branch("qa"),
        );
        assert_eq!(reg.policies().len(), 1);
        assert_eq!(
            reg.apply_column("public", "customers", "ssn", "reader", "main", Some("123-45-6789")).as_deref(),
            Some("*******6789")
        );
        assert_eq!(
            reg.apply_column("public", "customers", "ssn", "reader", "qa", Some("123-45-6789")).as_deref(),
            Some("123-45-6789")
        );
    }
}

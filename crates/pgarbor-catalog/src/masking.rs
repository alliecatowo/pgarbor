// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
//! Dynamic per-role and per-branch PII masking engine.
//!
//! Zero extra dependencies: includes pure-Rust FIPS 180-4 SHA-256 and
//! RFC 2104 HMAC-SHA256 implementations for [`MaskRule::Sha256Hash`] and the
//! keyed/salted rules ([`MaskRule::SaltedEmail`], [`MaskRule::SaltedPhone`],
//! [`MaskRule::SaltedHash`], [`MaskRule::FakeName`]).
use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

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
    /// Deterministically replace non-NULL values with `user_<8 hex>@example.invalid` via HMAC-SHA256.
    SaltedEmail,
    /// Deterministically replace non-NULL values with `+1-555-010-XXXX` via HMAC-SHA256.
    SaltedPhone,
    /// Deterministically replace non-NULL values with a 16-hex-char HMAC-SHA256 digest prefix.
    SaltedHash,
    /// Deterministically replace non-NULL values with `User <6 hex>` via HMAC-SHA256.
    FakeName,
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
    pub fn apply(&self, role: &str, branch: &str, value: Option<&str>) -> Option<String> {
        self.apply_salted(role, branch, value, &[])
    }

    /// Evaluate the policy for `(role, branch)` with an HMAC salt for keyed rules.
    pub fn apply_salted(
        &self,
        role: &str,
        branch: &str,
        value: Option<&str>,
        salt: &[u8],
    ) -> Option<String> {
        if self.should_mask(role, branch) {
            apply_mask_salted(self.rule, &self.table, &self.column, value, salt)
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
        self.apply_column_salted(schema, table, column, MaskContext::new(role, branch, &[]), value)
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

    /// Apply masking policies across a full projected row, preserving SQL `NULL`s and
    /// unmasked columns (ready for executor projection integration).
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

    /// Return all registered policies.
    pub fn policies(&self) -> &[MaskPolicy] {
        &self.policies
    }
}

/// Apply masking policies from `registry` across a projected row.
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

/// Apply `rule` to `value`, always preserving SQL `NULL` (`None`).
pub fn apply_mask(rule: MaskRule, value: Option<&str>) -> Option<String> {
    apply_mask_salted(rule, "", "", value, &[])
}

/// Apply `rule` to `value` with table/column domain separation and an HMAC-SHA256 `salt`.
/// Always preserves SQL `NULL` (`None`).
pub fn apply_mask_salted(
    rule: MaskRule,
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
        MaskRule::Sha256Hash => Some(sha256_hex(val.as_bytes())),
        MaskRule::SaltedEmail => {
            let d = digest_cell(table, column, val, salt);
            Some(format!(
                "user_{:02x}{:02x}{:02x}{:02x}@example.invalid",
                d[0], d[1], d[2], d[3]
            ))
        }
        MaskRule::SaltedPhone => {
            let d = digest_cell(table, column, val, salt);
            let n = u32::from_be_bytes([d[0], d[1], d[2], d[3]]) % 10_000;
            Some(format!("+1-555-010-{n:04}"))
        }
        MaskRule::SaltedHash => {
            let d = digest_cell(table, column, val, salt);
            Some(hex_encode(&d[..8]))
        }
        MaskRule::FakeName => {
            let d = digest_cell(table, column, val, salt);
            Some(format!("User {:02x}{:02x}{:02x}", d[0], d[1], d[2]))
        }
    }
}

/// Compute domain-separated `HMAC-SHA256(salt, lower(table) "." lower(column) "\0" value)`.
pub fn digest_cell(table: &str, column: &str, value: &str, salt: &[u8]) -> [u8; 32] {
    let mut buf = Vec::with_capacity(table.len() + column.len() + value.len() + 2);
    buf.extend_from_slice(table.to_ascii_lowercase().as_bytes());
    buf.push(b'.');
    buf.extend_from_slice(column.to_ascii_lowercase().as_bytes());
    buf.push(0);
    buf.extend_from_slice(value.as_bytes());
    hmac_sha256(salt, &buf)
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

// Pure-Rust FIPS 180-4 SHA-256 returning the raw 32-byte digest.
fn sha256_bytes(data: &[u8]) -> [u8; 32] {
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

    let mut out = [0u8; 32];
    for (i, word) in state.into_iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn sha256_hex(data: &[u8]) -> String {
    hex_encode(&sha256_bytes(data))
}

/// Pure-Rust RFC 2104 HMAC-SHA256 returning the raw 32-byte MAC.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256_bytes(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + message.len());
    for byte in k_block {
        inner.push(byte ^ 0x36);
    }
    inner.extend_from_slice(message);
    let inner_digest = sha256_bytes(&inner);

    let mut outer = [0u8; 64 + 32];
    for (i, byte) in k_block.into_iter().enumerate() {
        outer[i] = byte ^ 0x5c;
    }
    outer[64..].copy_from_slice(&inner_digest);
    sha256_bytes(&outer)
}

/// Pure-Rust RFC 2104 HMAC-SHA256 returning lowercase hex.
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    hex_encode(&hmac_sha256(key, message))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn null_values_are_preserved_for_every_rule() {
        for rule in [
            MaskRule::Keep,
            MaskRule::Redact,
            MaskRule::Nullify,
            MaskRule::Email,
            MaskRule::Phone,
            MaskRule::Last4,
            MaskRule::Sha256Hash,
            MaskRule::SaltedEmail,
            MaskRule::SaltedPhone,
            MaskRule::SaltedHash,
            MaskRule::FakeName,
        ] {
            assert_eq!(apply_mask(rule, None), None, "rule={rule:?}");
            assert_eq!(apply_mask_salted(rule, "users", "email", None, b"salt"), None, "rule={rule:?}");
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

    #[test]
    fn hmac_sha256_matches_rfc4231_test_vectors() {
        // RFC 4231 Test Case 1
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // RFC 4231 Test Case 2 ("Jefe")
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // RFC 4231 Test Case 6 (key > 64-byte block size)
        assert_eq!(
            hmac_sha256_hex(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    #[test]
    fn salted_rules_are_deterministic_domain_separated_and_salt_sensitive() {
        let salt_a = b"tenant-alpha";
        let salt_b = b"tenant-beta";

        let e1 = apply_mask_salted(MaskRule::SaltedEmail, "users", "email", Some("alice@corp.com"), salt_a).unwrap();
        let e2 = apply_mask_salted(MaskRule::SaltedEmail, "USERS", "EMAIL", Some("alice@corp.com"), salt_a).unwrap();
        let e_other_salt = apply_mask_salted(MaskRule::SaltedEmail, "users", "email", Some("alice@corp.com"), salt_b).unwrap();
        let e_other_col = apply_mask_salted(MaskRule::SaltedEmail, "users", "backup_email", Some("alice@corp.com"), salt_a).unwrap();
        assert_eq!(e1, e2);
        assert!(e1.starts_with("user_") && e1.ends_with("@example.invalid"));
        assert_ne!(e1, e_other_salt);
        assert_ne!(e1, e_other_col);

        let p = apply_mask_salted(MaskRule::SaltedPhone, "users", "phone", Some("555-1234"), salt_a).unwrap();
        assert!(p.starts_with("+1-555-010-") && p.len() == 15);
        assert_eq!(p, apply_mask_salted(MaskRule::SaltedPhone, "users", "phone", Some("555-1234"), salt_a).unwrap());

        let h = apply_mask_salted(MaskRule::SaltedHash, "users", "ssn", Some("123-45-6789"), salt_a).unwrap();
        assert_eq!(h.len(), 16);
        assert_ne!(h, apply_mask_salted(MaskRule::SaltedHash, "users", "ssn", Some("123-45-6789"), salt_b).unwrap());

        let n = apply_mask_salted(MaskRule::FakeName, "users", "full_name", Some("Alice"), salt_a).unwrap();
        assert!(n.starts_with("User ") && n.len() == 11);

        assert_eq!(
            apply_mask_salted(MaskRule::Keep, "users", "role", Some("admin"), salt_a).as_deref(),
            Some("admin")
        );
    }

    #[test]
    fn mask_row_values_projects_full_row_with_exemptions_and_nulls() {
        let mut reg = MaskRegistry::new();
        reg.register(
            MaskPolicy::new("public", "users", "email", MaskRule::SaltedEmail)
                .with_exempt_role("admin"),
        );
        reg.register(
            MaskPolicy::new("public", "users", "full_name", MaskRule::FakeName)
                .with_exempt_branch("dev"),
        );
        reg.register(MaskPolicy::new("public", "users", "role", MaskRule::Keep));

        let cols = ["id", "full_name", "email", "role"];
        let row = [Some("1"), Some("Alice"), Some("alice@example.com"), None];

        let masked = mask_row_values(
            &reg,
            "public",
            "users",
            &cols,
            MaskContext::new("analyst", "main", b"secret-salt"),
            &row,
        );
        assert_eq!(masked[0].as_deref(), Some("1"));
        assert!(masked[1].as_deref().unwrap().starts_with("User "));
        assert!(masked[2].as_deref().unwrap().starts_with("user_"));
        assert_eq!(masked[3], None);

        let method_out = reg.mask_row_values(
            "public",
            "users",
            &cols,
            MaskContext::new("admin", "dev", b"secret-salt"),
            &row,
        );
        assert_eq!(
            method_out,
            vec![
                Some("1".to_owned()),
                Some("Alice".to_owned()),
                Some("alice@example.com".to_owned()),
                None,
            ]
        );
    }
}

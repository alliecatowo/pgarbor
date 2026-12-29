// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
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
        policy.apply_checked("analyst", "main", Some("alice@example.com")).unwrap().as_deref(),
        Some("a***@example.com")
    );
    assert_eq!(
        policy.apply_checked("admin", "main", Some("alice@example.com")).unwrap().as_deref(),
        Some("alice@example.com")
    );
    assert_eq!(
        policy.apply_checked("analyst", "dev_sandbox", Some("alice@example.com")).unwrap().as_deref(),
        Some("alice@example.com")
    );
    assert_eq!(policy.apply_checked("analyst", "main", None).unwrap(), None);
    assert_eq!(policy.apply_checked("admin", "main", None).unwrap(), None);
}

#[test]
fn registry_replaces_target_and_leaves_unmasked_columns_unchanged() {
    let mut reg = MaskRegistry::new();
    reg.register(MaskPolicy::new("public", "customers", "ssn", MaskRule::Redact));
    assert_eq!(
        reg.apply_column_checked("public", "customers", "ssn", "reader", "main", Some("123-45-6789")).unwrap().as_deref(),
        Some("[REDACTED]")
    );
    assert_eq!(
        reg.apply_column_checked("public", "customers", "name", "reader", "main", Some("Alice")).unwrap().as_deref(),
        Some("Alice")
    );
    reg.register(
        MaskPolicy::new("public", "customers", "ssn", MaskRule::Last4)
            .with_exempt_branch("qa"),
    );
    assert_eq!(reg.policies().len(), 1);
    assert_eq!(
        reg.apply_column_checked("public", "customers", "ssn", "reader", "main", Some("123-45-6789")).unwrap().as_deref(),
        Some("*******6789")
    );
    assert_eq!(
        reg.apply_column_checked("public", "customers", "ssn", "reader", "qa", Some("123-45-6789")).unwrap().as_deref(),
        Some("123-45-6789")
    );
}

#[test]
fn hmac_sha256_matches_rfc4231_test_vectors() {
    assert_eq!(
        hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
        "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
    );
    assert_eq!(
        hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
        "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
    );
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

    let e1 = apply_mask_salted_checked(MaskRule::SaltedEmail, "public", "users", "email", Some("alice@corp.com"), salt_a).unwrap().unwrap();
    let e2 = apply_mask_salted_checked(MaskRule::SaltedEmail, "PUBLIC", "USERS", "EMAIL", Some("alice@corp.com"), salt_a).unwrap().unwrap();
    let e_other_salt = apply_mask_salted_checked(MaskRule::SaltedEmail, "public", "users", "email", Some("alice@corp.com"), salt_b).unwrap().unwrap();
    let e_other_col = apply_mask_salted_checked(MaskRule::SaltedEmail, "public", "users", "backup_email", Some("alice@corp.com"), salt_a).unwrap().unwrap();
    assert_eq!(e1, e2);
    assert!(e1.starts_with("user_") && e1.ends_with("@example.invalid"));
    assert_eq!(e1.len(), 37);
    assert!(e1[5..21].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    assert_ne!(e1, e_other_salt);
    assert_ne!(e1, e_other_col);

    let p = apply_mask_salted_checked(MaskRule::SaltedPhone, "public", "users", "phone", Some("555-1234"), salt_a).unwrap().unwrap();
    assert!(p.starts_with("+1-555-010-") && p.len() == 15);
    assert_eq!(p, apply_mask_salted_checked(MaskRule::SaltedPhone, "public", "users", "phone", Some("555-1234"), salt_a).unwrap().unwrap());

    let h = apply_mask_salted_checked(MaskRule::SaltedHash, "public", "users", "ssn", Some("123-45-6789"), salt_a).unwrap().unwrap();
    assert_eq!(h.len(), 16);
    assert_ne!(h, apply_mask_salted_checked(MaskRule::SaltedHash, "public", "users", "ssn", Some("123-45-6789"), salt_b).unwrap().unwrap());

    let n = apply_mask_salted_checked(MaskRule::FakeName, "public", "users", "full_name", Some("Alice"), salt_a).unwrap().unwrap();
    assert!(n.starts_with("User ") && n.len() == 17);
    assert!(n[5..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));

    assert_eq!(
        apply_mask_salted_checked(MaskRule::Keep, "public", "users", "role", Some("admin"), salt_a).unwrap().as_deref(),
        Some("admin")
    );
}

#[test]
fn digest_cell_is_length_prefixed_and_collision_free() {
    let salt = b"delim-test-salt";
    // Dot delimiter collisions across schema/table/column.
    assert_ne!(
        digest_cell("a.b", "c", "d", "val", salt),
        digest_cell("a", "b.c", "d", "val", salt)
    );
    assert_ne!(
        digest_cell("a", "b.c", "d", "val", salt),
        digest_cell("a", "b", "c.d", "val", salt)
    );
    // NUL delimiter collisions between column and value.
    assert_ne!(
        digest_cell("public", "users", "col\0x", "y", salt),
        digest_cell("public", "users", "col", "x\0y", salt)
    );
    // Empty boundary shifts.
    assert_ne!(
        digest_cell("", "ab", "c", "val", salt),
        digest_cell("a", "b", "c", "val", salt)
    );
    // Case-folding applies to identifiers only, not values.
    assert_eq!(
        digest_cell("PUBLIC", "Users", "Email", "Alice@Example.com", salt),
        digest_cell("public", "users", "email", "Alice@Example.com", salt)
    );
    assert_ne!(
        digest_cell("public", "users", "email", "Alice@Example.com", salt),
        digest_cell("public", "users", "email", "alice@example.com", salt)
    );
}

#[test]
fn cross_schema_separation_empty_salt_errors_and_utf8_safety() {
    let salt = b"schema-sep-salt";
    assert_eq!(
        digest_cell("PUBLIC", "users", "email", "a@b.test", salt),
        digest_cell("public", "USERS", "EMAIL", "a@b.test", salt)
    );
    assert_ne!(
        digest_cell("public", "users", "email", "a@b.test", salt),
        digest_cell("billing", "users", "email", "a@b.test", salt)
    );

    let mut reg = MaskRegistry::new();
    reg.register(MaskPolicy::new("public", "users", "email", MaskRule::SaltedEmail));
    reg.register(MaskPolicy::new("billing", "users", "email", MaskRule::SaltedEmail));
    let ctx = MaskContext::new("reader", "main", salt);
    let pub_tok = reg.apply_column_salted_checked("public", "users", "email", ctx, Some("alice@example.com")).unwrap();
    let bill_tok = reg.apply_column_salted_checked("billing", "users", "email", ctx, Some("alice@example.com")).unwrap();
    assert_ne!(pub_tok, bill_tok);

    for rule in [MaskRule::SaltedEmail, MaskRule::SaltedPhone, MaskRule::SaltedHash, MaskRule::FakeName] {
        let err = apply_mask_salted_checked(rule, "public", "users", "c", Some("x"), &[]).unwrap_err();
        assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "rule={rule:?}");
        let err_null = apply_mask_salted_checked(rule, "public", "users", "c", None, &[]).unwrap_err();
        assert_eq!(err_null.sqlstate, SqlState::INVALID_PARAMETER_VALUE, "null rule={rule:?}");

        let policy = MaskPolicy::new("public", "users", "c", rule).with_exempt_role("admin");
        assert_eq!(
            policy.apply_checked("reader", "main", Some("x")).unwrap_err().sqlstate,
            SqlState::INVALID_PARAMETER_VALUE
        );
        assert_eq!(
            policy.apply_salted_checked("reader", "main", Some("x"), &[]).unwrap_err().sqlstate,
            SqlState::INVALID_PARAMETER_VALUE
        );
        assert_eq!(policy.apply_checked("admin", "main", Some("x")).unwrap().as_deref(), Some("x"));

        let mut r = MaskRegistry::new();
        r.register(policy);
        assert_eq!(
            r.apply_column_checked("public", "users", "c", "reader", "main", Some("x")).unwrap_err().sqlstate,
            SqlState::INVALID_PARAMETER_VALUE
        );
    }

    for rule in [MaskRule::Keep, MaskRule::Redact, MaskRule::Nullify, MaskRule::Email, MaskRule::Phone, MaskRule::Last4, MaskRule::Sha256Hash] {
        assert!(apply_mask_salted_checked(rule, "public", "t", "c", Some("val"), &[]).is_ok());
        assert_eq!(apply_mask_salted_checked(rule, "public", "t", "c", None, &[]).unwrap(), None);
    }

    assert_eq!(
        apply_mask_salted_checked(MaskRule::Email, "públic", "用户", "メール", Some("日本語@例.jp"), salt).unwrap().as_deref(),
        Some("日***@例.jp")
    );
    assert_eq!(
        apply_mask_salted_checked(MaskRule::Last4, "públic", "用户", "カード", Some("🔐✨あいうえお"), salt).unwrap().as_deref(),
        Some("***いうえお")
    );
    assert!(
        apply_mask_salted_checked(MaskRule::FakeName, "públic", "用户", "名前", Some("山田太郎 🦀"), salt)
            .unwrap()
            .unwrap()
            .starts_with("User ")
    );
}

#[test]
fn mask_row_values_checked_projects_rows_and_rejects_empty_salt() {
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

    let masked = mask_row_values_checked(
        &reg,
        "public",
        "users",
        &cols,
        MaskContext::new("analyst", "main", b"secret-salt"),
        &row,
    )
    .unwrap();
    assert_eq!(masked[0].as_deref(), Some("1"));
    assert!(masked[1].as_deref().unwrap().starts_with("User "));
    assert!(masked[2].as_deref().unwrap().starts_with("user_"));
    assert_eq!(masked[3], None);

    let method_out = reg
        .mask_row_values_checked(
            "public",
            "users",
            &cols,
            MaskContext::new("admin", "dev", b"secret-salt"),
            &row,
        )
        .unwrap();
    assert_eq!(
        method_out,
        vec![
            Some("1".to_owned()),
            Some("Alice".to_owned()),
            Some("alice@example.com".to_owned()),
            None,
        ]
    );

    // Extra row cell beyond column list is passed through unchanged.
    let extra = reg
        .mask_row_values_checked(
            "public",
            "users",
            &["id"],
            MaskContext::new("analyst", "main", &[]),
            &[Some("1"), Some("trailing")],
        )
        .unwrap();
    assert_eq!(extra, vec![Some("1".to_owned()), Some("trailing".to_owned())]);

    // Empty salt with active keyed policy fails with 22023.
    let err = reg
        .mask_row_values_checked(
            "public",
            "users",
            &cols,
            MaskContext::new("analyst", "main", &[]),
            &row,
        )
        .unwrap_err();
    assert_eq!(err.sqlstate, SqlState::INVALID_PARAMETER_VALUE);

    // Exempt role + branch bypasses keyed rules even when salt is empty.
    let exempt = mask_row_values_checked(
        &reg,
        "public",
        "users",
        &cols,
        MaskContext::new("admin", "dev", &[]),
        &row,
    )
    .unwrap();
    assert_eq!(exempt[2].as_deref(), Some("alice@example.com"));
}

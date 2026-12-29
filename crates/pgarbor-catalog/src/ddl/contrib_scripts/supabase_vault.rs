//! Objects of the `supabase_vault` extension (`supabase_vault--0.3.1.sql`).

use super::super::contrib::{f, Script};

/// Version index 0 = `"0.3.1"`.
pub(crate) static SCRIPTS: &[Script] = &[Script {
    versions: (0, 0),
    types: &[],
    functions: &[
        f(
            "pg_vault_generate_key",
            &[],
            "bytea",
            false,
            "pg_vault_generate_key",
            false,
            b'v',
            true,
            b'r',
        ),
        f(
            "pg_vault_master_key",
            &[("bytea", "db_seed", b'i')],
            "bytea",
            false,
            "pg_vault_master_key",
            false,
            b's',
            true,
            b'r',
        ),
        f(
            "pg_vault_encrypt_b64",
            &[("text", "plaintext", b'i'), ("uuid", "key_id", b'i'), ("bytea", "master_key", b'i')],
            "text",
            false,
            "pg_vault_encrypt_b64",
            false,
            b'v',
            true,
            b'r',
        ),
        f(
            "pg_vault_decrypt_b64",
            &[("text", "ciphertext_b64", b'i'), ("uuid", "key_id", b'i'), ("bytea", "master_key", b'i')],
            "text",
            false,
            "pg_vault_decrypt_b64",
            false,
            b's',
            true,
            b'r',
        ),
    ],
    aggregates: &[],
    operators: &[],
    casts: &[],
    opclasses: &[],
}];

/// Follow-up SQL installing schema `vault`, tables, decrypted view, and helper functions.
/// Every secret is encrypted with AES-256-CTR + HMAC-SHA256 using a per-secret `key_id` and
/// a fresh CSPRNG nonce derived from either `vault.encryption_key` GUC or the per-DB random seed.
pub(crate) static SQL: &[&str] = &[
    "CREATE SCHEMA IF NOT EXISTS vault",
    "CREATE TABLE IF NOT EXISTS vault._config (
        id integer PRIMARY KEY,
        key_seed bytea NOT NULL,
        created_at timestamptz NOT NULL DEFAULT now()
    )",
    "REVOKE ALL ON TABLE vault._config FROM PUBLIC",
    "INSERT INTO vault._config (id, key_seed)
     VALUES (1, @extschema@.pg_vault_generate_key())
     ON CONFLICT (id) DO NOTHING",
    "CREATE TABLE IF NOT EXISTS vault.secrets (
        id uuid PRIMARY KEY DEFAULT gen_random_uuid(),
        name text,
        description text NOT NULL DEFAULT '',
        secret text NOT NULL,
        key_id uuid NOT NULL DEFAULT gen_random_uuid(),
        nonce bytea,
        created_at timestamptz NOT NULL DEFAULT now(),
        updated_at timestamptz NOT NULL DEFAULT now()
    )",
    "CREATE UNIQUE INDEX IF NOT EXISTS vault_secrets_name_idx
     ON vault.secrets (name) WHERE name IS NOT NULL",
    "CREATE OR REPLACE VIEW vault.decrypted_secrets AS
     SELECT
         s.id,
         s.name,
         s.description,
         s.secret,
         @extschema@.pg_vault_decrypt_b64(
             s.secret,
             s.key_id,
             @extschema@.pg_vault_master_key((SELECT c.key_seed FROM vault._config c WHERE c.id = 1))
         ) AS decrypted_secret,
         s.key_id,
         s.nonce,
         s.created_at,
         s.updated_at
     FROM vault.secrets s",
    "CREATE OR REPLACE FUNCTION vault.create_secret(
        new_secret text,
        new_name text DEFAULT NULL,
        new_description text DEFAULT ''
    ) RETURNS uuid
    LANGUAGE sql
    SECURITY DEFINER
    SET search_path = pg_catalog, vault, pg_temp
    AS $$
        WITH kid AS (SELECT pg_catalog.gen_random_uuid() AS id)
        INSERT INTO vault.secrets (name, description, secret, key_id)
        SELECT
            new_name,
            COALESCE(new_description, ''),
            @extschema@.pg_vault_encrypt_b64(
                new_secret,
                kid.id,
                @extschema@.pg_vault_master_key((SELECT c.key_seed FROM vault._config c WHERE c.id = 1))
            ),
            kid.id
        FROM kid
        RETURNING id
    $$",
    "REVOKE ALL ON FUNCTION vault.create_secret(text, text, text) FROM PUBLIC",
    "CREATE OR REPLACE FUNCTION vault.update_secret(
        secret_id uuid,
        new_secret text DEFAULT NULL,
        new_name text DEFAULT NULL,
        new_description text DEFAULT NULL
    ) RETURNS void
    LANGUAGE sql
    SECURITY DEFINER
    SET search_path = pg_catalog, vault, pg_temp
    AS $$
        UPDATE vault.secrets s
        SET
            secret = CASE
                WHEN new_secret IS NULL THEN s.secret
                ELSE @extschema@.pg_vault_encrypt_b64(
                    new_secret,
                    s.key_id,
                    @extschema@.pg_vault_master_key((SELECT c.key_seed FROM vault._config c WHERE c.id = 1))
                )
            END,
            name = COALESCE(new_name, s.name),
            description = COALESCE(new_description, s.description),
            updated_at = pg_catalog.now()
        WHERE s.id = secret_id
    $$",
    "REVOKE ALL ON FUNCTION vault.update_secret(uuid, text, text, text) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION @extschema@.pg_vault_generate_key() FROM PUBLIC",
    "REVOKE ALL ON FUNCTION @extschema@.pg_vault_master_key(bytea) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION @extschema@.pg_vault_encrypt_b64(text, uuid, bytea) FROM PUBLIC",
    "REVOKE ALL ON FUNCTION @extschema@.pg_vault_decrypt_b64(text, uuid, bytea) FROM PUBLIC",
];

#[cfg(test)]
mod tests {
    use super::SQL;

    #[test]
    fn vault_security_definer_functions_pin_search_path_and_revoke_public() {
        let create_fn = SQL.iter().find(|s| s.contains("FUNCTION vault.create_secret")).unwrap();
        let update_fn = SQL.iter().find(|s| s.contains("FUNCTION vault.update_secret")).unwrap();
        for sql in [create_fn, update_fn] {
            assert!(sql.contains("SECURITY DEFINER"));
            assert!(sql.contains("SET search_path = pg_catalog, vault, pg_temp"));
        }
        assert!(create_fn.contains("pg_catalog.gen_random_uuid()"));
        assert!(update_fn.contains("pg_catalog.now()"));
        assert!(SQL.contains(&"REVOKE ALL ON FUNCTION vault.create_secret(text, text, text) FROM PUBLIC"));
        assert!(SQL.contains(&"REVOKE ALL ON FUNCTION vault.update_secret(uuid, text, text, text) FROM PUBLIC"));
        assert!(SQL.contains(&"REVOKE ALL ON FUNCTION @extschema@.pg_vault_generate_key() FROM PUBLIC"));
        assert!(SQL.contains(&"REVOKE ALL ON FUNCTION @extschema@.pg_vault_master_key(bytea) FROM PUBLIC"));
        assert!(SQL.contains(&"REVOKE ALL ON FUNCTION @extschema@.pg_vault_encrypt_b64(text, uuid, bytea) FROM PUBLIC"));
        assert!(SQL.contains(&"REVOKE ALL ON FUNCTION @extschema@.pg_vault_decrypt_b64(text, uuid, bytea) FROM PUBLIC"));
    }
}

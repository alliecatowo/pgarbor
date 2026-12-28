//! Objects of the `sslinfo` extension (`sslinfo--1.2.sql`).
//!
//! Native zero-dependency implementation backed directly by `pg_catalog.pg_stat_ssl` for the
//! current backend (`WHERE pid = pg_catalog.pg_backend_pid()`).

use super::super::contrib::Script;

pub(crate) static SCRIPTS: &[Script] = &[];

/// Follow-up SQL defining `sslinfo` 1.2 functions.
pub(crate) static SQL: &[&str] = &[
    r#"CREATE OR REPLACE FUNCTION ssl_is_used()
    RETURNS boolean
    LANGUAGE sql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
        SELECT COALESCE(
            (SELECT s.ssl FROM pg_catalog.pg_stat_ssl s WHERE s.pid = pg_catalog.pg_backend_pid()),
            false
        )
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_version()
    RETURNS text
    LANGUAGE sql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
        SELECT CASE WHEN s.ssl THEN s.version ELSE NULL END
          FROM pg_catalog.pg_stat_ssl s
         WHERE s.pid = pg_catalog.pg_backend_pid()
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_cipher()
    RETURNS text
    LANGUAGE sql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
        SELECT CASE WHEN s.ssl THEN s.cipher ELSE NULL END
          FROM pg_catalog.pg_stat_ssl s
         WHERE s.pid = pg_catalog.pg_backend_pid()
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_client_cert_present()
    RETURNS boolean
    LANGUAGE sql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
        SELECT COALESCE(
            (SELECT s.ssl AND (s.client_dn IS NOT NULL OR s.client_serial IS NOT NULL)
               FROM pg_catalog.pg_stat_ssl s
              WHERE s.pid = pg_catalog.pg_backend_pid()),
            false
        )
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_client_serial()
    RETURNS numeric
    LANGUAGE sql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
        SELECT CASE
                 WHEN s.ssl AND (s.client_dn IS NOT NULL OR s.client_serial IS NOT NULL)
                 THEN s.client_serial
                 ELSE NULL
               END
          FROM pg_catalog.pg_stat_ssl s
         WHERE s.pid = pg_catalog.pg_backend_pid()
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_client_dn()
    RETURNS text
    LANGUAGE sql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
        SELECT CASE
                 WHEN s.ssl AND (s.client_dn IS NOT NULL OR s.client_serial IS NOT NULL)
                 THEN s.client_dn
                 ELSE NULL
               END
          FROM pg_catalog.pg_stat_ssl s
         WHERE s.pid = pg_catalog.pg_backend_pid()
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_issuer_dn()
    RETURNS text
    LANGUAGE sql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
        SELECT CASE
                 WHEN s.ssl AND (s.client_dn IS NOT NULL OR s.client_serial IS NOT NULL)
                 THEN s.issuer_dn
                 ELSE NULL
               END
          FROM pg_catalog.pg_stat_ssl s
         WHERE s.pid = pg_catalog.pg_backend_pid()
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_client_dn_field(text)
    RETURNS text
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
    DECLARE
        v_field text := $1;
        v_dn text;
        v_key text;
        v_part text;
        v_eq integer;
    BEGIN
        SELECT CASE
                 WHEN s.ssl AND (s.client_dn IS NOT NULL OR s.client_serial IS NOT NULL)
                 THEN s.client_dn
                 ELSE NULL
               END
          INTO v_dn
          FROM pg_catalog.pg_stat_ssl s
         WHERE s.pid = pg_catalog.pg_backend_pid();

        IF v_dn IS NULL THEN
            RETURN NULL;
        END IF;

        v_key := CASE v_field
            WHEN 'CN' THEN 'CN'
            WHEN 'commonName' THEN 'CN'
            WHEN 'O' THEN 'O'
            WHEN 'organizationName' THEN 'O'
            WHEN 'OU' THEN 'OU'
            WHEN 'organizationalUnitName' THEN 'OU'
            WHEN 'C' THEN 'C'
            WHEN 'countryName' THEN 'C'
            WHEN 'ST' THEN 'ST'
            WHEN 'stateOrProvinceName' THEN 'ST'
            WHEN 'L' THEN 'L'
            WHEN 'localityName' THEN 'L'
            WHEN 'DC' THEN 'DC'
            WHEN 'domainComponent' THEN 'DC'
            WHEN 'SN' THEN 'SN'
            WHEN 'surname' THEN 'SN'
            WHEN 'GN' THEN 'GN'
            WHEN 'givenName' THEN 'GN'
            WHEN 'UID' THEN 'UID'
            WHEN 'userId' THEN 'UID'
            WHEN 'emailAddress' THEN 'emailAddress'
            WHEN 'serialNumber' THEN 'serialNumber'
            WHEN 'title' THEN 'title'
            WHEN 'description' THEN 'description'
            WHEN 'street' THEN 'street'
            WHEN 'streetAddress' THEN 'street'
            WHEN 'postalCode' THEN 'postalCode'
            WHEN 'initials' THEN 'initials'
            WHEN 'generationQualifier' THEN 'generationQualifier'
            WHEN 'dnQualifier' THEN 'dnQualifier'
            WHEN 'pseudonym' THEN 'pseudonym'
            WHEN 'businessCategory' THEN 'businessCategory'
            WHEN 'organizationIdentifier' THEN 'organizationIdentifier'
            WHEN 'jurisdictionC' THEN 'jurisdictionC'
            WHEN 'jurisdictionCountryName' THEN 'jurisdictionC'
            WHEN 'jurisdictionST' THEN 'jurisdictionST'
            WHEN 'jurisdictionStateOrProvinceName' THEN 'jurisdictionST'
            WHEN 'jurisdictionL' THEN 'jurisdictionL'
            WHEN 'jurisdictionLocalityName' THEN 'jurisdictionL'
            ELSE NULL
        END;

        IF v_key IS NULL THEN
            RAISE EXCEPTION 'invalid X.509 field name: "%"', v_field
                USING ERRCODE = '22023';
        END IF;

        FOREACH v_part IN ARRAY pg_catalog.string_to_array(v_dn, '/') LOOP
            v_eq := position('=' IN v_part);
            IF v_eq > 0 AND left(v_part, v_eq - 1) = v_key THEN
                RETURN substr(v_part, v_eq + 1);
            END IF;
        END LOOP;

        RETURN NULL;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_issuer_field(text)
    RETURNS text
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
    DECLARE
        v_field text := $1;
        v_dn text;
        v_key text;
        v_part text;
        v_eq integer;
    BEGIN
        SELECT CASE
                 WHEN s.ssl AND (s.client_dn IS NOT NULL OR s.client_serial IS NOT NULL)
                 THEN s.issuer_dn
                 ELSE NULL
               END
          INTO v_dn
          FROM pg_catalog.pg_stat_ssl s
         WHERE s.pid = pg_catalog.pg_backend_pid();

        IF v_dn IS NULL THEN
            RETURN NULL;
        END IF;

        v_key := CASE v_field
            WHEN 'CN' THEN 'CN'
            WHEN 'commonName' THEN 'CN'
            WHEN 'O' THEN 'O'
            WHEN 'organizationName' THEN 'O'
            WHEN 'OU' THEN 'OU'
            WHEN 'organizationalUnitName' THEN 'OU'
            WHEN 'C' THEN 'C'
            WHEN 'countryName' THEN 'C'
            WHEN 'ST' THEN 'ST'
            WHEN 'stateOrProvinceName' THEN 'ST'
            WHEN 'L' THEN 'L'
            WHEN 'localityName' THEN 'L'
            WHEN 'DC' THEN 'DC'
            WHEN 'domainComponent' THEN 'DC'
            WHEN 'SN' THEN 'SN'
            WHEN 'surname' THEN 'SN'
            WHEN 'GN' THEN 'GN'
            WHEN 'givenName' THEN 'GN'
            WHEN 'UID' THEN 'UID'
            WHEN 'userId' THEN 'UID'
            WHEN 'emailAddress' THEN 'emailAddress'
            WHEN 'serialNumber' THEN 'serialNumber'
            WHEN 'title' THEN 'title'
            WHEN 'description' THEN 'description'
            WHEN 'street' THEN 'street'
            WHEN 'streetAddress' THEN 'street'
            WHEN 'postalCode' THEN 'postalCode'
            WHEN 'initials' THEN 'initials'
            WHEN 'generationQualifier' THEN 'generationQualifier'
            WHEN 'dnQualifier' THEN 'dnQualifier'
            WHEN 'pseudonym' THEN 'pseudonym'
            WHEN 'businessCategory' THEN 'businessCategory'
            WHEN 'organizationIdentifier' THEN 'organizationIdentifier'
            WHEN 'jurisdictionC' THEN 'jurisdictionC'
            WHEN 'jurisdictionCountryName' THEN 'jurisdictionC'
            WHEN 'jurisdictionST' THEN 'jurisdictionST'
            WHEN 'jurisdictionStateOrProvinceName' THEN 'jurisdictionST'
            WHEN 'jurisdictionL' THEN 'jurisdictionL'
            WHEN 'jurisdictionLocalityName' THEN 'jurisdictionL'
            ELSE NULL
        END;

        IF v_key IS NULL THEN
            RAISE EXCEPTION 'invalid X.509 field name: "%"', v_field
                USING ERRCODE = '22023';
        END IF;

        FOREACH v_part IN ARRAY pg_catalog.string_to_array(v_dn, '/') LOOP
            v_eq := position('=' IN v_part);
            IF v_eq > 0 AND left(v_part, v_eq - 1) = v_key THEN
                RETURN substr(v_part, v_eq + 1);
            END IF;
        END LOOP;

        RETURN NULL;
    END;
    $$"#,
    r#"CREATE OR REPLACE FUNCTION ssl_extension_info(
        OUT name text,
        OUT value text,
        OUT critical boolean
    ) RETURNS SETOF record
    LANGUAGE plpgsql
    VOLATILE
    STRICT
    PARALLEL RESTRICTED
    AS $$
    BEGIN
        RETURN;
    END;
    $$"#,
];

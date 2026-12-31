use super::*;
use crate::catalog_data::builtin_proc;
use crate::context::{IoConfig, TestSession};
use crate::datum::TypeId;
use crate::registry::builtin_env;
use pgarbor_common::Oid;

/// Deterministic message of length `n`: byte i = (7i + 3) mod 256.
fn pattern(n: usize) -> Vec<u8> {
    (0..n).map(|i| ((i * 7 + 3) & 0xFF) as u8).collect()
}

fn hex(b: &[u8]) -> String {
    hex_lower(b)
}

/// Run a registry-resolved scalar implementation directly (strictness is the dispatcher's job).
fn call(oid: Oid, args: &[Datum]) -> Result<Datum> {
    let proc = builtin_proc(oid).expect("proc exists in catalog_data");
    let f = match lookup(proc) {
        Some(FuncImpl::Scalar(f)) => f,
        other => panic!("expected scalar crypto implementation, got {other:?}"),
    };
    let arg_types: Vec<TypeId> = proc.arg_types.iter().map(|&o| TypeId::of(o)).collect();
    let io = IoConfig::default();
    let session = TestSession::default();
    let ctx = FuncCtx {
        env: builtin_env(),
        io: &io,
        session: &session,
        arg_types: &arg_types,
        result_type: TypeId::of(proc.ret),
        collation: 0,
    };
    f(args, &ctx)
}

#[test]
fn md5_rfc1321_vectors() {
    assert_eq!(hex(&md5(b"").unwrap()), "d41d8cd98f00b204e9800998ecf8427e");
    assert_eq!(hex(&md5(b"a").unwrap()), "0cc175b9c0f1b6a831c399e269772661");
    assert_eq!(hex(&md5(b"abc").unwrap()), "900150983cd24fb0d6963f7d28e17f72");
    assert_eq!(
        hex(&md5(b"message digest").unwrap()),
        "f96b697d7cb7938d525a2f31aaf161d0"
    );
    assert_eq!(
        hex(&md5(b"The quick brown fox jumps over the lazy dog").unwrap()),
        "9e107d9d372bb6826bd81d3542a419d6"
    );
}

#[test]
fn sha2_fips_vectors() {
    assert_eq!(
        hex(&sha256(b"abc").unwrap()),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        hex(&sha256(b"").unwrap()),
        "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    );
    assert_eq!(
        hex(&sha224(b"").unwrap()),
        "d14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f"
    );
    assert_eq!(
        hex(&sha224(b"abc").unwrap()),
        "23097d223405d8228642a477bda255b32aadbce4bda0b3f7e36c9da7"
    );
    assert_eq!(
        hex(&sha384(b"").unwrap()),
        "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b"
    );
    assert_eq!(
        hex(&sha512(b"abc").unwrap()),
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
    );
    assert_eq!(
        hex(&sha512(b"").unwrap()),
        "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
    );
}

/// Reference digests for lengths around every padding boundary (0, 55/56, 63/64, 111/112, 127/128).
/// Columns: length, md5, sha224, sha256, sha384, sha512, crc32 (IEEE), crc32c.
#[test]
fn padding_boundary_vectors() {
    type Vector<'a> = (usize, &'a str, &'a str, &'a str, &'a str, &'a str, u32, u32);
    let rows: &[Vector<'_>] = &[
        (0, "d41d8cd98f00b204e9800998ecf8427e", "d14a028c2a3a2bc9476102bb288234c415a2b01f828ea62ac5b3e42f",
         "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
         "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b",
         "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e",
         0, 0),
        (3, "c9aee4810523ef8658121b8d492c6b41", "956a7e9eeefc4f6175e8cd337cd28a80f6a0a988b3fe0ed647b4a953",
         "6ab0dba1f4f1dfbb37b4f9eeb092c09fca4900ad32bdcd147d8dde35d6c87c35",
         "de5060203c58b419f136c17666d339a05705575827e3600f0475f6fb3089870aede26c5a0903dea5938bcded4ee9e619",
         "8853167ab14c043919981a6409307ef68b5b726f4b80dcab259daa24b7cabcb8b4bbfd3e2e36ed98465059661f672e6529cdcc673e7eabfa78dd3186745b112a",
         1834528563, 3526284339),
        (55, "52c0e574e1198de5fe3f8f11440dcb1b", "703a7d6e61c83903b5db54ddf6dda2268211b47c90bbdac2ed306d8a",
         "e7313d333c272e639f790978283f9eb392e843d0f29b7016828bb1daa4aac70b",
         "fc2728f452750d08b5dbad1aea53202e7fc19c06894d13e36c433b0444a899277c49f16e0577c03db0f0605578836ef6",
         "14fd424b1fcadee624da946ab03f7e1def7c0d6e00f689594319881a26ff30b875ba4c622ac13100c8cc784c9c2eb23159aecbb4a02e3999062f551193e2b256",
         818496530, 2901753791),
        (56, "46c9907fc908ee68b1e7b8e71286a518", "850fef35478d7a94a417713dbded4a39c18be2b40e6f20f47066d306",
         "4324d65f3c103567f5589c710bc08f8523f929a9272e3af36fc968e52abc6c27",
         "6c969a865f38d2eaac60b7963a84c97ba27bcb76e589cbe1e2e89ead6aee4ad0337a4268f054be49c604ddd99692036d",
         "480fa85be41ef55a41208ca28ffc8743c91cf7d24758defe6f95bfb16de614fc86b701034896b047dd571de4318853d80e0809df162f1752cb26da6ddb94a0dd",
         3411939512, 4223354084),
        (63, "a62f6d59e837867693f042f5b8f5a236", "246a939bfdd1eedb1ad51b53a250d197b5752aab09580b7f1df50df7",
         "81c80242132f230c3bd41b3e63bbcff16107339549214a99614ff26664625055",
         "be67a9a1162c1d97f183980dc811f4f4f835b8b850eb32ecbf87397b26369bc6646a8f2234940dcff142b627c8e21ebb",
         "ecd42a703a4e93e163d60d55e3785b1a763838b0351bc2e6f7c94b4bfb24f9aa15da5d744ebcebe11f0fc4315d45ba3a047b6e60e07448357f2795bf34b73502",
         3073707050, 1084851031),
        (64, "7160b8fb5e9e4023d549c3971fbaeead", "e480c1c21ffd3f109fc0cde0daf967c748932b64f8e259d98db17420",
         "39e3d7b6b5d075d37d053ad89b24b41bef4f3c29760c84447cab3f3be1882241",
         "99d26430f561864c2f7d90b68650b960c86c85d6bf7f54ceeee404bdd59663a7f05588b5c750b862a2a24f6a9ad4c050",
         "8f3cc30b3fb5bf963688a46488249248ac2c67f0f85a145233c6c1e3c16dcd1df634c07d1d31da02576f65b9cf64e1c3fdb318b689b8a14e2e9552bcf30fb133",
         3420056816, 679803379),
        (111, "13f00cb15f0c3fe588d1c17cde14b38f", "5d5ba2469a7db3e3d5b622bdefbb8fef5582222b0f3dd41db4b62075",
         "67d9492e628fd376e0b2efec8ca2b99b123e202cf620deb270728df979b2f73e",
         "341388a9dc2275074e90cf394323761919761c805fd9e370977c9966a0e8c81a52135f02577670b0071638a4a26dbc31",
         "68cffa6d0d76f309c9ce0d35280939f8e25990c43b7b086ccdf709be35b07d4ddba599541ff2b1c19d34ea49aeafb9659adb7ac3c0b078bb30a22d57fc6687ef",
         1379087543, 4139396665),
        (112, "5fe6a9f76b541ec645559589da9a088a", "df564afcb13bf4a0b08d0d3132418ad63f523107e6003f3506167a5b",
         "96b928cff8528dbb99602c709a65b846cb6467acb8b722f0d758e4dc27bfc508",
         "619cc5d06138526d70659eccf602d197e63e1050e22039a7feb40a30a5b2b08fb03729e291df12f8c576e6f1cd8af22a",
         "d0865c524d1dddf7c23b799c413f5adcd7caefd3f66a9b49750ec81066012c25a8bcf94ddea6dc525691673097ca40e0101e897fc97218cfdb0704084e2bef4b",
         2397288125, 1469691090),
        (127, "acce2474d6cc8302120d09c818d17ef7", "f2d23206c9419be75e54c12e79b49903565a9240f09d0bf15c548ed4",
         "a8d23e75d936f303d248888d9b165ee543f4cbafcad3c9dd2a79bd84faa11d07",
         "f8234ab81f5f9641c656680825a9bbb3c2616bcc80b65d5e479a4d96742e1b8742330c9e8256ef5f03caa932487044ca",
         "e0b6a20f1c0c88970a9340152cd5a1c1ecf3d3b8de55102741879438079473540133b812706e5dbec322c8c9523b6fc8c6d16ee626e87ad5fe3d2916afedc369",
         4021710250, 36820307),
        (128, "10b2da1a82f16d99a81a7203fe9f02cb", "6df983e89c8c13cecdfb5f16fc67792ae3c4d062df69124d889a396f",
         "d2742f1f4ac6bb7ca2b239ee18402ba8b3f9f8e652d2a72973c2b9ba11c08cf6",
         "e8480e9c4dd90f88104a79cbaccec48edbd798a142b4f241d726dc252f1502350e824c7d18dadd59d7d716919fb8f9bf",
         "99b16f17aa0b969a5b8f08f367719d516e330ccd2660b6f0688ec031dbc783de50a1cd185a2568dba75070a2403d17d4741d163578515dfd2ff756ddfe4d47b1",
         3177000449, 751947902),
        (200, "4c79b81ac94bad7a875519ce6b964c66", "67e6d447872d6de5f0a53915ac4e88b60f08895e33f8453500d5bd30",
         "2c7e18c942ef065b526a2d4e5546283749cd3ddfb51d8fc71f42717363685f46",
         "8deb83535fa35d2f493c6c3695b1057b19232d2f531a0d398d2b958413855aa1594b6bcca0ddcbd24a981330a7ff1cc1",
         "cca3c0276046ef9f2897bdfc3ec330f77f4959914b1462bd581b232ddb3e9aa98acf5f5a2b21c7f49d2e43721daa61a2b5cee6af6052dfeb766e66ddb0d1719c",
         267479299, 184462485),
    ];
    for &(len, md5_hex, sha224_hex, sha256_hex, sha384_hex, sha512_hex, crc, crcc) in rows {
        let data = pattern(len);
        assert_eq!(hex(&md5(&data).unwrap()), md5_hex, "md5 len {len}");
        assert_eq!(hex(&sha224(&data).unwrap()), sha224_hex, "sha224 len {len}");
        assert_eq!(hex(&sha256(&data).unwrap()), sha256_hex, "sha256 len {len}");
        assert_eq!(hex(&sha384(&data).unwrap()), sha384_hex, "sha384 len {len}");
        assert_eq!(hex(&sha512(&data).unwrap()), sha512_hex, "sha512 len {len}");
        assert_eq!(crc32_ieee(&data), crc, "crc32 len {len}");
        assert_eq!(crc32c(&data), crcc, "crc32c len {len}");
    }
}

#[test]
fn crc_vectors() {
    assert_eq!(crc32_ieee(b"The quick brown fox jumps over the lazy dog"), 1_095_738_169);
    assert_eq!(crc32_ieee(b""), 0);
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(crc32c(b""), 0);
}

#[test]
fn lookup_covers_every_crypto_proc() {
    for oid in [2311u32, 2321, 3419, 3420, 3421, 3422, 6364, 6365] {
        let proc = builtin_proc(oid).expect("catalog row");
        assert!(matches!(lookup(proc), Some(FuncImpl::Scalar(_))), "oid {oid} ({})", proc.name);
    }
    // Unknown prosrc (not a crypto symbol) resolves to nothing.
    let other = builtin_proc(2311).expect("catalog row");
    let mut unknown = *other;
    unknown.prosrc = "md5_nonexistent";
    assert!(lookup(&unknown).is_none());
}

#[test]
fn sql_md5_text() {
    assert_eq!(
        call(2311, &[Datum::Text("abc".to_string())]).unwrap(),
        Datum::Text("900150983cd24fb0d6963f7d28e17f72".to_string())
    );
    assert_eq!(
        call(2311, &[Datum::Text(String::new())]).unwrap(),
        Datum::Text("d41d8cd98f00b204e9800998ecf8427e".to_string())
    );
}

#[test]
fn sql_md5_bytea_and_sha() {
    assert_eq!(
        call(2321, &[Datum::Bytea(b"abc".to_vec())]).unwrap(),
        Datum::Text("900150983cd24fb0d6963f7d28e17f72".to_string())
    );
    match call(3420, &[Datum::Bytea(b"abc".to_vec())]).unwrap() {
        Datum::Bytea(b) => assert_eq!(
            hex(&b),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        ),
        other => panic!("sha256 returned {other:?}"),
    }
    match call(3419, &[Datum::Bytea(Vec::new())]).unwrap() {
        Datum::Bytea(b) => assert_eq!(b.len(), 28),
        other => panic!("sha224 returned {other:?}"),
    }
    match call(3422, &[Datum::Bytea(b"abc".to_vec())]).unwrap() {
        Datum::Bytea(b) => assert_eq!(b.len(), 64),
        other => panic!("sha512 returned {other:?}"),
    }
}

#[test]
fn sql_crc_returns_unsigned_int8() {
    let fox = Datum::Bytea(b"The quick brown fox jumps over the lazy dog".to_vec());
    assert_eq!(call(6364, std::slice::from_ref(&fox)).unwrap(), Datum::Int8(1_095_738_169));
    assert_eq!(call(6365, &[Datum::Bytea(b"123456789".to_vec())]).unwrap(), Datum::Int8(0xE306_9283));
}

#[test]
fn sql_wrong_variant_is_an_error_not_a_panic() {
    assert!(call(2311, &[Datum::Int4(1)]).is_err());
    assert!(call(3420, &[Datum::Text("abc".to_string())]).is_err());
    assert!(call(6364, &[]).is_err());
}

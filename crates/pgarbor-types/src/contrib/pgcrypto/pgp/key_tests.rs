use super::*;

fn hex_big(s: &str) -> BigUint {
    BigUint::parse_bytes(s.as_bytes(), 16).unwrap_or_else(|| panic!("bad hex test vector"))
}

/// Build a deterministic 384-bit RSA keypair from two fixed verified primes for unit tests.
fn test_rsa_key() -> Key {
    let p = hex_big("ffffffffffffffffffffffffffffff61");
    let q = hex_big("fffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f");
    let n = &p * &q;
    let e = BigUint::from(65537u32);
    let one = BigUint::from(1u8);
    let phi = (&p - &one) * (&q - &one);
    let d = mod_inv(&e, &phi).unwrap_or_else(|| panic!("test e invertible"));
    Key {
        algorithm: RSA,
        id: [1, 2, 3, 4, 5, 6, 7, 8],
        public: vec![Mpi::of(&n).ok().unwrap(), Mpi::of(&e).ok().unwrap()],
        secret: vec![Mpi::of(&d).ok().unwrap(), Mpi::of(&p).ok().unwrap(), Mpi::of(&q).ok().unwrap(), Mpi::of(&one).ok().unwrap()],
    }
}

/// RFC 2409 Oakley Group 2 (1024-bit safe prime), generator `g = 2`.
fn test_elgamal_key() -> Key {
    let p = hex_big(
        "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD1\
         29024E088A67CC74020BBEA63B139B22514A08798E3404DD\
         EF9519B3CD3A431B302B0A6DF25F14374FE1356D6D51C245\
         E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED\
         EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE65381\
         FFFFFFFFFFFFFFFF",
    );
    let g = BigUint::from(2u8);
    let x = hex_big("00123456789abcdef0123456789abcdef0123456789abcdef0123456789abcde");
    let y = g.modpow(&x, &p);
    Key {
        algorithm: ELGAMAL,
        id: [9, 8, 7, 6, 5, 4, 3, 2],
        public: vec![Mpi::of(&p).ok().unwrap(), Mpi::of(&g).ok().unwrap(), Mpi::of(&y).ok().unwrap()],
        secret: vec![Mpi::of(&x).ok().unwrap()],
    }
}

#[test]
fn ct_power_matches_biguint_modpow() {
    let cases: &[(&str, &str, &str)] = &[
        ("123456789", "0", "1000000007"),
        ("123456789", "1", "1000000007"),
        ("123456789", "2", "1000000007"),
        ("123456789", "65537", "1000000007"),
        ("2", "1000000005", "1000000007"),
        ("987654321098765432109876543210987654321", "1234567890123456789012345678901", "170141183460469231731687303715884105727"),
        ("0xabcdef0123456789fedcba98765432100123456789abcdef", "0x10001", "0xffffffffffffffffffffffffffffff61"),
        ("0x123456789abcdef0123456789abcdef0", "0x5555555555555555aaaaaaaa55555555", "0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2f"),
    ];
    for &(b, e, m) in cases {
        let parse = |s: &str| {
            if let Some(h) = s.strip_prefix("0x") {
                BigUint::parse_bytes(h.as_bytes(), 16).unwrap()
            } else {
                BigUint::parse_bytes(s.as_bytes(), 10).unwrap()
            }
        };
        let (base, exp, modulus) = (parse(b), parse(e), parse(m));
        let got = match power(&base, &exp, &modulus) {
            Ok(v) => v,
            Err(_) => panic!("power failed for base={b} exp={e} mod={m}"),
        };
        let want = base.modpow(&exp, &modulus);
        assert_eq!(got, want, "base={b} exp={e} mod={m}");
    }
    assert!(power(&BigUint::from(3u32), &BigUint::from(5u32), &BigUint::from(10u32)).is_err());
}

#[test]
fn rsa_and_elgamal_roundtrip_and_deterministic_blinding() {
    let rsa = test_rsa_key();
    let sk = b"0123456789abcdef";
    let body = rsa.wrap(7, sk).ok().unwrap();
    let mut logs = Vec::new();
    let (cipher, got_sk) = rsa.unwrap(&body, &mut |m| logs.push(m.to_string())).ok().unwrap();
    assert_eq!(cipher, 7);
    assert_eq!(got_sk, sk);
    assert!(logs.is_empty());

    // Deterministic blinding helper check with explicit invertible r.
    let n = rsa.public[0].number();
    let e = rsa.public[1].number();
    let d = rsa.secret[0].number();
    let r = BigUint::from(123456789u64);
    let r_inv = mod_inv(&r, &n).unwrap();
    let msg = BigUint::from(0x0002_dead_beef_cafe_babe_u128);
    let c = msg.modpow(&e, &n);
    let blinded = rsa_decrypt_blinded(&c, &n, &e, &d, &r, &r_inv).ok().unwrap();
    let recovered = BigUint::new(blinded.0.iter().flat_map(|&w| [w as u32, (w >> 32) as u32]).collect());
    assert_eq!(recovered, msg);

    // Full ElGamal wrap/unwrap roundtrip (1024-bit safe prime, blinded decryption + inversion).
    let eg = test_elgamal_key();
    let eg_sk = b"fedcba98765432100123456789abcdef";
    let eg_body = eg.wrap(9, eg_sk).ok().unwrap();
    let (eg_cipher, got_eg_sk) = eg.unwrap(&eg_body, &mut |m| logs.push(m.to_string())).ok().unwrap();
    assert_eq!(eg_cipher, 9);
    assert_eq!(got_eg_sk, eg_sk);
    assert!(logs.is_empty());

    // Deterministic ElGamal blinding helper check (with short secret exponent padded to p limbs).
    let p = eg.public[0].number();
    let g = eg.public[1].number();
    let y = eg.public[2].number();
    let x = eg.secret[0].number();
    let k = BigUint::from(4242424242u64);
    let c1 = g.modpow(&k, &p);
    let c2 = (&msg * y.modpow(&k, &p)) % &p;
    let s = BigUint::from(7777777u64);
    let b = BigUint::from(9999991u64);
    let eg_blinded = elgamal_decrypt_blinded(
        &c1,
        &c2,
        &ElGamalKey { p: &p, g: &g, y: &y, x: &x },
        &s,
        &b,
    )
    .ok()
    .unwrap();
    let eg_recovered = BigUint::new(eg_blinded.0.iter().flat_map(|&w| [w as u32, (w >> 32) as u32]).collect());
    assert_eq!(eg_recovered, msg);
}

#[test]
fn pkcs1_v15_tampering_returns_unified_error() {
    let rsa = test_rsa_key();
    let n = rsa.public[0].number();
    let e = rsa.public[1].number();
    let mod_bytes = rsa.public[0].data.len();

    let make_body = |em: &[u8]| -> Vec<u8> {
        let m = BigUint::from_bytes_be(em);
        let c = m.modpow(&e, &n);
        let mut body = vec![3];
        body.extend_from_slice(&rsa.id);
        body.push(RSA);
        body.extend(Mpi::of(&c).ok().unwrap().written());
        body
    };

    // Valid baseline frame of exact modulus length.
    let sk = [0x42u8; 16];
    let sum = sk.iter().fold(0u16, |acc, &b| acc.wrapping_add(u16::from(b)));
    let pad_len = mod_bytes - 2 - 1 - 1 - sk.len() - 2;
    let mut valid_em = vec![0u8; mod_bytes];
    valid_em[0] = 0x00;
    valid_em[1] = 0x02;
    for b in &mut valid_em[2..2 + pad_len] {
        *b = 0x55;
    }
    valid_em[2 + pad_len] = 0x00;
    valid_em[3 + pad_len] = 7;
    valid_em[4 + pad_len..4 + pad_len + sk.len()].copy_from_slice(&sk);
    valid_em[mod_bytes - 2..].copy_from_slice(&sum.to_be_bytes());
    assert_eq!(rsa.unwrap(&make_body(&valid_em), &mut |_| {}).ok().unwrap(), (7, sk.to_vec()));

    // Craft distinct failure modes: bad leading byte, bad block type, zero in first 8 pad bytes,
    // short padding (< 8), missing separator, oversize session key (> 32), bad checksum,
    // and trailing packet byte. All must produce the exact same error and debug log.
    let mut bad_first = valid_em.clone();
    bad_first[0] = 0x01;
    let mut bad_bt = valid_em.clone();
    bad_bt[1] = 0x01;
    let mut zero_in_pad = valid_em.clone();
    zero_in_pad[5] = 0x00;
    let mut no_sep = valid_em.clone();
    no_sep[2 + pad_len] = 0x77;
    let mut bad_cksum = valid_em.clone();
    bad_cksum[mod_bytes - 1] ^= 0x01;
    let mut bad_cipher_len = vec![0x55u8; mod_bytes];
    bad_cipher_len[0] = 0x00;
    bad_cipher_len[1] = 0x02;
    bad_cipher_len[10] = 0x00; // session key len = mod_bytes - 14 > 32
    let mut short_pad = vec![0x55u8; mod_bytes];
    short_pad[0] = 0x00;
    short_pad[1] = 0x02;
    short_pad[9] = 0x00; // only 7 pad bytes
    let mut trailing_pkt = make_body(&valid_em);
    trailing_pkt.push(0xAA);

    let cases = [make_body(&bad_first),
        make_body(&bad_bt),
        make_body(&zero_in_pad),
        make_body(&no_sep),
        make_body(&bad_cksum),
        make_body(&bad_cipher_len),
        make_body(&short_pad),
        trailing_pkt];
    let expected_msg = Error::from(Fault::WrongKey).0.message.clone();
    for (idx, body) in cases.iter().enumerate() {
        let mut logs = Vec::new();
        let err = match rsa.unwrap(body, &mut |m| logs.push(m.to_string())) {
            Ok(_) => panic!("tampered case {idx} unexpectedly succeeded"),
            Err(e) => e,
        };
        assert_eq!(err.0.message, expected_msg, "case {idx} leaked distinct error message");
        assert_eq!(logs, vec!["pubenc decryption failed".to_string()], "case {idx} leaked debug message");
    }
}

#[test]
fn zeroize_helpers_clear_secret_buffers() {
    let mut bytes = [0xAAu8; 32];
    zeroize_u8(&mut bytes);
    for b in &bytes {
        // SAFETY: `b` is a valid, aligned, dereferenceable reference into the initialized stack array `bytes`.
        assert_eq!(unsafe { std::ptr::read_volatile(b) }, 0);
    }
    let mut limbs = [0xDEAD_BEEF_CAFE_BABEu64; 8];
    zeroize_u64(&mut limbs);
    for w in &limbs {
        // SAFETY: `w` is a valid, aligned, dereferenceable reference into the initialized stack array `limbs`.
        assert_eq!(unsafe { std::ptr::read_volatile(w) }, 0);
    }
}

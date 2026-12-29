#[test]
fn input_leniency_matches_postgresql() {
    assert!(super::parse_inet("2001:db8::1:/64", false).is_ok());
    assert!(super::parse_inet("2001:db8::1:", false).is_err());
    assert!(super::parse_macaddr8("08:00:2b:01:02:03:04:05x").is_ok());
    assert!(super::parse_macaddr8("08:00:2b:01:02:03 x").is_err());
}

use super::*;

fn inet_text(s: &str) -> String {
    parse_inet(s, false).unwrap().text(false)
}

#[test]
fn masks_beyond_the_written_octets_and_padded_v6_masks_are_refused() {
    for bad in ["1.2/24", "1.2.3/32", "::1/064", "::/00"] {
        assert!(parse_inet(bad, false).is_err(), "{bad}");
    }
    for good in ["1.2/23", "1.2.3/24", "1.2.3/31", "1.2.3.4/08", "::1/0"] {
        assert!(parse_inet(good, false).is_ok(), "{good}");
    }
}

#[test]
fn ipv6_compression_matches_postgres() {
    assert_eq!(inet_text("::ffff:5"), "::255.255.0.5");
    assert_eq!(inet_text("::ffff:1.2.3/120"), "::ffff:1.2.3.0/120");
    assert_eq!(inet_text("::5"), "::5");
    assert_eq!(inet_text("1:0:0:2:0:0:0:3"), "1:0:0:2::3");
    assert_eq!(inet_text("1:2:3:4:5:6:7::"), "1:2:3:4:5:6:7:0");
}

#[test]
fn cidr_classful_defaults_and_abbreviations() {
    let cidr = |s: &str| parse_inet(s, true).unwrap().text(true);
    assert_eq!(cidr("224"), "224.0.0.0/4");
    assert_eq!(cidr("128.1"), "128.1.0.0/16");
    assert_eq!(cidr("0xc0a8/16"), "192.168.0.0/16");
    let abbrev = |s: &str| parse_inet(s, true).unwrap().cidr_abbrev();
    assert_eq!(abbrev("0.0.0.0/0"), "0/0");
    assert_eq!(abbrev("10.0.0.0/17"), "10.0.0/17");
    assert_eq!(abbrev("2001:db8::/32"), "2001:db8/32");
    assert_eq!(abbrev("::ffff:1.2.3.0/120"), "::ffff:1.2.3/120");
}

#[test]
fn sort_keys_follow_network_order() {
    let values: Vec<Inet> = [
        "0.0.0.0/0", "10.0.0.0/8", "10.0.0.1/8", "10.0.0.0/16", "10.0.0.0", "128.0.0.0/1",
        "::/0", "::1",
    ]
    .iter()
    .map(|s| parse_inet(s, false).unwrap())
    .collect();
    for a in &values {
        for b in &values {
            let (mut x, mut y) = (Vec::new(), Vec::new());
            a.sort_key(&mut x);
            b.sort_key(&mut y);
            assert_eq!(x.cmp(&y), a.pg_cmp(b), "{a:?} {b:?}");
        }
    }
}

#[test]
fn mac_layouts() {
    assert_eq!(parse_macaddr(" 8:0:2b:1:2:3 ").unwrap(), [8, 0, 0x2b, 1, 2, 3]);
    assert_eq!(parse_macaddr("0800-2b01-0203").unwrap(), [8, 0, 0x2b, 1, 2, 3]);
    assert!(parse_macaddr("08:00-2b:01:02:03").is_err());
    assert_eq!(parse_macaddr8("08002b:010203").unwrap(), [8, 0, 0x2b, 0xff, 0xfe, 1, 2, 3]);
    assert!(parse_macaddr8("08:00:2b:01:02:03:04").is_err());
}

mod macaddr_hex_prefix_tests {
    use super::parse_macaddr;

    #[test]
    fn octets_take_sign_and_hex_prefix_as_sscanf_does() {
        let mac = [8, 0, 0x2b, 1, 2, 3];
        assert_eq!(parse_macaddr("0x08:00:2b:01:02:03").ok(), Some(mac));
        assert_eq!(parse_macaddr("+8:-0:+2b:0x1:0X2:3").ok(), Some(mac));
        assert_eq!(parse_macaddr("0x:00:2b:01:02:03").ok(), Some([0, 0, 0x2b, 1, 2, 3]));
        assert!(parse_macaddr("0x08002b010203").is_err());
        assert!(parse_macaddr("-1:0:0:0:0:0").is_err());
    }
}

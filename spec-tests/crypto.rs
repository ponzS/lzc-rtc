use super::*;

fn hex<const N: usize>(s: &str) -> [u8; N] {
    assert_eq!(s.len(), 2 * N);
    std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap())
}

#[test]
fn rfc3711_appendix_b3() {
    let c = platform::default_provider();
    let k = &hex::<16>("E1F97A0D3E018BE0D64FA32C06DE4139");
    let s = &hex::<14>("0EC675AD498AFEEBB6960B3AABE6");
    assert_eq!(
        expand::<16>(&c, k, s, 0),
        hex("C61E7A93744F39EE10734AFE3FF7A087")
    );
    assert_eq!(
        expand::<20>(&c, k, s, 1),
        hex("CEBE321F6FF7716B6FD4AB49AF256A156D38BAA4")
    );
    assert_eq!(
        expand::<14>(&c, k, s, 2),
        hex("30CBBC08863D8C85D49DB34A9AE1")
    );
}

#[test]
fn srtcp_authenticates_before_updating_the_replay_window() {
    let c = platform::default_provider();
    let report = [0x81, 206, 0, 2, 0, 0, 0, 4, 0, 0, 0, 7];
    for (profile, n) in [
        (SrtpProfile::AES128_CM_SHA1_80, 60),
        (SrtpProfile::AEAD_AES_128_GCM, 56),
        (SrtpProfile::AEAD_AES_256_GCM, 88),
    ] {
        let bytes: Vec<u8> = (1..=n).collect();
        let mut a = Keys::new(&c, &bytes, profile, true).unwrap();
        let mut b = Keys::new(&c, &bytes, profile, false).unwrap();
        let zero = a.control(4, &report).unwrap();
        let one = a.control(4, &report).unwrap();
        assert!(a.receive(&zero).is_none());
        for i in 0..one.len() {
            let mut forged = one.clone();
            forged[i] ^= 1;
            assert!(b.receive(&forged).is_none());
            assert!(b.receive(&one[..i]).is_none());
        }
        assert_eq!(b.receive(&one).unwrap(), report);
        assert_eq!(b.receive(&zero).unwrap(), report);
        assert!(b.receive(&one).is_none());
        let old = a.control(4, &report).unwrap();
        a.index += 64;
        assert_eq!(b.receive(&a.control(4, &report).unwrap()).unwrap(), report);
        assert!(b.receive(&old).is_none());
        a.index = 1 << 31;
        assert!(matches!(a.control(4, &report), Err(Error::Crypto)));
    }
}

#[test]
fn ice_requires_authenticated_nomination_and_keeps_the_selected_address() {
    use crate::ice::Ice;
    let now = Instant::now();
    let hmac = platform::default_provider().sha1_hmac_provider;
    let key = "secret-for-authenticated-checks";
    let remote_key = "peer-key-for-authenticated-checks";
    let mut ice = Ice::new(
        "sender:viewer".to_owned(),
        key.to_owned(),
        remote_key.to_owned(),
        hmac,
    )
    .unwrap();
    let from = "[::1]:5000".parse().unwrap();
    let other = "127.0.0.1:5100".parse().unwrap();
    let request = |nominate: bool| {
        let mut data = vec![0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42];
        data.extend_from_slice(&[7; 12]);
        data.extend_from_slice(b"\x00\x06\x00\x0dsender:viewer\0\0\0");
        data.extend_from_slice(&[0x80, 0x2a, 0, 8, 1, 2, 3, 4, 5, 6, 7, 8]);
        data.extend_from_slice(&[0, 0x24, 0, 4, 1, 2, 3, 4]);
        if nominate {
            data.extend_from_slice(&[0, 0x25, 0, 0])
        }
        data[3] = (data.len() + 24 - 20) as u8;
        let tag = hmac.sha1_hmac(key.as_bytes(), &[&data]);
        data.extend_from_slice(&[0, 8, 0, 20]);
        data.extend_from_slice(&tag);
        data
    };
    let mut hello = [0; 120];
    hello[0] = 22;
    hello[13] = 1;
    assert!(!ice.remember_hello(from, &hello));
    let mut check = request(false);
    assert!(ice.check(now, from, &check).is_some());
    assert_eq!(ice.address(), None);
    check.extend_from_slice(&[0, 0x25, 0, 0]);
    check[3] += 4;
    assert!(ice.check(now, from, &check).is_none());
    let mut bad = request(true);
    bad[10] ^= 1;
    assert!(ice.check(now, other, &bad).is_none());
    assert_eq!(ice.address(), None);
    let ok = request(true);
    let reply = ice.check(now, from, &ok).unwrap();
    assert_eq!(reply[25], 2);
    assert_eq!(ice.address(), None);
    assert!(ice.remember_hello(from, &hello));
    assert!(!ice.remember_hello(other, &hello));
    assert!(ice.take_hello().is_none());
    let success = |check: &[u8]| {
        let mut packet = vec![1, 1, 0, 0];
        packet.extend_from_slice(&check[4..20]);
        packet.extend_from_slice(&[0, 0x20, 0, 8, 0, 1, 0, 1, 0, 0, 0, 1]);
        packet[3] = (packet.len() - 20 + 24) as u8;
        let mac = hmac.sha1_hmac(remote_key.as_bytes(), &[&packet]);
        packet.extend_from_slice(&[0, 8, 0, 20]);
        packet.extend_from_slice(&mac);
        packet
    };
    let (dest, probe) = ice.poll(now).unwrap().unwrap();
    assert_eq!(dest, from);
    let good = success(&probe);
    assert!(!ice.success(now, other, &good));
    let mut corrupt = good.clone();
    corrupt[9] ^= 1;
    assert!(!ice.success(now, from, &corrupt));
    corrupt = good.clone();
    corrupt[40] ^= 1;
    assert!(!ice.success(now, from, &corrupt));
    assert_eq!(ice.address(), None);
    assert!(ice.success(now, from, &good));
    assert_eq!(ice.take_hello().unwrap(), hello);
    assert_eq!(ice.address(), Some(from));
    assert!(!ice.success(now, from, &good));
    let next = ice.deadline().unwrap();
    let (_, challenge) = ice.poll(next).unwrap().unwrap();
    assert_ne!(challenge[8..20], probe[8..20]);
    assert!(!ice.success(next, from, &good));
    assert!(ice.success(next, from, &success(&challenge)));
    assert_eq!(
        ice.expires(),
        Some(next + std::time::Duration::from_secs(30))
    );
    assert!(ice.check(now, other, &ok).is_some());
    assert_eq!(ice.address(), Some(from));
}

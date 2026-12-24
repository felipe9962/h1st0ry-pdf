use h1_crypt::{
    Decryptor, Error, aes_cbc_decrypt, aes_cbc_encrypt, aes_ecb_decrypt_block,
    aes_ecb_encrypt_block, md5, rc4, sha256, sha384, sha512,
};

fn decode_hex(s: &str) -> Vec<u8> {
    let bytes: Vec<u8> = s.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    assert_eq!(bytes.len() % 2, 0);
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for pair in bytes.as_chunks::<2>().0 {
        let hi = hex_nibble(pair[0]);
        let lo = hex_nibble(pair[1]);
        out.push((hi << 4) | lo);
    }
    out
}

fn hex_nibble(b: u8) -> u8 {
    match b {
        b'0'..=b'9' => b - b'0',
        b'a'..=b'f' => b - b'a' + 10,
        b'A'..=b'F' => b - b'A' + 10,
        _ => panic!("invalid hex byte: {b}"),
    }
}

fn encode_hex(data: &[u8]) -> String {
    let mut s = String::with_capacity(data.len() * 2);
    for &b in data {
        use core::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[test]
fn decryptor_is_send_sync_clone() {
    fn assert_traits<T: Send + Sync + Clone>() {}
    assert_traits::<Decryptor>();
}

#[test]
fn md5_rfc1321_vectors() {
    let cases: &[(&[u8], &str)] = &[
        (b"", "d41d8cd98f00b204e9800998ecf8427e"),
        (b"a", "0cc175b9c0f1b6a831c399e269772661"),
        (b"abc", "900150983cd24fb0d6963f7d28e17f72"),
        (b"message digest", "f96b697d7cb7938d525a2f31aaf161d0"),
        (
            b"abcdefghijklmnopqrstuvwxyz",
            "c3fcd3d76192e4007dfb496cca67e13b",
        ),
        (
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789",
            "d174ab98d277d9f5a5611c2c9f419d9f",
        ),
        (
            b"12345678901234567890123456789012345678901234567890123456789012345678901234567890",
            "57edf4a22be3c955ac49da2e2107b67a",
        ),
    ];

    for &(input, expected) in cases {
        assert_eq!(encode_hex(&md5(input)), expected);
    }
}

#[test]
fn sha256_fips180_4_vectors() {
    let cases: &[(&[u8], &str)] = &[
        (
            b"",
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        ),
        (
            b"abc",
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
        ),
        (
            b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1",
        ),
    ];
    for &(input, expected) in cases {
        assert_eq!(encode_hex(&sha256(input)), expected);
    }

    // Block boundary lengths (55, 56, 64 bytes)
    let b55: Vec<u8> = (0u8..55).collect();
    let b56: Vec<u8> = (0u8..56).collect();
    let b64: Vec<u8> = (0u8..64).collect();
    assert_eq!(
        encode_hex(&sha256(&b55)),
        "463eb28e72f82e0a96c0a4cc53690c571281131f672aa229e0d45ae59b598b59"
    );
    assert_eq!(
        encode_hex(&sha256(&b56)),
        "da2ae4d6b36748f2a318f23e7ab1dfdf45acdc9d049bd80e59de82a60895f562"
    );
    assert_eq!(
        encode_hex(&sha256(&b64)),
        "fdeab9acf3710362bd2658cdc9a29e8f9c757fcf9811603a8c447cd1d9151108"
    );

    // One million 'a'
    let million_a = vec![b'a'; 1_000_000];
    assert_eq!(
        encode_hex(&sha256(&million_a)),
        "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
    );
}

#[test]
fn sha384_fips180_4_vectors() {
    let s112 = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
    assert_eq!(
        encode_hex(&sha384(b"")),
        "38b060a751ac96384cd9327eb1b1e36a21fdb71114be07434c0cc7bf63f6e1da274edebfe76f65fbd51ad2f14898b95b"
    );
    assert_eq!(
        encode_hex(&sha384(b"abc")),
        "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
    );
    assert_eq!(
        encode_hex(&sha384(s112)),
        "09330c33f71147e83d192fc782cd1b4753111b173b3b05d22fa08086e3b0f712fcc7c71a557e2db966c3e9fa91746039"
    );

    let b111: Vec<u8> = (0u8..111).collect();
    let b128: Vec<u8> = (0u8..128).collect();
    assert_eq!(
        encode_hex(&sha384(&b111)),
        "f5f9fe110d809d34029de262a01b208356caec6e054c7f926b2591f6c9780579d4b59f5578c6f531a84f158a33660cef"
    );
    assert_eq!(
        encode_hex(&sha384(&b128)),
        "ca2385773319124534111a36d0581fc3f00815e907034b90cff9c3a861e126a741d5dfcff65a417b6d7296863ac0ec17"
    );

    let million_a = vec![b'a'; 1_000_000];
    assert_eq!(
        encode_hex(&sha384(&million_a)),
        "9d0e1809716474cb086e834e310a4a1ced149e9c00f248527972cec5704c2a5b07b8b3dc38ecc4ebae97ddd87f3d8985"
    );
}

#[test]
fn sha512_fips180_4_vectors() {
    let s112 = b"abcdefghbcdefghicdefghijdefghijkefghijklfghijklmghijklmnhijklmnoijklmnopjklmnopqklmnopqrlmnopqrsmnopqrstnopqrstu";
    assert_eq!(
        encode_hex(&sha512(b"")),
        "cf83e1357eefb8bdf1542850d66d8007d620e4050b5715dc83f4a921d36ce9ce47d0d13c5d85f2b0ff8318d2877eec2f63b931bd47417a81a538327af927da3e"
    );
    assert_eq!(
        encode_hex(&sha512(b"abc")),
        "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
    );
    assert_eq!(
        encode_hex(&sha512(s112)),
        "8e959b75dae313da8cf4f72814fc143f8f7779c6eb9f7fa17299aeadb6889018501d289e4900f7e4331b99dec4b5433ac7d329eeb6dd26545e96e55b874be909"
    );

    let b111: Vec<u8> = (0u8..111).collect();
    let b128: Vec<u8> = (0u8..128).collect();
    assert_eq!(
        encode_hex(&sha512(&b111)),
        "a1a111449b198d9b1f538bad7f3fc1022b3a5b1a5e90a0bc860de8512746cbc31599e6c834de3a3235327af0b51ff57bf7acf1974a73014d9c3953812edc7c8d"
    );
    assert_eq!(
        encode_hex(&sha512(&b128)),
        "1dffd5e3adb71d45d2245939665521ae001a317a03720a45732ba1900ca3b8351fc5c9b4ca513eba6f80bc7b1d1fdad4abd13491cb824d61b08d8c0e1561b3f7"
    );

    let million_a = vec![b'a'; 1_000_000];
    assert_eq!(
        encode_hex(&sha512(&million_a)),
        "e718483d0ce769644e2e42c7bc15b4638e1f98b13b2044285632a803afa973ebde0ff244877ea60a4cb0432ce577c31beb009c5c2c49aa2e4eadb217ad8cc09b"
    );
}

#[test]
fn rc4_rfc6229_vectors() {
    let cases: &[(usize, &str, &str, &str)] = &[
        (
            5,
            "b2396305f03dc027ccc3524a0a1118a8",
            "28cb1132c96ce286421dcaadb8b69eae",
            "068326a2118416d21f9d04b2cd1ca050",
        ),
        (
            7,
            "293f02d47f37c9b633f2af5285feb46b",
            "914f02531c9218810df60f67e338154c",
            "f3172ceffc3b3d997c85ccd5af1a950c",
        ),
        (
            8,
            "97ab8a1bf0afb96132f2f67258da15a8",
            "9636ebc9841926f4f7d1f362bddf6e18",
            "d5fa5a3469d29aaaf83d23589db8c85b",
        ),
        (
            10,
            "ede3b04643e586cc907dc21851709902",
            "3cfd6cb58ee0fdde640176ad0000044d",
            "1f135ed14ce60a91369d2322bef25e3c",
        ),
        (
            16,
            "9ac7cc9a609d1ef7b2932899cde41b97",
            "065902e4b620f6cc36c8589f66432f2b",
            "ff38265c1642c1abe8d3c2fe5e572bf8",
        ),
        (
            24,
            "0595e57fe5f0bb3c706edac8a4b2db11",
            "b06b9b1e195d13d8f4a7995c4553ac05",
            "29a0b8aed54a132324c62e423f54b4c8",
        ),
        (
            32,
            "eaa6bd25880bf93d3f5d1e4ca2611d91",
            "114ae344ded71b35f2e60febad727fd8",
            "a13a7c79c7e119b5ab0296ab28c300b9",
        ),
    ];

    for &(key_len, off0, off240, off4080) in cases {
        let key: Vec<u8> = (1u8..=(key_len as u8)).collect();
        let mut buf = vec![0u8; 4096];
        rc4(&key, &mut buf);
        assert_eq!(encode_hex(&buf[0..16]), off0);
        assert_eq!(encode_hex(&buf[240..256]), off240);
        assert_eq!(encode_hex(&buf[4080..4096]), off4080);

        // Self-inverse
        rc4(&key, &mut buf);
        assert!(buf.iter().all(|&b| b == 0));
    }

    // Empty key is a no-op
    let mut untouched = b"hello world".to_vec();
    rc4(b"", &mut untouched);
    assert_eq!(untouched, b"hello world");

    // Empty data is a no-op
    let mut empty: Vec<u8> = Vec::new();
    rc4(b"secret", &mut empty);
    assert!(empty.is_empty());
}

#[test]
fn aes_ecb_fips197_vectors() {
    let cases = [
        // Appendix B (AES-128)
        (
            "2b7e151628aed2a6abf7158809cf4f3c",
            "3243f6a8885a308d313198a2e0370734",
            "3925841d02dc09fbdc118597196a0b32",
        ),
        // Appendix C.1 (AES-128)
        (
            "000102030405060708090a0b0c0d0e0f",
            "00112233445566778899aabbccddeeff",
            "69c4e0d86a7b0430d8cdb78070b4c55a",
        ),
        // Appendix C.3 (AES-256)
        (
            "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f",
            "00112233445566778899aabbccddeeff",
            "8ea2b7ca516745bfeafc49904b496089",
        ),
    ];

    for (key_hex, pt_hex, ct_hex) in cases {
        let key = decode_hex(key_hex);
        let pt: [u8; 16] = decode_hex(pt_hex).try_into().unwrap();
        let ct: [u8; 16] = decode_hex(ct_hex).try_into().unwrap();

        let mut buf = pt;
        aes_ecb_encrypt_block(&key, &mut buf).unwrap();
        assert_eq!(buf, ct);

        aes_ecb_decrypt_block(&key, &mut buf).unwrap();
        assert_eq!(buf, pt);
    }
}

#[test]
fn aes_cbc_sp800_38a_vectors() {
    let pt = decode_hex(
        "6bc1bee22e409f96e93d7e117393172a\
         ae2d8a571e03ac9c9eb76fac45af8e51\
         30c81c46a35ce411e5fbc1191a0a52ef\
         f69f2445df4f9b17ad2b417be66c3710",
    );
    let iv: [u8; 16] = decode_hex("000102030405060708090a0b0c0d0e0f")
        .try_into()
        .unwrap();

    // F.2.1 / F.2.2: CBC-AES128
    let k128 = decode_hex("2b7e151628aed2a6abf7158809cf4f3c");
    let ct128 = decode_hex(
        "7649abac8119b246cee98e9b12e9197d\
         5086cb9b507219ee95db113a917678b2\
         73bed6b8e3c1743b7116e69e22229516\
         3ff1caa1681fac09120eca307586e1a7",
    );
    let mut buf = pt.clone();
    aes_cbc_encrypt(&k128, &iv, &mut buf).unwrap();
    assert_eq!(buf, ct128);
    aes_cbc_decrypt(&k128, &iv, &mut buf).unwrap();
    assert_eq!(buf, pt);

    // F.2.5 / F.2.6: CBC-AES256
    let k256 = decode_hex("603deb1015ca71be2b73aef0857d77811f352c073b6108d72d9810a30914dff4");
    let ct256 = decode_hex(
        "f58c4c04d6e5f1ba779eabfb5f7bfbd6\
         9cfc4e967edb808d679f777bc6702c7d\
         39f23369a9d9bacfa530e26304231461\
         b2eb05e2c39be9fcda6c19078c6a9d1b",
    );
    let mut buf = pt.clone();
    aes_cbc_encrypt(&k256, &iv, &mut buf).unwrap();
    assert_eq!(buf, ct256);
    aes_cbc_decrypt(&k256, &iv, &mut buf).unwrap();
    assert_eq!(buf, pt);

    // Odd block count (5 blocks) to exercise 2-block unrolled loop + 1-block tail
    let pt5: Vec<u8> = (0..80).map(|i| ((i * 37 + 11) & 0xff) as u8).collect();
    let ct128_5 = decode_hex(
        "f9cf35905947cde981c2c2072550f3d7\
         db7e4f81406a74ee68ba4b58d1ef25ca\
         4e5cce6cf3c0a86249eb01a17c27e1bc\
         f8e1d6702a7b19e1b7f09639cc4624d1\
         bf603ff1b15c984ab8ec67f820636c62",
    );
    let ct256_5 = decode_hex(
        "56e2633b4853ddefc9dc3a1c9bff7315\
         0ce0f5fc3e4d4c140f367a28bb51c357\
         1df0cfd0f77dbc3668cb9a0f9994444e\
         399a46985198615997d5e545bbce089c\
         0a93fb924b640462174849f660c9c629",
    );

    let mut buf = pt5.clone();
    aes_cbc_encrypt(&k128, &iv, &mut buf).unwrap();
    assert_eq!(buf, ct128_5);
    aes_cbc_decrypt(&k128, &iv, &mut buf).unwrap();
    assert_eq!(buf, pt5);

    let mut buf = pt5.clone();
    aes_cbc_encrypt(&k256, &iv, &mut buf).unwrap();
    assert_eq!(buf, ct256_5);
    aes_cbc_decrypt(&k256, &iv, &mut buf).unwrap();
    assert_eq!(buf, pt5);
}

#[test]
fn aes_edge_cases_and_errors() {
    let k128 = [0x42u8; 16];
    let iv = [0x11u8; 16];

    // Invalid key lengths (including AES-192 which PDF doesn't use and API rejects)
    for bad_len in [0usize, 1, 15, 17, 24, 31, 33, 64] {
        let key = vec![0u8; bad_len];
        let mut blk = [0u8; 16];
        assert_eq!(
            aes_ecb_decrypt_block(&key, &mut blk),
            Err(Error::InvalidKeyLength(bad_len))
        );
        assert_eq!(
            aes_ecb_encrypt_block(&key, &mut blk),
            Err(Error::InvalidKeyLength(bad_len))
        );
        assert_eq!(
            aes_cbc_decrypt(&key, &iv, &mut blk),
            Err(Error::InvalidKeyLength(bad_len))
        );
        assert_eq!(
            aes_cbc_encrypt(&key, &iv, &mut blk),
            Err(Error::InvalidKeyLength(bad_len))
        );
    }

    // Non-multiple-of-16 lengths: complete blocks processed, trailing bytes untouched
    for len in [0usize, 1, 7, 15, 16, 17, 31, 32, 33, 47, 50] {
        let orig: Vec<u8> = (0..len).map(|i| (i as u8).wrapping_mul(13) ^ 0xa5).collect();
        let whole = len & !15;
        let mut buf = orig.clone();
        aes_cbc_encrypt(&k128, &iv, &mut buf).unwrap();
        assert_eq!(&buf[whole..], &orig[whole..], "tail modified for len={len}");
        if whole > 0 {
            assert_ne!(&buf[..whole], &orig[..whole]);
        }
        aes_cbc_decrypt(&k128, &iv, &mut buf).unwrap();
        assert_eq!(buf, orig, "roundtrip failed for len={len}");
    }
}

#[test]
#[ignore = "throughput benchmark; run with `cargo test --release -- --ignored --nocapture`"]
fn aes_throughput_benchmark() {
    use std::hint::black_box;
    use std::time::Instant;

    let size = 16 * 1024 * 1024; // 16 MiB
    let iters = 8usize;
    let total_mib = (size * iters) as f64 / (1024.0 * 1024.0);
    let total_mb = (size * iters) as f64 / 1_000_000.0;
    let iv = [0x11u8; 16];
    let k128 = [0x2bu8; 16];
    let k256 = [0x60u8; 32];

    let mut buf = vec![0x5au8; size];

    // Warm up
    aes_cbc_decrypt(&k128, &iv, &mut buf).unwrap();

    for (label, key, is_dec) in [
        ("AES-128-CBC decrypt", &k128[..], true),
        ("AES-256-CBC decrypt", &k256[..], true),
        ("AES-128-CBC encrypt", &k128[..], false),
        ("AES-256-CBC encrypt", &k256[..], false),
    ] {
        let start = Instant::now();
        for _ in 0..iters {
            if is_dec {
                aes_cbc_decrypt(black_box(key), black_box(&iv), black_box(&mut buf)).unwrap();
            } else {
                aes_cbc_encrypt(black_box(key), black_box(&iv), black_box(&mut buf)).unwrap();
            }
        }
        let secs = start.elapsed().as_secs_f64();
        println!(
            "{label}: {:.1} MB/s ({:.1} MiB/s) over {:.0} MiB in {:.3}s",
            total_mb / secs,
            total_mib / secs,
            total_mib,
            secs
        );
    }
}

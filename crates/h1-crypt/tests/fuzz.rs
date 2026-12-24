use h1_crypt::{
    Decryptor, EncryptParams, Method, aes_cbc_decrypt, aes_cbc_encrypt, aes_ecb_decrypt_block,
    aes_ecb_encrypt_block, md5, rc4, sha256, sha384, sha512,
};

/// Deterministic xorshift64* PRNG (fixed seed, zero external dependencies).
struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        assert_ne!(seed, 0);
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn next_usize(&mut self, upper_exclusive: usize) -> usize {
        (self.next_u64() as usize) % upper_exclusive
    }

    fn next_i32(&mut self) -> i32 {
        self.next_u64() as i32
    }

    fn next_bool(&mut self) -> bool {
        (self.next_u64() & 1) != 0
    }

    fn fill_bytes(&mut self, dst: &mut [u8]) {
        let (chunks, rem) = dst.as_chunks_mut::<8>();
        for chunk in chunks {
            *chunk = self.next_u64().to_le_bytes();
        }
        if !rem.is_empty() {
            let bytes = self.next_u64().to_le_bytes();
            rem.copy_from_slice(&bytes[..rem.len()]);
        }
    }

    fn pick_method(&mut self) -> Method {
        match self.next_u64() & 3 {
            0 => Method::Identity,
            1 => Method::Rc4,
            2 => Method::AesV2,
            _ => Method::AesV3,
        }
    }

    fn pick_slice<'a>(&mut self, buf: &'a mut Vec<u8>, lens: &[usize]) -> &'a [u8] {
        let len = if self.next_usize(4) == 0 {
            self.next_usize(140)
        } else {
            lens[self.next_usize(lens.len())]
        };
        buf.resize(len, 0);
        self.fill_bytes(buf);
        buf.as_slice()
    }
}

#[test]
fn mutation_fuzz_encrypt_params_25000_cases() {
    let mut rng = Rng::new(0x4831_5354_3052_595f);

    let interesting_lengths: &[i32] = &[
        i32::MIN,
        -1000,
        -5,
        -1,
        0,
        1,
        4,
        5,
        7,
        8,
        15,
        16,
        17,
        32,
        39,
        40,
        41,
        48,
        56,
        64,
        127,
        128,
        129,
        256,
        100_000,
        i32::MAX,
    ];
    let slice_lens: &[usize] = &[0, 1, 5, 15, 16, 17, 31, 32, 33, 47, 48, 49, 64, 127, 130];

    let mut o_buf = Vec::with_capacity(140);
    let mut u_buf = Vec::with_capacity(140);
    let mut oe_buf = Vec::with_capacity(140);
    let mut ue_buf = Vec::with_capacity(140);
    let mut perms_buf = Vec::with_capacity(140);
    let mut id_buf = Vec::with_capacity(140);
    let mut pw_buf = Vec::with_capacity(160);
    let mut payload_buf = Vec::with_capacity(128);

    // Budget full R6 (Algorithm 2.B) calls so debug-mode `cargo test` finishes in a few seconds
    // while still thoroughly fuzzing R6 with diverse passwords, salts, and entry lengths.
    let mut full_r6_cases = 0usize;

    for case in 0..25_000usize {
        let (v, r) = match rng.next_usize(12) {
            0..=1 => (1, 2),
            2..=3 => (2, 3),
            4..=5 => (4, 4),
            6..=7 => (5, 5),
            8 => (5, 6),
            9 => (2, 2),
            10 => (rng.next_usize(8) as i32 - 1, rng.next_usize(9) as i32 - 1),
            _ => (rng.next_i32(), rng.next_i32()),
        };

        let length_bits = if rng.next_usize(5) == 0 {
            rng.next_i32()
        } else {
            interesting_lengths[rng.next_usize(interesting_lengths.len())]
        };

        let o = rng.pick_slice(&mut o_buf, slice_lens);
        let u = rng.pick_slice(&mut u_buf, slice_lens);
        let oe = rng.pick_slice(&mut oe_buf, slice_lens);
        let ue = rng.pick_slice(&mut ue_buf, slice_lens);
        let perms = rng.pick_slice(&mut perms_buf, &[0, 1, 15, 16, 17, 32]);
        let file_id = rng.pick_slice(&mut id_buf, &[0, 1, 16, 32, 64]);

        let pw_len = match rng.next_usize(6) {
            0 => 0,
            1 => 32,
            2 => 127,
            3 => 150,
            _ => rng.next_usize(140),
        };
        pw_buf.resize(pw_len, 0);
        rng.fill_bytes(&mut pw_buf);

        // Keep full-length R6 evaluations capped at 30 cases (still fuzzing short/malformed R6 freely).
        let effective_r = if v == 5 && r == 6 && u.len() >= 48 && (ue.len() >= 32 || (o.len() >= 48 && oe.len() >= 32)) {
            if full_r6_cases >= 30 {
                5
            } else {
                full_r6_cases += 1;
                6
            }
        } else {
            r
        };

        let params = EncryptParams {
            v,
            r: effective_r,
            length_bits,
            o,
            u,
            oe,
            ue,
            perms,
            p: rng.next_i32(),
            encrypt_metadata: rng.next_bool(),
            file_id,
            stream_method: rng.pick_method(),
            string_method: rng.pick_method(),
        };

        if let Ok(dec) = Decryptor::new(&params, &pw_buf) {
            let plen = rng.next_usize(128);
            payload_buf.resize(plen, 0);
            rng.fill_bytes(&mut payload_buf);
            let num = rng.next_u64() as u32;
            let gen_num = rng.next_u64() as u16;
            let _ = dec.decrypt_string(num, gen_num, &payload_buf);
            let _ = dec.decrypt_stream(num, gen_num, &payload_buf);
            let _ = dec.decrypt_with(rng.pick_method(), num, gen_num, &payload_buf);
        }

        // Prevent accidental dead-code elimination of case counter
        let _ = case;
    }

    assert_eq!(full_r6_cases, 30);
}

#[test]
fn mutation_fuzz_decrypt_paths_and_primitives_25000_cases() {
    let mut rng = Rng::new(0x0123_4567_89ab_cdef);

    // Construct a valid R2, R4, and R5 decryptor to fuzz all decryption paths across all data lengths.
    let r2_params = EncryptParams {
        v: 1,
        r: 2,
        length_bits: 40,
        o: &[
            0x99, 0x81, 0x89, 0x1e, 0xfa, 0x20, 0x74, 0x15, 0x54, 0x9f, 0x00, 0xe4,
            0x93, 0x43, 0x22, 0x5f, 0xb6, 0x77, 0x6e, 0x02, 0x72, 0x2c, 0x42, 0xc7,
            0x27, 0x65, 0x7f, 0x24, 0x84, 0xfd, 0x0b, 0x06,
        ],
        u: &[
            0x95, 0x2f, 0x26, 0x6d, 0xc8, 0xdf, 0x16, 0x59, 0x24, 0x5a, 0xa8, 0xd0,
            0x05, 0x93, 0x6f, 0x62, 0x7a, 0x9b, 0xcf, 0xbf, 0xab, 0x7b, 0x83, 0x5c,
            0xc7, 0x7a, 0xba, 0xd4, 0xce, 0x4f, 0x01, 0xb5,
        ],
        oe: &[],
        ue: &[],
        perms: &[],
        p: -16,
        encrypt_metadata: true,
        file_id: &[
            0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x01, 0x23, 0x45, 0x67,
            0x89, 0xab, 0xcd, 0xef,
        ],
        stream_method: Method::Rc4,
        string_method: Method::Rc4,
    };
    let dec_r2 = Decryptor::new(&r2_params, b"").unwrap();

    // Valid R5 decryptor with 32-byte key
    let salt = *b"12345678";
    let key_salt = *b"87654321";
    let mut u_r5 = sha256(&salt).to_vec();
    u_r5.extend_from_slice(&salt);
    u_r5.extend_from_slice(&key_salt);
    let ue_r5 = [0x5Au8; 32];
    let r5_params = EncryptParams {
        v: 5,
        r: 5,
        length_bits: 256,
        o: &[],
        u: &u_r5,
        oe: &[],
        ue: &ue_r5,
        perms: &[],
        p: -4,
        encrypt_metadata: true,
        file_id: &[],
        stream_method: Method::AesV3,
        string_method: Method::AesV3,
    };
    let dec_r5 = Decryptor::new(&r5_params, b"").unwrap();
    let decryptors = [&dec_r2, &dec_r5];

    let data_lens: &[usize] = &[0, 1, 2, 15, 16, 17, 31, 32, 33, 47, 48, 49, 63, 64, 65, 128, 257];
    let mut data = Vec::with_capacity(260);
    let mut key = Vec::with_capacity(40);

    for i in 0..25_000usize {
        let len = if (i & 3) == 0 {
            rng.next_usize(260)
        } else {
            data_lens[rng.next_usize(data_lens.len())]
        };
        data.resize(len, 0);
        rng.fill_bytes(&mut data);

        let dec = decryptors[i & 1];
        let method = rng.pick_method();
        let num = rng.next_u64() as u32;
        let gen_num = rng.next_u64() as u16;
        let out = dec.decrypt_with(method, num, gen_num, &data);

        match method {
            Method::Identity => assert_eq!(out, data),
            Method::Rc4 => assert_eq!(out.len(), data.len()),
            Method::AesV2 | Method::AesV3 => {
                if data.len() < 32 {
                    assert!(out.is_empty());
                } else {
                    assert!(out.len() <= (data.len() - 16) & !15);
                }
            }
        }

        // Also fuzz all crypto primitives on 1 in 5 iterations (5,000 cases)
        if i % 5 == 0 {
            let _ = md5(&data);
            let _ = sha256(&data);
            let _ = sha384(&data);
            let _ = sha512(&data);

            let klen = match rng.next_usize(5) {
                0 => 0,
                1 => 16,
                2 => 32,
                _ => rng.next_usize(40),
            };
            key.resize(klen, 0);
            rng.fill_bytes(&mut key);

            let mut rc4_buf = data.clone();
            rc4(&key, &mut rc4_buf);
            rc4(&key, &mut rc4_buf);
            assert_eq!(rc4_buf, data);

            let mut iv = [0u8; 16];
            rng.fill_bytes(&mut iv);
            let mut cbc_buf = data.clone();
            let enc_res = aes_cbc_encrypt(&key, &iv, &mut cbc_buf);
            let dec_res = aes_cbc_decrypt(&key, &iv, &mut cbc_buf);
            if klen == 16 || klen == 32 {
                assert!(enc_res.is_ok() && dec_res.is_ok());
                assert_eq!(cbc_buf, data);

                let mut blk = iv;
                aes_ecb_encrypt_block(&key, &mut blk).unwrap();
                aes_ecb_decrypt_block(&key, &mut blk).unwrap();
                assert_eq!(blk, iv);
            } else {
                assert!(enc_res.is_err() && dec_res.is_err());
            }
        }
    }
}

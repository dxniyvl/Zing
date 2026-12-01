use crate::error::CoreError;

/// Standard FIPS-197 AES-128 forward S-box.
const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

/// Standard FIPS-197 AES-128 inverse S-box.
const INV_SBOX: [u8; 256] = [
    0x52, 0x09, 0x6a, 0xd5, 0x30, 0x36, 0xa5, 0x38, 0xbf, 0x40, 0xa3, 0x9e, 0x81, 0xf3, 0xd7, 0xfb,
    0x7c, 0xe3, 0x39, 0x82, 0x9b, 0x2f, 0xff, 0x87, 0x34, 0x8e, 0x43, 0x44, 0xc4, 0xde, 0xe9, 0xcb,
    0x54, 0x7b, 0x94, 0x32, 0xa6, 0xc2, 0x23, 0x3d, 0xee, 0x4c, 0x95, 0x0b, 0x42, 0xfa, 0xc3, 0x4e,
    0x08, 0x2e, 0xa1, 0x66, 0x28, 0xd9, 0x24, 0xb2, 0x76, 0x5b, 0xa2, 0x49, 0x6d, 0x8b, 0xd1, 0x25,
    0x72, 0xf8, 0xf6, 0x64, 0x86, 0x68, 0x98, 0x16, 0xd4, 0xa4, 0x5c, 0xcc, 0x5d, 0x65, 0xb6, 0x92,
    0x6c, 0x70, 0x48, 0x50, 0xfd, 0xed, 0xb9, 0xda, 0x5e, 0x15, 0x46, 0x57, 0xa7, 0x8d, 0x9d, 0x84,
    0x90, 0xd8, 0xab, 0x00, 0x8c, 0xbc, 0xd3, 0x0a, 0xf7, 0xe4, 0x58, 0x05, 0xb8, 0xb3, 0x45, 0x06,
    0xd0, 0x2c, 0x1e, 0x8f, 0xca, 0x3f, 0x0f, 0x02, 0xc1, 0xaf, 0xbd, 0x03, 0x01, 0x13, 0x8a, 0x6b,
    0x3a, 0x91, 0x11, 0x41, 0x4f, 0x67, 0xdc, 0xea, 0x97, 0xf2, 0xcf, 0xce, 0xf0, 0xb4, 0xe6, 0x73,
    0x96, 0xac, 0x74, 0x22, 0xe7, 0xad, 0x35, 0x85, 0xe2, 0xf9, 0x37, 0xe8, 0x1c, 0x75, 0xdf, 0x6e,
    0x47, 0xf1, 0x1a, 0x71, 0x1d, 0x29, 0xc5, 0x89, 0x6f, 0xb7, 0x62, 0x0e, 0xaa, 0x18, 0xbe, 0x1b,
    0xfc, 0x56, 0x3e, 0x4b, 0xc6, 0xd2, 0x79, 0x20, 0x9a, 0xdb, 0xc0, 0xfe, 0x78, 0xcd, 0x5a, 0xf4,
    0x1f, 0xdd, 0xa8, 0x33, 0x88, 0x07, 0xc7, 0x31, 0xb1, 0x12, 0x10, 0x59, 0x27, 0x80, 0xec, 0x5f,
    0x60, 0x51, 0x7f, 0xa9, 0x19, 0xb5, 0x4a, 0x0d, 0x2d, 0xe5, 0x7a, 0x9f, 0x93, 0xc9, 0x9c, 0xef,
    0xa0, 0xe0, 0x3b, 0x4d, 0xae, 0x2a, 0xf5, 0xb0, 0xc8, 0xeb, 0xbb, 0x3c, 0x83, 0x53, 0x99, 0x61,
    0x17, 0x2b, 0x04, 0x7e, 0xba, 0x77, 0xd6, 0x26, 0xe1, 0x69, 0x14, 0x63, 0x55, 0x21, 0x0c, 0x7d,
];

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

const fn xtime_const(x: u8) -> u8 {
    (x << 1) ^ (((x >> 7) & 1) * 0x1b)
}

const fn gf_mul_const(mut a: u8, mut b: u8) -> u8 {
    let mut res = 0u8;
    let mut i = 0;
    while i < 8 {
        if (b & 1) != 0 {
            res ^= a;
        }
        a = xtime_const(a);
        b >>= 1;
        i += 1;
    }
    res
}

const fn build_mul_table(factor: u8) -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = gf_mul_const(i as u8, factor);
        i += 1;
    }
    table
}

const MUL_9: [u8; 256] = build_mul_table(0x09);
const MUL_11: [u8; 256] = build_mul_table(0x0b);
const MUL_13: [u8; 256] = build_mul_table(0x0d);
const MUL_14: [u8; 256] = build_mul_table(0x0e);

fn expand_key_128(key: &[u8; 16]) -> [[u8; 16]; 11] {
    let mut w = [0u8; 176];
    w[..16].copy_from_slice(key);
    for round in 1..=10 {
        let prev = (round - 1) * 16;
        let cur = round * 16;
        let mut t = [w[cur - 4], w[cur - 3], w[cur - 2], w[cur - 1]];
        t.rotate_left(1);
        for b in &mut t {
            *b = SBOX[*b as usize];
        }
        t[0] ^= RCON[round - 1];
        for i in 0..4 {
            w[cur + i] = w[prev + i] ^ t[i];
        }
        for i in 4..16 {
            w[cur + i] = w[prev + i] ^ w[cur + i - 4];
        }
    }
    let mut keys = [[0u8; 16]; 11];
    for (r, k) in keys.iter_mut().enumerate() {
        k.copy_from_slice(&w[r * 16..(r + 1) * 16]);
    }
    keys
}

/// Decryption key schedule supporting runtime AES-NI dispatch with software fallback.
#[derive(Clone, Copy)]
enum Aes128DecryptSchedule {
    #[cfg(target_arch = "x86_64")]
    AesNi([[u8; 16]; 11]),
    Software([[u8; 16]; 11]),
}

impl Aes128DecryptSchedule {
    fn new(key: &[u8; 16]) -> Self {
        let round_keys = expand_key_128(key);
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("aes") {
            // SAFETY: Runtime feature check confirmed AES-NI support on this CPU.
            let inv_keys = unsafe { aesni_prepare_dec_keys(&round_keys) };
            return Self::AesNi(inv_keys);
        }
        Self::Software(round_keys)
    }

    fn decrypt_cbc_blocks(
        &self,
        blocks: &[u8],
        prev_ct: &mut [u8; 16],
        out: &mut Vec<u8>,
    ) {
        debug_assert!(blocks.len().is_multiple_of(16));
        match self {
            #[cfg(target_arch = "x86_64")]
            Self::AesNi(inv_keys) => {
                // SAFETY: `Self::AesNi` is only constructed when AES-NI is detected.
                unsafe { aesni_decrypt_cbc_blocks(inv_keys, blocks, prev_ct, out) };
            }
            Self::Software(round_keys) => {
                software_decrypt_cbc_blocks(round_keys, blocks, prev_ct, out);
            }
        }
    }
}

fn software_decrypt_cbc_blocks(
    round_keys: &[[u8; 16]; 11],
    blocks: &[u8],
    prev_ct: &mut [u8; 16],
    out: &mut Vec<u8>,
) {
    let base = out.len();
    out.resize(base + blocks.len(), 0);
    let dst = &mut out[base..];
    for (ct_chunk, pt_chunk) in blocks.chunks_exact(16).zip(dst.chunks_exact_mut(16)) {
        let block: [u8; 16] = ct_chunk.try_into().expect("16-byte block");
        let mut plain = decrypt_block(&block, round_keys);
        for i in 0..16 {
            plain[i] ^= prev_ct[i];
        }
        pt_chunk.copy_from_slice(&plain);
        *prev_ct = block;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "aes")]
unsafe fn aesni_prepare_dec_keys(round_keys: &[[u8; 16]; 11]) -> [[u8; 16]; 11] {
    use core::arch::x86_64::{__m128i, _mm_aesimc_si128, _mm_loadu_si128, _mm_storeu_si128};

    let mut inv = [[0u8; 16]; 11];
    inv[0] = round_keys[10];
    for r in 1..10 {
        // SAFETY: `round_keys[10 - r]` and `inv[r]` are 16-byte buffers; SSE2+AES-NI enabled via `target_feature`.
        unsafe {
            let k = _mm_loadu_si128(round_keys[10 - r].as_ptr().cast::<__m128i>());
            let imc = _mm_aesimc_si128(k);
            _mm_storeu_si128(inv[r].as_mut_ptr().cast::<__m128i>(), imc);
        }
    }
    inv[10] = round_keys[0];
    inv
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "aes")]
unsafe fn aesni_decrypt_cbc_blocks(
    inv_keys: &[[u8; 16]; 11],
    blocks: &[u8],
    prev_ct: &mut [u8; 16],
    out: &mut Vec<u8>,
) {
    use core::arch::x86_64::{
        __m128i, _mm_aesdec_si128, _mm_aesdeclast_si128, _mm_loadu_si128, _mm_storeu_si128,
        _mm_xor_si128,
    };

    let base = out.len();
    out.resize(base + blocks.len(), 0);
    let dst = &mut out[base..];

    // SAFETY: Caller verified AES-NI; all pointer casts read/write valid slices of exact 16/64 bytes.
    unsafe {
        let rk0 = _mm_loadu_si128(inv_keys[0].as_ptr().cast::<__m128i>());
        let rk1 = _mm_loadu_si128(inv_keys[1].as_ptr().cast::<__m128i>());
        let rk2 = _mm_loadu_si128(inv_keys[2].as_ptr().cast::<__m128i>());
        let rk3 = _mm_loadu_si128(inv_keys[3].as_ptr().cast::<__m128i>());
        let rk4 = _mm_loadu_si128(inv_keys[4].as_ptr().cast::<__m128i>());
        let rk5 = _mm_loadu_si128(inv_keys[5].as_ptr().cast::<__m128i>());
        let rk6 = _mm_loadu_si128(inv_keys[6].as_ptr().cast::<__m128i>());
        let rk7 = _mm_loadu_si128(inv_keys[7].as_ptr().cast::<__m128i>());
        let rk8 = _mm_loadu_si128(inv_keys[8].as_ptr().cast::<__m128i>());
        let rk9 = _mm_loadu_si128(inv_keys[9].as_ptr().cast::<__m128i>());
        let rk10 = _mm_loadu_si128(inv_keys[10].as_ptr().cast::<__m128i>());

        let mut iv = _mm_loadu_si128(prev_ct.as_ptr().cast::<__m128i>());
        let mut offset = 0usize;

        while offset + 64 <= blocks.len() {
            let src_ptr = blocks.as_ptr().add(offset).cast::<__m128i>();
            let dst_ptr = dst.as_mut_ptr().add(offset).cast::<__m128i>();

            let c0 = _mm_loadu_si128(src_ptr);
            let c1 = _mm_loadu_si128(src_ptr.add(1));
            let c2 = _mm_loadu_si128(src_ptr.add(2));
            let c3 = _mm_loadu_si128(src_ptr.add(3));

            let mut s0 = _mm_xor_si128(c0, rk0);
            let mut s1 = _mm_xor_si128(c1, rk0);
            let mut s2 = _mm_xor_si128(c2, rk0);
            let mut s3 = _mm_xor_si128(c3, rk0);

            for rk in [rk1, rk2, rk3, rk4, rk5, rk6, rk7, rk8, rk9] {
                s0 = _mm_aesdec_si128(s0, rk);
                s1 = _mm_aesdec_si128(s1, rk);
                s2 = _mm_aesdec_si128(s2, rk);
                s3 = _mm_aesdec_si128(s3, rk);
            }

            s0 = _mm_aesdeclast_si128(s0, rk10);
            s1 = _mm_aesdeclast_si128(s1, rk10);
            s2 = _mm_aesdeclast_si128(s2, rk10);
            s3 = _mm_aesdeclast_si128(s3, rk10);

            _mm_storeu_si128(dst_ptr, _mm_xor_si128(s0, iv));
            _mm_storeu_si128(dst_ptr.add(1), _mm_xor_si128(s1, c0));
            _mm_storeu_si128(dst_ptr.add(2), _mm_xor_si128(s2, c1));
            _mm_storeu_si128(dst_ptr.add(3), _mm_xor_si128(s3, c2));

            iv = c3;
            offset += 64;
        }

        while offset + 16 <= blocks.len() {
            let c = _mm_loadu_si128(blocks.as_ptr().add(offset).cast::<__m128i>());
            let mut s = _mm_xor_si128(c, rk0);
            for rk in [rk1, rk2, rk3, rk4, rk5, rk6, rk7, rk8, rk9] {
                s = _mm_aesdec_si128(s, rk);
            }
            s = _mm_aesdeclast_si128(s, rk10);
            _mm_storeu_si128(dst.as_mut_ptr().add(offset).cast::<__m128i>(), _mm_xor_si128(s, iv));
            iv = c;
            offset += 16;
        }

        _mm_storeu_si128(prev_ct.as_mut_ptr().cast::<__m128i>(), iv);
    }
}

fn add_round_key(state: &mut [u8; 16], key: &[u8; 16]) {
    for i in 0..16 {
        state[i] ^= key[i];
    }
}

fn inv_shift_rows(s: &mut [u8; 16]) {
    // Row 1: shift right by 1
    let t = s[13];
    s[13] = s[9];
    s[9] = s[5];
    s[5] = s[1];
    s[1] = t;
    // Row 2: shift right by 2
    s.swap(2, 10);
    s.swap(6, 14);
    // Row 3: shift right by 3 (left by 1)
    let t = s[3];
    s[3] = s[7];
    s[7] = s[11];
    s[11] = s[15];
    s[15] = t;
}

fn inv_sub_bytes(s: &mut [u8; 16]) {
    for b in s.iter_mut() {
        *b = INV_SBOX[*b as usize];
    }
}

#[inline]
fn inv_mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = c * 4;
        let (a0, a1, a2, a3) = (
            s[i] as usize,
            s[i + 1] as usize,
            s[i + 2] as usize,
            s[i + 3] as usize,
        );
        s[i] = MUL_14[a0] ^ MUL_11[a1] ^ MUL_13[a2] ^ MUL_9[a3];
        s[i + 1] = MUL_9[a0] ^ MUL_14[a1] ^ MUL_11[a2] ^ MUL_13[a3];
        s[i + 2] = MUL_13[a0] ^ MUL_9[a1] ^ MUL_14[a2] ^ MUL_11[a3];
        s[i + 3] = MUL_11[a0] ^ MUL_13[a1] ^ MUL_9[a2] ^ MUL_14[a3];
    }
}

fn decrypt_block(block: &[u8; 16], round_keys: &[[u8; 16]; 11]) -> [u8; 16] {
    let mut state = *block;
    add_round_key(&mut state, &round_keys[10]);
    for r in (1..10).rev() {
        inv_shift_rows(&mut state);
        inv_sub_bytes(&mut state);
        add_round_key(&mut state, &round_keys[r]);
        inv_mix_columns(&mut state);
    }
    inv_shift_rows(&mut state);
    inv_sub_bytes(&mut state);
    add_round_key(&mut state, &round_keys[0]);
    state
}

/// Decrypts an HLS `METHOD=AES-128` (AES-128-CBC with PKCS#7 padding) segment in memory.
pub fn decrypt_aes_128_cbc_pkcs7(
    ciphertext: &[u8],
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Result<Vec<u8>, CoreError> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Err(CoreError::Media(format!(
            "AES-128 segment length {} is not a non-empty multiple of 16 bytes",
            ciphertext.len()
        )));
    }
    let schedule = Aes128DecryptSchedule::new(key);
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut prev = *iv;
    schedule.decrypt_cbc_blocks(ciphertext, &mut prev, &mut out);

    let pad = *out.last().unwrap_or(&0) as usize;
    if pad == 0 || pad > 16 || pad > out.len() {
        return Err(CoreError::Media(
            "invalid PKCS#7 padding in decrypted AES-128 segment".to_string(),
        ));
    }
    if !out[out.len() - pad..].iter().all(|&b| b as usize == pad) {
        return Err(CoreError::Media(
            "corrupt PKCS#7 padding bytes in decrypted AES-128 segment".to_string(),
        ));
    }
    out.truncate(out.len() - pad);
    Ok(out)
}

/// Streaming AES-128-CBC + PKCS#7 decryptor writing batched plaintext chunks into `W`
/// using hardware AES-NI (when available on x86_64) with O(chunk) scratch memory.
pub struct Aes128CbcDecryptWriter<W: std::io::Write> {
    writer: W,
    schedule: Aes128DecryptSchedule,
    prev_ct: [u8; 16],
    rem: [u8; 16],
    rem_len: usize,
    pending_plain: Option<[u8; 16]>,
    scratch_plain: Vec<u8>,
    total_in: u64,
}

impl<W: std::io::Write> Aes128CbcDecryptWriter<W> {
    pub fn new(writer: W, key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self {
            writer,
            schedule: Aes128DecryptSchedule::new(key),
            prev_ct: *iv,
            rem: [0u8; 16],
            rem_len: 0,
            pending_plain: None,
            scratch_plain: Vec::with_capacity(64 * 1024),
            total_in: 0,
        }
    }

    fn decrypt_aligned_blocks(&mut self, aligned: &[u8]) -> Result<(), CoreError> {
        if aligned.is_empty() {
            return Ok(());
        }
        debug_assert!(aligned.len().is_multiple_of(16));
        self.scratch_plain.clear();
        if let Some(prev) = self.pending_plain.take() {
            self.scratch_plain.extend_from_slice(&prev);
        }
        self.schedule
            .decrypt_cbc_blocks(aligned, &mut self.prev_ct, &mut self.scratch_plain);
        let tail_start = self.scratch_plain.len() - 16;
        let last: [u8; 16] = self.scratch_plain[tail_start..]
            .try_into()
            .expect("16-byte tail block");
        self.pending_plain = Some(last);
        if tail_start > 0 {
            self.writer.write_all(&self.scratch_plain[..tail_start])?;
        }
        Ok(())
    }

    pub fn write_ciphertext(&mut self, mut input: &[u8]) -> Result<(), CoreError> {
        if input.is_empty() {
            return Ok(());
        }
        self.total_in = self.total_in.saturating_add(input.len() as u64);

        if self.rem_len > 0 {
            let need = 16 - self.rem_len;
            let take = need.min(input.len());
            self.rem[self.rem_len..self.rem_len + take].copy_from_slice(&input[..take]);
            self.rem_len += take;
            input = &input[take..];
            if self.rem_len == 16 {
                let block = self.rem;
                self.rem_len = 0;
                self.decrypt_aligned_blocks(&block)?;
            }
        }

        let aligned_len = input.len() & !15;
        if aligned_len > 0 {
            self.decrypt_aligned_blocks(&input[..aligned_len])?;
        }
        let leftover = &input[aligned_len..];
        if !leftover.is_empty() {
            self.rem[..leftover.len()].copy_from_slice(leftover);
            self.rem_len = leftover.len();
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<W, CoreError> {
        if self.total_in == 0 || self.rem_len != 0 {
            return Err(CoreError::Media(format!(
                "AES-128 segment length {} is not a non-empty multiple of 16 bytes",
                self.total_in
            )));
        }
        let last = self.pending_plain.take().ok_or_else(|| {
            CoreError::Media("AES-128 segment contained no complete blocks".to_string())
        })?;
        let pad = last[15] as usize;
        if pad == 0 || pad > 16 {
            return Err(CoreError::Media(
                "invalid PKCS#7 padding in decrypted AES-128 segment".to_string(),
            ));
        }
        if !last[16 - pad..].iter().all(|&b| b as usize == pad) {
            return Err(CoreError::Media(
                "corrupt PKCS#7 padding bytes in decrypted AES-128 segment".to_string(),
            ));
        }
        if pad < 16 {
            self.writer.write_all(&last[..16 - pad])?;
        }
        self.writer.flush()?;
        Ok(self.writer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_known_aes_128_cbc_vector() {
        // NIST SP 800-38A F.2.2 CBC-AES128.Decrypt block 1 + PKCS#7 padding block
        // Key: 2b7e151628aed2a6abf7158809cf4f3c
        // IV:  000102030405060708090a0b0c0d0e0f
        // Plaintext block 1: 6bc1bee22e409f96e93d7e117393172a
        // Ciphertext block 1: 7649abac8119b246cee98e9b12e9197d
        let key: [u8; 16] = hex::decode("2b7e151628aed2a6abf7158809cf4f3c")
            .unwrap()
            .try_into()
            .unwrap();
        let iv: [u8; 16] = hex::decode("000102030405060708090a0b0c0d0e0f")
            .unwrap()
            .try_into()
            .unwrap();

        // Check raw block 1 decryption without padding check
        let round_keys = expand_key_128(&key);
        let c1: [u8; 16] = hex::decode("7649abac8119b246cee98e9b12e9197d")
            .unwrap()
            .try_into()
            .unwrap();
        let mut p1 = decrypt_block(&c1, &round_keys);
        for i in 0..16 {
            p1[i] ^= iv[i];
        }
        assert_eq!(hex::encode(p1), "6bc1bee22e409f96e93d7e117393172a");

        // Verify streaming decryptor matches in-memory decryptor across uneven chunk boundaries.
        // Build a valid 2-block ciphertext whose 2nd block decrypts to 16 bytes of 0x10 PKCS#7 padding.
        let mut c2 = [0x42u8; 16];
        let raw_p2 = decrypt_block(&c2, &round_keys);
        // Pick a synthetic IV2 = c1, or adjust c1? Instead decrypt raw_p2 with pad = 0x10 by
        // using c1_adj = raw_p2 ^ 0x10 as block 1 so block 2 yields all 0x10 padding!
        let mut c1_adj = [0u8; 16];
        for i in 0..16 {
            c1_adj[i] = raw_p2[i] ^ 0x10;
        }
        let mut ct = Vec::with_capacity(32);
        ct.extend_from_slice(&c1_adj);
        ct.extend_from_slice(&c2);
        let expected = decrypt_aes_128_cbc_pkcs7(&ct, &key, &iv).expect("in-memory decrypt");

        for chunk_sz in [1usize, 3, 7, 16, 19, 32] {
            let mut dec = Aes128CbcDecryptWriter::new(Vec::new(), &key, &iv);
            for ch in ct.chunks(chunk_sz) {
                dec.write_ciphertext(ch).expect("write chunk");
            }
            let got = dec.finish().expect("finish");
            assert_eq!(got, expected, "mismatch for chunk_sz={chunk_sz}");
        }
        let _ = &mut c2;
    }

    #[test]
    fn aesni_matches_software_path_across_multi_block_and_unaligned_chunks() {
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let round_keys = expand_key_128(&key);

        // Construct a 2 MiB ciphertext (131_072 blocks) whose final block decrypts cleanly to 0x10 padding.
        let total_blocks = 131_072usize;
        let mut ct = vec![0u8; total_blocks * 16];
        for (idx, byte) in ct[..(total_blocks - 1) * 16].iter_mut().enumerate() {
            *byte = ((idx.wrapping_mul(31) ^ (idx >> 5)) & 0xFF) as u8;
        }
        let last_ct = [0x5Au8; 16];
        let raw_last = decrypt_block(&last_ct, &round_keys);
        let prev_idx = (total_blocks - 2) * 16;
        for i in 0..16 {
            ct[prev_idx + i] = raw_last[i] ^ 0x10;
        }
        ct[(total_blocks - 1) * 16..].copy_from_slice(&last_ct);

        let mut sw_prev = iv;
        let mut sw_plain = Vec::with_capacity(ct.len());
        software_decrypt_cbc_blocks(&round_keys, &ct, &mut sw_prev, &mut sw_plain);
        sw_plain.truncate(sw_plain.len() - 16);

        let in_mem = decrypt_aes_128_cbc_pkcs7(&ct, &key, &iv).expect("in-memory decrypt");
        assert_eq!(in_mem, sw_plain);

        for chunk_sz in [1usize, 7, 15, 16, 17, 64, 1024, 65537] {
            let mut dec = Aes128CbcDecryptWriter::new(Vec::with_capacity(sw_plain.len()), &key, &iv);
            for ch in ct.chunks(chunk_sz) {
                dec.write_ciphertext(ch).expect("write chunk");
            }
            let got = dec.finish().expect("finish");
            assert_eq!(got, sw_plain, "stream mismatch at chunk_sz={chunk_sz}");
        }
    }
}

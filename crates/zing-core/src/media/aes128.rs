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
    let round_keys = expand_key_128(key);
    let mut out = Vec::with_capacity(ciphertext.len());
    let mut prev = *iv;

    for chunk in ciphertext.chunks_exact(16) {
        let block: [u8; 16] = chunk.try_into().expect("16-byte chunk");
        let mut plain = decrypt_block(&block, &round_keys);
        for i in 0..16 {
            plain[i] ^= prev[i];
        }
        out.extend_from_slice(&plain);
        prev = block;
    }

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

/// Streaming AES-128-CBC + PKCS#7 decryptor writing plaintext directly into `W`
/// with O(1) memory overhead (~256 bytes of cipher state).
pub struct Aes128CbcDecryptWriter<W: std::io::Write> {
    writer: W,
    round_keys: [[u8; 16]; 11],
    prev_ct: [u8; 16],
    rem: [u8; 16],
    rem_len: usize,
    pending_plain: Option<[u8; 16]>,
    total_in: u64,
}

impl<W: std::io::Write> Aes128CbcDecryptWriter<W> {
    pub fn new(writer: W, key: &[u8; 16], iv: &[u8; 16]) -> Self {
        Self {
            writer,
            round_keys: expand_key_128(key),
            prev_ct: *iv,
            rem: [0u8; 16],
            rem_len: 0,
            pending_plain: None,
            total_in: 0,
        }
    }

    #[inline]
    fn decrypt_and_emit_block(&mut self, block: [u8; 16]) -> Result<(), CoreError> {
        let mut plain = decrypt_block(&block, &self.round_keys);
        for i in 0..16 {
            plain[i] ^= self.prev_ct[i];
        }
        self.prev_ct = block;
        if let Some(prev_plain) = self.pending_plain.replace(plain) {
            self.writer.write_all(&prev_plain)?;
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
                self.decrypt_and_emit_block(block)?;
            }
        }

        let mut chunks = input.chunks_exact(16);
        for chunk in &mut chunks {
            let block: [u8; 16] = chunk.try_into().expect("16-byte chunk");
            self.decrypt_and_emit_block(block)?;
        }
        let leftover = chunks.remainder();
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
}

//! Opt-in encrypted block device. Caller supplies fresh CSPRNG entropy.
//!
//! Physical block 0 holds the header: magic, three u32 algorithm identifiers,
//! flags, UUID, logical block count, four 96-byte slots, and trailing CRC32.
//! Each slot stores active flag, salt, wrap nonce, KDF parameters, wrapped DEK
//! and tag. All integers are little-endian. The following ceil(N/128) blocks
//! hold 32-byte entries (nonce, tag, epoch), followed by N ciphertext blocks.
//! Metadata updates use one 512-byte sector and require sector-atomic writes
//! and durable flushes. Epoch reservation invalidates the block until its tag
//! is published. K1FS CoW/A-B protects the committed tree during that window.
//! The format does not provide external rollback protection.
use super::{BLOCK, MIN_BLOCKS, crc32};
use crate::fat::BlockDevice;
use alloc::{boxed::Box, vec::Vec};
use core::sync::atomic::{Ordering, compiler_fence};

fn wipe<T: Default>(data: &mut [T]) {
    for value in data {
        unsafe { core::ptr::write_volatile(value, T::default()) };
    }
    compiler_fence(Ordering::SeqCst);
}
struct Secret<const N: usize>([u8; N]);
impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        wipe(&mut self.0);
    }
}
const IV: [u64; 8] = [
    0x6a09e667f3bcc908,
    0xbb67ae8584caa73b,
    0x3c6ef372fe94f82b,
    0xa54ff53a5f1d36f1,
    0x510e527fade682d1,
    0x9b05688c2b3e6c1f,
    0x1f83d9abfb41bd6b,
    0x5be0cd19137e2179,
];
const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];
fn u32le(x: &[u8]) -> u32 {
    u32::from_le_bytes(x[..4].try_into().unwrap())
}
fn u64le(x: &[u8]) -> u64 {
    u64::from_le_bytes(x[..8].try_into().unwrap())
}
fn mix(v: &mut [u64], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64, argon: bool) {
    let add = |a: u64, b: u64| {
        a.wrapping_add(b).wrapping_add(if argon {
            2u64.wrapping_mul((a as u32 as u64) * (b as u32 as u64))
        } else {
            0
        })
    };
    v[a] = add(v[a], v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = add(v[c], v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = add(v[a], v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = add(v[c], v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}
const QUADS: [[usize; 4]; 8] = [
    [0, 4, 8, 12],
    [1, 5, 9, 13],
    [2, 6, 10, 14],
    [3, 7, 11, 15],
    [0, 5, 10, 15],
    [1, 6, 11, 12],
    [2, 7, 8, 13],
    [3, 4, 9, 14],
];
pub fn blake2b(input: &[u8], len: usize) -> Vec<u8> {
    assert!((1..=64).contains(&len));
    let mut h = IV;
    h[0] ^= 0x01010000 | len as u64;
    let count = input.len().div_ceil(128).max(1);
    for i in 0..count {
        let chunk = &input[i * 128..input.len().min((i + 1) * 128)];
        let mut block = [0u8; 128];
        block[..chunk.len()].copy_from_slice(chunk);
        let mut m = [0u64; 16];
        for (j, w) in m.iter_mut().enumerate() {
            *w = u64le(&block[j * 8..]);
        }
        let mut v = [0u64; 16];
        v[..8].copy_from_slice(&h);
        v[8..].copy_from_slice(&IV);
        v[12] ^= (i * 128 + chunk.len()) as u64;
        if i + 1 == count {
            v[14] = !v[14];
        }
        for r in 0..12 {
            let s = SIGMA[r % 10];
            for (j, [a, b, c, d]) in QUADS.into_iter().enumerate() {
                mix(&mut v, a, b, c, d, m[s[2 * j]], m[s[2 * j + 1]], false);
            }
        }
        for j in 0..8 {
            h[j] ^= v[j] ^ v[j + 8];
        }
        wipe(&mut block);
        wipe(&mut m);
        wipe(&mut v);
    }
    let mut out = Vec::with_capacity(len);
    for w in &h {
        let mut bytes = w.to_le_bytes();
        out.extend_from_slice(&bytes[..(len - out.len()).min(8)]);
        wipe(&mut bytes);
    }
    wipe(&mut h);
    out
}
fn long_hash(input: &[u8], len: usize) -> Vec<u8> {
    let mut data = Vec::with_capacity(4 + input.len());
    data.extend_from_slice(&(len as u32).to_le_bytes());
    data.extend_from_slice(input);
    let mut v = blake2b(&data, len.min(64));
    wipe(&mut data);
    if len <= 64 {
        return v;
    }
    let mut out = Vec::with_capacity(len);
    while len - out.len() > 64 {
        out.extend_from_slice(&v[..32]);
        if len - out.len() > 64 {
            let next = blake2b(&v, 64);
            wipe(&mut v);
            v = next;
        }
    }
    let mut last = blake2b(&v, len - out.len());
    out.extend_from_slice(&last);
    wipe(&mut v);
    wipe(&mut last);
    out
}
type ArgBlock = [u64; 128];
struct Memory(Vec<ArgBlock>);
impl Drop for Memory {
    fn drop(&mut self) {
        for block in &mut self.0 {
            wipe(block);
        }
    }
}
fn arg_round(v: &mut [u64; 16]) {
    for [a, b, c, d] in QUADS {
        mix(v, a, b, c, d, 0, 0, true);
    }
}
fn compress(a: &ArgBlock, b: &ArgBlock) -> ArgBlock {
    let mut r = [0u64; 128];
    for i in 0..128 {
        r[i] = a[i] ^ b[i];
    }
    let mut z = r;
    for row in z.chunks_exact_mut(16) {
        arg_round(row.try_into().unwrap());
    }
    for i in 0..8 {
        let mut col = [0u64; 16];
        for j in 0..8 {
            col[2 * j] = z[16 * j + 2 * i];
            col[2 * j + 1] = z[16 * j + 2 * i + 1];
        }
        arg_round(&mut col);
        for j in 0..8 {
            z[16 * j + 2 * i] = col[2 * j];
            z[16 * j + 2 * i + 1] = col[2 * j + 1];
        }
        wipe(&mut col);
    }
    for i in 0..128 {
        z[i] ^= r[i];
    }
    wipe(&mut r);
    z
}
pub const DEFAULT_M_KIB: u32 = 65536;
pub const DEFAULT_T_COST: u32 = 3;
pub const DEFAULT_LANES: u32 = 1;
#[derive(Clone, Copy, Debug)]
pub struct KdfParams {
    pub m_kib: u32,
    pub t_cost: u32,
    pub lanes: u32,
}
impl Default for KdfParams {
    fn default() -> Self {
        Self {
            m_kib: DEFAULT_M_KIB,
            t_cost: DEFAULT_T_COST,
            lanes: DEFAULT_LANES,
        }
    }
}
impl KdfParams {
    fn valid(self) -> bool {
        self.lanes > 0
            && self.lanes <= 64
            && self.m_kib >= 8 * self.lanes
            && self.m_kib <= 1024 * 1024
            && (1..=32).contains(&self.t_cost)
    }
    fn bytes(self) -> [u8; 12] {
        let mut b = [0; 12];
        b[..4].copy_from_slice(&self.m_kib.to_le_bytes());
        b[4..8].copy_from_slice(&self.t_cost.to_le_bytes());
        b[8..].copy_from_slice(&self.lanes.to_le_bytes());
        b
    }
}
pub fn argon2id(
    password: &[u8],
    salt: &[u8],
    p: KdfParams,
    secret: &[u8],
    associated: &[u8],
) -> Result<[u8; 32], ()> {
    if !p.valid() || salt.len() < 8 {
        return Err(());
    }
    let lanes = p.lanes as usize;
    let segment = p.m_kib as usize / (4 * lanes);
    let lane_len = segment * 4;
    let n = lane_len * lanes;
    let mut initial =
        Vec::with_capacity(40 + password.len() + salt.len() + secret.len() + associated.len());
    for word in [p.lanes, 32, p.m_kib, p.t_cost, 0x13, 2] {
        initial.extend_from_slice(&word.to_le_bytes());
    }
    for b in [password, salt, secret, associated] {
        initial.extend_from_slice(&(b.len() as u32).to_le_bytes());
        initial.extend_from_slice(b);
    }
    let mut mem = Memory(Vec::new());
    if mem.0.try_reserve_exact(n).is_err() {
        wipe(&mut initial);
        return Err(());
    }
    let mut h = blake2b(&initial, 64);
    wipe(&mut initial);
    mem.0.resize(n, [0; 128]);
    for lane in 0..lanes {
        for i in 0..2 {
            let mut b = Vec::with_capacity(72);
            b.extend_from_slice(&h);
            b.extend_from_slice(&(i as u32).to_le_bytes());
            b.extend_from_slice(&(lane as u32).to_le_bytes());
            let mut hash = long_hash(&b, 1024);
            for j in 0..128 {
                mem.0[lane * lane_len + i][j] = u64le(&hash[j * 8..]);
            }
            wipe(&mut hash);
            wipe(&mut b);
        }
    }
    wipe(&mut h);
    for pass in 0..p.t_cost as usize {
        for slice in 0..4 {
            for lane in 0..lanes {
                let independent = pass == 0 && slice < 2;
                let start = if pass == 0 && slice == 0 { 2 } else { 0 };
                let mut addr = [0; 128];
                let mut input = [0; 128];
                input[..6].copy_from_slice(&[
                    pass as u64,
                    lane as u64,
                    slice as u64,
                    n as u64,
                    p.t_cost as u64,
                    2,
                ]);
                for i in start..segment {
                    let idx = slice * segment + i;
                    let cur = lane * lane_len + idx;
                    let prev = lane * lane_len + (idx + lane_len - 1) % lane_len;
                    let pseudo = if independent {
                        if i == start || i % 128 == 0 {
                            input[6] += 1;
                            addr = compress(&[0; 128], &compress(&[0; 128], &input));
                        }
                        addr[i % 128]
                    } else {
                        mem.0[prev][0]
                    };
                    let other = if pass == 0 && slice == 0 {
                        lane
                    } else {
                        (pseudo >> 32) as usize % lanes
                    };
                    let same = other == lane;
                    let area = if pass == 0 {
                        if same {
                            idx - 1
                        } else {
                            slice * segment - usize::from(i == 0)
                        }
                    } else if same {
                        lane_len - segment + i - 1
                    } else {
                        lane_len - segment - usize::from(i == 0)
                    };
                    let j = pseudo as u32 as u64;
                    let j = (j * j) >> 32;
                    let relative = area - 1 - ((area as u64 * j) >> 32) as usize;
                    let base = if pass == 0 {
                        0
                    } else {
                        ((slice + 1) * segment) % lane_len
                    };
                    let reference = other * lane_len + (base + relative) % lane_len;
                    let mut next = compress(&mem.0[prev], &mem.0[reference]);
                    if pass != 0 {
                        for (a, b) in next.iter_mut().zip(&mem.0[cur]) {
                            *a ^= *b;
                        }
                    }
                    mem.0[cur] = next;
                    wipe(&mut next);
                }
                wipe(&mut addr);
                wipe(&mut input);
            }
        }
    }
    let mut final_block = [0u64; 128];
    for lane in 0..lanes {
        for j in 0..128 {
            final_block[j] ^= mem.0[(lane + 1) * lane_len - 1][j];
        }
    }
    let mut bytes = Vec::with_capacity(1024);
    for w in final_block {
        bytes.extend_from_slice(&w.to_le_bytes());
    }
    wipe(&mut final_block);
    let mut hash = long_hash(&bytes, 32);
    wipe(&mut bytes);
    let result = hash.as_slice().try_into().unwrap();
    wipe(&mut hash);
    Ok(result)
}
fn chacha(key: &[u8; 32], nonce: &[u8; 12], counter: u32) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[..4].copy_from_slice(&[0x61707865, 0x3320646e, 0x79622d32, 0x6b206574]);
    for i in 0..8 {
        state[4 + i] = u32le(&key[i * 4..]);
    }
    state[12] = counter;
    for i in 0..3 {
        state[13 + i] = u32le(&nonce[i * 4..]);
    }
    let mut x = state;
    for _ in 0..10 {
        for [a, b, c, d] in QUADS {
            x[a] = x[a].wrapping_add(x[b]);
            x[d] = (x[d] ^ x[a]).rotate_left(16);
            x[c] = x[c].wrapping_add(x[d]);
            x[b] = (x[b] ^ x[c]).rotate_left(12);
            x[a] = x[a].wrapping_add(x[b]);
            x[d] = (x[d] ^ x[a]).rotate_left(8);
            x[c] = x[c].wrapping_add(x[d]);
            x[b] = (x[b] ^ x[c]).rotate_left(7);
        }
    }
    let mut out = [0; 64];
    for i in 0..16 {
        out[i * 4..i * 4 + 4].copy_from_slice(&x[i].wrapping_add(state[i]).to_le_bytes());
    }
    wipe(&mut x);
    wipe(&mut state);
    out
}
fn poly1305(key: &[u8], msg: &[u8]) -> [u8; 16] {
    let mask = (1u64 << 26) - 1;
    let mut r = [
        u32le(key) as u64 & mask,
        (u32le(&key[3..]) as u64 >> 2) & 0x3ffff03,
        (u32le(&key[6..]) as u64 >> 4) & 0x3ffc0ff,
        (u32le(&key[9..]) as u64 >> 6) & 0x3f03fff,
        (u32le(&key[12..]) as u64 >> 8) & 0x00fffff,
    ];
    let mut h = [0u64; 5];
    for chunk in msg.chunks(16) {
        let mut b = [0u8; 17];
        b[..chunk.len()].copy_from_slice(chunk);
        b[chunk.len()] = 1;
        for i in 0..5 {
            let bit = i * 26;
            let byte = bit / 8;
            let mut w = [0u8; 8];
            let n = (17 - byte).min(8);
            w[..n].copy_from_slice(&b[byte..byte + n]);
            h[i] += (u64le(&w) >> (bit % 8)) & mask;
        }
        let mut d = [0u64; 5];
        for i in 0..5 {
            for j in 0..5 {
                let k = (i + 5 - j) % 5;
                d[i] += h[j] * r[k] * if j > i { 5 } else { 1 };
            }
        }
        for i in 0..4 {
            d[i + 1] += d[i] >> 26;
            h[i] = d[i] & mask;
        }
        h[4] = d[4] & mask;
        h[0] += (d[4] >> 26) * 5;
        h[1] += h[0] >> 26;
        h[0] &= mask;
    }
    for i in 1..4 {
        h[i + 1] += h[i] >> 26;
        h[i] &= mask;
    }
    h[0] += (h[4] >> 26) * 5;
    h[4] &= mask;
    h[1] += h[0] >> 26;
    h[0] &= mask;
    let mut g = h;
    g[0] += 5;
    for i in 0..4 {
        g[i + 1] += g[i] >> 26;
        g[i] &= mask;
    }
    g[4] = g[4].wrapping_sub(1 << 26);
    let select = (g[4] >> 63).wrapping_sub(1);
    for i in 0..5 {
        h[i] = (h[i] & !select) | (g[i] & select);
    }
    let mut out = [0; 16];
    let mut carry = 0;
    for i in 0..4 {
        let bit = i * 32;
        let limb = bit / 26;
        let shift = bit % 26;
        let word = ((h[limb] >> shift) | (h[limb + 1] << (26 - shift))) & 0xffffffff;
        carry = word + u32le(&key[16 + i * 4..]) as u64 + (carry >> 32);
        out[i * 4..i * 4 + 4].copy_from_slice(&(carry as u32).to_le_bytes());
    }
    wipe(&mut r);
    wipe(&mut h);
    wipe(&mut g);
    out
}
fn tag(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &[u8]) -> [u8; 16] {
    let mut one = chacha(key, nonce, 0);
    let mut msg = Vec::new();
    for part in [aad, data] {
        msg.extend_from_slice(part);
        msg.resize(msg.len().next_multiple_of(16), 0);
    }
    msg.extend_from_slice(&(aad.len() as u64).to_le_bytes());
    msg.extend_from_slice(&(data.len() as u64).to_le_bytes());
    let result = poly1305(&one[..32], &msg);
    wipe(&mut one);
    result
}
fn stream(key: &[u8; 32], nonce: &[u8; 12], data: &mut [u8]) {
    for (i, chunk) in data.chunks_mut(64).enumerate() {
        let mut block = chacha(key, nonce, (i + 1) as u32);
        for (a, b) in chunk.iter_mut().zip(&block) {
            *a ^= *b;
        }
        wipe(&mut block);
    }
}
pub fn seal(key: &[u8; 32], nonce: &[u8; 12], aad: &[u8], data: &mut [u8]) -> [u8; 16] {
    stream(key, nonce, data);
    tag(key, nonce, aad, data)
}
pub fn open(
    key: &[u8; 32],
    nonce: &[u8; 12],
    aad: &[u8],
    data: &mut [u8],
    expected: &[u8; 16],
) -> Result<(), ()> {
    let actual = tag(key, nonce, aad, data);
    let mut diff = 0;
    for i in 0..16 {
        diff |= actual[i] ^ expected[i];
    }
    if diff != 0 {
        return Err(());
    }
    stream(key, nonce, data);
    Ok(())
}

pub const MAGIC: &[u8; 8] = b"K1FSCR01";
const SLOT_SIZE: usize = 96;
const SLOTS: usize = 4;
/// A passphrase-specific AEAD envelope for the volume DEK.
struct KeySlot {
    active: bool,
    salt: [u8; 16],
    nonce: [u8; 12],
    params: KdfParams,
    wrapped: [u8; 32],
    tag: [u8; 16],
}
impl KeySlot {
    fn decode(raw: &[u8]) -> Self {
        Self {
            active: raw[0] == 1,
            salt: raw[4..20].try_into().unwrap(),
            nonce: raw[20..32].try_into().unwrap(),
            params: KdfParams {
                m_kib: u32le(&raw[32..]),
                t_cost: u32le(&raw[36..]),
                lanes: u32le(&raw[40..]),
            },
            wrapped: raw[44..76].try_into().unwrap(),
            tag: raw[76..92].try_into().unwrap(),
        }
    }
    fn encode(&self, raw: &mut [u8]) {
        raw.fill(0);
        raw[0] = u8::from(self.active);
        raw[4..20].copy_from_slice(&self.salt);
        raw[20..32].copy_from_slice(&self.nonce);
        raw[32..44].copy_from_slice(&self.params.bytes());
        raw[44..76].copy_from_slice(&self.wrapped);
        raw[76..92].copy_from_slice(&self.tag);
    }
}
#[derive(Clone)]
pub struct CryptHeader {
    raw: [u8; BLOCK],
}
impl CryptHeader {
    pub fn active_slots(&self) -> u64 {
        (0..SLOTS).filter(|&i| self.slot(i).active).count() as u64
    }

    pub fn read(dev: &mut impl BlockDevice) -> Result<Self, ()> {
        let mut header = Self { raw: [0; BLOCK] };
        dev.read(0, 8, &mut header.raw)?;
        if &header.raw[..8] != MAGIC
            || header.raw[8..24] != [1, 0, 0, 0, 1, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0]
            || crc32(&header.raw[..BLOCK - 4]) != u32le(&header.raw[BLOCK - 4..])
            || header.blocks() < MIN_BLOCKS
            || header.blocks() > u64::MAX / 16
        {
            return Err(());
        }
        Ok(header)
    }

    fn blocks(&self) -> u64 {
        u64le(&self.raw[40..])
    }
    fn slot(&self, i: usize) -> KeySlot {
        KeySlot::decode(&self.raw[48 + i * SLOT_SIZE..48 + (i + 1) * SLOT_SIZE])
    }
    fn aad(&self, i: usize, params: KdfParams) -> Vec<u8> {
        let mut aad = b"K1FS-SLOT".to_vec();
        aad.extend_from_slice(&(i as u32).to_le_bytes());
        aad.extend_from_slice(&self.raw[24..40]);
        aad.extend_from_slice(&params.bytes());
        aad
    }
    fn persist(&mut self, dev: &mut impl BlockDevice) -> Result<(), ()> {
        let crc = crc32(&self.raw[..BLOCK - 4]);
        self.raw[BLOCK - 4..].copy_from_slice(&crc.to_le_bytes());
        dev.write(0, 8, &self.raw)?;
        dev.flush()
    }
    fn wrap(
        &mut self,
        i: usize,
        password: &[u8],
        entropy: &[u8; 28],
        params: KdfParams,
        dek: &[u8; 32],
    ) -> Result<(), ()> {
        let kek = Secret(argon2id(password, &entropy[..16], params, &[], &[])?);
        let mut slot = KeySlot {
            active: true,
            salt: entropy[..16].try_into().unwrap(),
            nonce: entropy[16..].try_into().unwrap(),
            params,
            wrapped: *dek,
            tag: [0; 16],
        };
        slot.tag = seal(&kek.0, &slot.nonce, &self.aad(i, params), &mut slot.wrapped);
        slot.encode(&mut self.raw[48 + i * SLOT_SIZE..48 + (i + 1) * SLOT_SIZE]);
        Ok(())
    }
}
/// The underlying trait has no size query, so format receives physical blocks.
/// The seed must contain 76 fresh cryptographically random bytes (DEK, UUID,
/// slot salt and wrap nonce). Slot addition likewise requires fresh entropy.
pub struct CryptDisk<D: BlockDevice> {
    dev: D,
    header: CryptHeader,
    dek: Box<Secret<32>>,
    rng: Option<fn(&mut [u8]) -> Result<(), ()>>,
}
impl<D: BlockDevice> CryptDisk<D> {
    pub fn format(
        mut dev: D,
        physical_blocks: u64,
        password: &[u8],
        seed: &[u8; 76],
        params: KdfParams,
    ) -> Result<Self, ()> {
        let available = physical_blocks.checked_sub(1).ok_or(())?;
        let blocks = available - available.div_ceil(129);
        if blocks < MIN_BLOCKS || physical_blocks > u64::MAX / 8 {
            return Err(());
        }
        let dek = Box::new(Secret(seed[..32].try_into().unwrap()));
        let mut header = CryptHeader { raw: [0; BLOCK] };
        header.raw[..8].copy_from_slice(MAGIC);
        for i in 0..3 {
            header.raw[8 + i * 4..12 + i * 4].copy_from_slice(&1u32.to_le_bytes());
        }
        header.raw[24..40].copy_from_slice(&seed[32..48]);
        header.raw[40..48].copy_from_slice(&blocks.to_le_bytes());
        header.wrap(0, password, seed[48..].try_into().unwrap(), params, &dek.0)?;
        // Initialize every metadata entry before publishing the header.
        for i in 0..blocks.div_ceil(128) {
            dev.write((1 + i) * 8, 8, &[0; BLOCK])?;
        }
        dev.flush()?;
        header.persist(&mut dev)?;
        Ok(Self {
            dev,
            header,
            dek,
            rng: None,
        })
    }
    pub fn unlock(dev: D, password: &[u8]) -> Result<Self, ()> {
        Self::unlock_recover(dev, password, None).map_err(|_| ())
    }

    /// Retain the block device on failure so a locked service can retry.
    pub fn unlock_recover(
        mut dev: D,
        password: &[u8],
        rng: Option<fn(&mut [u8]) -> Result<(), ()>>,
    ) -> Result<Self, D> {
        let Ok(header) = CryptHeader::read(&mut dev) else {
            return Err(dev);
        };
        for i in 0..SLOTS {
            let slot = header.slot(i);
            if !slot.active {
                continue;
            }
            let Ok(key) = argon2id(password, &slot.salt, slot.params, &[], &[]) else {
                continue;
            };
            let kek = Secret(key);
            let mut dek = Box::new(Secret(slot.wrapped));
            if open(
                &kek.0,
                &slot.nonce,
                &header.aad(i, slot.params),
                &mut dek.0,
                &slot.tag,
            )
            .is_ok()
            {
                return Ok(Self {
                    dev,
                    header,
                    dek,
                    rng,
                });
            }
        }
        Err(dev)
    }
    pub fn active_slots(&self) -> u64 {
        self.header.active_slots()
    }
    pub fn blocks(&self) -> u64 {
        self.header.blocks()
    }
    pub fn lock(mut self) -> D {
        // The boxed DEK has a stable address across volume state changes.
        wipe(&mut self.dek.0);
        // Host lifecycle tests enable debug assertions and inspect the key
        // while its allocation is still live.
        debug_assert!(
            self.dek
                .0
                .iter()
                .all(|byte| unsafe { core::ptr::read_volatile(byte) == 0 })
        );
        self.dev
    }
    pub fn add_passphrase(
        &mut self,
        password: &[u8],
        entropy: &[u8; 28],
        params: KdfParams,
    ) -> Result<usize, ()> {
        let i = (0..SLOTS)
            .find(|&i| !self.header.slot(i).active)
            .ok_or(())?;
        let mut next = self.header.clone();
        next.wrap(i, password, entropy, params, &self.dek.0)?;
        next.persist(&mut self.dev)?;
        self.header = next;
        Ok(i)
    }
    pub fn remove_slot(&mut self, i: usize) -> Result<(), ()> {
        if i >= SLOTS
            || !self.header.slot(i).active
            || (0..SLOTS).filter(|&j| self.header.slot(j).active).count() == 1
        {
            return Err(());
        }
        let mut next = self.header.clone();
        next.raw[48 + i * SLOT_SIZE..48 + (i + 1) * SLOT_SIZE].fill(0);
        next.persist(&mut self.dev)?;
        self.header = next;
        Ok(())
    }
    fn aad(&self, block: u64) -> [u8; 24] {
        let mut aad = [0; 24];
        aad[..16].copy_from_slice(&self.header.raw[24..40]);
        aad[16..].copy_from_slice(&block.to_le_bytes());
        aad
    }
    fn location(&self, block: u64) -> (u64, u64, usize) {
        (
            (1 + self.blocks().div_ceil(128) + block) * 8,
            8 + block / 16,
            (block % 16) as usize * 32,
        )
    }
    fn read_one(&mut self, block: u64, out: &mut [u8]) -> Result<(), ()> {
        let (data, meta, off) = self.location(block);
        let mut m = [0; 512];
        self.dev.read(meta, 1, &mut m)?;
        if u64le(&m[off..]) != block
            || u32le(&m[off + 8..]) != u32le(&m[off + 28..])
            || u32le(&m[off + 28..]) == 0
        {
            return Err(());
        }
        self.dev.read(data, 8, out)?;
        open(
            &self.dek.0,
            m[off..off + 12].try_into().unwrap(),
            &self.aad(block),
            out,
            m[off + 12..off + 28].try_into().unwrap(),
        )
    }
    fn write_one(&mut self, block: u64, plain: &[u8]) -> Result<(), ()> {
        let (data, meta, off) = self.location(block);
        let mut m = [0; 512];
        self.dev.read(meta, 1, &mut m)?;
        let aad = self.aad(block);
        // Reserve the epoch durably before any ciphertext using it is written.
        // CoW ensures only free blocks or the inactive superblock are affected.
        let previous = u32le(&m[off + 28..]);
        if previous == 0 {
            if m[off..off + 32].iter().any(|&byte| byte != 0) {
                return Err(());
            }
        } else if u64le(&m[off..]) != block || u32le(&m[off + 8..]) != previous {
            return Err(());
        }
        // For a never-written block, ring-3 callers can seed its epoch with
        // kernel entropy. Subsequent writes must monotonically advance the
        // persisted epoch; random replacement could reuse a nonce.
        let epoch = if previous == 0
            && let Some(rng) = self.rng
        {
            let mut random = [0; 4];
            rng(&mut random)?;
            (u32::from_le_bytes(random) & 0x7fff_ffff) + 1
        } else {
            previous.checked_add(1).ok_or(())?
        };
        let mut nonce = [0; 12];
        nonce[..8].copy_from_slice(&block.to_le_bytes());
        nonce[8..].copy_from_slice(&epoch.to_le_bytes());
        m[off..off + 12].copy_from_slice(&nonce);
        m[off + 12..off + 28].fill(0);
        m[off + 28..off + 32].copy_from_slice(&epoch.to_le_bytes());
        self.dev.write(meta, 1, &m)?;
        self.dev.flush()?;
        let mut cipher = plain.to_vec();
        let tag = seal(&self.dek.0, &nonce, &aad, &mut cipher);
        m[off..off + 12].copy_from_slice(&nonce);
        m[off + 12..off + 28].copy_from_slice(&tag);
        self.dev.write(data, 8, &cipher)?;
        self.dev.flush()?;
        self.dev.write(meta, 1, &m)?;
        self.dev.flush()
    }
}
impl<D: BlockDevice> BlockDevice for CryptDisk<D> {
    fn read(&mut self, lba: u64, count: usize, out: &mut [u8]) -> Result<(), ()> {
        if lba % 8 != 0
            || count % 8 != 0
            || count.checked_mul(512).ok_or(())? > out.len()
            || lba.checked_add(count as u64).ok_or(())? > self.blocks() * 8
        {
            return Err(());
        }
        for (i, b) in out[..count * 512].chunks_exact_mut(BLOCK).enumerate() {
            self.read_one(lba / 8 + i as u64, b)?;
        }
        Ok(())
    }
    fn write(&mut self, lba: u64, count: usize, data: &[u8]) -> Result<(), ()> {
        if lba % 8 != 0
            || count % 8 != 0
            || count.checked_mul(512).ok_or(())? > data.len()
            || lba.checked_add(count as u64).ok_or(())? > self.blocks() * 8
        {
            return Err(());
        }
        for (i, b) in data[..count * 512].chunks_exact(BLOCK).enumerate() {
            self.write_one(lba / 8 + i as u64, b)?;
        }
        Ok(())
    }
    fn flush(&mut self) -> Result<(), ()> {
        self.dev.flush()
    }
}

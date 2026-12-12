//! Linux AF_ALG userspace crypto socket support.
//!
//! A bound socket owns the algorithm and key configuration.  `accept()`
//! creates an operation socket with independent message accumulation, IV,
//! operation and output state.  This mirrors Linux's control/request socket
//! split and, importantly, makes `MSG_MORE` and partial reads stateful rather
//! than treating every write as an unrelated one-shot request.

use alloc::{
    string::{String, ToString},
    vec,
    vec::Vec,
};
use core::{cmp::min, str::from_utf8};

use aes::cipher::{generic_array::GenericArray, BlockDecrypt, BlockEncrypt, KeyInit};
use aes::{Aes128, Aes192, Aes256};
use hmac::{Hmac, Mac};
use salsa20::{
    cipher::{KeyIvInit, StreamCipher},
    Salsa20,
};
use sha1::Sha1;
use sha2::{Digest, Sha224, Sha256, Sha384, Sha512};

use crate::{
    net::socket::SockResult,
    syscall::{SysError, SysResult},
};

pub const ALG_OP_DECRYPT: u32 = 0;
pub const ALG_OP_ENCRYPT: u32 = 1;
pub const SOL_ALG: i32 = 279;
pub const ALG_SET_IV: i32 = 2;
pub const ALG_SET_OP: i32 = 3;
pub const ALG_SET_AEAD_ASSOCLEN: i32 = 4;

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct SockAddrAlg {
    pub salg_family: u16,
    pub salg_type: [u8; 14],
    pub salg_feat: u32,
    pub salg_mask: u32,
    pub salg_name: [u8; 64],
}

fn c_string(bytes: &[u8]) -> Result<&str, SysError> {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    if end == 0 {
        return Err(SysError::EINVAL);
    }
    from_utf8(&bytes[..end]).map_err(|_| SysError::EINVAL)
}

impl SockAddrAlg {
    pub fn get_name(&self) -> Result<&str, SysError> {
        c_string(&self.salg_name)
    }

    pub fn check_alg(&self) -> SockResult<isize> {
        let kind = AlgType::from_bytes(&self.salg_type)?;
        let name = self.get_name()?;
        let supported = match kind {
            AlgType::Hash => matches!(
                name,
                "sha1"
                    | "sha224"
                    | "sha256"
                    | "sha384"
                    | "sha512"
                    | "hmac(sha1)"
                    | "hmac(sha256)"
                    | "hmac(sha512)"
            ),
            AlgType::Skcipher => matches!(
                name,
                "cbc(aes)" | "cbc(aes-generic)" | "ctr(aes)" | "ctr(aes-generic)" | "salsa20"
            ),
            AlgType::Aead => name == "gcm(aes)",
            _ => false,
        };
        if supported {
            Ok(0)
        } else {
            Err(SysError::EOPNOTSUPP)
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum AlgType {
    Acomp,
    Aead,
    Akcipher,
    Hash,
    Skcipher,
    Kpp,
    Rng,
    Scomp,
    Unknown(String),
}

impl AlgType {
    pub fn from_bytes(bytes: &[u8; 14]) -> Result<Self, SysError> {
        Ok(match c_string(bytes)? {
            "hash" => Self::Hash,
            "skcipher" => Self::Skcipher,
            "aead" => Self::Aead,
            "rng" => Self::Rng,
            "akcipher" => Self::Akcipher,
            "kpp" => Self::Kpp,
            "scomp" => Self::Scomp,
            "acomp" => Self::Acomp,
            other => Self::Unknown(other.to_string()),
        })
    }
}

#[derive(Clone)]
pub struct AlgInstance {
    pub alg_type: AlgType,
    pub alg_name: String,
    pub alg_key: Vec<u8>,
    pub auth_size: usize,
}

impl AlgInstance {
    pub fn new_without_key(alg_type: AlgType, alg_name: String) -> Self {
        Self {
            alg_type,
            alg_name,
            alg_key: Vec::new(),
            auth_size: 16,
        }
    }

    pub fn set_key(&mut self, raw_key: &[u8]) -> SockResult<()> {
        validate_key(self, raw_key)?;
        self.alg_key.clear();
        self.alg_key
            .try_reserve_exact(raw_key.len())
            .map_err(|_| SysError::ENOMEM)?;
        self.alg_key.extend_from_slice(raw_key);
        Ok(())
    }

    pub fn set_auth_size(&mut self, size: usize) -> SockResult<()> {
        if self.alg_type != AlgType::Aead || !(4..=16).contains(&size) {
            return Err(SysError::EINVAL);
        }
        self.auth_size = size;
        Ok(())
    }
}

fn validate_key(alg: &AlgInstance, key: &[u8]) -> SockResult<()> {
    match alg.alg_type {
        AlgType::Hash if alg.alg_name.starts_with("hmac(") => {
            if key.is_empty() {
                Err(SysError::EINVAL)
            } else {
                Ok(())
            }
        }
        AlgType::Hash => Err(SysError::ENOPROTOOPT),
        AlgType::Skcipher if alg.alg_name == "salsa20" => {
            // The RustCrypto Salsa20 type implements the 256-bit-key variant.
            // Reject the distinct 128-bit-key construction instead of silently
            // emulating it by repeating the key (which produces the wrong
            // Salsa20 constant schedule).
            if key.len() == 32 {
                Ok(())
            } else {
                Err(SysError::EINVAL)
            }
        }
        AlgType::Skcipher | AlgType::Aead => {
            if matches!(key.len(), 16 | 24 | 32) {
                Ok(())
            } else {
                Err(SysError::EINVAL)
            }
        }
        _ => Err(SysError::EOPNOTSUPP),
    }
}

#[derive(Clone)]
pub struct AlgRequestState {
    pub pending: Vec<u8>,
    pub output: Vec<u8>,
    pub output_offset: usize,
    pub operation: u32,
    pub iv: Vec<u8>,
    pub assoc_len: usize,
}

impl AlgRequestState {
    pub fn new() -> Self {
        Self {
            pending: Vec::new(),
            output: Vec::new(),
            output_offset: 0,
            operation: ALG_OP_DECRYPT,
            iv: Vec::new(),
            assoc_len: 0,
        }
    }

    pub fn read_output(&mut self, destination: &mut [u8], peek: bool) -> SockResult<usize> {
        if self.output_offset >= self.output.len() {
            return Err(SysError::EAGAIN);
        }
        let count = min(destination.len(), self.output.len() - self.output_offset);
        destination[..count]
            .copy_from_slice(&self.output[self.output_offset..self.output_offset + count]);
        if !peek {
            self.output_offset += count;
            if self.output_offset == self.output.len() {
                self.output.clear();
                self.output_offset = 0;
            }
        }
        Ok(count)
    }
}

fn align(value: usize) -> usize {
    (value + core::mem::size_of::<usize>() - 1) & !(core::mem::size_of::<usize>() - 1)
}

fn parse_controls(state: &mut AlgRequestState, control: &[u8]) -> SockResult<()> {
    let header_len = core::mem::size_of::<usize>() + 8;
    let mut offset = 0usize;
    while offset < control.len() {
        if control.len() - offset < header_len {
            return Err(SysError::EINVAL);
        }
        let mut length_bytes = [0u8; core::mem::size_of::<usize>()];
        let word_len = core::mem::size_of::<usize>();
        length_bytes.copy_from_slice(&control[offset..offset + word_len]);
        let length = usize::from_ne_bytes(length_bytes);
        if length < header_len || length > control.len() - offset {
            return Err(SysError::EINVAL);
        }
        let level_at = offset + core::mem::size_of::<usize>();
        let level = i32::from_ne_bytes(control[level_at..level_at + 4].try_into().unwrap());
        let kind = i32::from_ne_bytes(control[level_at + 4..level_at + 8].try_into().unwrap());
        if level != SOL_ALG {
            return Err(SysError::EINVAL);
        }
        let payload = &control[offset + header_len..offset + length];
        match kind {
            ALG_SET_OP => {
                if payload.len() < 4 {
                    return Err(SysError::EINVAL);
                }
                let operation = u32::from_ne_bytes(payload[..4].try_into().unwrap());
                if !matches!(operation, ALG_OP_DECRYPT | ALG_OP_ENCRYPT) {
                    return Err(SysError::EINVAL);
                }
                state.operation = operation;
            }
            ALG_SET_IV => {
                if payload.len() < 4 {
                    return Err(SysError::EINVAL);
                }
                let iv_len = u32::from_ne_bytes(payload[..4].try_into().unwrap()) as usize;
                if iv_len == 0 || iv_len > payload.len() - 4 {
                    return Err(SysError::EINVAL);
                }
                state.iv.clear();
                state
                    .iv
                    .try_reserve_exact(iv_len)
                    .map_err(|_| SysError::ENOMEM)?;
                state.iv.extend_from_slice(&payload[4..4 + iv_len]);
            }
            ALG_SET_AEAD_ASSOCLEN => {
                if payload.len() < 4 {
                    return Err(SysError::EINVAL);
                }
                state.assoc_len = u32::from_ne_bytes(payload[..4].try_into().unwrap()) as usize;
            }
            _ => return Err(SysError::EOPNOTSUPP),
        }
        offset = offset.checked_add(align(length)).ok_or(SysError::EINVAL)?;
    }
    Ok(())
}

pub fn submit(
    socket: &super::socket::Socket,
    input: &[u8],
    control: &[u8],
    more: bool,
) -> SysResult {
    if socket.domain != crate::net::SaFamily::Alg || !socket.get_is_af_alg() {
        return Err(SysError::EINVAL);
    }
    if !socket.is_alg_request() {
        return Err(SysError::ENOTCONN);
    }
    let algorithm = socket.get_alg_instance().ok_or(SysError::EINVAL)?;
    let mut request = socket.alg_request.lock();
    if request.output_offset < request.output.len() {
        return Err(SysError::EBUSY);
    }
    parse_controls(&mut request, control)?;
    request
        .pending
        .try_reserve(input.len())
        .map_err(|_| SysError::ENOMEM)?;
    request.pending.extend_from_slice(input);
    if more {
        return Ok(input.len() as isize);
    }
    let operation = request.operation;
    let iv = request.iv.clone();
    let assoc_len = request.assoc_len;
    let output = execute(&algorithm, operation, &iv, assoc_len, &request.pending)?;
    request.pending.clear();
    request.output = output;
    request.output_offset = 0;
    request.assoc_len = 0;
    Ok(input.len() as isize)
}

pub fn encode_raw(socket: &super::socket::Socket, input: &[u8]) -> SysResult {
    submit(socket, input, &[], false)
}

fn execute(
    algorithm: &AlgInstance,
    operation: u32,
    iv: &[u8],
    assoc_len: usize,
    input: &[u8],
) -> SockResult<Vec<u8>> {
    match algorithm.alg_type {
        AlgType::Hash => hash(algorithm, input),
        AlgType::Skcipher => skcipher(algorithm, operation, iv, input),
        AlgType::Aead if algorithm.alg_name == "gcm(aes)" => {
            gcm(algorithm, operation, iv, assoc_len, input)
        }
        _ => Err(SysError::EOPNOTSUPP),
    }
}

fn hash(algorithm: &AlgInstance, input: &[u8]) -> SockResult<Vec<u8>> {
    if algorithm.alg_name.starts_with("hmac(") && algorithm.alg_key.is_empty() {
        return Err(SysError::ENOKEY);
    }
    let plain = match algorithm.alg_name.as_str() {
        "sha1" => Sha1::digest(input).to_vec(),
        "sha224" => Sha224::digest(input).to_vec(),
        "sha256" => Sha256::digest(input).to_vec(),
        "sha384" => Sha384::digest(input).to_vec(),
        "sha512" => Sha512::digest(input).to_vec(),
        "hmac(sha1)" => {
            let mut mac = <Hmac<Sha1> as Mac>::new_from_slice(&algorithm.alg_key)
                .map_err(|_| SysError::EINVAL)?;
            mac.update(input);
            mac.finalize().into_bytes().to_vec()
        }
        "hmac(sha256)" => {
            let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&algorithm.alg_key)
                .map_err(|_| SysError::EINVAL)?;
            mac.update(input);
            mac.finalize().into_bytes().to_vec()
        }
        "hmac(sha512)" => {
            let mut mac = <Hmac<Sha512> as Mac>::new_from_slice(&algorithm.alg_key)
                .map_err(|_| SysError::EINVAL)?;
            mac.update(input);
            mac.finalize().into_bytes().to_vec()
        }
        _ => return Err(SysError::EOPNOTSUPP),
    };
    Ok(plain)
}

fn aes_encrypt(key: &[u8], block: &mut [u8; 16]) -> SockResult<()> {
    let block = GenericArray::from_mut_slice(block);
    match key.len() {
        16 => Aes128::new_from_slice(key).unwrap().encrypt_block(block),
        24 => Aes192::new_from_slice(key).unwrap().encrypt_block(block),
        32 => Aes256::new_from_slice(key).unwrap().encrypt_block(block),
        _ => return Err(SysError::EINVAL),
    }
    Ok(())
}

fn aes_decrypt(key: &[u8], block: &mut [u8; 16]) -> SockResult<()> {
    let block = GenericArray::from_mut_slice(block);
    match key.len() {
        16 => Aes128::new_from_slice(key).unwrap().decrypt_block(block),
        24 => Aes192::new_from_slice(key).unwrap().decrypt_block(block),
        32 => Aes256::new_from_slice(key).unwrap().decrypt_block(block),
        _ => return Err(SysError::EINVAL),
    }
    Ok(())
}

fn increment_counter(counter: &mut [u8; 16]) {
    for byte in counter.iter_mut().rev() {
        let (next, carry) = byte.overflowing_add(1);
        *byte = next;
        if !carry {
            break;
        }
    }
}

fn skcipher(
    algorithm: &AlgInstance,
    operation: u32,
    iv: &[u8],
    input: &[u8],
) -> SockResult<Vec<u8>> {
    if algorithm.alg_key.is_empty() {
        return Err(SysError::ENOKEY);
    }
    match algorithm.alg_name.as_str() {
        "salsa20" => {
            if iv.len() != 8 {
                return Err(SysError::EINVAL);
            }
            let mut key = [0u8; 32];
            key.copy_from_slice(&algorithm.alg_key);
            let mut output = input.to_vec();
            Salsa20::new(&key.into(), iv.into()).apply_keystream(&mut output);
            Ok(output)
        }
        "ctr(aes)" | "ctr(aes-generic)" => {
            if iv.len() != 16 {
                return Err(SysError::EINVAL);
            }
            let mut counter: [u8; 16] = iv.try_into().unwrap();
            let mut output = input.to_vec();
            for chunk in output.chunks_mut(16) {
                let mut stream = counter;
                aes_encrypt(&algorithm.alg_key, &mut stream)?;
                for (byte, mask) in chunk.iter_mut().zip(stream) {
                    *byte ^= mask;
                }
                increment_counter(&mut counter);
            }
            Ok(output)
        }
        "cbc(aes)" | "cbc(aes-generic)" => {
            if iv.len() != 16 || input.len() % 16 != 0 {
                return Err(SysError::EINVAL);
            }
            let mut previous: [u8; 16] = iv.try_into().unwrap();
            let mut output = Vec::new();
            output
                .try_reserve_exact(input.len())
                .map_err(|_| SysError::ENOMEM)?;
            for chunk in input.chunks_exact(16) {
                let mut block: [u8; 16] = chunk.try_into().unwrap();
                if operation == ALG_OP_ENCRYPT {
                    for index in 0..16 {
                        block[index] ^= previous[index];
                    }
                    aes_encrypt(&algorithm.alg_key, &mut block)?;
                    previous = block;
                } else {
                    let ciphertext = block;
                    aes_decrypt(&algorithm.alg_key, &mut block)?;
                    for index in 0..16 {
                        block[index] ^= previous[index];
                    }
                    previous = ciphertext;
                }
                output.extend_from_slice(&block);
            }
            Ok(output)
        }
        _ => Err(SysError::EOPNOTSUPP),
    }
}

fn xor_block(left: &mut [u8; 16], right: &[u8; 16]) {
    for index in 0..16 {
        left[index] ^= right[index];
    }
}

/// GHASH multiplication in GF(2^128), using the bit order defined by GCM.
fn ghash_mul(mut x: u128, mut y: u128) -> u128 {
    let mut z = 0u128;
    for _ in 0..128 {
        if x & (1u128 << 127) != 0 {
            z ^= y;
        }
        x <<= 1;
        let low = y & 1;
        y >>= 1;
        if low != 0 {
            y ^= 0xe1000000000000000000000000000000u128;
        }
    }
    z
}

fn ghash(hash_key: [u8; 16], aad: &[u8], ciphertext: &[u8]) -> [u8; 16] {
    let h = u128::from_be_bytes(hash_key);
    let mut value = 0u128;
    for data in [aad, ciphertext] {
        for chunk in data.chunks(16) {
            let mut block = [0u8; 16];
            block[..chunk.len()].copy_from_slice(chunk);
            value = ghash_mul(value ^ u128::from_be_bytes(block), h);
        }
    }
    let lengths = ((aad.len() as u128 * 8) << 64) | (ciphertext.len() as u128 * 8);
    ghash_mul(value ^ lengths, h).to_be_bytes()
}

fn gcm_counter_block(iv: &[u8], hash_key: [u8; 16]) -> SockResult<[u8; 16]> {
    if iv.len() == 12 {
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(iv);
        j0[15] = 1;
        return Ok(j0);
    }
    Ok(ghash(hash_key, &[], iv))
}

fn gcm(
    algorithm: &AlgInstance,
    operation: u32,
    iv: &[u8],
    assoc_len: usize,
    input: &[u8],
) -> SockResult<Vec<u8>> {
    if algorithm.alg_key.is_empty() {
        return Err(SysError::ENOKEY);
    }
    if iv.is_empty() || assoc_len > input.len() {
        return Err(SysError::EINVAL);
    }
    let aad = &input[..assoc_len];
    let mut hash_key = [0u8; 16];
    aes_encrypt(&algorithm.alg_key, &mut hash_key)?;
    let j0 = gcm_counter_block(iv, hash_key)?;
    let mut counter = j0;
    increment_counter(&mut counter);
    let auth_size = algorithm.auth_size;
    let (ciphertext, expected_tag) = if operation == ALG_OP_DECRYPT {
        if input.len() < assoc_len + auth_size {
            return Err(SysError::EINVAL);
        }
        let tag_at = input.len() - auth_size;
        (&input[assoc_len..tag_at], Some(&input[tag_at..]))
    } else {
        (&input[assoc_len..], None)
    };
    let mut transformed = ciphertext.to_vec();
    for chunk in transformed.chunks_mut(16) {
        let mut stream = counter;
        aes_encrypt(&algorithm.alg_key, &mut stream)?;
        for (byte, mask) in chunk.iter_mut().zip(stream) {
            *byte ^= mask;
        }
        increment_counter(&mut counter);
    }
    let authenticated_ciphertext = if operation == ALG_OP_ENCRYPT {
        transformed.as_slice()
    } else {
        ciphertext
    };
    let mut tag = ghash(hash_key, aad, authenticated_ciphertext);
    let mut encrypted_j0 = j0;
    aes_encrypt(&algorithm.alg_key, &mut encrypted_j0)?;
    xor_block(&mut tag, &encrypted_j0);
    if let Some(expected) = expected_tag {
        let mut difference = 0u8;
        for index in 0..auth_size {
            difference |= tag[index] ^ expected[index];
        }
        if difference != 0 {
            return Err(SysError::EBADMSG);
        }
    }
    let extra = if operation == ALG_OP_ENCRYPT {
        auth_size
    } else {
        0
    };
    let mut output = Vec::new();
    output
        .try_reserve_exact(aad.len() + transformed.len() + extra)
        .map_err(|_| SysError::ENOMEM)?;
    output.extend_from_slice(aad);
    output.extend_from_slice(&transformed);
    if operation == ALG_OP_ENCRYPT {
        output.extend_from_slice(&tag[..auth_size]);
    }
    Ok(output)
}

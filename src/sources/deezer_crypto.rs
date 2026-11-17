//! The Deezer track codec: key derivation from the `secret` and a whole-track
//! Blowfish-CBC transform with no padding.
//!
//! This is the codec the plan fixes for the fixture contract (D8): the live
//! CDN actually serves BF_CBC_STRIPE, which the `deezer-client` crate decrypts
//! on its own, so nothing here ever sees a real track. Everything in this
//! module is pure: no network, no async, no I/O.

use anyhow::{anyhow, bail};
use blowfish::Blowfish;
use cbc::cipher::block_padding::NoPadding;
use cbc::cipher::{BlockDecryptMut, BlockEncryptMut, KeyIvInit};
use cbc::{Decryptor, Encryptor};
use md5::{Digest, Md5};

/// The Blowfish block size in bytes; ciphertext lengths must divide it.
const BLOCK_LEN: usize = 8;

/// How many leading bytes of the MP3 frame-sync scan are inspected.
const SYNC_SCAN_LEN: usize = 4096;

/// The 16-byte track key: the first 16 ASCII characters of the hex MD5 of
/// `track_id` immediately followed by `secret`.
pub fn derive_key(track_id: &str, secret: &str) -> [u8; 16] {
    let digest = format!("{:x}", Md5::digest(format!("{track_id}{secret}")));
    let mut key = [0u8; 16];
    key.copy_from_slice(&digest.as_bytes()[..16]);
    key
}

/// Decrypts a whole track with Blowfish-CBC and no padding.
///
/// The output is exactly as long as the input; a length that is not a whole
/// number of blocks is refused before any block is touched.
pub fn decrypt_track(key: &[u8; 16], iv: &[u8; 8], ciphertext: &[u8]) -> anyhow::Result<Vec<u8>> {
    if !ciphertext.len().is_multiple_of(BLOCK_LEN) {
        bail!(
            "Deezer: длина шифртекста {} не кратна 8 байтам",
            ciphertext.len()
        );
    }
    let decryptor = Decryptor::<Blowfish>::new_from_slices(key, iv)
        .map_err(|error| anyhow!("Deezer: некорректный ключ или IV: {error}"))?;
    decryptor
        .decrypt_padded_vec_mut::<NoPadding>(ciphertext)
        .map_err(|error| anyhow!("Deezer: поток не расшифрован: {error}"))
}

/// Encrypts a whole track with Blowfish-CBC and no padding.
///
/// The mirror of [`decrypt_track`]; it exists so the recorded fixtures can be
/// generated from a plaintext rather than trusted as opaque bytes.
pub fn encrypt_track(key: &[u8; 16], iv: &[u8; 8], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    if !plaintext.len().is_multiple_of(BLOCK_LEN) {
        bail!(
            "Deezer: длина открытого текста {} не кратна 8 байтам",
            plaintext.len()
        );
    }
    let encryptor = Encryptor::<Blowfish>::new_from_slices(key, iv)
        .map_err(|error| anyhow!("Deezer: некорректный ключ или IV: {error}"))?;
    Ok(encryptor.encrypt_padded_vec_mut::<NoPadding>(plaintext))
}

/// Whether `bytes` plausibly start an MP3: an `ID3` tag, or a valid MPEG
/// audio frame header within the first [`SYNC_SCAN_LEN`] bytes.
///
/// A wrong key always produces well-formed Blowfish output, so this is the
/// only signal that separates a decoded track from garbage. The header is
/// validated past the 11-bit sync (D9): version `01`, layer `00`, the bitrate
/// indices `0`/`15` and the sample-rate index `11` are reserved. Accepting
/// bare `0xFF 0xEx` would let one coincidental pair in 4 KiB of noise pass as
/// audio, and a wrong key produces exactly that.
pub fn decrypted_looks_like_mp3(bytes: &[u8]) -> bool {
    if bytes.starts_with(b"ID3") {
        return true;
    }
    let window = &bytes[..bytes.len().min(SYNC_SCAN_LEN)];
    window.windows(4).any(|header| {
        // The 11-bit sync, then the reserved values of the following fields.
        header[0] == 0xFF
            && (header[1] & 0xE0) == 0xE0
            && (header[1] >> 3) & 0x3 != 0b01
            && (header[1] >> 1) & 0x3 != 0b00
            && header[2] >> 4 != 0x0
            && header[2] >> 4 != 0xF
            && (header[2] >> 2) & 0x3 != 0b11
    })
}

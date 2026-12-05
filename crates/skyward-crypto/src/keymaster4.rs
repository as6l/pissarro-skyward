//! The older key service, Keymaster 4.0, reached over the hardware
//! service directory. A phone that describes no AIDL IKeyMintDevice keeps
//! its keys here instead: the same AES-GCM unwrapping, but spoken in the
//! older HIDL layout, where every vec and structure is a buffer of its own
//! and an operation is named by a number rather than handed back as an
//! object.
//!
//! What is written here follows the interface as Android declares it:
//! `hardware/interfaces/keymaster/4.0/IKeymasterDevice.hal` and its
//! `types.hal`. The method numbers are the order the interface declares
//! them, from one, and the structures are the fields of those two files in
//! the order and alignment HIDL gives them.
//!
//! A HIDL method answers with a status and then each value it generates,
//! in the order IKeymasterDevice.hal declares: a scalar sits among the
//! values, while a vec or a struct is a buffer of its own whose pointer
//! the driver has already moved into this program's room. gatekeeper.rs
//! reads a struct-valued answer the same way. The method numbers, the
//! structures and the order of the generated values all follow
//! hardware/interfaces/keymaster/4.0/IKeymasterDevice.hal and types.hal.

use anyhow::{bail, Context, Result};
use crate::token::Token;
use skyward_binder::driver::Handle;
use skyward_binder::hidl::{Answer, Message};
use skyward_binder::status;

/// What the service is called in a report of it not running.
pub const SERVICE: &str = "android.hardware.keymaster@4.0::IKeymasterDevice/default";
/// The interface and the instance are asked for separately in the
/// hardware service directory, as gatekeeper.rs asks for its own.
pub const HARDWARE_SERVICE: &str = "android.hardware.keymaster@4.0::IKeymasterDevice";
pub const INSTANCE: &str = "default";
const INTERFACE: &str = HARDWARE_SERVICE;

// IKeymasterDevice declares nineteen methods. Only the ones a recovery
// needs to unwrap a key are named here.
const GET_HARDWARE_INFO: u32 = 1;
const GET_KEY_CHARACTERISTICS: u32 = 9;
const UPGRADE_KEY: u32 = 12;
const BEGIN: u32 = 16;
const UPDATE: u32 = 17;
const FINISH: u32 = 18;
const ABORT: u32 = 19;

const OK: i32 = 0;
const KEY_REQUIRES_UPGRADE: i32 = -62;

/// On a phone with no AIDL KeyMint HAL, keystore2 speaks Keymaster 4.0
/// through its km_compat wrapper. That wrapper puts this marker and one
/// byte saying which device made the key in front of the HAL's own blob.
/// AOSP's km_compat.cpp keeps `kKeyBlobMagic` and `kKeyBlobPrefixSize = 8`,
/// and strips the prefix in KeyMintDevice::beginInternal just before it
/// calls the HAL. vold stores the *prefixed* blob in the key directory,
/// so a recovery that calls the HAL itself has to strip it too.
const KM_COMPAT_MAGIC: &[u8] = b"pKMblob";
const KM_COMPAT_PREFIX_BYTES: usize = 8;

// Keymaster's own tag space, shared unchanged with KeyMint.
const TAG_PURPOSE: i32 = 536_870_913;
const TAG_BLOCK_MODE: i32 = 536_870_916;
const TAG_PADDING: i32 = 536_870_918;
const TAG_MAC_LENGTH: i32 = 805_307_371;
const TAG_APPLICATION_ID: i32 = -1_879_047_591;
const TAG_NONCE: i32 = -1_879_047_191;
const PURPOSE_DECRYPT: i32 = 1;
const BLOCK_MODE_GCM: i32 = 32;
const PADDING_NONE: i32 = 1;
const NONCE_BYTES: usize = 12;

// KeyParameter is Tag(4), padding(4), IntegerParams(8), vec(16).
const PARAMETER_BYTES: usize = 32;
// HardwareAuthToken: five 64-bit fields, a 32-bit enum with padding, and
// the vec holding the note's signature.
const AUTH_TOKEN_BYTES: usize = 56;
// VerificationToken: two 64-bit fields, a vec of parameters, a 32-bit
// security level with padding, and the vec holding its signature.
const VERIFICATION_TOKEN_BYTES: usize = 56;

// KeyCharacteristics is two hidl_vec headers side by side; each is a
// pointer, a count, and a byte saying who owns the buffer.
const SOFTWARE_PARAMS: usize = 0;
const HARDWARE_PARAMS: usize = 16;

/// The older key service, already looked up in the hardware directory.
pub struct Older<'a> {
    device: Handle<'a>,
}

impl<'a> Older<'a> {
    pub fn new(device: Handle<'a>) -> Older<'a> {
        Older { device }
    }

    /// What the service says about itself, for the recovery's own report
    /// of which key hardware it reached.
    pub fn hardware(&self) -> Result<crate::keymint::Hardware> {
        let reply = self.device.transact(GET_HARDWARE_INFO, &Message::call(INTERFACE)).context("ask the key service about itself")?;
        let mut read = Answer::new(reply.bytes());
        read.status().context("ask the key service about itself")?;
        // generates (SecurityLevel securityLevel, string keymasterName,
        // string keymasterAuthorName): a scalar, then two buffers.
        let security_level = read.i32().context("read the key hardware's security level")?;
        let name = read.vec().context("read the key hardware's name")?;
        let author = read.vec().context("read the key hardware's author")?;
        Ok(crate::keymint::Hardware {
            version: 4,
            security_level,
            name: String::from_utf8_lossy(name).trim_end_matches('\0').to_owned(),
            author: String::from_utf8_lossy(author).trim_end_matches('\0').to_owned(),
        })
    }

    /// What a key may be used for. The two lists the service answers are
    /// read as the tag and the number or length that came with each.
    pub fn authorizations(&self, stored: &[u8], app_id: &[u8]) -> Result<Vec<(i32, i64)>> {
        let key_blob = hal_blob(stored)?;
        let mut call = Message::call(INTERFACE);
        bytes(&mut call, key_blob);
        bytes(&mut call, app_id);
        call.empty_vec();
        let reply = self.device.transact(GET_KEY_CHARACTERISTICS, &call).context("ask what the key may be used for")?;
        let mut read = Answer::new(reply.bytes());
        checked(&mut read).context("ask what the key may be used for")?;
        // generates (ErrorCode error, KeyCharacteristics keyCharacteristics):
        // after the two scalars, one buffer holds the two vec headers.
        let out = read.pointed().context("read the key's characteristics")?;
        let mut all = key_parameters(out, SOFTWARE_PARAMS).context("read the key's software authorizations")?;
        all.extend(key_parameters(out, HARDWARE_PARAMS).context("read the key's hardware authorizations")?);
        Ok(all)
    }

    /// Keymaster 4.0 has no convertStorageKey. A phone whose fstab asks
    /// for a hardware-wrapped inline encryption key needs the newer key
    /// service; this one cannot make one, and says so rather than guessing.
    pub fn ephemeral_storage_key(&self, _key: &[u8]) -> Result<Vec<u8>> {
        bail!("this phone's key service is Keymaster 4.0, which has no convertStorageKey; a key wrapped for the storage hardware cannot be made")
    }

    /// Undo an AES-GCM encryption the key service did with `key_blob`. A
    /// key made under an older build is renewed first, as the newer
    /// service's keys are. A key guarded by a screen lock takes the note
    /// the secure world wrote when it was answered.
    pub fn gcm_decrypt(&self, stored: &[u8], app_id: &[u8], nonce: &[u8], body: &[u8], note: Option<&Token>) -> Result<Vec<u8>> {
        let key_blob = hal_blob(stored)?;
        let operation = match self.begin(key_blob, app_id, nonce, note) {
            Ok(operation) => operation,
            Err(e) if status::refused_with(&e) == Some(KEY_REQUIRES_UPGRADE) => {
                let renewed = self.upgrade(key_blob, app_id, nonce).context("renew the key for the firmware running now")?;
                self.begin(&renewed, app_id, nonce, note)?
            }
            Err(e) => return Err(e),
        };
        let mut out = self.update(operation, body, note)?;
        out.extend_from_slice(&self.finish(operation, note)?);
        Ok(out)
    }

    /// Whether the secure world will unwrap the key at all: a decryption
    /// opened on it under a nonce of nothing, then dropped again.
    pub fn usable(&self, stored: &[u8], app_id: &[u8]) -> Result<()> {
        let key_blob = hal_blob(stored)?;
        let operation = self.begin(key_blob, app_id, &[0; NONCE_BYTES], None)?;
        self.abort(operation)
    }

    fn begin(&self, key_blob: &[u8], app_id: &[u8], nonce: &[u8], note: Option<&Token>) -> Result<u64> {
        let mut call = Message::call(INTERFACE);
        call.u32(PURPOSE_DECRYPT as u32);
        bytes(&mut call, key_blob);
        let (params, blobs) = gcm_params(app_id, nonce);
        call.vec_of(params, PARAMETER_BYTES, blobs);
        let (token, embedded) = auth_token(note);
        call.structure(token, embedded);
        let reply = match self.device.transact(BEGIN, &call) {
            Ok(reply) => reply,
            Err(e) => {
                // A refusal with TF_STATUS_CODE comes from libhwbinder
                // while it reads the request, before the key service runs
                // the method at all. Say what was sent and try two smaller
                // calls, so one log tells which part of the shape is wrong.
                eprintln!("the key service's decryption was refused before it ran: {e:#}");
                self.diagnose(key_blob, app_id, nonce, note);
                return Err(e).context("start a decryption");
            }
        };
        let raw = reply.bytes();
        let mut read = Answer::new(raw);
        // generates (ErrorCode error, vec<KeyParameter> outParams,
        // OperationHandle operationHandle). The error is a scalar among
        // the values, not the first field of a structure: the -33 that
        // once came back sat here at bytes 4..8.
        let operation = (|| -> Result<u64> {
            checked(&mut read).context("start a decryption")?;
            read.vec().context("read the parameters the key service sent back")?;
            read.u64().context("read the operation the key service opened")
        })()
        .map_err(|e| {
            eprintln!(
                "the key service's begin answered {} bytes, starting {:02x?}",
                raw.len(),
                &raw[..raw.len().min(96)]
            );
            e
        })?;
        eprintln!("the key service opened decryption operation {operation}");
        Ok(operation)
    }

    fn upgrade(&self, key_blob: &[u8], app_id: &[u8], nonce: &[u8]) -> Result<Vec<u8>> {
        let mut call = Message::call(INTERFACE);
        bytes(&mut call, key_blob);
        let (params, blobs) = gcm_params(app_id, nonce);
        call.vec_of(params, PARAMETER_BYTES, blobs);
        let reply = self.device.transact(UPGRADE_KEY, &call).context("renew the key")?;
        let mut read = Answer::new(reply.bytes());
        // generates (ErrorCode error, vec<uint8_t> upgradedKeyBlob)
        checked(&mut read).context("renew the key")?;
        Ok(read.vec().context("read the renewed key")?.to_vec())
    }

    fn update(&self, operation: u64, input: &[u8], note: Option<&Token>) -> Result<Vec<u8>> {
        let mut call = Message::call(INTERFACE);
        call.u64(operation);
        call.empty_vec();
        bytes(&mut call, input);
        let (token, embedded) = auth_token(note);
        call.structure(token, embedded);
        let (verified, embedded) = empty_verification_token();
        call.structure(verified, embedded);
        let reply = self.device.transact(UPDATE, &call).context("feed the decryption")?;
        let mut read = Answer::new(reply.bytes());
        // generates (ErrorCode error, uint32_t inputConsumed,
        // vec<KeyParameter> outParams, vec<uint8_t> output)
        checked(&mut read).context("feed the decryption")?;
        read.i32().context("read how much of the input was taken")?;
        read.vec().context("read the parameters that came back")?;
        Ok(read.vec().context("read what the decryption gave back")?.to_vec())
    }

    fn finish(&self, operation: u64, note: Option<&Token>) -> Result<Vec<u8>> {
        let mut call = Message::call(INTERFACE);
        call.u64(operation);
        call.empty_vec();
        call.empty_vec();
        call.empty_vec();
        let (token, embedded) = auth_token(note);
        call.structure(token, embedded);
        let (verified, embedded) = empty_verification_token();
        call.structure(verified, embedded);
        let reply = self.device.transact(FINISH, &call).context("close the decryption")?;
        let mut read = Answer::new(reply.bytes());
        // generates (ErrorCode error, vec<KeyParameter> outParams,
        // vec<uint8_t> output)
        checked(&mut read).context("close the decryption, which is where a wrong key is refused")?;
        read.vec().context("read the parameters that came back")?;
        Ok(read.vec().context("read what the decryption ended with")?.to_vec())
    }

    fn abort(&self, operation: u64) -> Result<()> {
        let mut call = Message::call(INTERFACE);
        call.u64(operation);
        let reply = self.device.transact(ABORT, &call).context("drop the decryption")?;
        let mut read = Answer::new(reply.bytes());
        checked(&mut read).context("drop the decryption")?;
        Ok(())
    }

    /// Where a driver-level refusal came from. Three calls are compared:
    /// one carrying no buffers at all, a decryption carrying none of the
    /// key parameters, and the decryption as it was actually sent. AOSP's
    /// Parcel::verifyBufferObject refuses a buffer whose length, flags,
    /// parent, or parent offset does not match what the generated reader
    /// expects, and returns -22 without the method ever running.
    fn diagnose(&self, key_blob: &[u8], app_id: &[u8], nonce: &[u8], note: Option<&Token>) {
        let plain = Message::call(INTERFACE);
        match self.device.transact(GET_HARDWARE_INFO, &plain) {
            Ok(reply) => eprintln!("  a call carrying no buffers: answered {} bytes", reply.bytes().len()),
            Err(e) => eprintln!("  a call carrying no buffers: {e:#}"),
        }

        let mut minimal = Message::call(INTERFACE);
        minimal.u32(PURPOSE_DECRYPT as u32);
        bytes(&mut minimal, key_blob);
        minimal.empty_vec();
        let (token, embedded) = auth_token(note);
        minimal.structure(token, embedded);
        eprintln!("  a decryption with no parameters carries {} object structs ({} offsets): {}", minimal.object_count(), minimal.address_count(), minimal.describe());
        match self.device.transact(BEGIN, &minimal) {
            Ok(reply) => {
                let b = reply.bytes();
                eprintln!("  a decryption with no parameters: answered {} bytes, opening {:?}", b.len(), &b[..b.len().min(16)]);
            }
            Err(e) => eprintln!("  a decryption with no parameters: {e:#}"),
        }

        let mut full = Message::call(INTERFACE);
        full.u32(PURPOSE_DECRYPT as u32);
        bytes(&mut full, key_blob);
        let (params, blobs) = gcm_params(app_id, nonce);
        full.vec_of(params, PARAMETER_BYTES, blobs);
        let (token, embedded) = auth_token(note);
        full.structure(token, embedded);
        eprintln!("  the decryption as sent carries {} object structs ({} offsets): {}", full.object_count(), full.address_count(), full.describe());
    }
}

/// The blob as the hardware service itself reads it. A blob written by
/// an older system has no prefix and is used as it stands.
fn hal_blob(stored: &[u8]) -> Result<&[u8]> {
    let Some(after_magic) = stored.strip_prefix(KM_COMPAT_MAGIC) else {
        return Ok(stored);
    };
    if stored.len() < KM_COMPAT_PREFIX_BYTES {
        return Ok(stored);
    }
    let kind = after_magic[0];
    let bare = &after_magic[1..];
    match kind {
        0 => {
            eprintln!(
                "the key blob carries keystore2's km_compat marker: {} bytes, {} for the key hardware",
                stored.len(),
                bare.len()
            );
            Ok(bare)
        }
        1 => bail!("the key was made by keystore2's software KeyMint, which the phone's key hardware cannot open"),
        _ => Ok(stored),
    }
}

/// Read the status and the error code that opens every method a recovery
/// calls here. IKeymasterDevice.hal declares `ErrorCode error` first for
/// all of them, and HIDL writes that enum among the values, right after
/// the four-byte status. The code is given back as the service's own
/// refusal, so a caller can act on KEY_REQUIRES_UPGRADE as it does with
/// a newer key service.
fn checked(read: &mut Answer<'_>) -> Result<()> {
    read.status().context("read whether the call went through")?;
    let code = read.i32().context("read how the key service answered")?;
    if code != OK {
        return Err(status::Fault::Service { code, said: String::new() }.into());
    }
    Ok(())
}

/// The tags of a vec<KeyParameter> in an answered structure. Each
/// parameter is thirty-two bytes: the tag, the integer or enum value in
/// its union, and the vec for a blob, whose length is all the caller
/// wants of it here.
fn key_parameters(out: &[u8], header: usize) -> Result<Vec<(i32, i64)>> {
    if out.len() < header + 12 {
        bail!("the service answered {} bytes, too few for a vec at {header}", out.len());
    }
    let at = u64::from_le_bytes(out[header..header + 8].try_into().expect("eight bytes"));
    let count = u32::from_le_bytes(out[header + 8..header + 12].try_into().expect("four bytes")) as usize;
    let mut all = Vec::new();
    if at == 0 || count == 0 {
        return Ok(all);
    }
    if count > 1 << 20 {
        bail!("the service answered {count} key parameters");
    }
    let raw = unsafe { std::slice::from_raw_parts(at as *const u8, count * PARAMETER_BYTES) };
    // The answer holds a whole number of thirty-two-byte parameters, so
    // as_chunks gives each of them with no tail to step over.
    for p in raw.as_chunks::<PARAMETER_BYTES>().0 {
        let tag = i32::from_le_bytes(p[0..4].try_into().expect("four bytes"));
        let integer = u64::from_le_bytes(p[8..16].try_into().expect("eight bytes"));
        let blob = u32::from_le_bytes(p[24..28].try_into().expect("four bytes"));
        all.push((tag, if blob > 0 { blob as i64 } else { integer as i64 }));
    }
    Ok(all)
}

/// A vec<uint8_t> that may be empty. An empty one has only its frame and
/// a zero-length buffer embedded in it.
fn bytes(call: &mut Message, data: &[u8]) {
    if data.is_empty() {
        call.empty_vec();
    } else {
        call.bytes(data);
    }
}

/// One KeyParameter, 32 bytes: the tag, the integer or enum value in the
/// union, and the vec for a blob. Blobs are handed over separately so
/// their pointers can be put in place by `vec_of`.
fn parameter(elements: &mut Vec<u8>, blobs: &mut Vec<(usize, Vec<u8>)>, tag: i32, integer: i32, blob: Option<&[u8]>) {
    let at = elements.len();
    let (count, data) = match blob {
        Some(value) => (value.len() as u32, value.to_vec()),
        None => (0, Vec::new()),
    };
    let mut p = vec![0u8; PARAMETER_BYTES];
    p[0..4].copy_from_slice(&tag.to_le_bytes());
    p[8..12].copy_from_slice(&integer.to_le_bytes());
    p[24..28].copy_from_slice(&count.to_le_bytes());
    // Even an empty blob is a hidl_vec: the generated writer puts a
    // null child object among the values for it.
    blobs.push((at + 16, data));
    elements.extend_from_slice(&p);
}

/// What the key service has to be told to use an AES-GCM key. The order
/// and the tags are those the newer service is given, written in the
/// older service's structure.
fn gcm_params(app_id: &[u8], nonce: &[u8]) -> (Vec<u8>, Vec<(usize, Vec<u8>)>) {
    let mut elements = Vec::new();
    let mut blobs = Vec::new();
    parameter(&mut elements, &mut blobs, TAG_BLOCK_MODE, BLOCK_MODE_GCM, None);
    parameter(&mut elements, &mut blobs, TAG_PADDING, PADDING_NONE, None);
    parameter(&mut elements, &mut blobs, TAG_MAC_LENGTH, 128, None);
    if !app_id.is_empty() {
        parameter(&mut elements, &mut blobs, TAG_APPLICATION_ID, 0, Some(app_id));
    }
    parameter(&mut elements, &mut blobs, TAG_NONCE, 0, Some(nonce));
    parameter(&mut elements, &mut blobs, TAG_PURPOSE, PURPOSE_DECRYPT, None);
    (elements, blobs)
}

/// The note the secure world wrote when a screen lock was answered, or an
/// all-zero token where a key is guarded by nothing. Its signature is a
/// vec of its own, embedded in the structure.
fn auth_token(note: Option<&Token>) -> (Vec<u8>, Vec<(usize, Vec<u8>)>) {
    let mut token = vec![0u8; AUTH_TOKEN_BYTES];
    let mut embedded = Vec::new();
    if let Some(n) = note {
        token[0..8].copy_from_slice(&(n.challenge as u64).to_le_bytes());
        token[8..16].copy_from_slice(&(n.user as u64).to_le_bytes());
        token[16..24].copy_from_slice(&(n.authenticator as u64).to_le_bytes());
        token[24..28].copy_from_slice(&n.kind.to_le_bytes());
        token[32..40].copy_from_slice(&(n.when as u64).to_le_bytes());
    }
    let mac = match note {
        Some(n) => n.mac.clone(),
        None => Vec::new(),
    };
    // The mac is a vec embedded in the token. Where it is empty the
    // generated writer still puts a null child object among the values.
    token[48..52].copy_from_slice(&(mac.len() as u32).to_le_bytes());
    embedded.push((40, mac));
    (token, embedded)
}

/// A verification token with nothing in its two vecs. The recovery needs
/// none where a key is not guarded by a time-bound authorisation, but the
/// interface still takes the structure and its two embedded buffers.
fn empty_verification_token() -> (Vec<u8>, Vec<(usize, Vec<u8>)>) {
    // Both vecs stay null pointers in the structure; each still has a
    // null child object written among the values.
    (vec![0; VERIFICATION_TOKEN_BYTES], vec![(16, Vec::new()), (40, Vec::new())])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blob_keystore2_wrapped_keeps_only_the_hardware_blob() {
        let bare = vec![0xA5; 416];
        let mut stored = KM_COMPAT_MAGIC.to_vec();
        stored.push(0);
        stored.extend_from_slice(&bare);
        assert_eq!(hal_blob(&stored).unwrap(), bare.as_slice());
    }

    #[test]
    fn a_blob_without_the_marker_is_used_as_it_stands() {
        let bare = vec![0x5A; 424];
        assert_eq!(hal_blob(&bare).unwrap(), bare.as_slice());
    }

    #[test]
    fn a_marker_for_software_keymint_is_not_given_to_the_hardware() {
        let mut stored = KM_COMPAT_MAGIC.to_vec();
        stored.push(1);
        stored.extend_from_slice(&[7; 100]);
        assert!(hal_blob(&stored).is_err());
    }

    #[test]
    fn the_status_then_the_error_code_is_how_a_method_answers() {
        // IKeymasterDevice.hal declares ErrorCode first for every method
        // a recovery calls; HIDL writes it among the values, not inside a
        // structure. This is where the -33 of a blob it could not read
        // and the -62 of a key it wants renewed both arrive.
        let mut right = 0i32.to_le_bytes().to_vec();
        right.extend_from_slice(&OK.to_le_bytes());
        assert!(checked(&mut Answer::new(&right)).is_ok());

        let mut refused = 0i32.to_le_bytes().to_vec();
        refused.extend_from_slice(&(-33i32).to_le_bytes());
        let e = checked(&mut Answer::new(&refused)).unwrap_err();
        assert_eq!(status::refused_with(&e), Some(-33));
    }
}

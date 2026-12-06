//! Keeping this recovery in a boot partition an install has written over.
//! The project's own `LegacyBootImage` unpacks and packs the older v0/v1/v2
//! layout this phone's boot image uses: the ramdisk of the image this
//! recovery was started from goes into the image the install has just put
//! in a slot, and that image's kernel, second stage, recovery DTBO, DTB,
//! header and page size all stay as its own build wrote them. The ramdisk
//! is carried over still compressed, in the one format both kernels read,
//! so a rebuilt image needs no change to how the kernel unpacks it.
//! The AVB footer and the vbmeta image it points to come after the rebuilt
//! image, with the footer's sizes pointing at the new layout. `image::flash`
//! puts the footer back at the end of the partition and reads each byte back.

use anyhow::{ensure, Context, Result};
use skyward_bootimg::legacy::{is_legacy, LegacyBootImage};
use std::fs;
use std::io::{Cursor, Seek, SeekFrom};
use std::path::PathBuf;

const FOOTER: &[u8] = b"AVBf";
const FOOTER_BYTES: usize = 64;
/// An AvbFooter: magic 4, two versions 4 each, then three big-endian
/// 64-bit fields, then 28 reserved bytes. All of it is 64 bytes long.
const ORIGINAL_AT: usize = 12;
const VBMETA_OFFSET_AT: usize = 20;
const VBMETA_SIZE_AT: usize = 28;

fn big_endian(bytes: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(bytes.get(at..at + 8)?.try_into().ok()?))
}

fn set_big_endian(bytes: &mut [u8], at: usize, value: u64) -> Result<()> {
    let into = bytes.get_mut(at..at + 8).context("the AVB footer is too short")?;
    into.copy_from_slice(&value.to_be_bytes());
    Ok(())
}

/// The ramdisk this recovery was started with, as its own boot image holds
/// it: still compressed, in the form its kernel unpacks.
fn own_ramdisk(own: &[u8]) -> Result<Vec<u8>> {
    ensure!(is_legacy(own), "the recovery's own boot image is not of the older layout");
    Ok(LegacyBootImage::parse(own)
        .context("unpack the recovery's own boot image")?
        .ramdisk)
}

/// Put the signing footer, and the vbmeta image it points to, after a
/// rebuilt boot image. The footer says how long the un-signed image was
/// and where the vbmeta sat; the ramdisk changes the first, so leaving the
/// old numbers there makes a bootloader read the vbmeta from the wrong
/// place. Dropping the vbmeta itself is worse: `image::flash` fills the
/// room up to the footer with zeros, which would erase it outright.
fn with_avb_tail(whole: &[u8], packed: Vec<u8>, size: u64) -> Result<Vec<u8>> {
    let Some(footer) = whole
        .get(whole.len().saturating_sub(FOOTER_BYTES)..)
        .filter(|tail| tail.starts_with(FOOTER))
    else {
        ensure!(
            (packed.len() as u64) <= size,
            "the rebuilt boot image is {} bytes, more than the {} its partition holds",
            packed.len(),
            size
        );
        return Ok(packed);
    };
    let mut footer = footer.to_vec();
    let vbmeta_size = big_endian(&footer, VBMETA_SIZE_AT).context("read the vbmeta size from the AVB footer")?;
    let vbmeta_offset = big_endian(&footer, VBMETA_OFFSET_AT).context("read the vbmeta offset from the AVB footer")?;
    let vbmeta = if vbmeta_size == 0 {
        // The vbmeta lives in a partition of its own; the footer says so
        // with a zero offset and only the image length needs updating.
        Vec::new()
    } else {
        let at = usize::try_from(vbmeta_offset).context("the vbmeta offset does not fit")?;
        let len = usize::try_from(vbmeta_size).context("the vbmeta size does not fit")?;
        let end = at.checked_add(len).context("the vbmeta runs past the end of the partition")?;
        whole
            .get(at..end)
            .with_context(|| format!("the footer points to {len} bytes of vbmeta at {at}"))?
            .to_vec()
    };
    let original = u64::try_from(packed.len()).context("the rebuilt image is too long")?;
    set_big_endian(&mut footer, ORIGINAL_AT, original)?;
    // Where there is a vbmeta to carry over, it now sits right after the
    // rebuilt image. Where the footer says there is none, leave its offset
    // alone: a zero size already tells the bootloader to look elsewhere.
    if !vbmeta.is_empty() {
        set_big_endian(&mut footer, VBMETA_OFFSET_AT, original)?;
    }
    let mut out = packed;
    out.extend_from_slice(&vbmeta);
    out.extend_from_slice(&footer);
    ensure!(
        (out.len() as u64) < size,
        "the rebuilt boot image is {} bytes, no less than the {} its partition holds",
        out.len(),
        size
    );
    Ok(out)
}

/// The bytes one slot's boot partition becomes. `LegacyBootImage` keeps
/// every part of the newer image beside its ramdisk, and only the
/// ramdisk's size in the header is written anew.
fn into_boot(own_cpio: &[u8], device: &PathBuf, size: u64) -> Result<Vec<u8>> {
    let whole = fs::read(device)
        .with_context(|| format!("read the newer boot image in {}", device.display()))?;
    ensure!(
        whole.len() as u64 == size,
        "{} gave {} bytes to read, not the {} its partition holds",
        device.display(),
        whole.len(),
        size
    );
    ensure!(is_legacy(&whole), "{} holds no boot image of the older layout", device.display());
    let mut newer = LegacyBootImage::parse(&whole)
        .with_context(|| format!("unpack the newer boot image in {}", device.display()))?;
    newer.set_ramdisk(own_cpio.to_vec());
    let packed = newer.to_bytes().context("pack the newer boot image")?;
    with_avb_tail(&whole, packed, size)
}

/// A boot partition an install has just written may carry the read-only
/// mark Android puts on a partition it mounts, or that the install leaves
/// on the slot it wrote. Opening such a device read-write succeeds, but its
/// first write is refused with EPERM. Take the mark off only while this
/// recovery goes in, and put it back as it was -- the same thing an image
/// written to a partition does before it is opened for writing.
#[cfg(target_os = "android")]
fn writable<T>(device: &PathBuf, work: impl FnOnce() -> Result<T>) -> Result<T> {
    let marked = skyward_block::read_only(device)
        .with_context(|| format!("ask whether {} is read-only", device.display()))?;
    if marked {
        skyward_block::set_read_only(device, false)
            .with_context(|| format!("take the read-only mark off {}", device.display()))?;
    }
    let ended = work();
    if let Some(Err(e)) = marked.then(|| skyward_block::set_read_only(device, true)) {
        let _ = skyward_sys::kmsg(&format!("install: {} is left writable: {e:#}", device.display()));
    }
    ended
}

/// On a host there is no block device to mark, so the work is done as it is.
#[cfg(not(target_os = "android"))]
fn writable<T>(_device: &PathBuf, work: impl FnOnce() -> Result<T>) -> Result<T> {
    work()
}

/// Write this recovery's ramdisk into each slot's newer boot image, and
/// flash it back; `progress` hears the bytes so far, of all.
pub fn write_back(own: &[u8], devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    let ramdisk = own_ramdisk(own).context("take this recovery's ramdisk out of its image")?;
    // A block device has no file size in its inode: `metadata().len()` is
    // zero for /dev/block/by-name/boot_a even though reading it to the end
    // gives the whole partition. `image::write` finds a partition's size
    // the same way, by seeking its open file to the end.
    let sizes: Vec<u64> = devices
        .iter()
        .map(|device| {
            let mut file = fs::File::open(device)
                .with_context(|| format!("open {}", device.display()))?;
            file.seek(SeekFrom::End(0))
                .with_context(|| format!("find the size of {}", device.display()))
        })
        .collect::<Result<_>>()?;
    let total: u64 = sizes.iter().map(|size| 2 * *size).sum();
    let mut so_far = 0u64;
    for (device, size) in devices.iter().zip(&sizes) {
        let out = into_boot(&ramdisk, device, *size)
            .with_context(|| format!("keep this recovery in {}", device.display()))?;
        writable(device, || {
            crate::image::flash(
                &mut Cursor::new(&out),
                out.len() as u64,
                std::slice::from_ref(device),
                &mut |_, _| {},
            )
            .with_context(|| format!("write this recovery into {}", device.display()))
        })?;
        so_far += 2 * *size;
        progress(so_far, total);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn footer(original: u64, offset: u64, size: u64) -> Vec<u8> {
        let mut f = vec![0u8; FOOTER_BYTES];
        f[..4].copy_from_slice(FOOTER);
        set_big_endian(&mut f, ORIGINAL_AT, original).unwrap();
        set_big_endian(&mut f, VBMETA_OFFSET_AT, offset).unwrap();
        set_big_endian(&mut f, VBMETA_SIZE_AT, size).unwrap();
        f
    }

    #[test]
    fn a_rebuilt_image_keeps_its_vbmeta_and_the_footer_points_at_it() {
        let vbmeta = vec![0xabu8; 20];
        let mut whole = vec![0u8; 100];
        whole.extend_from_slice(&vbmeta);
        whole.resize(4096 - FOOTER_BYTES, 0);
        whole.extend_from_slice(&footer(100, 100, 20));
        let packed = vec![0x5au8; 80];
        let out = with_avb_tail(&whole, packed.clone(), 4096).unwrap();
        assert_eq!(&out[..80], packed.as_slice());
        assert_eq!(&out[80..100], vbmeta.as_slice());
        let tail = &out[out.len() - FOOTER_BYTES..];
        assert_eq!(big_endian(tail, ORIGINAL_AT), Some(80));
        assert_eq!(big_endian(tail, VBMETA_OFFSET_AT), Some(80));
        assert_eq!(big_endian(tail, VBMETA_SIZE_AT), Some(20));
    }

    #[test]
    fn a_footer_without_a_vbmeta_only_gets_a_new_length() {
        let mut whole = vec![0u8; 4096 - FOOTER_BYTES];
        whole.extend_from_slice(&footer(100, 100, 0));
        let packed = vec![0x5au8; 80];
        let out = with_avb_tail(&whole, packed.clone(), 4096).unwrap();
        assert_eq!(out.len(), 80 + FOOTER_BYTES);
        assert_eq!(big_endian(&out[80..], ORIGINAL_AT), Some(80));
        assert_eq!(big_endian(&out[80..], VBMETA_OFFSET_AT), Some(100), "the footer's own offset is left alone");
    }

    #[test]
    fn a_partition_without_a_footer_keeps_just_the_rebuilt_image() {
        let whole = vec![0u8; 4096];
        let packed = vec![0x5au8; 80];
        assert_eq!(with_avb_tail(&whole, packed.clone(), 4096).unwrap(), packed);
    }

    #[test]
    fn a_host_leaves_the_read_only_mark_to_the_phone() {
        let device = PathBuf::from("boot_b");
        assert_eq!(writable(&device, || Ok(7)).unwrap(), 7);
        assert!(writable(&device, || Err::<(), _>(anyhow::anyhow!("no"))).is_err());
    }
}

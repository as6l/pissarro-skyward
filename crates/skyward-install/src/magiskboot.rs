//! Keeping this recovery in a boot partition an install has written over.
//! `magiskboot`, built from its own sources and carried in the ramdisk beside
//! the recovery program, unpacks the image this recovery was started from
//! and the one the install has just put in a slot; the recovery's ramdisk
//! goes into the latter before it is packed again. The kernel, its device
//! tree, the header and the signing footer of the newer image stay as they
//! are, so the slot starts the system the install wrote with this recovery
//! beside it.

use anyhow::{ensure, Context, Result};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where the binary built from Magisk's sources is kept in the ramdisk.
pub const PROGRAM: &str = "/system/bin/magiskboot";

/// A folder in the recovery's own tmpfs, where the images are unpacked.
const WORK: &str = "reflash";
const OWN: &str = "own";
const NEW: &str = "new";
const SKYWARD_IMAGE: &str = "skyward.img";
const NEW_IMAGE: &str = "new.img";
const OUT_IMAGE: &str = "out.img";
/// What `magiskboot unpack` calls the ramdisk it has decompressed.
const RAMDISK: &str = "ramdisk.cpio";
const FOOTER: &[u8] = b"AVBf";
const FOOTER_BYTES: usize = 64;

fn work() -> PathBuf {
    Path::new(skyward_sys::RUN).join(WORK)
}

/// Unpack the boot image this recovery was started from, and give back
/// the ramdisk `magiskboot` took out of it.
pub fn own_ramdisk(own: &[u8]) -> Result<Vec<u8>> {
    ensure!(Path::new(PROGRAM).is_file(), "{PROGRAM} is not in the ramdisk; the recovery was packed without magiskboot");
    let work = work();
    if work.exists() {
        fs::remove_dir_all(&work).context("clear the folder the images are unpacked in")?;
    }
    let own_at = work.join(OWN);
    fs::create_dir_all(&own_at).context("make the folder for this recovery's image")?;
    let image = work.join(SKYWARD_IMAGE);
    fs::write(&image, own).context("hold this recovery's image where magiskboot reads it")?;
    call(&own_at, &[OsStr::new("unpack"), image.as_os_str()])?;
    let cpio = own_at.join(RAMDISK);
    ensure!(cpio.is_file(), "magiskboot took no {RAMDISK} out of this recovery's image");
    fs::read(&cpio).with_context(|| format!("read {}", cpio.display()))
}

/// The image one slot's boot partition becomes: `magiskboot` unpacks the
/// boot image the install has just written there, this recovery's ramdisk
/// takes the place of that image's own, and `magiskboot` packs it again.
/// Its AVB footer is put back at the end of the whole partition.
fn into_boot(own_cpio: &[u8], device: &Path) -> Result<(PathBuf, u64)> {
    let work = work();
    let new_at = work.join(NEW);
    if new_at.exists() {
        fs::remove_dir_all(&new_at).context("clear the folder for the newer image")?;
    }
    fs::create_dir_all(&new_at).context("make the folder for the newer image")?;
    let image = work.join(NEW_IMAGE);
    let out = work.join(OUT_IMAGE);
    fs::copy(device, &image).with_context(|| format!("hold {} where magiskboot reads it", device.display()))?;
    let _ = fs::remove_file(&out);
    call(&new_at, &[OsStr::new("unpack"), image.as_os_str()])?;
    let cpio = new_at.join(RAMDISK);
    ensure!(cpio.is_file(), "magiskboot took no {RAMDISK} out of {}", device.display());
    fs::write(&cpio, own_cpio).with_context(|| format!("put this recovery's ramdisk into {}", cpio.display()))?;
    call(&new_at, &[OsStr::new("repack"), image.as_os_str(), out.as_os_str()])?;
    ensure!(out.is_file(), "magiskboot packed no image for {}", device.display());

    let size = fs::metadata(&image).context("measure the boot partition")?.len();
    let fallback = tail(&image, size)?.and_then(|t| t.starts_with(FOOTER).then_some(t));
    place_footer(&out, size, fallback).context("put the signing footer at the end of the image")?;
    Ok((out, size))
}

/// Write each slot's new image back into it, with this recovery's ramdisk
/// inside; `progress` hears the bytes written and read back, of all.
pub fn write_back(own: &[u8], devices: &[PathBuf], progress: &mut dyn FnMut(u64, u64)) -> Result<()> {
    let own_cpio = own_ramdisk(own).context("take this recovery's ramdisk out of its image")?;
    let mut made = Vec::with_capacity(devices.len());
    for device in devices {
        let (out, size) = into_boot(&own_cpio, device).with_context(|| format!("keep this recovery in {}", device.display()))?;
        made.push((device.clone(), out, size));
    }
    let total: u64 = made.iter().map(|(_, _, size)| 2 * size).sum();
    let mut so_far = 0u64;
    for (device, out, size) in &made {
        let mut file = File::open(out).with_context(|| format!("open the packed image {}", out.display()))?;
        crate::image::flash(&mut file, *size, std::slice::from_ref(device), &mut |_, _| {})
            .with_context(|| format!("write this recovery into {}", device.display()))?;
        so_far += 2 * size;
        progress(so_far, total);
    }
    Ok(())
}

/// Run `magiskboot` in `at`; its own report goes where the recovery's
/// reports go, which is how a failure to unpack or pack is read.
fn call(at: &Path, args: &[&OsStr]) -> Result<()> {
    let status = Command::new(PROGRAM)
        .args(args)
        .current_dir(at)
        .status()
        .with_context(|| format!("run {PROGRAM} in {}", at.display()))?;
    ensure!(status.success(), "{PROGRAM} ended {status} in {}", at.display());
    Ok(())
}

/// The last bytes of `path`, where a signing footer sits in a partition.
fn tail(path: &Path, size: u64) -> Result<Option<[u8; FOOTER_BYTES]>> {
    let Some(at) = size.checked_sub(FOOTER_BYTES as u64) else { return Ok(None) };
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(at))?;
    let mut bytes = [0u8; FOOTER_BYTES];
    file.read_exact(&mut bytes)?;
    Ok(Some(bytes))
}

/// Leave the footer `magiskboot` wrote at the end of the whole partition,
/// with zeros between it and the image. Its own footer says where the
/// signature of the image it just made sits; the one the install wrote is
/// used only where it wrote no footer at all.
fn place_footer(out: &Path, size: u64, fallback: Option<[u8; FOOTER_BYTES]>) -> Result<()> {
    let mut file = OpenOptions::new().read(true).write(true).open(out)?;
    let len = file.metadata()?.len();
    let own_footer = tail(out, len)?.filter(|last| last.starts_with(FOOTER));
    let footer = match own_footer.or(fallback) {
        Some(footer) => footer,
        None => return Ok(()),
    };
    let content = if own_footer.is_some() { len - FOOTER_BYTES as u64 } else { len };
    ensure!(content + FOOTER_BYTES as u64 <= size, "the packed image is {content} bytes, more than the {size} its partition holds");
    file.set_len(content).context("take the footer off the packed image")?;
    file.set_len(size).context("give the packed image the whole partition")?;
    file.seek(SeekFrom::Start(size - FOOTER_BYTES as u64))?;
    file.write_all(&footer).context("write the footer at the end of the partition")?;
    file.flush()?;
    Ok(())
}

//! The libraries a phone's own programs ask for, taken out of the stock
//! build's full update package on its server. A recovery built on a kernel
//! that cannot open the runtime APEX still has to give those programs the
//! libraries the APEX keeps, so the build takes them out of the package
//! and the packer puts them in the ramdisk as plain files. Nothing is kept
//! beside the device's configuration: a newer stock build is packed with
//! the libraries it carries, with no one having to copy them by hand.
//!
//! The system partition is written out whole, rather than read through a
//! filesystem of one kind. Its own superblock says which kind it is, and
//! the shell that calls this reads the files out of it with the matching
//! tool: debugfs for ext4, as the pissarro build's system partition is,
//! and the erofs reader elsewhere. Reading a whole partition takes more of
//! the package than reading a few files out of one, but it needs no guess
//! about a filesystem the stock build may change between releases.

use anyhow::{Context, Result};
use fs_erofs::{FileType, Filesystem};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use unpayload::{ExtractOptions, ImageOptions, Payload, ReadAt};

/// The partition these libraries and the runtime bundle live in.
const PARTITION: &str = "system";

/// Where the superblock of each kind of filesystem puts its magic.
const EXT4_MAGIC_AT: u64 = 1080;
const EXT4_MAGIC: [u8; 2] = [0x53, 0xef];
const EROFS_MAGIC_AT: u64 = 1024;
const EROFS_MAGIC: [u8; 4] = [0xe2, 0xe1, 0xf5, 0xe0];

/// Take the system partition out of the full update package at `package`
/// and write it as `system.img` under `out`, saying which filesystem its
/// own superblock names. The caller reads the libraries out of it; where
/// the partition cannot be taken, the recovery is packed without them, so
/// a device that needs none is packed exactly as before.
pub fn take(package: &str, out: &Path) -> Result<()> {
    fs::create_dir_all(out).with_context(|| format!("make {}", out.display()))?;
    let payload = Payload::open_url(package).with_context(|| format!("open {package}"))?;
    let options = ExtractOptions { output_dir: out.to_path_buf(), partitions: vec![PARTITION.into()], ..Default::default() };
    let report = |event: unpayload::Event<'_>| match event {
        unpayload::Event::Started { partitions } => {
            for (name, bytes) in partitions {
                println!("taking {name} out of the package: {bytes} bytes");
            }
        }
        unpayload::Event::Extracted(image) => println!("took {} out: {} bytes", image.partition, image.size),
        unpayload::Event::Progress { .. } => {}
    };
    let taken = payload.extract(&options, &report).with_context(|| format!("take the {PARTITION} partition out of {package}"))?;
    let image = taken.iter().find(|i| i.partition == PARTITION).with_context(|| format!("{package} holds no {PARTITION} partition"))?;
    let into = out.join("system.img");
    std::fs::rename(&image.path, &into).with_context(|| format!("move {} to {}", image.path.display(), into.display()))?;
    let mut f = fs::File::open(&into).with_context(|| format!("open {}", into.display()))?;
    let mut ext4 = [0u8; 2];
    f.seek(SeekFrom::Start(EXT4_MAGIC_AT)).and_then(|_| f.read_exact(&mut ext4)).with_context(|| format!("read the superblock of {}", into.display()))?;
    let mut erofs = [0u8; 4];
    f.seek(SeekFrom::Start(EROFS_MAGIC_AT)).and_then(|_| f.read_exact(&mut erofs)).with_context(|| format!("read the superblock of {}", into.display()))?;
    let kind = if ext4 == EXT4_MAGIC {
        "ext4"
    } else if erofs == EROFS_MAGIC {
        "erofs"
    } else {
        "of a kind not named here"
    };
    println!("the {PARTITION} partition is {kind}; wrote {} ({} bytes)", into.display(), image.size);
    Ok(())
}

/// A partition in the stock package, read where the erofs filesystem asks
/// for it, so only the parts of the package that hold the named files are
/// downloaded. The same reader the recovery uses to open a vendor image is
/// used here, with no outside tool needed.
struct VendorImage(unpayload::PartitionImage);

impl fs_core::BlockRead for VendorImage {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.0.read_exact_at(buf, offset).map_err(fs_core::Error::Io)
    }

    fn size_bytes(&self) -> u64 {
        self.0.size()
    }
}

/// Take files out of the `vendor` partition of the stock package at
/// `package` and write each to the path paired with it in `files`.
///
/// These are the programs a recovery runs from the phone's own vendor
/// partition together with the libraries they ask for that the recovery's
/// own library folder lacks. Putting them in the ramdisk lets the recovery
/// run with no system partition mounted at all: a phone being flashed, or
/// one whose system cannot be mounted, still has its keys and its WLAN.
/// Only the parts of the package holding these files are downloaded, each
/// checked against the package's own sum. The partition is opened once for
/// all of them.
pub fn take_vendor(package: &str, files: &[String]) -> Result<()> {
    let mut pending: Vec<(String, String)> = Vec::new();
    for entry in files {
        let (name, path) = entry.split_once('=').with_context(|| format!("{entry} is not NAME=PATH"))?;
        anyhow::ensure!(!name.is_empty() && !path.is_empty(), "{entry} has an empty name or path");
        pending.push((name.to_string(), path.to_string()));
    }
    if pending.is_empty() {
        return Ok(());
    }
    let payload = Payload::open_url(package).with_context(|| format!("open {package}"))?;
    let image = payload
        .open_image("vendor", &ImageOptions::default())
        .context("open the vendor partition of the stock package")?;
    let filesystem = Filesystem::open(Arc::new(VendorImage(image))).context("read the vendor filesystem")?;
    for (name, path) in pending {
        let into = Path::new(&name);
        if into.exists() {
            continue;
        }
        if let Some(parent) = into.parent() {
            fs::create_dir_all(parent).with_context(|| format!("make {}", parent.display()))?;
        }
        let inode = filesystem.lookup_path(&path).with_context(|| format!("look for {path} in vendor"))?;
        anyhow::ensure!(inode.file_type() == FileType::RegularFile, "{path} is not a file in vendor");
        let size = usize::try_from(inode.size).context("a file too large to hold")?;
        let mut data = vec![0u8; size];
        filesystem.read_file(&inode, 0, &mut data).with_context(|| format!("read {path}"))?;
        fs::write(into, &data).with_context(|| format!("write {}", into.display()))?;
        println!("took {path} out of vendor: {} bytes -> {}", data.len(), into.display());
    }
    Ok(())
}

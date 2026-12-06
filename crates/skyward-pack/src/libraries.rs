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
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use unpayload::{ExtractOptions, Payload};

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

use anyhow::{ensure, Context, Result};
use clap::{Parser, Subcommand};
use sha2::{Digest, Sha256};
use skyward_config::ramdisk as paths;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

mod avb;
mod described;
mod libraries;

use skyward_bootimg::{legacy, BootImage, Compression, LegacyBootImage, Ramdisk, VendorBootImage};

/// Builds Skyward recovery images from a device's own stock images.
#[derive(Parser)]
#[command(name = "skyward-pack")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Print an image's header and the files in its ramdisk.
    List { image: PathBuf },
    /// Write one ramdisk file to stdout.
    Cat { image: PathBuf, path: String },
    /// Unpack and pack an image's ramdisk unchanged, to check that a rebuilt
    /// archive keeps every entry.
    Repack { image: PathBuf, out: PathBuf },
    /// Join a kernel and another image's ramdisk into one boot image.
    Boot {
        /// Image holding the kernel (the device's boot partition).
        #[arg(long)]
        kernel: PathBuf,
        /// Image holding the ramdisk.
        #[arg(long)]
        ramdisk: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Build a Skyward recovery image on top of the device's stock recovery:
    /// its init, adbd, SELinux policy and libraries stay, the recovery
    /// service becomes Skyward. The image fills the whole partition and ends
    /// in an unsigned AVB footer of its own. A stock recovery may be a boot
    /// image for a `recovery` partition or a vendor boot image for a
    /// `vendor_boot` one, as MediaTek phones whose recovery rides there
    /// keep theirs; either is written back as it was read.
    Recovery {
        /// The device's stock recovery image: the whole partition, as the
        /// phone or a full update package holds it, ending in its AVB
        /// footer; a boot image or a vendor boot image.
        #[arg(long)]
        stock: PathBuf,
        /// Skyward built for the device (aarch64-linux-android).
        #[arg(long)]
        binary: PathBuf,
        /// The first program of a system installed beside the installed
        /// one, skyward-system-init built for the device and linked
        /// statically.
        #[arg(long)]
        system_init: PathBuf,
        /// What the phone's C library asks of characters past ASCII,
        /// skyward-icu built for the device.
        #[arg(long)]
        icu: PathBuf,
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// The UI typeface.
        #[arg(long)]
        font: PathBuf,
        /// The terminal's monospaced typeface.
        #[arg(long)]
        mono: PathBuf,
        /// The monospaced typeface's licence, which goes with it.
        #[arg(long)]
        mono_license: PathBuf,
        /// A file to put in the ramdisk, as NAME=PATH: the name it has in
        /// the archive, and the file on this computer.
        #[arg(long = "add", value_name = "NAME=PATH")]
        add: Vec<String>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Print the stock build a device's recovery is made on, as lines of
    /// name=value: its version, where its full update package is, and the
    /// SHA-256 of the recovery partition in that package. Given somewhere
    /// to write it, also take that partition out of the package on its
    /// server, reading only what the partition takes, and write it there
    /// once its SHA-256 is that one.
    Stock {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// Where to write the stock recovery image.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Take what a device's own partitions say of the programs they carry
    /// out of its stock build's full update package on its server: the
    /// init scripts, the service descriptions, the accounts and the build
    /// properties of each partition that carries such programs, written
    /// under `out` as the partition and then the path in it. Only the
    /// parts of the package that hold these files are downloaded, each
    /// checked against the package's own sum of it.
    Described {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// A partition to take them out of; vendor, odm and system_ext
        /// when none is named.
        #[arg(long = "partition")]
        partitions: Vec<String>,
        /// The folder to write the files under, which is not there yet.
        #[arg(long)]
        out: PathBuf,
    },    /// Take the libraries the phone's own programs ask for out of the
    /// stock build's full update package, so a build on a newer stock
    /// package carries the libraries that package holds. Each is written
    /// under `out` by its own name, for the packer to put in the ramdisk.
    Libraries {
        /// The device configuration, devices/<codename>.toml.
        #[arg(long)]
        config: PathBuf,
        /// The folder to write the libraries under.
        #[arg(long)]
        out: PathBuf,
        /// A file to take out of the vendor partition of the stock package
        /// as `NAME=PATH`: the name it has under `out`, and its path in
        /// vendor. Repeat for each program or library the recovery has to
        /// carry in its ramdisk to run with no system partition mounted.
        #[arg(long = "vendor-file", value_name = "NAME=PATH")]
        vendor_files: Vec<String>,
    },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::List { image } => list(&image),
        Cmd::Cat { image, path } => {
            let rd = Ramdisk::decode(Image::read(&image)?.ramdisk())?;
            let e = rd.find(&path).with_context(|| format!("{path} is not in the ramdisk"))?;
            std::io::stdout().write_all(&e.data)?;
            Ok(())
        }
        Cmd::Repack { image, out } => {
            let mut img = Image::read(&image)?;
            let format = Compression::of(img.ramdisk());
            let ramdisk = Ramdisk::decode(img.ramdisk())?.encode_as(format)?;
            img.set_ramdisk(ramdisk)?;
            let bytes = img.to_bytes()?;
            std::fs::write(&out, &bytes).with_context(|| format!("write {}", out.display()))?;
            println!("wrote {} ({} bytes)", out.display(), bytes.len());
            Ok(())
        }
        Cmd::Boot { kernel, ramdisk, out } => {
            let mut img = BootImage::read(&ramdisk)?;
            img.kernel = BootImage::read(&kernel)?.kernel;
            write(&out, &img, &img.to_bytes()?)
        }
        Cmd::Recovery { stock, binary, system_init, icu, config, font, mono, mono_license, add, out } => {
            let cfg = skyward_config::DeviceConfig::load(&config)?;
            let size = partition_size(&stock, cfg.stock.as_ref().and_then(|s| s.partition_size))?;
            let mut img = Image::read(&stock)?;
            let format = Compression::of(img.ramdisk());
            let mut rd = Ramdisk::decode(img.ramdisk())?;
            let files = Packed { binary: &binary, system_init: &system_init, icu: &icu, config: &config, font: &font, mono: &mono, mono_license: &mono_license };
            edit_ramdisk(&mut rd, &stock, &files, &add, &cfg.properties)?;
            img.set_ramdisk(rd.encode_as(format)?)?;
            let bytes = img.to_bytes()?;
            // The AVB footer names the partition the image really lives in.
            // A boot-as-recovery phone keeps its recovery in boot_a/boot_b,
            // not in the partition the image's own format would suggest.
            let partition = cfg.device.recovery_partition.as_str();
            // The bootloader holds the rollback index of each partition
            // against the one stored on the phone: the stock recovery set
            // the bar the built recovery has to keep up with, as an index
            // below it is refused as a rollback even unlocked.
            let rollback_index = avb::stock_rollback_index(&std::fs::read(&stock).with_context(|| format!("read {}", stock.display()))?)
                .with_context(|| format!("{} has no vbmeta image the rollback index is read of", stock.display()))?;
            let footed = avb::footed(&bytes, partition, size, &Sha256::digest(&bytes), rollback_index)?;
            std::fs::write(&out, &footed).with_context(|| format!("write {}", out.display()))?;
            println!(
                "wrote {} ({} bytes of image, {} bytes in all, ending in an unsigned {partition} footer)",
                out.display(),
                bytes.len(),
                footed.len()
            );
            Ok(())
        }
        Cmd::Stock { config, out } => {
            let cfg = skyward_config::DeviceConfig::load(&config)?;
            let stock = cfg.stock.as_ref().with_context(|| format!("{} names no stock build", config.display()))?;
            println!("version={}\npackage={}\nimage={}\nrecovery={}", stock.version, stock.package, stock.image.as_deref().unwrap_or("(none)"), stock.recovery);
            match out {
                Some(out) => take_stock_recovery(stock, &cfg.device.recovery_partition, &out),
                None => Ok(()),
            }
        }
        Cmd::Described { config, partitions, out } => {
            let stock = skyward_config::DeviceConfig::load(&config)?.stock.with_context(|| format!("{} names no stock build", config.display()))?;
            let partitions = if partitions.is_empty() { skyward_programs::phone::PARTITIONS.map(str::to_string).to_vec() } else { partitions };
            described::take(&stock.package, &partitions, &out)
        }
        Cmd::Libraries { config, out, vendor_files } => {
            let stock = skyward_config::DeviceConfig::load(&config)?.stock.with_context(|| format!("{} names no stock build", config.display()))?;
            libraries::take(&stock.package, &out)?;
            // NAME is relative to `out`, PATH is the file's place in vendor.
            let pairs: Vec<String> = vendor_files
                .iter()
                .map(|entry| {
                    let (name, path) = entry.split_once('=').with_context(|| format!("{entry} is not NAME=PATH"))?;
                    ensure!(!name.is_empty() && !path.is_empty(), "{entry} has an empty name or path");
                    Ok(format!("{}={}", out.join(name).display(), path))
                })
                .collect::<Result<Vec<_>>>()?;
            libraries::take_vendor(&stock.package, &pairs)
        }
    }
}

/// Take the partition the recovery is made on out of the stock build's full
/// update package on its server, reading only what that partition takes of
/// it, and write it to `out` once its SHA-256 is the one the configuration
/// names. A phone whose recovery lives in its vendor boot image names that
/// partition rather than a recovery one.
fn take_stock_recovery(stock: &skyward_config::Stock, partition: &str, out: &Path) -> Result<()> {
    let parent = out.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent).with_context(|| format!("make {}", parent.display()))?;
    // A local copy of the partition is used as it is; its SHA-256 is held
    // against the configuration just as a downloaded one's is. It lets a
    // phone running a system other than the stock one build on its own
    // kernel, which is the one its vendor programs were started against.
    if let Some(image) = &stock.image {
        let bytes = std::fs::read(image).with_context(|| format!("read {image}"))?;
        let sum = hex::encode(Sha256::digest(&bytes));
        ensure!(
            sum == stock.recovery,
            "{image} has the SHA-256 {sum}, where the configuration names {}",
            stock.recovery
        );
        std::fs::write(out, &bytes).with_context(|| format!("write {}", out.display()))?;
        println!("wrote {} ({} bytes), its SHA-256 the one the configuration names", out.display(), bytes.len());
        return Ok(());
    }
    // Taken out beside where it goes, so it is moved there whole.
    let work = tempfile::Builder::new().prefix(".stock").tempdir_in(parent).with_context(|| format!("make a folder in {}", parent.display()))?;
    let payload = unpayload::Payload::open_url(&stock.package).with_context(|| format!("open {}", stock.package))?;
    let options = unpayload::ExtractOptions { output_dir: work.path().to_path_buf(), partitions: vec![partition.into()], ..Default::default() };
    let report = |event: unpayload::Event<'_>| match event {
        unpayload::Event::Started { partitions } => {
            for (name, bytes) in partitions {
                println!("taking {name} out of the package: {bytes} bytes");
            }
        }
        unpayload::Event::Extracted(image) => println!("took {} out: {} bytes", image.partition, image.size),
        unpayload::Event::Progress { .. } => {}
    };
    let taken = payload.extract(&options, &report).with_context(|| format!("take {partition} out of {}", stock.package))?;
    let image = taken.iter().find(|i| i.partition == partition).with_context(|| format!("{} holds no {partition} partition", stock.package))?;
    let sum = hex::encode(image.sha256.as_deref().context("the package's own sum of the image was not checked")?);
    ensure!(sum == stock.recovery, "the {partition} partition in {} has the SHA-256 {sum}, where the configuration names {}", stock.package, stock.recovery);
    std::fs::rename(&image.path, out).with_context(|| format!("move {} to {}", image.path.display(), out.display()))?;
    println!("wrote {} ({} bytes), its SHA-256 the one the configuration names", out.display(), image.size);
    Ok(())
}

/// The size of the partition `stock` fills: all of it, as the phone and a
/// full update package hold it, which its AVB footer ends.
fn partition_size(stock: &Path, given: Option<usize>) -> Result<usize> {
    let mut file = File::open(stock).with_context(|| format!("open {}", stock.display()))?;
    let len = file.metadata().with_context(|| format!("stat {}", stock.display()))?.len();
    let mut magic = [0u8; 4];
    if len >= 64 {
        file.seek(SeekFrom::Start(len - 64)).with_context(|| format!("seek in {}", stock.display()))?;
        file.read_exact(&mut magic).with_context(|| format!("read {}", stock.display()))?;
    }
    let size = if &magic == b"AVBf" {
        usize::try_from(len)?
    } else {
        let size = given.with_context(|| format!("{} does not end in an AVB footer; give the whole recovery partition, as the phone or a full update package holds it, or name its size in [stock] partition_size", stock.display()))?;
        ensure!(
            size >= usize::try_from(len)? + 64,
            "[stock] partition_size: {} leaves no room for {} bytes of image and the AVB footer",
            size, len
        );
        size
    };
    Ok(size)
}

/// What a recovery image says about the build it is: the version and patch
/// levels of its own ramdisk's system and vendor partition, which are older
/// than those installed beside it whenever the phone has taken an update.
/// The phone's secure services read these to tell the secure world which
/// build is running, and keys the installed system made are refused when
/// they say the wrong one, so they are left out here for the recovery to
/// fill in from the installed system once it has that mounted.
const BUILD_VERSION: [&str; 3] = ["ro.build.version.release", "ro.build.version.security_patch", "ro.vendor.build.security_patch"];

/// The scheduling profiles a recovery's programs look up by name. A
/// recovery's cgroup setup mounts no controllers, so of all a system's
/// profiles do, only the timer slack applies here.
const TASK_PROFILES: &[u8] = include_bytes!("task_profiles.json");

/// The init rules that give the USB port file transfer, beside adb or
/// alone, which a stock recovery does not offer.
const MTP_RC: &[u8] = include_bytes!("mtp.rc");

/// A property file without the lines that set any of `names`.
fn without(props: &[u8], names: &[&str]) -> Vec<u8> {
    let mut out = Vec::with_capacity(props.len());
    for line in props.split_inclusive(|b| *b == b'\n') {
        let key = line.split(|b| *b == b'=').next().unwrap_or_default();
        if !names.iter().any(|n| n.as_bytes() == key) {
            out.extend_from_slice(line);
        }
    }
    out
}

/// Write `bytes`, the image `img` makes, to `out`.
/// An image the packer reads: a boot image for a `recovery`, `boot` or
/// `init_boot` partition, or a vendor boot image for a `vendor_boot` one,
/// as MediaTek phones whose recovery rides there use.
enum Image {
    Boot(BootImage),
    /// A boot image of header version 0, 1 or 2: the older layout, whose
    /// recovery rides in boot on a phone without a recovery partition.
    Legacy(LegacyBootImage),
    Vendor(VendorBootImage),
}

impl Image {
    fn read(path: &Path) -> Result<Self> {
        let bytes = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
        Image::parse(&bytes).with_context(|| format!("read {}", path.display()))
    }

    fn parse(bytes: &[u8]) -> Result<Self> {
        if bytes.starts_with(b"VNDRBOOT") {
            Ok(Image::Vendor(VendorBootImage::parse(bytes)?))
        } else if legacy::is_legacy(bytes) {
            Ok(Image::Legacy(LegacyBootImage::parse(bytes)?))
        } else {
            Ok(Image::Boot(BootImage::parse(bytes)?))
        }
    }

    fn ramdisk(&self) -> &[u8] {
        match self {
            Image::Boot(img) => &img.ramdisk,
            Image::Legacy(img) => &img.ramdisk,
            Image::Vendor(img) => &img.ramdisk,
        }
    }

    fn set_ramdisk(&mut self, ramdisk: Vec<u8>) -> Result<()> {
        match self {
            Image::Boot(img) => img.ramdisk = ramdisk,
            Image::Legacy(img) => img.set_ramdisk(ramdisk),
            Image::Vendor(img) => *img = img.with_ramdisk(ramdisk)?,
        }
        Ok(())
    }

    fn to_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Image::Boot(img) => img.to_bytes(),
            Image::Legacy(img) => img.to_bytes(),
            Image::Vendor(img) => img.to_bytes(),
        }
    }
}

/// The files Skyward is packed from.
struct Packed<'a> {
    binary: &'a Path,
    system_init: &'a Path,
    icu: &'a Path,
    config: &'a Path,
    font: &'a Path,
    mono: &'a Path,
    mono_license: &'a Path,
}

/// What Skyward adds to a stock ramdisk and changes in it.
fn edit_ramdisk(rd: &mut Ramdisk, stock: &Path, files: &Packed<'_>, add: &[String], properties: &std::collections::BTreeMap<String, String>) -> Result<()> {
    // A stock recovery ramdisk has no third-party tree; refuse to build on
    // top of another custom recovery.
    if let Some(e) = rd.entries.iter().find(|e| e.name == "FFiles" || e.name.starts_with("twres")) {
        anyhow::bail!("{} holds {}, which is not a stock recovery", stock.display(), e.name);
    }
    let read = |p: &Path| std::fs::read(p).with_context(|| format!("read {}", p.display()));
    // A phone whose recovery rides in boot may keep an ordinary boot
    // ramdisk, with no recovery program of its own to replace. The
    // recovery is the program Skyward brings either way.
    let binary = read(files.binary)?;
    if rd.find(paths::RECOVERY).is_some() {
        rd.replace(paths::RECOVERY, binary)?;
    } else {
        rd.add(paths::RECOVERY, 0o755, binary)?;
    }
    // Install scripts look for the commands a stock recovery lacks among
    // its programs, and its unzip there too, a link to ziptool until it
    // points here; the recovery binary is each of them.
    let (_, recovery) = paths::RECOVERY.rsplit_once('/').expect("the recovery binary is in a folder");
    for command in paths::COMMANDS {
        rd.link(command, recovery)?;
    }
    rd.add(paths::SYSTEM_INIT, 0o755, read(files.system_init)?)?;
    rd.add(paths::CONFIG, 0o644, read(files.config)?)?;
    rd.add(paths::FONT, 0o644, read(files.font)?)?;
    rd.add(paths::MONO, 0o644, read(files.mono)?)?;
    rd.add(paths::MONO_LICENSE, 0o644, read(files.mono_license)?)?;
    // A photo of the phone beside its configuration, for the home page's
    // device card; a build whose device has none keeps the stock outline.
    let portrait = files.config.with_extension("png");
    if portrait.is_file() {
        rd.add(paths::PORTRAIT, 0o644, read(&portrait)?)?;
    }
    // A stock ramdisk may run logd without any scheduling profiles, and
    // logd stops as soon as it cannot find the one it asks for.
    if rd.find(paths::TASK_PROFILES).is_none() {
        rd.add(paths::TASK_PROFILES, 0o644, TASK_PROFILES.to_vec())?;
    }
    rd.add(paths::MTP_RC, 0o644, MTP_RC.to_vec())?;
    if rd.find(paths::ICU).is_none() {
        rd.add(paths::ICU, 0o644, read(files.icu)?)?;
    }
    for extra in add {
        let (given, path) = extra.split_once('=').with_context(|| format!("{extra} is not NAME=PATH"))?;
        ensure!(given.starts_with('/') && !given.ends_with('/'), "{given} is not a file's path in the ramdisk");
        // The archive keeps paths without the leading slash, as the stock
        // ramdisk does; a program in a bin folder has to be runnable.
        let name = given.trim_start_matches('/');
        let mode = if name.starts_with("system/bin/") || name.starts_with("sbin/") { 0o755 } else { 0o644 };
        // A device may give a file the stock ramdisk already points at,
        // a link into a bundle among them; what it gives takes its place.
        rd.put(name, mode, read(Path::new(path))?)?;
    }
    // On an unlocked device adbd keeps root when ro.secure is 0 and lets any
    // computer in without authorization when ro.adb.secure is 0; init lets a
    // later line of a property file override an earlier one. update_engine
    // refuses a package built before the recovery itself unless both of the
    // last two are set; the recovery checks packages against the installed
    // system instead.
    // A normal boot ramdisk, as a phone whose recovery rides in boot
    // keeps, may hold no prop.default of its own. The properties Skyward
    // asks for are added either way.
    let mut props = match rd.find(paths::PROP_DEFAULT) {
        Some(e) => without(&e.data, &BUILD_VERSION),
        None => Vec::new(),
    };
    props.extend_from_slice(b"\nro.secure=0\nro.adb.secure=0\nro.debuggable=1\nro.ota.allow_downgrade=true\n");
    // What the phone's own secure world and encryption ask of the
    // properties, taken from its own device tree rather than read from a
    // partition that may not be there to mount.
    for (name, value) in properties {
        props.extend_from_slice(format!("\n{name}={value}\n").as_bytes());
    }
    if rd.find(paths::PROP_DEFAULT).is_some() {
        rd.replace(paths::PROP_DEFAULT, props)?;
    } else {
        rd.add(paths::PROP_DEFAULT, 0o644, props)?;
    }
    Ok(())
}

fn write(out: &Path, img: &BootImage, bytes: &[u8]) -> Result<()> {
    std::fs::write(out, bytes).with_context(|| format!("write {}", out.display()))?;
    println!(
        "wrote {} ({} bytes kernel, {} bytes ramdisk, {} bytes in all)",
        out.display(),
        img.kernel.len(),
        img.ramdisk.len(),
        bytes.len()
    );
    Ok(())
}

fn list(image: &Path) -> Result<()> {
    let img = Image::read(image)?;
    let rd = img.ramdisk();
    println!("ramdisk {} bytes, {:?}, starts with {:x?}", rd.len(), Compression::of(rd), &rd[..rd.len().min(8)]);
    match &img {
        Image::Boot(img) => println!(
            "boot image v{}  kernel {} bytes  ramdisk {} bytes  {:?}",
            img.header.header_version(),
            img.kernel.len(),
            img.ramdisk.len(),
            img.header.osversionpatch
        ),
        Image::Legacy(img) => println!(
            "boot image v{}  kernel {} bytes  ramdisk {} bytes  second {} bytes  dtbo {} bytes  dtb {} bytes",
            img.version,
            img.kernel.len(),
            img.ramdisk.len(),
            img.second.len(),
            img.recovery_dtbo.len(),
            img.dtb.len()
        ),
        Image::Vendor(img) => println!(
            "vendor boot image v{}  ramdisk {} bytes  dtb {} bytes  {} fragment(s)  {} bytes of bootconfig",
            img.header.header_version(),
            img.ramdisk.len(),
            img.dtb.len(),
            img.table.len(),
            img.bootconfig.len()
        ),
    }
    if img.ramdisk().is_empty() {
        return Ok(());
    }
    let rd = Ramdisk::decode(img.ramdisk())?;
    for e in &rd.entries {
        println!("{:06o} {:>5}:{:<5} {:>10}  {}", e.mode, e.uid, e.gid, e.data.len(), e.name);
    }
    println!("{} entries", rd.entries.len());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lines_that_set_a_name_are_the_only_ones_left_out() {
        let props = b"ro.build.id=TQ\nro.build.version.release=13\nro.build.version.release_or_codename=13\nro.product.name=ishtar\n\
ro.vendor.build.security_patch=2026-10-01\nro.vendor.build.security_patch_level=1\n";
        let out = without(props, &BUILD_VERSION);
        let text = String::from_utf8(out).expect("property files are text");
        assert!(!text.contains("ro.build.version.release=13"));
        assert!(!text.contains("ro.vendor.build.security_patch=2026-10-01"), "the vendor partition's patch level is left out too");
        assert!(text.contains("ro.build.version.release_or_codename=13"), "a longer name is left alone");
        assert!(text.contains("ro.vendor.build.security_patch_level=1"), "a longer name is left alone");
        assert!(text.contains("ro.build.id=TQ") && text.contains("ro.product.name=ishtar"));
    }

    #[test]
    fn the_profiles_name_all_the_recovery_asks_for() {
        let profiles: serde_json::Value = serde_json::from_slice(TASK_PROFILES).expect("the profiles are JSON");
        let names = |key: &str| -> Vec<String> {
            profiles[key].as_array().expect("a list").iter().map(|p| p["Name"].as_str().expect("a name").to_string()).collect()
        };
        let (plain, aggregate) = (names("Profiles"), names("AggregateProfiles"));
        // What libprocessgroup asks for when a program sets its scheduling
        // policy, and what the recovery's own init scripts give logd.
        let asked = [
            "SCHED_SP_DEFAULT",
            "SCHED_SP_BACKGROUND",
            "SCHED_SP_FOREGROUND",
            "SCHED_SP_TOP_APP",
            "SCHED_SP_SYSTEM",
            "SCHED_SP_RT_APP",
            "CPUSET_SP_DEFAULT",
            "CPUSET_SP_BACKGROUND",
            "CPUSET_SP_FOREGROUND",
            "CPUSET_SP_TOP_APP",
            "CPUSET_SP_SYSTEM",
            "CPUSET_SP_RESTRICTED",
            "BlkIOBackground",
            "BlkIOForeground",
            "ServiceCapacityLow",
        ];
        for name in asked {
            assert!(plain.iter().chain(&aggregate).any(|n| n == name), "{name} is missing");
        }
        for a in profiles["AggregateProfiles"].as_array().expect("a list") {
            for part in a["Profiles"].as_array().expect("a list") {
                let part = part.as_str().expect("a name");
                assert!(plain.iter().any(|n| n == part), "{} is made of {part}, which is not a profile", a["Name"]);
            }
        }
    }

    #[test]
    fn the_partition_is_as_large_as_a_stock_image_ending_in_its_footer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recovery.img");
        let mut whole = vec![0u8; 8192];
        whole[8192 - 64..8192 - 60].copy_from_slice(b"AVBf");
        std::fs::write(&path, &whole).unwrap();
        assert_eq!(partition_size(&path, None).unwrap(), 8192);
        std::fs::write(&path, &whole[..8000]).unwrap();
        assert!(partition_size(&path, None).is_err(), "an image cut short of its partition's end");
        std::fs::write(&path, b"AVBf").unwrap();
        assert!(partition_size(&path, None).is_err(), "too short to end in a footer");
    }

    #[test]
    fn a_file_without_a_last_newline_keeps_its_last_line() {
        let out = without(b"a=1\nro.build.version.release=13", &BUILD_VERSION);
        assert_eq!(out, b"a=1\n");
        let kept = without(b"a=1\nb=2", &BUILD_VERSION);
        assert_eq!(kept, b"a=1\nb=2");
    }
}

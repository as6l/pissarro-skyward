//! The phone's boot control: which slot the bootloader starts next, and
//! what it holds of each slot. The phone's own service does the work, as
//! the bootloader reads it from where only the phone's own code knows to
//! write it.
//!
//! A phone has one of two kinds of boot control: the newer kind, registered
//! with the service directory, or the older kind, a hardware service. The
//! newer kind is taken where the phone describes one, as Android's own
//! update_engine takes it.

use crate::{BootSlots, MergeStatus, Slot};
use anyhow::{bail, Context, Result};
use skyward_binder::driver::{Binder, Handle};
use skyward_binder::hidl::{self, Answer, Message};
use skyward_binder::parcel::{Parcel, Reader};
use skyward_binder::{service, status};

/// The newer kind, as it registers with the service directory.
pub const SERVICE: &str = "android.hardware.boot.IBootControl/default";
const INTERFACE: &str = "android.hardware.boot.IBootControl";

/// The older kind, by the version that also tells which slot starts next.
/// Each of its methods is called by the name of the version it came with,
/// which the service checks.
pub const HARDWARE_SERVICE: &str = "android.hardware.boot@1.2::IBootControl";
const FIRST: &str = "android.hardware.boot@1.0::IBootControl";
/// The version that tells the bootloader where an update stands.
const MERGE: &str = "android.hardware.boot@1.1::IBootControl";
const INSTANCE: &str = "default";

/// The methods, numbered as the newer kind numbers them.
const GET_ACTIVE: u32 = 1;
const GET_MERGE_STATUS: u32 = 4;
const IS_BOOTABLE: u32 = 6;
const IS_SUCCESSFUL: u32 = 7;
const SET_ACTIVE_SLOT: u32 = 9;
const SET_SNAPSHOT_MERGE_STATUS: u32 = 11;

/// The methods, numbered as the older kind numbers them: the first
/// version's in their order, then those each later version added.
const SET_ACTIVE: u32 = 4;
const BOOTABLE: u32 = 6;
const SUCCESSFUL: u32 = 7;
const SET_MERGE_STATUS: u32 = 9;
const MERGE_STATUS: u32 = 10;
const ACTIVE: u32 = 11;

/// How the older kind answers whether something holds of a slot.
const NO: i32 = 0;
const YES: i32 = 1;

/// The phone's boot control, as this program talks to it.
pub enum BootControl<'a> {
    Newer(Handle<'a>),
    Older(Handle<'a>),
    /// No service of the phone's own is running: this recovery reads the
    /// A/B metadata for itself. It is deliberately not registered under the
    /// phone's own name, as the phone's update_engine takes any service it
    /// finds there as the whole truth.
    Internal,
}

/// The slot the bootloader starts next, as the running boot control tells
/// it.
pub fn next_slot() -> Result<Slot> {
    let (binder, hardware) = (Binder::open()?, Binder::hardware()?);
    let control = BootControl::open(&binder, &hardware)?;
    control.active()
}

/// Call `method` of the newer kind with what `args` writes, and read what
/// it answered with `answer`.
fn newer<T>(control: &Handle, method: u32, args: impl FnOnce(&mut Parcel), answer: impl FnOnce(&mut Reader) -> Result<T>) -> Result<T> {
    let mut call = Parcel::call(INTERFACE);
    args(&mut call);
    let reply = control.transact(method, &call)?;
    let mut read = reply.read();
    status::ok(&mut read)?;
    answer(&mut read)
}

/// Call `method` of the older kind, by the name of the version it came
/// with, with what `args` writes, and read what it answered with `answer`.
fn older<T>(
    control: &Handle,
    version: &str,
    method: u32,
    args: impl FnOnce(&mut Message),
    answer: impl FnOnce(&mut Answer) -> Result<T>,
) -> Result<T> {
    let mut call = Message::call(version);
    args(&mut call);
    let reply = control.transact(method, &call)?;
    let mut read = Answer::new(reply.bytes());
    read.status()?;
    answer(&mut read)
}

impl<'a> BootControl<'a> {
    /// Reach the running boot control: the newer kind through `binder`
    /// where the phone describes one, the older kind through `hardware`
    /// otherwise. Say so where it is not running.
    pub fn open(binder: &'a Binder, hardware: &'a Binder) -> Result<BootControl<'a>> {
        if let Ok(Some(control)) = service::find(binder, SERVICE) {
            return Ok(BootControl::Newer(control));
        }
        if let Ok(Some(control)) = hidl::find(hardware, HARDWARE_SERVICE, INSTANCE) {
            return Ok(BootControl::Older(control));
        }
        // The phone describes a boot control that rides in an APEX this
        // recovery cannot mount. Registering under the phone's own name
        // would make update_engine stop looking for the HAL it can use and
        // take ours instead, then ask methods ours does not number as it
        // does. This recovery asks about the slots for itself instead.
        Ok(BootControl::Internal)
    }

    /// The slot the bootloader starts next.
    pub fn active(&self) -> Result<Slot> {
        let number = match self {
            BootControl::Newer(c) => newer(c, GET_ACTIVE, |_| {}, |r| r.i32()),
            BootControl::Older(c) => older(c, HARDWARE_SERVICE, ACTIVE, |_| {}, |r| r.i32()),
            BootControl::Internal => internal::active(),
        }
        .context("ask which slot starts next")?;
        match number {
            0 => Ok(Slot::A),
            1 => Ok(Slot::B),
            other => bail!("the boot control says slot {other} starts next"),
        }
    }

    /// What it holds of the slots now.
    pub fn slots(&self) -> Result<BootSlots> {
        let mut slots = BootSlots { active: self.active()?, bootable: [false; 2], successful: [false; 2] };
        for slot in [Slot::A, Slot::B] {
            let at = slot.number() as usize;
            slots.bootable[at] = self.bootable(slot).with_context(|| format!("ask whether slot {} starts", slot.letter()))?;
            slots.successful[at] = self.successful(slot).with_context(|| format!("ask whether slot {} has started fully", slot.letter()))?;
        }
        Ok(slots)
    }

    fn bootable(&self, slot: Slot) -> Result<bool> {
        match self {
            BootControl::Newer(c) => newer(c, IS_BOOTABLE, |p| p.i32(slot.number() as i32), |r| r.bool()),
            BootControl::Older(c) => older(c, FIRST, BOOTABLE, |m| m.u32(slot.number()), answered),
            BootControl::Internal => Ok(internal::bootable(slot.number() as i32)),
        }
    }

    fn successful(&self, slot: Slot) -> Result<bool> {
        match self {
            BootControl::Newer(c) => newer(c, IS_SUCCESSFUL, |p| p.i32(slot.number() as i32), |r| r.bool()),
            BootControl::Older(c) => older(c, FIRST, SUCCESSFUL, |m| m.u32(slot.number()), answered),
            BootControl::Internal => Ok(internal::successful(slot.number() as i32)),
        }
    }

    /// Where an update stands, as the bootloader is told.
    pub fn merge_status(&self) -> Result<MergeStatus> {
        let said = match self {
            BootControl::Newer(c) => newer(c, GET_MERGE_STATUS, |_| {}, |r| r.i32()),
            BootControl::Older(c) => older(c, MERGE, MERGE_STATUS, |_| {}, |r| r.i32()),
            BootControl::Internal => internal::merge_status(),
        }
        .context("ask where an update stands")?;
        Ok(match said {
            0 => MergeStatus::None,
            1 => MergeStatus::Unknown,
            2 => MergeStatus::Snapshotted,
            3 => MergeStatus::Merging,
            4 => MergeStatus::Cancelled,
            other => bail!("the boot control says an update stands at {other}"),
        })
    }

    /// Tell the bootloader where an update stands.
    pub fn set_merge_status(&self, status: MergeStatus) -> Result<()> {
        let what = || format!("tell the bootloader an update stands at {status:?}");
        let done = match self {
            BootControl::Newer(c) => newer(c, SET_SNAPSHOT_MERGE_STATUS, |p| p.i32(status as i32), |_| Ok(true)),
            BootControl::Older(c) => older(c, MERGE, SET_MERGE_STATUS, |m| m.u32(status as u32), |r| r.bool()),
            BootControl::Internal => internal::set_merge_status(status as i32),
        }
        .with_context(what)?;
        if !done {
            bail!("the boot control would not {}", what());
        }
        Ok(())
    }

    /// Have the bootloader start `slot` next. The boot control gives it the
    /// tries a slot gets and takes away any mark that it does not start.
    pub fn set_active(&self, slot: Slot) -> Result<()> {
        let what = || format!("have slot {} start next", slot.letter());
        match self {
            BootControl::Newer(c) => newer(c, SET_ACTIVE_SLOT, |p| p.i32(slot.number() as i32), |_| Ok(())).with_context(what),
            BootControl::Older(c) => {
                // The answer is whether it worked, and why not in text it
                // points at.
                let why = older(c, FIRST, SET_ACTIVE, |m| m.u32(slot.number()), |r| {
                    let done = r.pointed()?;
                    if done.first().is_some_and(|&b| b != 0) {
                        return Ok(None);
                    }
                    let why = r.pointed()?;
                    Ok(Some(String::from_utf8_lossy(why.split(|&b| b == 0).next().unwrap_or_default()).into_owned()))
                })
                .with_context(what)?;
                match why {
                    None => Ok(()),
                    Some(why) => bail!("the boot control would not {}: {why}", what()),
                }
            }
            BootControl::Internal => internal::set_active(slot.number()).with_context(what),
        }
    }
}

/// Whether what the older kind was asked holds of a slot.
fn answered(read: &mut Answer) -> Result<bool> {
    match read.i32()? {
        YES => Ok(true),
        NO => Ok(false),
        other => bail!("the boot control answered {other}"),
    }
}

/// What this recovery answers when no boot control of the phone's own is
/// running. It reads the `bootloader_control` at 2 KiB in misc, the same
/// block the bootloader reads, and keeps the merge status to itself: the
/// phone's update_engine is left to find the HAL it can use.
mod internal {
    use anyhow::{ensure, Context as _, Result};
    use std::fs::{File, OpenOptions};
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicI32, Ordering};

    /// `offsetof(struct bootloader_message_ab, slot_suffix)`, and the size
    /// of the `bootloader_control` kept there.
    const AT: u64 = 2048;
    const BYTES: usize = 32;
    /// `BOOT_CTRL_MAGIC` = 0x42414342, whose little-endian bytes are these.
    const MAGIC: [u8; 4] = [0x42, 0x41, 0x43, 0x42];
    const VERSION: u8 = 1;
    /// `slot_info[4]`, two bytes a slot.
    const SLOT_INFO: usize = 12;
    /// The CRC-32 of the 28 bytes ahead of it, little endian.
    const CRC_AT: usize = 28;

    static MERGE: AtomicI32 = AtomicI32::new(0);

    fn misc() -> PathBuf {
        Path::new(skyward_block::BY_NAME).join("misc")
    }

    pub fn active() -> Result<i32> {
        let slot = crate::current_slot()?.context("the phone is not an A/B phone")?;
        Ok(slot.number() as i32)
    }

    /// A slot with no priority is one the bootloader will not start; where
    /// its metadata cannot be read, every slot is taken as bootable.
    pub fn bootable(slot: i32) -> bool {
        match slot {
            0 | 1 => match read_ab() {
                Ok(ab) => ab[SLOT_INFO + slot as usize * 2] & 0x0f != 0,
                Err(_) => true,
            },
            _ => false,
        }
    }

    pub fn successful(slot: i32) -> bool {
        match slot {
            0 | 1 => match read_ab() {
                Ok(ab) => ab[SLOT_INFO + slot as usize * 2] & 0x80 != 0,
                Err(_) => true,
            },
            _ => false,
        }
    }

    pub fn merge_status() -> Result<i32> {
        Ok(MERGE.load(Ordering::Relaxed))
    }

    pub fn set_merge_status(status: i32) -> Result<bool> {
        MERGE.store(status, Ordering::Relaxed);
        Ok(true)
    }

    /// Give `slot` the highest priority and its tries again, and take the
    /// other slot down below it. Only the 32 bytes of `bootloader_control`
    /// are written, so the bootloader message ahead of it and the vendor
    /// space after it stay as they were.
    pub fn set_active(slot: u32) -> Result<()> {
        ensure!(slot == 0 || slot == 1, "the phone has no slot {slot}");
        let at = slot as usize;
        let mut ab = read_ab()?;
        ab[..2].copy_from_slice(if at == 0 { b"_a" } else { b"_b" });
        for i in 0..2 {
            let byte = SLOT_INFO + i * 2;
            let meta = ab[byte];
            ab[byte] = if i == at {
                // priority 15, seven tries, not marked successful yet
                15 | (7 << 4)
            } else if meta & 0x0f >= 15 {
                (meta & 0xf0) | 14
            } else {
                meta
            };
            if i == at {
                ab[byte + 1] &= !1; // no dm-verity corruption
            }
        }
        let crc = crc32(&ab[..CRC_AT]);
        ab[CRC_AT..CRC_AT + 4].copy_from_slice(&crc.to_le_bytes());
        let path = misc();
        let file = OpenOptions::new().write(true).open(&path).with_context(|| format!("open {}", path.display()))?;
        file.write_all_at(&ab, AT).with_context(|| format!("write the boot control in {}", path.display()))?;
        file.sync_all().with_context(|| format!("sync {}", path.display()))?;
        Ok(())
    }

    fn read_ab() -> Result<[u8; BYTES]> {
        let mut ab = [0u8; BYTES];
        let path = misc();
        File::open(&path)
            .and_then(|f| f.read_exact_at(&mut ab, AT))
            .with_context(|| format!("read the boot control in {}", path.display()))?;
        ensure!(ab.get(4..8) == Some(&MAGIC[..]), "the boot control has no boot control magic");
        ensure!(ab[8] == VERSION, "the boot control is of version {}", ab[8]);
        let crc = u32::from_le_bytes(ab[CRC_AT..CRC_AT + 4].try_into().expect("four bytes of crc32"));
        ensure!(crc == crc32(&ab[..CRC_AT]), "the boot control's crc32 does not match");
        Ok(ab)
    }

    /// CRC-32 as the bootloader computes it over the bytes ahead of it.
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xffff_ffffu32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = match crc & 1 {
                    1 => (crc >> 1) ^ 0xedb8_8320u32,
                    _ => crc >> 1,
                };
            }
        }
        !crc
    }
}

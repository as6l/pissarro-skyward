//! Boot images whose header is of version 0, 1 or 2. These keep the
//! kernel, the ramdisk, a second stage, a recovery DTBO and a DTB one
//! after another, each starting on a page boundary, and say how large
//! each is in the header. Headers 3 and 4 put the kernel and ramdisk in
//! an image of their own; `image.rs` handles those.

use abootimg_oxide::{binrw::io::Cursor, Header, HeaderV0Versioned};
use anyhow::{anyhow, bail, ensure, Context, Result};

/// Where the part after one ends begins: the next page boundary.
fn page_after(at: usize, page: usize) -> usize {
    at.div_ceil(page) * page
}

fn section(bytes: &[u8], at: usize, len: u32, what: &str) -> Result<Vec<u8>> {
    bytes.get(at..at + len as usize).map(<[u8]>::to_vec).ok_or_else(|| anyhow!("{what} runs past the end of the image"))
}

/// Whether an image opens with a header of versions 0 through 2.
pub fn is_legacy(bytes: &[u8]) -> bool {
    matches!(Header::parse(&mut Cursor::new(bytes)), Ok(Header::V0(_)))
}

/// The parts of a boot image of the older layout, in the order the phone's
/// bootloader reads them.
pub struct LegacyBootImage {
    pub version: u32,
    pub kernel: Vec<u8>,
    pub ramdisk: Vec<u8>,
    pub second: Vec<u8>,
    pub recovery_dtbo: Vec<u8>,
    pub dtb: Vec<u8>,
    page: usize,
    head: Vec<u8>,
}

impl LegacyBootImage {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        let header = match Header::parse(&mut Cursor::new(bytes)).context("header")? {
            Header::V0(h) => h,
            Header::V3(_) => bail!("header version 3 or 4 is not the older layout"),
        };
        let version = header.header_version();
        let page = usize::try_from(header.page_size).context("page size")?;
        ensure!(page > 0, "the boot image gives a page size of zero");
        let kernel_at = header.kernel_position();
        let ramdisk_at = header.ramdisk_position();
        let second_at = header.second_bootloader_position();
        let dtbo_at = page_after(second_at + header.second_bootloader_size as usize, page);
        let (dtbo_size, dtb_size) = match &header.versioned {
            HeaderV0Versioned::V0 => (0, 0),
            HeaderV0Versioned::V1 { recovery_dtbo_size, .. } => (*recovery_dtbo_size, 0),
            HeaderV0Versioned::V2 { recovery_dtbo_size, dtb_size, .. } => (*recovery_dtbo_size, *dtb_size),
        };
        let dtb_at = page_after(dtbo_at + dtbo_size as usize, page);
        Ok(Self {
            version,
            head: bytes.get(..kernel_at).map(<[u8]>::to_vec).ok_or_else(|| anyhow!("the header runs past the end of the image"))?,
            kernel: section(bytes, kernel_at, header.kernel_size, "kernel")?,
            ramdisk: section(bytes, ramdisk_at, header.ramdisk_size, "ramdisk")?,
            second: section(bytes, second_at, header.second_bootloader_size, "second bootloader")?,
            recovery_dtbo: section(bytes, dtbo_at, dtbo_size, "recovery dtbo")?,
            dtb: section(bytes, dtb_at, dtb_size, "dtb")?,
            page,
        })
    }

    pub fn set_ramdisk(&mut self, ramdisk: Vec<u8>) {
        self.ramdisk = ramdisk;
    }

    /// The image as the partition holds it before its AVB footer. The
    /// ramdisk's size is the one field that changes: the header keeps its
    /// kernel, addresses, command line and id as the phone's own build
    /// wrote them, and every part after the ramdisk follows it again on
    /// the next page boundary.
    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        let size = u32::try_from(self.ramdisk.len()).context("ramdisk size")?;
        let mut out = self.head.clone();
        let field = out.get_mut(16..20).ok_or_else(|| anyhow!("the boot image header is too short"))?;
        field.copy_from_slice(&size.to_le_bytes());
        for part in [&self.kernel, &self.ramdisk, &self.second, &self.recovery_dtbo, &self.dtb] {
            out.extend_from_slice(part);
            out.resize(page_after(out.len(), self.page), 0);
        }
        Ok(out)
    }
}

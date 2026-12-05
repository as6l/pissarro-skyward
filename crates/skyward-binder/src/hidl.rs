//! The older layout, which the phone's hardware services still speak. A
//! call in it carries plain numbers the way the newer one does, but hands
//! anything longer over as an address: the driver copies what the address
//! points at into the far side's own room and rewrites the address to
//! match. Where the newer layout writes a length and then the bytes, this
//! one writes a frame saying where the bytes are, and then an address for
//! the bytes themselves pointing back at that frame.

use crate::parcel::Payload;
use anyhow::{bail, Context, Result};

/// An address a call hands over, as the driver carries it.
const ADDRESS: u32 = u32::from_be_bytes([b'p', b't', b'*', 0x85]);

/// An object in the sending process, as the driver carries it.
const OBJECT: u32 = u32::from_be_bytes([b's', b'h', b'*', 0x85]);

/// The bytes this address points at sit inside what another address of the
/// same call points at.
const INSIDE_ANOTHER: u32 = 1;

/// How much room an address takes among the values.
const ADDRESS_BYTES: usize = 40;

/// How much room an object takes among the values. The newer layout adds a
/// word saying how far the object's interface travels; this one does not.
const OBJECT_BYTES: usize = 24;

/// A frame as the phone's own libraries hold one in memory: where the bytes
/// are, how many there are, and whether whoever holds it frees them.
const FRAME_BYTES: usize = 16;

/// What the driver copies for an address is rounded up to a whole word.
const WORD: u64 = 8;

/// A call being written. What the addresses point at is kept here too, so
/// it stays where it is until the driver has read it.
#[derive(Default)]
pub struct Message {
    data: Vec<u8>,
    addresses: Vec<u64>,
    objects: Vec<usize>,
    held: Vec<Box<[u8]>>,
    pointed: u64,
}

impl Message {
    /// A call to `interface`, opened with the name the far side checks
    /// before it looks at anything the method itself takes.
    pub fn call(interface: &str) -> Message {
        let mut m = Message::default();
        m.data.extend_from_slice(interface.as_bytes());
        m.data.push(0);
        while !m.data.len().is_multiple_of(4) {
            m.data.push(0);
        }
        m
    }

    pub fn u32(&mut self, v: u32) {
        self.data.extend_from_slice(&v.to_le_bytes());
    }

    pub fn u64(&mut self, v: u64) {
        self.data.extend_from_slice(&v.to_le_bytes());
    }

    /// How many buffers the driver is told about. A null pointer's object
    /// is written among the values but is not named in the offsets.
    pub fn address_count(&self) -> usize {
        self.addresses.len()
    }

    /// How many object structures the call writes among its values. A
    /// vec with nothing in it still writes a second, null one; only the
    /// first is named in the offsets the driver is given.
    pub fn object_count(&self) -> usize {
        self.objects.len()
    }

    /// A short account of every object structure the call writes, for a
    /// log that has to say why the far side refused to read one. Each
    /// entry is its flags, its length, the buffer it points at, and the
    /// buffer and byte offset it sits inside.
    pub fn describe(&self) -> String {
        let mut parts = Vec::new();
        for (index, at) in self.objects.iter().enumerate() {
            let o = *at;
            if o + ADDRESS_BYTES > self.data.len() {
                break;
            }
            let flags = u32::from_le_bytes(self.data[o + 4..o + 8].try_into().expect("four bytes"));
            let points = u64::from_le_bytes(self.data[o + 8..o + 16].try_into().expect("eight bytes"));
            let length = u64::from_le_bytes(self.data[o + 16..o + 24].try_into().expect("eight bytes"));
            let parent = u64::from_le_bytes(self.data[o + 24..o + 32].try_into().expect("eight bytes"));
            let offset = u64::from_le_bytes(self.data[o + 32..o + 40].try_into().expect("eight bytes"));
            parts.push(format!("#{index}:{flags}/{length}/buf{points}/parent{parent}+{offset}"));
        }
        parts.join(", ")
    }

    /// A run of bytes: the frame that says where they are, then an address
    /// for the bytes themselves.
    pub fn bytes(&mut self, value: &[u8]) {
        let at = self.keep(value.to_vec());
        self.framed(at, value.len(), value.len());
    }

    /// Text, which is a run of bytes with a terminator the count leaves
    /// out.
    pub fn text(&mut self, value: &str) {
        let mut raw = value.as_bytes().to_vec();
        raw.push(0);
        let at = self.keep(raw);
        self.framed(at, value.len(), value.len() + 1);
    }

    /// Hold on to bytes the driver will read, and say where they are.
    fn keep(&mut self, bytes: Vec<u8>) -> u64 {
        let bytes = bytes.into_boxed_slice();
        let at = bytes.as_ptr() as u64;
        self.held.push(bytes);
        at
    }

    /// The pair of addresses a run of bytes is written as: the frame, and
    /// then the bytes it points at.
    fn framed(&mut self, at: u64, count: usize, length: usize) {
        let mut frame = Vec::with_capacity(FRAME_BYTES);
        frame.extend_from_slice(&at.to_le_bytes());
        frame.extend_from_slice(&(count as u32).to_le_bytes());
        // Whoever reads the frame does not free what it points at.
        frame.extend_from_slice(&[0; 4]);
        let frame_at = self.keep(frame);
        let parent = self.address(frame_at, FRAME_BYTES, None);
        // The address inside the frame is the frame's first field.
        self.address(at, length, Some((parent, 0)));
    }

    /// A structure passed by value: its own bytes are a buffer of their
    /// own, and each of `children` is a buffer whose pointer sits at that
    /// byte offset inside the structure. This is how a structure carrying
    /// a vec<uint8_t> of its own is written.
    pub fn structure(&mut self, bytes: Vec<u8>, children: Vec<(usize, Vec<u8>)>) {
        let (bytes, held) = self.embed(bytes, children);
        let at = self.keep(bytes.clone());
        let length = bytes.len();
        let parent = self.address(at, length, None);
        for (offset, child_at, child_len) in held {
            self.address(child_at, child_len, Some((parent, offset)));
        }
    }

    /// A vec<T> of structures: a frame saying how many there are, a buffer
    /// holding them, and a buffer for each vec the structures carry.
    /// `stride` is how many bytes one T takes.
    pub fn vec_of(&mut self, elements: Vec<u8>, stride: usize, children: Vec<(usize, Vec<u8>)>) {
        let (elements, held) = self.embed(elements, children);
        let count = elements.len() / stride;
        if count == 0 {
            // The generated writer still puts a null child object for
            // the vec's own null pointer; it is not named in the offsets.
            self.framed(0, 0, 0);
            return;
        }
        let at = self.keep(elements.clone());
        let length = elements.len();
        let mut frame = Vec::with_capacity(FRAME_BYTES);
        frame.extend_from_slice(&at.to_le_bytes());
        frame.extend_from_slice(&(count as u32).to_le_bytes());
        frame.extend_from_slice(&[0; 4]);
        let frame_at = self.keep(frame);
        let parent = self.address(frame_at, FRAME_BYTES, None);
        let array = self.address(at, length, Some((parent, 0)));
        for (offset, child_at, child_len) in held {
            self.address(child_at, child_len, Some((array, offset)));
        }
    }

    /// A vec with nothing in it, written where a method takes one. Its
    /// header is named in the offsets, and the null child object behind
    /// its null pointer is written among the values but not named.
    pub fn empty_vec(&mut self) {
        self.framed(0, 0, 0);
    }

    /// Put the address of each child buffer into the pointer field of the
    /// structure that carries it, before that structure is itself held.
    fn embed(&mut self, mut bytes: Vec<u8>, children: Vec<(usize, Vec<u8>)>) -> (Vec<u8>, Vec<(usize, u64, usize)>) {
        let mut held = Vec::with_capacity(children.len());
        for (offset, data) in children {
            if data.is_empty() {
                // The generated writer still puts an object for this
                // vec's null pointer among the values, even though it is
                // not named in the offsets.
                held.push((offset, 0, 0));
                continue;
            }
            let length = data.len();
            let at = self.keep(data);
            if offset + 8 <= bytes.len() {
                bytes[offset..offset + 8].copy_from_slice(&at.to_le_bytes());
            }
            held.push((offset, at, length));
        }
        (bytes, held)
    }

    /// Write an address among the values and say where it sits, which is
    /// how the driver finds it. `parent`, where there is one, names the
    /// address of the buffer that holds this one's pointer and the byte
    /// offset of that pointer inside it. The answer is which address this
    /// is, for the ones pointing inside it to name.
    fn address(&mut self, at: u64, length: usize, parent: Option<(usize, usize)>) -> usize {
        // AOSP's Parcel::writeObject writes this structure where the
        // values stand, padded only to four, and names it in the offsets
        // only when its buffer pointer is not null. An empty hidl_vec
        // still writes a null child object here, but leaves it out of
        // the offsets the driver is given.
        let which = self.addresses.len();
        let named = at != 0 || length != 0;
        let position = self.data.len();
        self.objects.push(position);
        if named {
            self.addresses.push(position as u64);
        }
        self.data.extend_from_slice(&ADDRESS.to_le_bytes());
        self.data.extend_from_slice(&parent.map_or(0, |_| INSIDE_ANOTHER).to_le_bytes());
        self.data.extend_from_slice(&at.to_le_bytes());
        self.data.extend_from_slice(&(length as u64).to_le_bytes());
        self.data.extend_from_slice(&(parent.map_or(0, |(index, _)| index) as u64).to_le_bytes());
        self.data.extend_from_slice(&(parent.map_or(0, |(_, offset)| offset) as u64).to_le_bytes());
        self.pointed += (length as u64).next_multiple_of(WORD);
        if named { which } else { usize::MAX }
    }
}

impl Payload for Message {
    fn values(&self) -> &[u8] {
        &self.data
    }

    fn addresses(&self) -> &[u64] {
        &self.addresses
    }

    fn pointed(&self) -> u64 {
        self.pointed
    }
}

/// Reads back what a hardware service answered.
pub struct Answer<'a> {
    data: &'a [u8],
    at: usize,
}

impl<'a> Answer<'a> {
    pub fn new(data: &'a [u8]) -> Answer<'a> {
        Answer { data, at: 0 }
    }

    /// Whether the call went through. A service that refused says so first,
    /// and says why in the text that follows.
    pub fn status(&mut self) -> Result<()> {
        let code = self.i32().context("read whether the service took the call")?;
        if code == 0 {
            return Ok(());
        }
        match self.text() {
            Ok(why) if !why.is_empty() => bail!("the service refused the call: {why}"),
            _ => bail!("the service refused the call with its code {code}"),
        }
    }

    pub fn i32(&mut self) -> Result<i32> {
        Ok(i32::from_le_bytes(self.take(4)?.try_into().expect("four bytes")))
    }

    pub fn u64(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("eight bytes")))
    }

    /// The bytes a vec or a string in the reply carries. Its frame is one
    /// address and its contents another; an empty one still writes a null
    /// child object, which is stepped over here. Neither is read as a
    /// value here, only the second address's buffer is wanted.
    pub fn vec(&mut self) -> Result<&'a [u8]> {
        let frame = self.take(ADDRESS_BYTES)?;
        let kind = u32::from_le_bytes(frame[0..4].try_into().expect("four bytes"));
        if kind != ADDRESS {
            bail!("the reply holds {kind:#x} where a vec's frame was expected");
        }
        let data = self.data;
        let mut contents: &'a [u8] = &[];
        if self.at + ADDRESS_BYTES <= data.len() {
            let raw = &data[self.at..self.at + ADDRESS_BYTES];
            let kind = u32::from_le_bytes(raw[0..4].try_into().expect("four bytes"));
            let flags = u32::from_le_bytes(raw[4..8].try_into().expect("four bytes"));
            if kind == ADDRESS && flags == INSIDE_ANOTHER {
                self.at += ADDRESS_BYTES;
                let at = u64::from_le_bytes(raw[8..16].try_into().expect("eight bytes"));
                let length = u64::from_le_bytes(raw[16..24].try_into().expect("eight bytes")) as usize;
                if at != 0 && length != 0 {
                    contents = unsafe { std::slice::from_raw_parts(at as *const u8, length) };
                }
                // The elements of a vec may carry buffers of their own
                // (a KeyParameter's blob, say). They sit in the values
                // right after the array's object, and have a parent too;
                // step over them so the next argument is read where it
                // lies. A scalar or a top-level object ends the run.
                while self.at + ADDRESS_BYTES <= data.len() {
                    let next = &data[self.at..self.at + ADDRESS_BYTES];
                    let kind = u32::from_le_bytes(next[0..4].try_into().expect("four bytes"));
                    let flags = u32::from_le_bytes(next[4..8].try_into().expect("four bytes"));
                    if kind != ADDRESS || flags != INSIDE_ANOTHER {
                        break;
                    }
                    self.at += ADDRESS_BYTES;
                }
            }
        }
        Ok(contents)
    }

    /// A truth value: a byte, padded to four as everything is.
    pub fn bool(&mut self) -> Result<bool> {
        Ok(self.take(4)?[0] != 0)
    }

    /// Whether the next thing among the values is an address. A method
    /// that answers with several things writes one structure holding all
    /// of them as an address; one that answers with a single number writes
    /// that number where it falls. The two are told apart here.
    pub fn peek_address(&self) -> bool {
        self.at + ADDRESS_BYTES <= self.data.len()
            && u32::from_le_bytes(self.data[self.at..self.at + 4].try_into().expect("four bytes")) == ADDRESS
    }

    /// The bytes an address in the reply points at. The driver has already
    /// moved them into this program's own room and rewritten the address,
    /// so they are read where they lie.
    pub fn pointed(&mut self) -> Result<&'a [u8]> {
        let raw = self.take(ADDRESS_BYTES)?;
        let kind = u32::from_le_bytes(raw[0..4].try_into().expect("four bytes"));
        if kind != ADDRESS {
            bail!("the reply holds {kind:#x} where an address was expected");
        }
        let at = u64::from_le_bytes(raw[8..16].try_into().expect("eight bytes"));
        let length = u64::from_le_bytes(raw[16..24].try_into().expect("eight bytes"));
        if at == 0 {
            bail!("the service left out something the call asked for");
        }
        Ok(unsafe { std::slice::from_raw_parts(at as *const u8, length as usize) })
    }

    /// Text the far side wrote as its own value rather than as a frame.
    fn text(&mut self) -> Result<String> {
        let units = self.i32()?;
        if units < 0 {
            bail!("text of length {units} was read where some was expected");
        }
        let raw = self.take((units as usize + 1) * 2)?;
        while !self.at.is_multiple_of(4) && self.at < self.data.len() {
            self.at += 1;
        }
        let utf16: Vec<u16> = raw[..units as usize * 2].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        Ok(String::from_utf16_lossy(&utf16))
    }

    /// The handle of an object in the answering process.
    pub fn object(&mut self) -> Result<Option<u32>> {
        let raw = self.take(OBJECT_BYTES)?;
        let kind = u32::from_le_bytes(raw[0..4].try_into().expect("four bytes"));
        let handle = u32::from_le_bytes(raw[8..12].try_into().expect("four bytes"));
        Ok((kind == OBJECT).then_some(handle))
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self.at + n;
        if end > self.data.len() {
            bail!("the reply holds {} bytes, {n} more were read at {}", self.data.len(), self.at);
        }
        let out = &self.data[self.at..end];
        self.at = end;
        Ok(out)
    }
}

/// The hardware service serving `interface` as `instance`, or `None` while
/// nothing has registered it.
#[cfg(target_os = "android")]
pub fn find<'a>(binder: &'a crate::driver::Binder, interface: &str, instance: &str) -> Result<Option<crate::driver::Handle<'a>>> {
    use crate::driver::Handle;
    // The directory the phone's hardware services register with, which is
    // a second one beside the directory the rest of the phone uses, and
    // the call that asks it for a service.
    const DIRECTORY: &str = "android.hidl.manager@1.0::IServiceManager";
    const GET: u32 = 1;
    let directory = binder.directory()?;
    let mut call = Message::call(DIRECTORY);
    call.text(interface);
    call.text(instance);
    let reply = match directory.transact(GET, &call) {
        Ok(reply) => reply,
        Err(e) => {
            eprintln!("look up {interface}/{instance} was refused before it ran: {e:#}; {} object structs ({} offsets): {}", call.object_count(), call.address_count(), call.describe());
            return Err(e).with_context(|| format!("look up {interface}/{instance}"));
        }
    };
    let mut read = Answer::new(reply.bytes());
    read.status().with_context(|| format!("look up {interface}/{instance}"))?;
    match read.object().with_context(|| format!("read what the directory answered for {interface}"))? {
        Some(handle) => Ok(Some(Handle::hold(reply.binder(), handle)?)),
        None => Ok(None),
    }
}

/// The name a hardware service gives for the interface it was reached by,
/// which is what a call that changes nothing answers.
#[cfg(target_os = "android")]
pub fn describes(service: &crate::driver::Handle) -> Result<String> {
    // Every hardware service serves this interface besides its own, and a
    // call on it is named as being on it whatever else the service serves.
    const BASE: &str = "android.hidl.base@1.0::IBase";
    const DESCRIBE: u32 = 256_136_003;
    let reply = service.transact(DESCRIBE, &Message::call(BASE)).context("ask the service what it serves")?;
    let mut read = Answer::new(reply.bytes());
    read.status().context("ask the service what it serves")?;
    let frame = read.pointed().context("read the frame of what the service serves")?;
    if frame.len() < FRAME_BYTES {
        bail!("the service answered a frame of {} bytes", frame.len());
    }
    let name = read.pointed().context("read the name of what the service serves")?;
    Ok(String::from_utf8_lossy(name.trim_suffix(&[0])).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Reads the parts of a written call back out of its own memory, the
    /// way the driver does: the values, and each address among them.
    fn written(m: &Message) -> Vec<(u32, u64, Vec<u8>)> {
        m.addresses
            .iter()
            .map(|at| {
                let raw = &m.data[*at as usize..*at as usize + ADDRESS_BYTES];
                let flags = u32::from_le_bytes(raw[4..8].try_into().unwrap());
                let points = u64::from_le_bytes(raw[8..16].try_into().unwrap());
                let length = u64::from_le_bytes(raw[16..24].try_into().unwrap()) as usize;
                let inside = u64::from_le_bytes(raw[24..32].try_into().unwrap());
                // An empty vec or an empty string's child buffer has a
                // null pointer and no bytes. A slice cannot be made from
                // a null pointer even when its length is zero, so what it
                // holds is read as nothing rather than as a slice.
                let bytes = match (points, length) {
                    (0, _) | (_, 0) => Vec::new(),
                    _ => unsafe { std::slice::from_raw_parts(points as *const u8, length) }.to_vec(),
                };
                assert_eq!(u32::from_le_bytes(raw[0..4].try_into().unwrap()), ADDRESS);
                // An address that sits inside another now says where in
                // its parent its pointer is; it is zero only for one that
                // sits inside nothing. The recovery needs that offset to
                // describe a structure's own vecs.
                let within = u64::from_le_bytes(raw[32..40].try_into().unwrap());
                assert!((flags == 0 && within == 0) || flags == INSIDE_ANOTHER, "an address inside another says where in it");
                (flags, inside, bytes)
            })
            .collect()
    }

    #[test]
    fn a_call_opens_with_the_interface_name_and_a_terminator() {
        let m = Message::call("a.b@1.0::IC");
        assert_eq!(&m.data[..11], b"a.b@1.0::IC");
        assert_eq!(m.data.len(), 12, "the name, its terminator, and padding to four");
        assert_eq!(m.data[11], 0);
        assert!(m.addresses.is_empty());
    }

    #[test]
    fn numbers_are_written_where_they_fall() {
        let mut m = Message::call("a.b@1.0::IC");
        m.u32(7);
        m.u64(1 << 40);
        assert_eq!(m.data.len(), 12 + 4 + 8, "a word is not moved to a boundary of its own");
        assert_eq!(u32::from_le_bytes(m.data[12..16].try_into().unwrap()), 7);
        assert_eq!(u64::from_le_bytes(m.data[16..24].try_into().unwrap()), 1 << 40);
    }

    #[test]
    fn bytes_are_written_as_a_frame_and_the_bytes_it_points_at() {
        let mut m = Message::call("a.b@1.0::IC");
        m.bytes(&[1, 2, 3]);
        let parts = written(&m);
        assert_eq!(parts.len(), 2, "the frame, then the bytes");
        assert_eq!(parts[0].0, 0, "the frame points inside nothing");
        assert_eq!(parts[0].2.len(), FRAME_BYTES);
        assert_eq!(u32::from_le_bytes(parts[0].2[8..12].try_into().unwrap()), 3, "how many bytes there are");
        assert_eq!(parts[1].0, INSIDE_ANOTHER, "the bytes sit inside the frame");
        assert_eq!(parts[1].1, 0, "inside the first address of the call");
        assert_eq!(parts[1].2, vec![1, 2, 3]);
        assert_eq!(m.pointed, FRAME_BYTES as u64 + WORD, "both rounded up to a word");
    }

    #[test]
    fn text_counts_its_characters_and_carries_a_terminator() {
        let mut m = Message::call("a.b@1.0::IC");
        m.text("default");
        let parts = written(&m);
        assert_eq!(u32::from_le_bytes(parts[0].2[8..12].try_into().unwrap()), 7, "the terminator is not counted");
        assert_eq!(parts[1].2, b"default\0", "but it is carried");
    }

    #[test]
    fn the_frame_points_at_the_bytes_that_follow_it() {
        let mut m = Message::call("a.b@1.0::IC");
        m.bytes(&[9; 5]);
        let parts = written(&m);
        let in_frame = u64::from_le_bytes(parts[0].2[0..8].try_into().unwrap());
        let raw = &m.data[m.addresses[1] as usize..];
        assert_eq!(in_frame, u64::from_le_bytes(raw[8..16].try_into().unwrap()));
    }

    #[test]
    fn an_empty_vec_writes_a_header_and_a_null_child() {
        let mut m = Message::call("a.b@1.0::IC");
        m.empty_vec();
        let parts = written(&m);
        assert_eq!(m.address_count(), 1, "only the header is named in the offsets");
        assert_eq!(m.object_count(), 2, "the null child object is still among the values");
        assert_eq!(parts.len(), 1, "written() follows the offsets, not the null child");
        assert_eq!(parts[0].2.len(), FRAME_BYTES);
        assert_eq!(&parts[0].2[..12], &[0; 12], "a null pointer and a count of nothing");
        assert_eq!(parts[0].0, 0, "it sits inside nothing");
        let child = m.addresses[0] as usize + ADDRESS_BYTES;
        assert_eq!(u32::from_le_bytes(m.data[child..child + 4].try_into().unwrap()), ADDRESS);
        assert_eq!(u32::from_le_bytes(m.data[child + 4..child + 8].try_into().unwrap()), INSIDE_ANOTHER);
        assert_eq!(u64::from_le_bytes(m.data[child + 8..child + 16].try_into().unwrap()), 0, "a null buffer");
        assert_eq!(u64::from_le_bytes(m.data[child + 16..child + 24].try_into().unwrap()), 0, "no bytes");
    }

    #[test]
    fn an_empty_blob_in_a_parameter_writes_a_null_child() {
        let mut m = Message::call("a.b@1.0::IC");
        m.vec_of(vec![0u8; 32], 32, vec![(16, Vec::new())]);
        assert_eq!(m.address_count(), 2, "the frame and the array");
        assert_eq!(m.object_count(), 3, "plus the parameter's empty blob");
        let child = m.addresses[1] as usize + ADDRESS_BYTES;
        assert_eq!(u32::from_le_bytes(m.data[child + 4..child + 8].try_into().unwrap()), INSIDE_ANOTHER);
        assert_eq!(u64::from_le_bytes(m.data[child + 8..child + 16].try_into().unwrap()), 0, "a null buffer");
        assert_eq!(u64::from_le_bytes(m.data[child + 24..child + 32].try_into().unwrap()), 1, "inside the array");
        assert_eq!(u64::from_le_bytes(m.data[child + 32..child + 40].try_into().unwrap()), 16, "at the blob's pointer");
    }

    #[test]
    fn empty_vecs_inside_a_structure_write_null_children() {
        let mut m = Message::call("a.b@1.0::IC");
        m.structure(vec![0u8; 56], vec![(16, Vec::new()), (40, Vec::new())]);
        assert_eq!(m.address_count(), 1, "only the structure is named");
        assert_eq!(m.object_count(), 3, "the structure and its two empty vecs");
        let first = m.addresses[0] as usize + ADDRESS_BYTES;
        let second = first + ADDRESS_BYTES;
        assert_eq!(u64::from_le_bytes(m.data[first + 32..first + 40].try_into().unwrap()), 16);
        assert_eq!(u64::from_le_bytes(m.data[second + 32..second + 40].try_into().unwrap()), 40);
    }

    #[test]
    fn a_vec_of_structures_puts_each_child_inside_the_array() {
        let mut m = Message::call("a.b@1.0::IC");
        // One 32-byte element whose blob sits at offset 16.
        let element = vec![0u8; 32];
        m.vec_of(element, 32, vec![(16, vec![7, 8, 9])]);
        let parts = written(&m);
        assert_eq!(parts.len(), 3, "the frame, the array, and the blob");
        assert_eq!(parts[1].0, INSIDE_ANOTHER, "the array sits inside the frame");
        assert_eq!(parts[2].0, INSIDE_ANOTHER, "the blob sits inside the array");
        assert_eq!(parts[2].1, 1, "inside the array, the second address");
        assert_eq!(parts[2].2, vec![7, 8, 9]);
        let blob_at = m.addresses[2] as usize;
        assert_eq!(u64::from_le_bytes(m.data[blob_at + 32..blob_at + 40].try_into().unwrap()), 16, "at the blob's pointer inside the element");
    }

    #[test]
    fn a_service_that_refused_the_call_is_an_error() {
        let mut reply = 3i32.to_le_bytes().to_vec();
        reply.extend_from_slice(&(-1i32).to_le_bytes());
        assert!(Answer::new(&reply).status().is_err());
        assert!(Answer::new(&0i32.to_le_bytes()).status().is_ok());
    }

    #[test]
    fn reading_past_the_end_of_a_reply_is_an_error() {
        assert!(Answer::new(&[]).i32().is_err());
        assert!(Answer::new(&[0; 8]).pointed().is_err());
    }

    #[test]
    fn a_truth_value_is_a_byte_padded_to_four() {
        let mut read = Answer::new(&[1, 0, 0, 0, 0, 0, 0, 0, 7, 0, 0, 0]);
        assert!(read.bool().unwrap());
        assert!(!read.bool().unwrap());
        assert_eq!(read.i32().unwrap(), 7, "what follows it starts four bytes on");
        assert!(Answer::new(&[1, 0]).bool().is_err());
    }
}

//! A minimal ZIP archive writer: stored or deflated entries, std only.
//!
//! The retired `.hnmod` bundle used the `zip` crate. An SDK mod may not add a registry
//! dependency (it would have to be pinned with `horizon-launcher native-lock`, which the
//! campaign cannot run here), so this module writes the archive the port needs with nothing
//! but `std`: local file headers, a central directory, the end-of-central-directory record,
//! and ZIP64 records when a file or the archive passes 4 GiB or 65535 entries.
//!
//! Entries are **deflated** (method 8) at the configured compression effort, or **stored**
//! (method 0) at level 0 and for the small in-memory entries the port keeps readable without
//! a decoder (its manifest). The deflate here is the port's own: fixed-Huffman LZ77 over a
//! 32 KiB window, one block per input chunk, with a stored block whenever the fixed
//! encoding would be larger - so incompressible data never grows and every reader accepts
//! the archive. A minimal inflater reads the port's own entries back.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Signature of a local file header.
const LOCAL_HEADER: u32 = 0x0403_4b50;
/// Signature of a central-directory entry.
const CENTRAL_HEADER: u32 = 0x0201_4b50;
/// Signature of the end-of-central-directory record.
const END_OF_CENTRAL: u32 = 0x0605_4b50;
/// Signature of the ZIP64 end-of-central-directory record.
const ZIP64_END_OF_CENTRAL: u32 = 0x0606_4b50;
/// Signature of the ZIP64 end-of-central-directory locator.
const ZIP64_LOCATOR: u32 = 0x0706_4b50;
/// The ZIP64 extended-information extra field.
const ZIP64_EXTRA: u16 = 0x0001;
/// General-purpose flag: the name is UTF-8 (`EFS`, bit 11).
const FLAG_UTF8: u16 = 0x0800;
/// Stored: no compression.
const METHOD_STORED: u16 = 0;
/// Deflated: the fixed-Huffman LZ77 stream [`Deflater`] writes.
const METHOD_DEFLATED: u16 = 8;
/// The entry's CRC and sizes follow the data instead of the local header (bit 3), which is
/// what makes a one-pass copy of a file that is still being written sound.
const FLAG_DATA_DESCRIPTOR: u16 = 0x0008;
/// The data descriptor's signature.
const DATA_DESCRIPTOR: u32 = 0x0807_4b50;
/// 1980-01-01, the DOS epoch: the oldest date a ZIP field can carry.
const DOS_DATE_1980: u16 = 0x0021;
/// The largest size or offset a 32-bit field holds.
const MAX_32: u64 = 0xFFFF_FFFF;
/// The largest entry count a 16-bit field holds.
const MAX_16: u16 = 0xFFFF;

/// One entry, as the central directory needs it.
struct Entry {
    name: String,
    crc: u32,
    /// Uncompressed length.
    bytes: u64,
    /// Bytes actually written for the entry.
    compressed: u64,
    method: u16,
    offset: u64,
}

/// A ZIP archive builder over a seekable writer.
pub struct ZipWriter<W: Write + Seek> {
    out: W,
    entries: Vec<Entry>,
    offset: u64,
    /// The LZ search depth for entries added now; `None` writes stored entries.
    effort: Option<u32>,
    /// Write ZIP64 records regardless of size, so the path a >4 GiB world takes is testable.
    force_zip64: bool,
}

impl<W: Write + Seek> ZipWriter<W> {
    /// Start an archive at the writer's current position.
    pub fn new(out: W) -> Self {
        Self {
            out,
            entries: Vec::new(),
            offset: 0,
            effort: None,
            force_zip64: false,
        }
    }

    /// Set the LZ search depth for the entries added after this call: `Some(depth)` writes
    /// deflated entries, `None` writes stored ones. The default is stored.
    pub fn set_compression(&mut self, effort: Option<u32>) {
        self.effort = effort;
    }

    /// Ask for ZIP64 records even when every field would fit in 32 bits (tests only).
    #[cfg(test)]
    pub fn force_zip64(&mut self) {
        self.force_zip64 = true;
    }

    /// Add the file at `path` as the entry `name`, deflated at the current effort or stored.
    ///
    /// The file is copied in **one** pass and its CRC and sizes travel in a data descriptor
    /// after it (flag bit 3), so a file that changes between a checksum pass and a copy pass
    /// cannot put a wrong CRC in the header: the archive always matches the bytes it holds.
    /// (0.2.0 read the file twice and a save or a chunk write in between produced an entry
    /// whose CRC failed on read-back.)
    ///
    /// # Errors
    ///
    /// The file could not be read, or the writer failed.
    pub fn add_file(&mut self, name: &str, path: &Path) -> io::Result<()> {
        match self.effort {
            None => {
                let local_offset = self.begin_entry(name, METHOD_STORED)?;
                let (crc, bytes) = self.copy_computing(path)?;
                self.end_entry(name, local_offset, crc, bytes, bytes, METHOD_STORED)
            }
            Some(effort) => {
                let local_offset = self.begin_entry(name, METHOD_DEFLATED)?;
                let (crc, bytes, compressed) = self.copy_deflating(path, effort)?;
                self.end_entry(name, local_offset, crc, bytes, compressed, METHOD_DEFLATED)
            }
        }
    }

    /// Add a byte slice as the entry `name`, deflated at the current effort or stored.
    ///
    /// # Errors
    ///
    /// The entry name is too long, or the writer failed.
    pub fn add_bytes(&mut self, name: &str, bytes: &[u8]) -> io::Result<()> {
        let crc = crc_update(0xFFFF_FFFF, bytes) ^ 0xFFFF_FFFF;
        match self.effort {
            None => {
                let local_offset = self.begin_entry(name, METHOD_STORED)?;
                self.write(bytes)?;
                self.end_entry(
                    name,
                    local_offset,
                    crc,
                    bytes.len() as u64,
                    bytes.len() as u64,
                    METHOD_STORED,
                )
            }
            Some(effort) => {
                let local_offset = self.begin_entry(name, METHOD_DEFLATED)?;
                let mut deflater = Deflater::new(effort);
                let mut encoded = Vec::new();
                for chunk in bytes.chunks(DEFLATE_CHUNK) {
                    deflater.push(chunk, &mut encoded);
                }
                deflater.finish(&mut encoded);
                let compressed = encoded.len() as u64;
                self.write(&encoded)?;
                self.end_entry(
                    name,
                    local_offset,
                    crc,
                    bytes.len() as u64,
                    compressed,
                    METHOD_DEFLATED,
                )
            }
        }
    }

    /// Write the local header for `name` and return its offset.
    fn begin_entry(&mut self, name: &str, method: u16) -> io::Result<u64> {
        let name_len = u16::try_from(name.len()).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "the entry name is too long")
        })?;
        let force = self.force_zip64;
        let local_offset = self.offset;
        let mut header = Vec::with_capacity(30 + name.len());
        put_u32(&mut header, LOCAL_HEADER);
        put_u16(&mut header, if force { 45 } else { 20 });
        put_u16(&mut header, FLAG_UTF8 | FLAG_DATA_DESCRIPTOR);
        put_u16(&mut header, method);
        put_u16(&mut header, 0);
        put_u16(&mut header, DOS_DATE_1980);
        put_u32(&mut header, 0);
        let placeholder = if force { MAX_32 as u32 } else { 0 };
        put_u32(&mut header, placeholder);
        put_u32(&mut header, placeholder);
        put_u16(&mut header, name_len);
        put_u16(&mut header, 0);
        header.extend_from_slice(name.as_bytes());
        self.write(&header)?;
        Ok(local_offset)
    }

    /// Write the data descriptor for the entry that started at `local_offset`.
    fn end_entry(
        &mut self,
        name: &str,
        local_offset: u64,
        crc: u32,
        bytes: u64,
        compressed: u64,
        method: u16,
    ) -> io::Result<()> {
        let zip64 = self.force_zip64 || bytes >= MAX_32 || compressed >= MAX_32;
        let mut descriptor = Vec::with_capacity(24);
        put_u32(&mut descriptor, DATA_DESCRIPTOR);
        put_u32(&mut descriptor, crc);
        if zip64 {
            put_u64(&mut descriptor, compressed);
            put_u64(&mut descriptor, bytes);
        } else {
            put_u32(&mut descriptor, compressed as u32);
            put_u32(&mut descriptor, bytes as u32);
        }
        self.write(&descriptor)?;
        self.entries.push(Entry {
            name: name.to_owned(),
            crc,
            bytes,
            compressed,
            method,
            offset: local_offset,
        });
        Ok(())
    }

    /// Write the central directory and the end record, and return the writer.
    ///
    /// # Errors
    ///
    /// The writer failed.
    pub fn finish(mut self) -> io::Result<W> {
        let cd_offset = self.offset;
        for index in 0..self.entries.len() {
            let entry = &self.entries[index];
            let name = entry.name.clone();
            let name_len = name.len() as u16;
            let zip64 = self.force_zip64
                || entry.bytes >= MAX_32
                || entry.compressed >= MAX_32
                || entry.offset >= MAX_32;
            let mut record = Vec::with_capacity(46 + name.len() + 28);
            put_u32(&mut record, CENTRAL_HEADER);
            put_u16(&mut record, 20);
            put_u16(&mut record, if zip64 { 45 } else { 20 });
            put_u16(&mut record, FLAG_UTF8);
            put_u16(&mut record, entry.method);
            put_u16(&mut record, 0);
            put_u16(&mut record, DOS_DATE_1980);
            put_u32(&mut record, entry.crc);
            let compressed = if zip64 {
                MAX_32 as u32
            } else {
                entry.compressed as u32
            };
            let uncompressed = if zip64 {
                MAX_32 as u32
            } else {
                entry.bytes as u32
            };
            put_u32(&mut record, compressed);
            put_u32(&mut record, uncompressed);
            put_u16(&mut record, name_len);
            put_u16(&mut record, if zip64 { 28 } else { 0 });
            put_u16(&mut record, 0);
            put_u16(&mut record, 0);
            put_u16(&mut record, 0);
            put_u32(&mut record, 0);
            put_u32(
                &mut record,
                if zip64 {
                    MAX_32 as u32
                } else {
                    entry.offset as u32
                },
            );
            record.extend_from_slice(name.as_bytes());
            if zip64 {
                put_u16(&mut record, ZIP64_EXTRA);
                put_u16(&mut record, 24);
                put_u64(&mut record, entry.bytes);
                put_u64(&mut record, entry.compressed);
                put_u64(&mut record, entry.offset);
            }
            self.write(&record)?;
        }
        let cd_size = self.offset - cd_offset;
        let count = u64::try_from(self.entries.len()).unwrap_or(u64::MAX);
        let needs_zip64 = self.force_zip64
            || count > u64::from(MAX_16)
            || cd_offset >= MAX_32
            || cd_size >= MAX_32;

        if needs_zip64 {
            let zip64_end = self.offset;
            let mut record = Vec::with_capacity(56);
            put_u32(&mut record, ZIP64_END_OF_CENTRAL);
            put_u64(&mut record, 44);
            put_u16(&mut record, 45);
            put_u16(&mut record, 45);
            put_u32(&mut record, 0);
            put_u32(&mut record, 0);
            put_u64(&mut record, count);
            put_u64(&mut record, count);
            put_u64(&mut record, cd_size);
            put_u64(&mut record, cd_offset);
            self.write(&record)?;

            let mut locator = Vec::with_capacity(20);
            put_u32(&mut locator, ZIP64_LOCATOR);
            put_u32(&mut locator, 0);
            put_u64(&mut locator, zip64_end);
            put_u32(&mut locator, 1);
            self.write(&locator)?;
        }

        let mut end = Vec::with_capacity(22);
        put_u32(&mut end, END_OF_CENTRAL);
        put_u16(&mut end, 0);
        put_u16(&mut end, 0);
        put_u16(&mut end, if needs_zip64 { MAX_16 } else { count as u16 });
        put_u16(&mut end, if needs_zip64 { MAX_16 } else { count as u16 });
        put_u32(
            &mut end,
            if needs_zip64 {
                MAX_32 as u32
            } else {
                cd_size as u32
            },
        );
        put_u32(
            &mut end,
            if needs_zip64 {
                MAX_32 as u32
            } else {
                cd_offset as u32
            },
        );
        put_u16(&mut end, 0);
        self.write(&end)?;
        self.out.flush()?;
        Ok(self.out)
    }

    /// Write bytes and count them.
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.out.write_all(bytes)?;
        self.offset += bytes.len() as u64;
        Ok(())
    }

    /// Copy `path` after the writer in one pass, returning its CRC-32 and length. A file that
    /// grows is copied to its end; one that shrinks cannot make the header lie, because the
    /// header carries no size.
    fn copy_computing(&mut self, path: &Path) -> io::Result<(u32, u64)> {
        let mut source = File::open(path)?;
        let mut buffer = [0u8; 64 * 1024];
        let mut crc = 0xFFFF_FFFFu32;
        let mut bytes = 0u64;
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            crc = crc_update(crc, &buffer[..read]);
            bytes += read as u64;
            self.write(&buffer[..read])?;
        }
        Ok((crc ^ 0xFFFF_FFFF, bytes))
    }

    /// Copy `path` through the deflater, returning its CRC-32, its uncompressed length and the
    /// bytes written.
    fn copy_deflating(&mut self, path: &Path, effort: u32) -> io::Result<(u32, u64, u64)> {
        let mut source = File::open(path)?;
        let mut deflater = Deflater::new(effort);
        let mut buffer = [0u8; DEFLATE_CHUNK];
        let mut crc = 0xFFFF_FFFFu32;
        let mut bytes = 0u64;
        let start = self.offset;
        loop {
            let read = source.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            crc = crc_update(crc, &buffer[..read]);
            bytes += read as u64;
            let mut encoded = Vec::new();
            deflater.push(&buffer[..read], &mut encoded);
            self.write(&encoded)?;
        }
        let mut tail = Vec::new();
        deflater.finish(&mut tail);
        self.write(&tail)?;
        Ok((crc ^ 0xFFFF_FFFF, bytes, self.offset - start))
    }
}

/// The most input one deflate block carries (a stored block holds at most 65535 bytes).
const DEFLATE_CHUNK: usize = 32 * 1024;
/// The LZ77 window deflate may reference.
const DEFLATE_WINDOW: usize = 32 * 1024;
/// The longest match deflate encodes.
const DEFLATE_MAX_MATCH: usize = 258;
/// The shortest match worth encoding (a shorter one costs more than its literals).
const DEFLATE_MIN_MATCH: usize = 3;
/// Bits of the three-byte match hash.
const HASH_BITS: u32 = 15;
/// Slots in the match hash table.
const HASH_SIZE: usize = 1 << HASH_BITS;

/// The length codes 257..=285: their base length and extra-bit count.
const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
/// The distance codes 0..=29: their base distance and extra-bit count.
const DISTANCE_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DISTANCE_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// A deflate stream writer: fixed-Huffman LZ77 with a 32 KiB window, one block per chunk.
///
/// Every chunk becomes one block. A fixed-Huffman block is used when it is smaller than the
/// chunk, and a stored block otherwise, so incompressible input never grows by more than the
/// five bytes a stored block adds. Chunks stay independent blocks but share the window, so a
/// match may cross a block boundary (which deflate allows: the window is the stream's history,
/// not the block's).
struct Deflater {
    /// The last (at most) 32 KiB of input, the match history for the next chunk.
    window: Vec<u8>,
    /// Hash-chain search depth.
    effort: u32,
    /// The bit state carried across blocks: deflate blocks are bit-contiguous, so only a
    /// stored block (and the end of the stream) may pad to a byte boundary.
    bits: BitWriter,
}

impl Deflater {
    fn new(effort: u32) -> Self {
        Self {
            window: Vec::new(),
            effort: effort.max(1),
            bits: BitWriter::default(),
        }
    }

    /// Compress one chunk (at most [`DEFLATE_CHUNK`] bytes), appending the encoded block.
    fn push(&mut self, chunk: &[u8], out: &mut Vec<u8>) {
        let history = self.window.len();
        let mut data = Vec::with_capacity(history + chunk.len());
        data.extend_from_slice(&self.window);
        data.extend_from_slice(chunk);

        // Encode the fixed-Huffman block on a copy of the bit state first: it is kept when
        // it is smaller than a stored block would be, and dropped otherwise.
        let mut trial = self.bits;
        let mut encoded = Vec::new();
        trial.put(0, 1, &mut encoded); // BFINAL: the empty block at finish ends the stream
        trial.put(1, 2, &mut encoded); // BTYPE: fixed Huffman
        self.encode(&data, history, &mut trial, &mut encoded);
        put_literal(&mut trial, 256, &mut encoded); // end of block
        let fixed_len = encoded.len() + usize::from(trial.count > 0);

        if fixed_len < chunk.len() + 5 {
            out.extend_from_slice(&encoded);
            self.bits = trial;
        } else {
            // Incompressible: a stored block carries the bytes with five bytes of overhead.
            self.bits.put(0, 1, out);
            self.bits.put(0, 2, out);
            self.bits.flush(out); // a stored block starts on a byte boundary
            let len = chunk.len() as u16;
            out.extend_from_slice(&len.to_le_bytes());
            out.extend_from_slice(&(!len).to_le_bytes());
            out.extend_from_slice(chunk);
        }

        let keep = data.len().min(DEFLATE_WINDOW);
        self.window.clear();
        self.window.extend_from_slice(&data[data.len() - keep..]);
    }

    /// End the stream with an empty final block.
    fn finish(&mut self, out: &mut Vec<u8>) {
        self.bits.put(1, 1, out); // BFINAL
        self.bits.put(1, 2, out); // fixed Huffman
        put_literal(&mut self.bits, 256, out); // end of block
        self.bits.flush(out);
        self.window.clear();
    }

    /// Encode `data[start..]` as LZ77 tokens, matching back into `data[..pos]`.
    fn encode(&self, data: &[u8], start: usize, bits: &mut BitWriter, out: &mut Vec<u8>) {
        let mut head = vec![usize::MAX; HASH_SIZE];
        let mut prev = vec![usize::MAX; data.len()];
        for pos in 0..start {
            insert(data, pos, &mut head, &mut prev);
        }
        let mut pos = start;
        while pos < data.len() {
            let (length, distance) = self.longest_match(data, pos, &head, &prev);
            if length >= DEFLATE_MIN_MATCH {
                let (symbol, extra, value) = length_code(length);
                put_literal(bits, symbol, out);
                if extra > 0 {
                    bits.put(u32::from(value), u32::from(extra), out);
                }
                let (code, extra, value) = distance_code(distance);
                bits.put(u32::from(reverse_bits(u16::from(code), 5)), 5, out);
                if extra > 0 {
                    bits.put(u32::from(value), u32::from(extra), out);
                }
                for step in 0..length {
                    insert(data, pos + step, &mut head, &mut prev);
                }
                pos += length;
            } else {
                put_literal(bits, u16::from(data[pos]), out);
                insert(data, pos, &mut head, &mut prev);
                pos += 1;
            }
        }
    }

    /// The longest match for `data[pos..]` among the hashed earlier positions, and its distance.
    fn longest_match(
        &self,
        data: &[u8],
        pos: usize,
        head: &[usize],
        prev: &[usize],
    ) -> (usize, usize) {
        if pos + DEFLATE_MIN_MATCH > data.len() {
            return (0, 0);
        }
        let limit = (data.len() - pos).min(DEFLATE_MAX_MATCH);
        let mut best = 0;
        let mut best_distance = 0;
        let mut candidate = head[hash(data, pos)];
        let mut budget = self.effort;
        while candidate != usize::MAX && budget > 0 {
            budget -= 1;
            let distance = pos - candidate;
            if distance > DEFLATE_WINDOW {
                break; // chains run oldest-last, so nothing further can fit the window
            }
            let mut length = 0;
            while length < limit && data[candidate + length] == data[pos + length] {
                length += 1;
            }
            if length > best {
                best = length;
                best_distance = distance;
                if best == limit {
                    break;
                }
            }
            candidate = prev[candidate];
        }
        (best, best_distance)
    }
}

/// Hash the three bytes at `pos`.
fn hash(data: &[u8], pos: usize) -> usize {
    let a = usize::from(data[pos]);
    let b = usize::from(data[pos + 1]);
    let c = usize::from(data[pos + 2]);
    ((a << 10) ^ (b << 5) ^ c) & (HASH_SIZE - 1)
}

/// Put `pos` at the head of its hash chain.
fn insert(data: &[u8], pos: usize, head: &mut [usize], prev: &mut [usize]) {
    if pos + DEFLATE_MIN_MATCH > data.len() {
        return;
    }
    let slot = hash(data, pos);
    prev[pos] = head[slot];
    head[slot] = pos;
}

/// The length symbol for a match: `(symbol, extra bits, extra value)`.
fn length_code(length: usize) -> (u16, u8, u16) {
    for index in (0..LENGTH_BASE.len()).rev() {
        let base = usize::from(LENGTH_BASE[index]);
        if length >= base {
            return (
                257 + index as u16,
                LENGTH_EXTRA[index],
                (length - base) as u16,
            );
        }
    }
    unreachable!("a match is at least {DEFLATE_MIN_MATCH} bytes")
}

/// The distance code for a match: `(code, extra bits, extra value)`.
fn distance_code(distance: usize) -> (u8, u8, u16) {
    for index in (0..DISTANCE_BASE.len()).rev() {
        let base = usize::from(DISTANCE_BASE[index]);
        if distance >= base {
            return (index as u8, DISTANCE_EXTRA[index], (distance - base) as u16);
        }
    }
    unreachable!("a distance is at least one byte")
}

/// The fixed-Huffman code for a literal/length symbol: `(code, bit length)`.
fn fixed_code(symbol: u16) -> (u16, u8) {
    match symbol {
        0..=143 => (0x30 + symbol, 8),
        144..=255 => (0x190 + (symbol - 144), 9),
        256..=279 => (symbol - 256, 7),
        280..=287 => (0xC0 + (symbol - 280), 8),
        _ => unreachable!("a fixed-Huffman symbol above 287"),
    }
}

/// Write a literal/length symbol in the fixed Huffman code.
fn put_literal(bits: &mut BitWriter, symbol: u16, out: &mut Vec<u8>) {
    let (code, length) = fixed_code(symbol);
    bits.put(
        u32::from(reverse_bits(code, length)),
        u32::from(length),
        out,
    );
}

/// Reverse the low `length` bits of `code` (Huffman codes go out most significant bit first).
fn reverse_bits(code: u16, length: u8) -> u16 {
    let mut out = 0;
    for index in 0..length {
        out = (out << 1) | ((code >> index) & 1);
    }
    out
}

/// Packs bits least significant first, the order a deflate stream reads them.
#[derive(Default, Clone, Copy)]
struct BitWriter {
    bits: u64,
    count: u32,
}

impl BitWriter {
    fn put(&mut self, value: u32, count: u32, out: &mut Vec<u8>) {
        self.bits |= u64::from(value) << self.count;
        self.count += count;
        while self.count >= 8 {
            out.push((self.bits & 0xFF) as u8);
            self.bits >>= 8;
            self.count -= 8;
        }
    }

    fn flush(&mut self, out: &mut Vec<u8>) {
        if self.count > 0 {
            out.push((self.bits & 0xFF) as u8);
            self.bits = 0;
            self.count = 0;
        }
    }
}

/// Reads bits least significant first, as a deflate stream stores them.
struct BitReader<'a> {
    data: &'a [u8],
    at: usize,
    bits: u64,
    count: u32,
}

impl BitReader<'_> {
    fn get(&mut self, count: u32) -> io::Result<u32> {
        while self.count < count {
            let byte = *self
                .data
                .get(self.at)
                .ok_or_else(|| invalid("the deflate stream ends early"))?;
            self.at += 1;
            self.bits |= u64::from(byte) << self.count;
            self.count += 8;
        }
        let mask = if count >= 32 {
            u64::from(u32::MAX)
        } else {
            (1u64 << count) - 1
        };
        let value = (self.bits & mask) as u32;
        self.bits >>= count;
        self.count -= count;
        Ok(value)
    }

    /// Drop the partial byte, as a stored block needs.
    fn align(&mut self) {
        let drop = self.count % 8;
        self.bits >>= drop;
        self.count -= drop;
    }
}

/// Inflate one stream this port wrote, checking its length against the directory record.
fn inflate(input: &[u8], expected: u64) -> io::Result<Vec<u8>> {
    let mut reader = BitReader {
        data: input,
        at: 0,
        bits: 0,
        count: 0,
    };
    let mut out = Vec::new();
    loop {
        let last = reader.get(1)? == 1;
        match reader.get(2)? {
            0 => stored_block(&mut reader, &mut out)?,
            1 => fixed_block(&mut reader, &mut out)?,
            2 => {
                return Err(invalid(
                    "a dynamic-Huffman deflate block is not written by this port",
                ));
            }
            _ => return Err(invalid("a reserved deflate block type")),
        }
        if last {
            break;
        }
    }
    if out.len() as u64 != expected {
        return Err(invalid(
            "the deflate stream's length does not match its directory record",
        ));
    }
    Ok(out)
}

/// Copy an uncompressed (stored) block.
fn stored_block(reader: &mut BitReader, out: &mut Vec<u8>) -> io::Result<()> {
    reader.align();
    let len = reader.get(16)? as u16;
    let nlen = reader.get(16)? as u16;
    if len != !nlen {
        return Err(invalid("a stored block's length check failed"));
    }
    for _ in 0..len {
        out.push(reader.get(8)? as u8);
    }
    Ok(())
}

/// Decode one fixed-Huffman block.
fn fixed_block(reader: &mut BitReader, out: &mut Vec<u8>) -> io::Result<()> {
    loop {
        let symbol = decode_fixed(reader)?;
        match symbol {
            0..=255 => out.push(symbol as u8),
            256 => return Ok(()),
            257..=285 => {
                let index = usize::from(symbol - 257);
                let length = usize::from(LENGTH_BASE[index])
                    + reader.get(u32::from(LENGTH_EXTRA[index]))? as usize;
                let code = reverse_bits(reader.get(5)? as u16, 5) as usize;
                if code >= DISTANCE_BASE.len() {
                    return Err(invalid("a deflate distance code out of range"));
                }
                let distance = usize::from(DISTANCE_BASE[code])
                    + reader.get(u32::from(DISTANCE_EXTRA[code]))? as usize;
                if distance > out.len() {
                    return Err(invalid("a deflate match before the start of the output"));
                }
                for _ in 0..length {
                    let byte = out[out.len() - distance];
                    out.push(byte);
                }
            }
            _ => return Err(invalid("a deflate length symbol that is never used")),
        }
    }
}

/// Decode one literal/length symbol from the fixed Huffman table.
fn decode_fixed(reader: &mut BitReader) -> io::Result<u16> {
    let raw7 = reader.get(7)? as u16;
    let prefix = reverse_bits(raw7, 7);
    if prefix <= 0x17 {
        return Ok(256 + prefix);
    }
    let raw8 = raw7 | ((reader.get(1)? as u16) << 7);
    let prefix = reverse_bits(raw8, 8);
    if (0x30..=0xBF).contains(&prefix) {
        return Ok(prefix - 0x30);
    }
    if (0xC0..=0xC7).contains(&prefix) {
        return Ok(280 + prefix - 0xC0);
    }
    let raw9 = raw8 | ((reader.get(1)? as u16) << 8);
    let prefix = reverse_bits(raw9, 9);
    if (0x190..=0x1FF).contains(&prefix) {
        return Ok(144 + prefix - 0x190);
    }
    Err(invalid(
        "a fixed-Huffman code that the table does not define",
    ))
}

/// The CRC-32 table (polynomial 0xEDB88320, the ZIP/Gzip one).
const CRC_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut index = 0;
    while index < 256 {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < 8 {
            value = if value & 1 == 1 {
                (value >> 1) ^ 0xEDB8_8320
            } else {
                value >> 1
            };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
};

/// Fold one buffer into a running CRC-32 (the caller seeds and finishes it).
fn crc_update(crc: u32, bytes: &[u8]) -> u32 {
    let mut value = crc;
    for byte in bytes {
        value = CRC_TABLE[((value ^ u32::from(*byte)) & 0xFF) as usize] ^ (value >> 8);
    }
    value
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// The largest entry [`read_entry`] loads. Only the manifest is read in production; this bounds
/// a hostile archive rather than a real one.
const MAX_ENTRY_READ: u64 = 1 << 20;

/// The most central-directory records a reader indexes.
const MAX_RECORDS: u64 = 1_000_000;

/// The most bytes of central directory a reader loads.
const MAX_CENTRAL: u64 = 64 * 1024 * 1024;

/// One central-directory record, with the local header located but not yet parsed.
struct Record {
    name: String,
    local: u64,
    /// Compressed size (the bytes on disk).
    bytes: u64,
    /// Uncompressed size.
    uncompressed: u64,
    method: u16,
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn u16_at(bytes: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([bytes[at], bytes[at + 1]])
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

/// The values a ZIP64 extra field carries, in the order the 0xFFFFFFFF placeholders named them.
fn zip64_values(extra: &[u8]) -> Vec<u64> {
    let mut at = 0;
    while at + 4 <= extra.len() {
        let id = u16_at(extra, at);
        let len = usize::from(u16_at(extra, at + 2));
        if at + 4 + len > extra.len() {
            return Vec::new();
        }
        if id == ZIP64_EXTRA {
            let fields = &extra[at + 4..at + 4 + len];
            return (0..fields.len() / 8)
                .filter(|index| (index + 1) * 8 <= fields.len())
                .map(|index| u64_at(fields, index * 8))
                .collect();
        }
        at += 4 + len;
    }
    Vec::new()
}

/// Index an archive's central directory.
fn records(file: &mut File) -> io::Result<Vec<Record>> {
    let len = file.seek(SeekFrom::End(0))?;
    if len < 22 {
        return Err(invalid("no end-of-central-directory record"));
    }
    let window = len.min(22 + u64::from(MAX_16));
    let start = len - window;
    let mut tail = vec![0u8; window as usize];
    file.seek(SeekFrom::Start(start))?;
    file.read_exact(&mut tail)?;
    let eocd = (0..=tail.len() - 22)
        .rev()
        .find(|at| u32_at(&tail, *at) == END_OF_CENTRAL)
        .ok_or_else(|| invalid("no end-of-central-directory record"))?;
    let mut count = u64::from(u16_at(&tail, eocd + 10));
    let mut cd_size = u64::from(u32_at(&tail, eocd + 12));
    let mut cd_offset = u64::from(u32_at(&tail, eocd + 16));
    if count == u64::from(MAX_16) || cd_size == MAX_32 || cd_offset == MAX_32 {
        if eocd < 20 || u32_at(&tail, eocd - 20) != ZIP64_LOCATOR {
            return Err(invalid("no ZIP64 end-of-central-directory locator"));
        }
        let zip64 = u64_at(&tail, eocd - 12);
        if zip64 + 56 > len {
            return Err(invalid("ZIP64 end record outside the file"));
        }
        let mut end = [0u8; 56];
        file.seek(SeekFrom::Start(zip64))?;
        file.read_exact(&mut end)?;
        if u32_at(&end, 0) != ZIP64_END_OF_CENTRAL {
            return Err(invalid("not a ZIP64 end-of-central-directory record"));
        }
        count = u64_at(&end, 32);
        cd_size = u64_at(&end, 40);
        cd_offset = u64_at(&end, 48);
    }
    if count > MAX_RECORDS || cd_size > MAX_CENTRAL || cd_offset.saturating_add(cd_size) > len {
        return Err(invalid("central directory does not fit the file"));
    }
    let mut central = vec![0u8; cd_size as usize];
    file.seek(SeekFrom::Start(cd_offset))?;
    file.read_exact(&mut central)?;
    let mut at = 0usize;
    let mut out = Vec::with_capacity(count as usize);
    for _ in 0..count {
        if at + 46 > central.len() || u32_at(&central, at) != CENTRAL_HEADER {
            return Err(invalid("truncated or malformed central directory"));
        }
        let method = u16_at(&central, at + 10);
        let compressed = u64::from(u32_at(&central, at + 20));
        let uncompressed = u64::from(u32_at(&central, at + 24));
        let name_len = usize::from(u16_at(&central, at + 28));
        let extra_len = usize::from(u16_at(&central, at + 30));
        let comment_len = usize::from(u16_at(&central, at + 32));
        let local = u64::from(u32_at(&central, at + 42));
        let end = at + 46 + name_len + extra_len + comment_len;
        if end > central.len() {
            return Err(invalid("central-directory record overruns itself"));
        }
        let name = String::from_utf8(central[at + 46..at + 46 + name_len].to_vec())
            .map_err(|_| invalid("an entry name is not UTF-8"))?;
        let extra = &central[at + 46 + name_len..at + 46 + name_len + extra_len];
        let mut values = zip64_values(extra).into_iter();
        let mut take = |field: u64| -> io::Result<u64> {
            if field == MAX_32 {
                values
                    .next()
                    .ok_or_else(|| invalid("a ZIP64 field is missing"))
            } else {
                Ok(field)
            }
        };
        let uncompressed = take(uncompressed)?;
        let bytes = take(compressed)?;
        let local = take(local)?;
        out.push(Record {
            name,
            local,
            bytes,
            uncompressed,
            method,
        });
        at = end;
    }
    Ok(out)
}

/// Read one entry from the archive at `path`, or `None` when it has no such entry (or the
/// entry is compressed with a method this reader cannot decode).
///
/// # Errors
///
/// The file cannot be read, or is not a ZIP archive this reader understands.
pub fn read_entry(path: &Path, wanted: &str) -> io::Result<Option<Vec<u8>>> {
    read_entry_capped(path, wanted, MAX_ENTRY_READ)
}

/// Read any entry without the small `read_entry` cap, for a merge that must copy a whole
/// world's files. The archive is one this port wrote, so its entries are stored or deflated.
///
/// # Errors
///
/// The file cannot be read, or is not a ZIP archive this reader understands.
pub fn read_entry_all(path: &Path, wanted: &str) -> io::Result<Option<Vec<u8>>> {
    read_entry_capped(path, wanted, u64::MAX)
}

/// Read one entry, refusing one whose uncompressed length is larger than `max`.
fn read_entry_capped(path: &Path, wanted: &str, max: u64) -> io::Result<Option<Vec<u8>>> {
    let mut file = File::open(path)?;
    let index = records(&mut file)?;
    let Some(record) = index.iter().find(|record| record.name == wanted) else {
        return Ok(None);
    };
    if record.uncompressed > max {
        return Ok(None);
    }
    let mut header = [0u8; 30];
    file.seek(SeekFrom::Start(record.local))?;
    file.read_exact(&mut header)?;
    if u32_at(&header, 0) != LOCAL_HEADER {
        return Err(invalid("the local header is not where the directory says"));
    }
    let name_len = u64::from(u16_at(&header, 26));
    let extra_len = u64::from(u16_at(&header, 28));
    let data = record.local + 30 + name_len + extra_len;
    let mut bytes = vec![0u8; record.bytes as usize];
    file.seek(SeekFrom::Start(data))?;
    file.read_exact(&mut bytes)?;
    match record.method {
        METHOD_STORED => Ok(Some(bytes)),
        METHOD_DEFLATED => Ok(Some(inflate(&bytes, record.uncompressed)?)),
        _ => Ok(None),
    }
}

/// The entry names of the archive at `path`, from its central directory.
///
/// # Errors
///
/// The file cannot be read, or is not a ZIP archive this reader understands.
pub fn entry_names(path: &Path) -> io::Result<Vec<String>> {
    let mut file = File::open(path)?;
    Ok(records(&mut file)?
        .into_iter()
        .map(|record| record.name)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// A scratch directory that removes itself.
    struct Scratch(std::path::PathBuf);

    impl Scratch {
        fn new(tag: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let dir = std::env::temp_dir().join(format!(
                "simplebackups-zip-{tag}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Self(dir)
        }

        fn file(&self, name: &str, bytes: &[u8]) -> std::path::PathBuf {
            let path = self.0.join(name);
            std::fs::write(&path, bytes).expect("scratch file");
            path
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// What an independent reader recovers from an archive.
    #[derive(Debug, PartialEq, Eq)]
    struct ReadEntry {
        name: String,
        crc: u32,
        bytes: Vec<u8>,
    }

    fn u16_at(bytes: &[u8], at: usize) -> u16 {
        u16::from_le_bytes([bytes[at], bytes[at + 1]])
    }

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
    }

    fn u64_at(bytes: &[u8], at: usize) -> u64 {
        let mut word = [0u8; 8];
        word.copy_from_slice(&bytes[at..at + 8]);
        u64::from_le_bytes(word)
    }

    /// The 8-byte values a ZIP64 extra field carries, in the order the 0xFFFFFFFF placeholders
    /// named them: uncompressed size, compressed size, local-header offset.
    fn zip64_fields(extra: &[u8]) -> Vec<u64> {
        let mut at = 0;
        while at + 4 <= extra.len() {
            let id = u16::from_le_bytes([extra[at], extra[at + 1]]);
            let len = usize::from(u16::from_le_bytes([extra[at + 2], extra[at + 3]]));
            if id == ZIP64_EXTRA {
                let fields = &extra[at + 4..at + 4 + len];
                assert!(fields.len().is_multiple_of(8), "whole 8-byte values");
                return (0..fields.len() / 8)
                    .map(|index| u64_at(fields, index * 8))
                    .collect();
            }
            at += 4 + len;
        }
        Vec::new()
    }

    /// Walk an archive the way a reader does: end record, central directory, local headers.
    fn read_archive(bytes: &[u8]) -> Vec<ReadEntry> {
        let eocd = (0..=bytes.len().saturating_sub(22))
            .rev()
            .find(|at| u32_at(bytes, *at) == END_OF_CENTRAL)
            .expect("an end-of-central-directory record");
        let mut count = usize::from(u16_at(bytes, eocd + 10));
        let mut cd_offset = u64::from(u32_at(bytes, eocd + 16));
        let cd_size = u64::from(u32_at(bytes, eocd + 12));
        if count == usize::from(MAX_16) || cd_offset == MAX_32 || cd_size == MAX_32 {
            let locator = eocd - 20;
            assert_eq!(
                u32_at(bytes, locator),
                ZIP64_LOCATOR,
                "the locator precedes the end record"
            );
            let zip64 = u64_at(bytes, locator + 8) as usize;
            assert_eq!(
                u32_at(bytes, zip64),
                ZIP64_END_OF_CENTRAL,
                "the ZIP64 end record is where the locator says"
            );
            count = u64_at(bytes, zip64 + 32) as usize;
            cd_offset = u64_at(bytes, zip64 + 48);
        }
        let mut at = cd_offset as usize;
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            assert_eq!(u32_at(bytes, at), CENTRAL_HEADER, "a central entry");
            let method = u16_at(bytes, at + 10);
            assert!(
                method == METHOD_STORED || method == METHOD_DEFLATED,
                "stored or deflated, not {method}"
            );
            assert_ne!(u16_at(bytes, at + 8) & FLAG_UTF8, 0, "the name is UTF-8");
            let crc = u32_at(bytes, at + 16);
            let name_len = usize::from(u16_at(bytes, at + 28));
            let extra_len = usize::from(u16_at(bytes, at + 30));
            let comment_len = usize::from(u16_at(bytes, at + 32));
            let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec())
                .expect("a UTF-8 name");
            let central_extra = &bytes[at + 46 + name_len..at + 46 + name_len + extra_len];
            let overflow = |field: u32, values: &mut std::vec::IntoIter<u64>| {
                if field == MAX_32 as u32 {
                    values.next().expect("a ZIP64 value for the placeholder")
                } else {
                    u64::from(field)
                }
            };
            let mut values = zip64_fields(central_extra).into_iter();
            let uncompressed = overflow(u32_at(bytes, at + 24), &mut values);
            let compressed = overflow(u32_at(bytes, at + 20), &mut values);
            let local = overflow(u32_at(bytes, at + 42), &mut values) as usize;
            assert_eq!(u32_at(bytes, local), LOCAL_HEADER, "a local header: {name}");
            let local_name_len = usize::from(u16_at(bytes, local + 26));
            let local_extra_len = usize::from(u16_at(bytes, local + 28));
            let start = local + 30 + local_name_len + local_extra_len;
            let flags = u16_at(bytes, local + 6);
            if flags & 0x0008 != 0 {
                // The CRC and sizes travel in the data descriptor after the entry.
                let descriptor = start + compressed as usize;
                assert_eq!(
                    u32_at(bytes, descriptor),
                    DATA_DESCRIPTOR,
                    "a data descriptor follows the entry: {name}"
                );
                assert_eq!(
                    u32_at(bytes, descriptor + 4),
                    crc,
                    "the descriptor carries the same CRC: {name}"
                );
            } else {
                assert_eq!(
                    u32_at(bytes, local + 14),
                    crc,
                    "the local header carries the same CRC: {name}"
                );
            }
            let raw = bytes[start..start + compressed as usize].to_vec();
            let data = if method == METHOD_DEFLATED {
                inflate(&raw, uncompressed).expect("our own deflate stream decodes")
            } else {
                assert_eq!(
                    compressed, uncompressed,
                    "a stored entry has one size: {name}"
                );
                raw
            };
            entries.push(ReadEntry {
                name,
                crc,
                bytes: data,
            });
            at += 46 + name_len + extra_len + comment_len;
        }
        entries
    }

    fn crc32_of(bytes: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for (index, slot) in table.iter_mut().enumerate() {
            let mut value = index as u32;
            for _ in 0..8 {
                value = if value & 1 == 1 {
                    (value >> 1) ^ 0xEDB8_8320
                } else {
                    value >> 1
                };
            }
            *slot = value;
        }
        let mut crc = 0xFFFF_FFFFu32;
        for byte in bytes {
            crc = table[((crc ^ u32::from(*byte)) & 0xFF) as usize] ^ (crc >> 8);
        }
        crc ^ 0xFFFF_FFFF
    }

    fn build(scratch: &Scratch, names: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (index, (name, bytes)) in names.iter().enumerate() {
            let path = scratch.file(&format!("source-{index}"), bytes);
            writer.add_file(name, &path).expect("add_file");
        }
        writer.finish().expect("finish").into_inner()
    }

    /// Build an archive with the given compression effort, returning its bytes.
    fn build_with(scratch: &Scratch, effort: Option<u32>, names: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.set_compression(effort);
        for (index, (name, bytes)) in names.iter().enumerate() {
            let path = scratch.file(&format!("source-{index}"), bytes);
            writer.add_file(name, &path).expect("add_file");
        }
        writer.finish().expect("finish").into_inner()
    }

    /// A deterministic, highly repetitive payload.
    fn repetitive(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 7) as u8).collect()
    }

    /// A central entry's compression method, by name.
    fn method_of(bytes: &[u8], wanted: &str) -> u16 {
        let eocd = (0..=bytes.len() - 22)
            .rev()
            .find(|at| u32_at(bytes, *at) == END_OF_CENTRAL)
            .expect("an end record");
        let mut at = u32_at(bytes, eocd + 16) as usize;
        for _ in 0..u16_at(bytes, eocd + 10) {
            let name_len = usize::from(u16_at(bytes, at + 28));
            let extra_len = usize::from(u16_at(bytes, at + 30));
            let comment_len = usize::from(u16_at(bytes, at + 32));
            let name = String::from_utf8(bytes[at + 46..at + 46 + name_len].to_vec())
                .expect("a UTF-8 name");
            if name == wanted {
                return u16_at(bytes, at + 10);
            }
            at += 46 + name_len + extra_len + comment_len;
        }
        panic!("no entry {wanted}");
    }

    #[test]
    fn a_deflated_entry_round_trips_through_the_reader() {
        let scratch = Scratch::new("deflate-read");
        let payload = repetitive(200_000); // crosses the 32 KiB window many times
        let bytes = build_with(&scratch, Some(6), &[("World/region/r.0.0.mca", &payload)]);
        let archive = scratch.0.join("deflated.zip");
        std::fs::write(&archive, &bytes).expect("write archive");
        assert_eq!(
            read_entry_all(&archive, "World/region/r.0.0.mca")
                .expect("read")
                .expect("the entry is present"),
            payload
        );
    }

    #[test]
    fn the_compression_level_reaches_the_written_archive() {
        let scratch = Scratch::new("deflate-level");
        let payload = repetitive(64 * 1024);
        let deflated = build_with(&scratch, Some(6), &[("World/level.dat", &payload)]);
        let stored = build_with(&scratch, None, &[("World/level.dat", &payload)]);
        assert!(
            deflated.len() < stored.len() / 4,
            "deflate shrinks repetitive bytes: {} vs {}",
            deflated.len(),
            stored.len()
        );
        assert_eq!(method_of(&deflated, "World/level.dat"), METHOD_DEFLATED);
        assert_eq!(method_of(&stored, "World/level.dat"), METHOD_STORED);
    }

    #[test]
    fn incompressible_bytes_do_not_grow_the_entry() {
        let scratch = Scratch::new("deflate-random");
        let mut state = 0x1234_5678u32;
        let payload: Vec<u8> = (0..70_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xFF) as u8
            })
            .collect();
        let bytes = build_with(&scratch, Some(9), &[("World/random.bin", &payload)]);
        assert!(
            bytes.len() < payload.len() + 1024,
            "a stored block bounds the overhead: {} for {}",
            bytes.len(),
            payload.len()
        );
        let archive = scratch.0.join("random.zip");
        std::fs::write(&archive, &bytes).expect("write archive");
        assert_eq!(
            read_entry_all(&archive, "World/random.bin")
                .expect("read")
                .expect("the entry is present"),
            payload
        );
    }

    #[test]
    fn an_empty_file_is_a_valid_deflated_entry() {
        let scratch = Scratch::new("deflate-empty");
        let bytes = build_with(&scratch, Some(6), &[("World/empty.dat", b"")]);
        let archive = scratch.0.join("empty.zip");
        std::fs::write(&archive, &bytes).expect("write archive");
        assert_eq!(
            read_entry_all(&archive, "World/empty.dat").expect("read"),
            Some(Vec::new())
        );
    }

    #[test]
    fn python_reads_a_deflated_archive_and_checks_every_crc() {
        let scratch = Scratch::new("deflate-python");
        let bytes = build_with(
            &scratch,
            Some(6),
            &[
                ("World/level.dat", b"level data"),
                ("World/region/r.0.0.mca", &repetitive(4096)),
            ],
        );
        let archive = scratch.0.join("archive.zip");
        std::fs::write(&archive, &bytes).expect("write archive");
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("python3 is absent: the independent check did not run");
            return;
        }
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import sys, zipfile\n\
                 a = zipfile.ZipFile(sys.argv[1])\n\
                 assert a.testzip() is None, 'a CRC failed'\n\
                 assert all(i.compress_type == zipfile.ZIP_DEFLATED for i in a.infolist()), [i.compress_type for i in a.infolist()]\n\
                 assert a.read('World/level.dat') == b'level data'\n\
                 print('|'.join(a.namelist()))\n",
            )
            .arg(&archive)
            .output()
            .expect("run python3");
        assert!(
            output.status.success(),
            "python3 refused the deflated archive: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    #[test]
    fn an_archive_carries_each_entry_name_and_its_bytes() {
        let scratch = Scratch::new("entries");
        let level = scratch.file("level.dat", b"level data");
        let region = scratch.file("r.0.0.mca", b"");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_file("World/level.dat", &level)
            .expect("level.dat");
        writer
            .add_file("World/region/r.0.0.mca", &region)
            .expect("region");
        let bytes = writer.finish().expect("finish").into_inner();

        let entries = read_archive(&bytes);
        assert_eq!(entries.len(), 2, "two entries");
        assert_eq!(entries[0].name, "World/level.dat");
        assert_eq!(entries[0].bytes, b"level data");
        assert_eq!(entries[0].crc, crc32_of(b"level data"));
        assert_eq!(entries[1].name, "World/region/r.0.0.mca");
        assert!(entries[1].bytes.is_empty(), "an empty file is an entry");
        assert_eq!(entries[1].crc, 0, "the CRC of nothing is zero");
    }

    #[test]
    fn a_manifest_entry_is_read_back_from_the_archive() {
        let scratch = Scratch::new("read-entry");
        let level = scratch.file("level.dat", b"level data");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .add_bytes(
                "simplebackups.json",
                br#"{"format":"simplebackups/1","world":"World"}"#,
            )
            .expect("manifest");
        writer.add_file("World/level.dat", &level).expect("level");
        let bytes = writer.finish().expect("finish").into_inner();
        let archive = scratch.0.join("archive.zip");
        std::fs::write(&archive, &bytes).expect("write archive");

        assert_eq!(
            read_entry(&archive, "simplebackups.json")
                .expect("read")
                .as_deref(),
            Some(br#"{"format":"simplebackups/1","world":"World"}"#.as_slice())
        );
        assert!(
            read_entry(&archive, "missing").expect("read").is_none(),
            "an absent entry is None, not an error"
        );
        assert_eq!(
            entry_names(&archive).expect("names"),
            ["simplebackups.json", "World/level.dat"]
        );
        assert_eq!(read_archive(&bytes).len(), 2, "still a well-formed archive");
    }

    #[test]
    fn a_zip_without_the_manifest_has_no_entry_to_read() {
        let scratch = Scratch::new("read-missing");
        let bytes = build(&scratch, &[("notes.txt", b"hello")]);
        let archive = scratch.0.join("foreign.zip");
        std::fs::write(&archive, &bytes).expect("write archive");
        assert!(
            read_entry(&archive, "simplebackups.json")
                .expect("read")
                .is_none()
        );
        assert_eq!(entry_names(&archive).expect("names"), ["notes.txt"]);
    }

    #[test]
    fn a_file_that_is_not_a_zip_is_an_error_not_an_empty_archive() {
        let scratch = Scratch::new("not-a-zip");
        let path = scratch.0.join("notes.zip");
        std::fs::write(&path, b"not a zip at all").expect("write");
        assert!(read_entry(&path, "simplebackups.json").is_err());
        assert!(entry_names(&path).is_err());
    }

    #[test]
    fn a_zip64_archive_reads_its_entries_back() {
        let scratch = Scratch::new("read-zip64");
        let level = scratch.file("level.dat", b"a world file");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.force_zip64();
        writer
            .add_bytes("simplebackups.json", b"{\"format\":\"simplebackups/1\"}")
            .expect("manifest");
        writer.add_file("World/level.dat", &level).expect("level");
        let bytes = writer.finish().expect("finish").into_inner();
        let archive = scratch.0.join("zip64.zip");
        std::fs::write(&archive, &bytes).expect("write archive");

        assert_eq!(
            read_entry(&archive, "simplebackups.json")
                .expect("read")
                .as_deref(),
            Some(b"{\"format\":\"simplebackups/1\"}".as_slice())
        );
        assert_eq!(
            entry_names(&archive).expect("names"),
            ["simplebackups.json", "World/level.dat"]
        );
    }

    #[test]
    fn an_empty_archive_is_valid() {
        let bytes = ZipWriter::new(Cursor::new(Vec::new()))
            .finish()
            .expect("finish")
            .into_inner();
        assert!(read_archive(&bytes).is_empty(), "no entries");
        assert_eq!(&bytes[..4], &END_OF_CENTRAL.to_le_bytes(), "only the end");
    }

    #[test]
    fn the_crc_matches_the_reference_value() {
        // The CRC-32 of "123456789" is the check value every specification quotes.
        assert_eq!(crc32_of(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_of(b""), 0);
    }

    #[test]
    fn a_missing_file_is_an_error_and_writes_no_entry() {
        let scratch = Scratch::new("missing");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let error = writer.add_file("World/gone.dat", &scratch.0.join("gone.dat"));
        assert!(error.is_err(), "a missing source is refused");
        let bytes = writer.finish().expect("finish").into_inner();
        assert!(read_archive(&bytes).is_empty(), "nothing was added");
    }

    #[test]
    fn a_forced_zip64_archive_is_well_formed() {
        // The 4 GiB path cannot be built in a test, so the writer is asked for the ZIP64
        // records anyway: a reader must follow the locator and the 8-byte fields.
        let scratch = Scratch::new("zip64");
        let path = scratch.file("payload", b"a world file");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        writer.force_zip64();
        writer.add_file("World/level.dat", &path).expect("add_file");
        let bytes = writer.finish().expect("finish").into_inner();
        let entries = read_archive(&bytes);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].bytes, b"a world file");
        assert_eq!(entries[0].crc, crc32_of(b"a world file"));

        let archive = scratch.0.join("zip64.zip");
        std::fs::write(&archive, &bytes).expect("write archive");
        if std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_err()
        {
            eprintln!("python3 is absent: the independent check did not run");
            return;
        }
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg("import sys, zipfile; a = zipfile.ZipFile(sys.argv[1]); print(a.testzip(), a.namelist())")
            .arg(&archive)
            .output()
            .expect("run python3");
        assert!(
            output.status.success(),
            "python3 refused the ZIP64 archive: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("World/level.dat"));
    }

    #[test]
    fn python_reads_the_archive_and_checks_every_crc() {
        // The game's own readers are not the only oracle: CPython's zipfile validates the
        // structure, the offsets and every entry's CRC. Skipped only where python3 is absent.
        let scratch = Scratch::new("python");
        let bytes = build(
            &scratch,
            &[
                ("World/level.dat", b"level data"),
                ("World/region/r.0.0.mca", &[0u8; 4096]),
                ("World/session.lock", b"not included in real backups"),
            ],
        );
        let archive = scratch.0.join("archive.zip");
        std::fs::write(&archive, &bytes).expect("write archive");

        let visible = std::process::Command::new("python3")
            .arg("--version")
            .output();
        if visible.is_err() {
            eprintln!("python3 is absent: the independent check did not run");
            return;
        }
        let output = std::process::Command::new("python3")
            .arg("-c")
            .arg(
                "import sys, zipfile\n\
                 a = zipfile.ZipFile(sys.argv[1])\n\
                 assert a.testzip() is None, 'a CRC failed'\n\
                 print('|'.join(a.namelist()))\n",
            )
            .arg(&archive)
            .output()
            .expect("run python3");
        assert!(
            output.status.success(),
            "python3 refused the archive: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let names = String::from_utf8_lossy(&output.stdout);
        assert_eq!(
            names.trim(),
            "World/level.dat|World/region/r.0.0.mca|World/session.lock"
        );
    }

    #[test]
    fn the_archive_stays_well_formed_across_many_entries() {
        let scratch = Scratch::new("many");
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for index in 0..300u32 {
            let path = scratch.file(&format!("file-{index}"), format!("{index}").as_bytes());
            writer
                .add_file(&format!("World/data/{index}.dat"), &path)
                .expect("add_file");
        }
        let entries = read_archive(&writer.finish().expect("finish").into_inner());
        assert_eq!(entries.len(), 300);
        assert_eq!(entries[299].name, "World/data/299.dat");
        assert_eq!(entries[299].bytes, b"299");
        assert_eq!(entries[299].crc, crc32_of(b"299"));
    }
}

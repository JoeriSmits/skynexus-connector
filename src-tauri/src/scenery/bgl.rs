//! The airport idents in an MSFS BGL file.
//!
//! A BGL starts with a 0x38-byte header (magic `0x19920201`, the header
//! size, two time words, a second magic, the number of sections, eight QMID
//! words), then one 20-byte header per section: type, size flag, number of
//! subsections, offset of the first subsection header, their total size.
//! Airport sections (type 3) have 16-byte subsection headers: id, number of
//! records, offset of the first record, data size. Each airport record starts
//! with a u16 id and a u32 size (subrecords included) and holds the airport's
//! ICAO ident at offset 0x28, packed as described at [`decode_ident`].
//!
//! Only those few words are read, with seeks, so a large terrain or
//! photogrammetry BGL costs a header read. A file that is not a BGL (an
//! encrypted Marketplace file) or is cut short gives `None`.

use std::io::{Read, Seek, SeekFrom};

pub const MAGIC: u32 = 0x1992_0201;
const HEADER_SIZE: u64 = 0x38;
const SECTION_HEADER_SIZE: u64 = 20;
const SECTION_AIRPORT: u32 = 0x03;
const SUBSECTION_HEADER_SIZE: u64 = 16;
/// Where the ident sits in an airport record, and the least a record can be.
const IDENT_OFFSET: u64 = 0x28;
const RECORD_MIN: u64 = IDENT_OFFSET + 4;
/// Sanity bounds: more than this is a broken file, not scenery.
const SECTIONS_MAX: u32 = 1_024;
const SUBSECTIONS_MAX: u32 = 4_096;
const RECORDS_MAX: u32 = 50_000;

fn u32_at<R: Read + Seek>(r: &mut R, at: u64) -> Option<u32> {
    let mut b = [0u8; 4];
    r.seek(SeekFrom::Start(at)).ok()?;
    r.read_exact(&mut b).ok()?;
    Some(u32::from_le_bytes(b))
}

/// The ident of an airport record: the value shifted right by 5 bits is the
/// ident in base 38, most significant digit first, with 2 to 11 for `0` to
/// `9` and 12 to 37 for `A` to `Z`. None for a value that is not an ident.
pub fn decode_ident(raw: u32) -> Option<String> {
    let mut v = raw >> 5;
    if v == 0 {
        return None;
    }
    let mut out = Vec::new();
    while v > 0 {
        let c = (v % 38) as u8;
        v /= 38;
        out.push(match c {
            2..=11 => b'0' + (c - 2),
            12..=37 => b'A' + (c - 12),
            _ => return None,
        });
    }
    out.reverse();
    String::from_utf8(out).ok()
}

/// The idents of every airport record in the file, in file order. None when
/// it is not a BGL that can be read.
pub fn airport_idents<R: Read + Seek>(r: &mut R) -> Option<Vec<String>> {
    let len = r.seek(SeekFrom::End(0)).ok()?;
    if len < HEADER_SIZE || u32_at(r, 0)? != MAGIC {
        return None;
    }
    let sections = u32_at(r, 0x14)?;
    if sections > SECTIONS_MAX || HEADER_SIZE + u64::from(sections) * SECTION_HEADER_SIZE > len {
        return None;
    }
    let mut idents = Vec::new();
    for s in 0..u64::from(sections) {
        let at = HEADER_SIZE + s * SECTION_HEADER_SIZE;
        if u32_at(r, at)? != SECTION_AIRPORT {
            continue;
        }
        let flag = u32_at(r, at + 4)?;
        if u64::from(((flag & 0x10000) | 0x40000) >> 0x0E) != SUBSECTION_HEADER_SIZE {
            continue;
        }
        let subsections = u32_at(r, at + 8)?;
        let first = u64::from(u32_at(r, at + 12)?);
        if subsections > SUBSECTIONS_MAX || first + u64::from(subsections) * SUBSECTION_HEADER_SIZE > len {
            return None;
        }
        for i in 0..u64::from(subsections) {
            let sub = first + i * SUBSECTION_HEADER_SIZE;
            let records = u32_at(r, sub + 4)?;
            let data = u64::from(u32_at(r, sub + 8)?);
            let size = u64::from(u32_at(r, sub + 12)?);
            let end = data.checked_add(size)?;
            if records > RECORDS_MAX || end > len {
                return None;
            }
            let mut pos = data;
            for _ in 0..records {
                let rec_size = u64::from(u32_at(r, pos + 2)?);
                if rec_size < RECORD_MIN || pos + rec_size > end {
                    break;
                }
                if let Some(ident) = decode_ident(u32_at(r, pos + IDENT_OFFSET)?) {
                    idents.push(ident);
                }
                pos += rec_size;
            }
        }
    }
    Some(idents)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Cursor;

    /// The inverse of [`decode_ident`], for building fixtures.
    pub(crate) fn encode_ident(s: &str) -> u32 {
        let v = s.bytes().fold(0u32, |v, c| {
            let d = match c {
                b'0'..=b'9' => c - b'0' + 2,
                b'A'..=b'Z' => c - b'A' + 12,
                _ => panic!("not an ident char"),
            };
            v * 38 + u32::from(d)
        });
        v << 5
    }

    fn put(buf: &mut Vec<u8>, at: usize, v: u32) {
        if buf.len() < at + 4 {
            buf.resize(at + 4, 0);
        }
        buf[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    /// A synthetic BGL: a scenery-object section first, then an airport
    /// section with one subsection holding these airports. Each record is
    /// `size` bytes (0x44 is the MSFS airport record without subrecords).
    pub(crate) fn synthetic_bgl(airports: &[(&str, u32)]) -> Vec<u8> {
        let mut b = vec![0u8; HEADER_SIZE as usize];
        put(&mut b, 0, MAGIC);
        put(&mut b, 4, HEADER_SIZE as u32);
        put(&mut b, 0x10, 0x0805_1803);
        put(&mut b, 0x14, 2);
        let sec0 = HEADER_SIZE as usize;
        let sec1 = sec0 + SECTION_HEADER_SIZE as usize;
        let sub0 = sec1 + SECTION_HEADER_SIZE as usize;
        let sub1 = sub0 + SUBSECTION_HEADER_SIZE as usize;
        let data = sub1 + SUBSECTION_HEADER_SIZE as usize;
        let data_size: u32 = airports.iter().map(|(_, s)| s).sum();
        // Section 0: scenery objects (0x25), one subsection with junk.
        put(&mut b, sec0, 0x25);
        put(&mut b, sec0 + 4, 1);
        put(&mut b, sec0 + 8, 1);
        put(&mut b, sec0 + 12, sub0 as u32);
        put(&mut b, sec0 + 16, 16);
        put(&mut b, sub0, 0xdead_beef);
        put(&mut b, sub0 + 4, 7);
        put(&mut b, sub0 + 8, 0);
        put(&mut b, sub0 + 12, 0);
        // Section 1: airports.
        put(&mut b, sec1, SECTION_AIRPORT);
        put(&mut b, sec1 + 4, 1);
        put(&mut b, sec1 + 8, 1);
        put(&mut b, sec1 + 12, sub1 as u32);
        put(&mut b, sec1 + 16, 16);
        put(&mut b, sub1, 0x0123_4567);
        put(&mut b, sub1 + 4, airports.len() as u32);
        put(&mut b, sub1 + 8, data as u32);
        put(&mut b, sub1 + 12, data_size);
        let mut pos = data;
        for (ident, size) in airports {
            b.resize(pos + *size as usize, 0);
            b[pos..pos + 2].copy_from_slice(&0x0056u16.to_le_bytes());
            put(&mut b, pos + 2, *size);
            put(&mut b, pos + IDENT_OFFSET as usize, encode_ident(ident));
            pos += *size as usize;
        }
        b
    }

    #[test]
    fn idents_decode_from_base_38() {
        // Worked by hand: EHAM = ((16*38 + 19)*38 + 12)*38 + 24 = 905868, shifted by 5.
        assert_eq!(decode_ident(905_868 << 5).as_deref(), Some("EHAM"));
        assert_eq!(decode_ident(0x01BA_5180).as_deref(), Some("EHAM"));
        // KJFK = ((22*38 + 21)*38 + 17)*38 + 22.
        let kjfk = ((22 * 38 + 21) * 38 + 17) * 38 + 22;
        assert_eq!(decode_ident(kjfk << 5).as_deref(), Some("KJFK"));
        // Digits: K2W6 and 00AL.
        assert_eq!(decode_ident(encode_ident("K2W6")).as_deref(), Some("K2W6"));
        assert_eq!(decode_ident(encode_ident("00AL")).as_deref(), Some("00AL"));
        // The low 5 bits carry nothing of the ident.
        assert_eq!(decode_ident(encode_ident("LFPG") | 0x1f).as_deref(), Some("LFPG"));
        for s in ["EDDF", "LOWW", "YSSY", "SBGR", "A1", "ZZZZZ"] {
            assert_eq!(decode_ident(encode_ident(s)).as_deref(), Some(s));
        }
    }

    #[test]
    fn values_that_are_no_ident_give_none() {
        assert_eq!(decode_ident(0), None);
        assert_eq!(decode_ident(0x1f), None);
        // A digit of 0 (blank) or 1 inside the ident.
        assert_eq!(decode_ident((12 * 38) << 5), None);
        assert_eq!(decode_ident((12 * 38 + 1) << 5), None);
    }

    #[test]
    fn airport_records_are_read_from_airport_sections() {
        let b = synthetic_bgl(&[("EHAM", 0x44), ("EHRD", 0x200), ("EHLE", 0x44)]);
        assert_eq!(
            airport_idents(&mut Cursor::new(b)),
            Some(vec!["EHAM".to_string(), "EHRD".into(), "EHLE".into()])
        );
        assert_eq!(airport_idents(&mut Cursor::new(synthetic_bgl(&[]))), Some(vec![]));
    }

    #[test]
    fn what_is_not_a_bgl_gives_none() {
        assert_eq!(airport_idents(&mut Cursor::new(Vec::new())), None);
        assert_eq!(airport_idents(&mut Cursor::new(vec![0x42; 4096])), None);
        // Cut short inside the section table.
        let mut b = synthetic_bgl(&[("EHAM", 0x44)]);
        b.truncate(0x40);
        assert_eq!(airport_idents(&mut Cursor::new(b)), None);
    }

    #[test]
    fn a_record_size_that_runs_past_its_subsection_stops_the_subsection() {
        let mut b = synthetic_bgl(&[("EHAM", 0x44), ("EHRD", 0x44)]);
        let second = b.len() - 0x44;
        put(&mut b, second + 2, 0x10_0000);
        assert_eq!(airport_idents(&mut Cursor::new(b)), Some(vec!["EHAM".to_string()]));
    }
}

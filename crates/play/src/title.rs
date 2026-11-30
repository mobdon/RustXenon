//! A title's own name and icon, read at run time from the player's
//! executable: the title database (XDBF) among its resources holds the name
//! in a string table and the icon as a PNG. Nothing of a game is kept here.
//!
//! Only an executable whose image is stored plain (no encryption, no
//! compression, as a patched one is) is read; any other gives nothing and the
//! launcher falls back to the folder's name and initials.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The name and the icon (as PNG bytes) a title gives itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Title {
    pub name: Option<String>,
    pub icon: Option<Vec<u8>>,
}

/// Optional header keys (the low byte is the value's size in words; 0 or 1
/// means the value is the data itself, else an offset to it).
const RESOURCE_INFO: u32 = 0x0000_02FF;
const FILE_FORMAT: u32 = 0x0000_03FF;
const BASE_ADDRESS: u32 = 0x0001_0201;
/// Where the load address sits in the security info.
const SECURITY_LOAD_ADDRESS: usize = 0x110;
/// The title database: section namespaces and the title's own id.
const NS_IMAGE: u16 = 2;
const NS_STRING: u16 = 3;
const TITLE_ID: u64 = 0x8000;
/// Most bytes read for the headers and for the title database.
const HEADER_MAX: u32 = 1 << 20;
const XDBF_MAX: u32 = 16 << 20;

fn be32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(b.get(at..at + 2)?.try_into().ok()?))
}

fn be64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Reads the executable at `path`; `None` when it cannot be read or holds no
/// plain title database.
pub fn read(path: &Path) -> Option<Title> {
    let mut f = File::open(path).ok()?;
    let mut head = [0u8; 12];
    f.read_exact(&mut head).ok()?;
    if &head[..4] != b"XEX2" {
        return None;
    }
    let size = be32(&head, 8)?.min(HEADER_MAX);
    let mut hdr = vec![0; size as usize];
    f.seek(SeekFrom::Start(0)).ok()?;
    f.read_exact(&mut hdr).ok()?;
    let (offset, len) = xdbf_place(&hdr)?;
    let mut db = vec![0; len.min(XDBF_MAX) as usize];
    f.seek(SeekFrom::Start(offset)).ok()?;
    f.read_exact(&mut db).ok()?;
    parse_xdbf(&db)
}

/// Where the title database sits in the file, from the executable's
/// headers: (file offset, length).
fn xdbf_place(hdr: &[u8]) -> Option<(u64, u32)> {
    let header_size = be32(hdr, 8)?;
    let count = be32(hdr, 20)? as usize;
    let (mut res, mut format, mut base) = (None, None, None);
    for i in 0..count.min(4096) {
        let at = 24 + i * 8;
        let (key, value) = (be32(hdr, at)?, be32(hdr, at + 4)?);
        match key {
            RESOURCE_INFO => res = Some(value as usize),
            FILE_FORMAT => format = Some(value as usize),
            BASE_ADDRESS => base = Some(value),
            _ => {}
        }
    }
    // Encryption and compression both 0: the image is stored as loaded.
    let format = format?;
    if be16(hdr, format + 4)? != 0 || be16(hdr, format + 6)? != 0 {
        return None;
    }
    // Without its own header the base is the security info's load address.
    let base = match base {
        Some(b) => b,
        None => be32(hdr, be32(hdr, 16)? as usize + SECURITY_LOAD_ADDRESS)?,
    };
    let res = res?;
    // A size, then 16-byte entries: an 8-byte name, the address, the size;
    // never more than the headers hold.
    let entries = (be32(hdr, res)? as usize).saturating_sub(4) / 16;
    let entries = entries.min(hdr.len().saturating_sub(res + 4) / 16);
    let (addr, len) = (0..entries).find_map(|i| {
        let at = res + 4 + i * 16;
        // The title database is named by the title's id in hex.
        if !hdr.get(at..at + 8)?.iter().all(u8::is_ascii_hexdigit) {
            return None;
        }
        Some((be32(hdr, at + 8)?, be32(hdr, at + 12)?))
    })?;
    let offset = u64::from(header_size) + u64::from(addr.checked_sub(base)?);
    Some((offset, len))
}

/// The title's name (English string table) and icon from a title database.
pub fn parse_xdbf(db: &[u8]) -> Option<Title> {
    if db.get(..4)? != b"XDBF" {
        return None;
    }
    let (table, used, free) = (be32(db, 8)?, be32(db, 12)?, be32(db, 16)?);
    const ENTRY: usize = 18;
    let data = 24 + table as usize * ENTRY + free as usize * 8;
    let section = |ns: u16, id: u64| {
        // Never more entries than the database holds.
        let fit = db.len().saturating_sub(24) / ENTRY;
        (0..(used.min(table) as usize).min(fit)).find_map(|i| {
            let at = 24 + i * ENTRY;
            if be16(db, at)? != ns || be64(db, at + 2)? != id {
                return None;
            }
            let (off, len) = (be32(db, at + 10)? as usize, be32(db, at + 14)? as usize);
            db.get(data + off..data.checked_add(off)?.checked_add(len)?)
        })
    };
    let icon = section(NS_IMAGE, TITLE_ID)
        .filter(|png| png.starts_with(b"\x89PNG"))
        .map(<[u8]>::to_vec);
    // Language 1 is English.
    let name = section(NS_STRING, 1).and_then(|t| string(t, TITLE_ID as u16));
    (name.is_some() || icon.is_some()).then_some(Title { name, icon })
}

/// String `id` of a string table: a 14-byte header with the count, then
/// entries of an id, a length and UTF-8 bytes.
fn string(t: &[u8], id: u16) -> Option<String> {
    if t.get(..4)? != b"XSTR" {
        return None;
    }
    let mut at = 14;
    for _ in 0..be16(t, 12)? {
        let (sid, len) = (be16(t, at)?, be16(t, at + 2)? as usize);
        let s = t.get(at + 4..at + 4 + len)?;
        if sid == id {
            let s = String::from_utf8_lossy(s).trim().to_string();
            return (!s.is_empty()).then_some(s);
        }
        at += 4 + len;
    }
    None
}

/// A decoded picture: 8-bit RGBA rows, top first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Icon {
    pub w: usize,
    pub h: usize,
    pub rgba: Vec<u8>,
}

/// Largest icon side taken; a title's icon is 64 pixels.
const ICON_MAX: u32 = 1024;

/// Decodes PNG bytes to RGBA; `None` if they are not a PNG this reads.
pub fn decode_png(bytes: &[u8]) -> Option<Icon> {
    let mut d = png::Decoder::new(bytes);
    d.set_transformations(png::Transformations::normalize_to_color8());
    let mut r = d.read_info().ok()?;
    let (w, h) = (r.info().width, r.info().height);
    if w == 0 || h == 0 || w > ICON_MAX || h > ICON_MAX {
        return None;
    }
    let mut buf = vec![0; r.output_buffer_size()];
    let f = r.next_frame(&mut buf).ok()?;
    let px = &buf[..f.buffer_size()];
    use png::ColorType as C;
    let rgba: Vec<u8> = match f.color_type {
        C::Rgba => px.to_vec(),
        C::Rgb => px.chunks(3).flat_map(|p| [p[0], p[1], p[2], 255]).collect(),
        C::GrayscaleAlpha => px
            .chunks(2)
            .flat_map(|p| [p[0], p[0], p[0], p[1]])
            .collect(),
        C::Grayscale => px.iter().flat_map(|&g| [g, g, g, 255]).collect(),
        C::Indexed => return None,
    };
    (rgba.len() == w as usize * h as usize * 4).then_some(Icon {
        w: w as usize,
        h: h as usize,
        rgba,
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A made-up title database: one string table and one icon.
    pub fn xdbf(name: &str, icon: &[u8]) -> Vec<u8> {
        let mut strs = b"XSTR".to_vec();
        strs.extend(1u32.to_be_bytes());
        strs.extend(0u32.to_be_bytes()); // its size: not read
        strs.extend(2u16.to_be_bytes());
        for (id, s) in [(0x0001u16, "other"), (0x8000, name)] {
            strs.extend(id.to_be_bytes());
            strs.extend((s.len() as u16).to_be_bytes());
            strs.extend(s.as_bytes());
        }
        let sections: [(u16, u64, &[u8]); 2] = [(NS_STRING, 1, &strs), (NS_IMAGE, TITLE_ID, icon)];
        let (table, free) = (4u32, 1u32);
        let mut db = b"XDBF".to_vec();
        for v in [0x10000, table, sections.len() as u32, free, 0] {
            db.extend(v.to_be_bytes());
        }
        let mut off = 0u32;
        for (ns, id, bytes) in sections {
            db.extend(ns.to_be_bytes());
            db.extend(id.to_be_bytes());
            db.extend(off.to_be_bytes());
            db.extend((bytes.len() as u32).to_be_bytes());
            off += bytes.len() as u32;
        }
        db.resize(24 + table as usize * 18 + free as usize * 8, 0);
        for (.., bytes) in sections {
            db.extend(bytes);
        }
        db
    }

    /// A small RGB PNG, every pixel (10, 20, 30).
    pub fn png_bytes(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        let mut e = png::Encoder::new(&mut out, w, h);
        e.set_color(png::ColorType::Rgb);
        e.set_depth(png::BitDepth::Eight);
        let mut wr = e.write_header().unwrap();
        wr.write_image_data(&[10, 20, 30].repeat((w * h) as usize))
            .unwrap();
        drop(wr);
        out
    }

    /// A made-up plain executable holding `db` as its one resource.
    pub fn xex(db: &[u8], encrypted: bool) -> Vec<u8> {
        xex_with(db, encrypted, true)
    }

    /// The same, with or without its own base address header (else the
    /// base comes from the security info).
    pub fn xex_with(db: &[u8], encrypted: bool, base_header: bool) -> Vec<u8> {
        let header_size = 0x200u32;
        let (res, format) = (0x100usize, 0x140usize);
        let mut x = b"XEX2".to_vec();
        x.extend([0; 4]);
        x.extend(header_size.to_be_bytes());
        let security = 0xE0usize; // its load address at 0x1F0, inside the headers
        x.extend([0; 4]);
        x.extend((security as u32).to_be_bytes());
        let base = if base_header { BASE_ADDRESS } else { 0 };
        x.extend(3u32.to_be_bytes());
        for (k, v) in [
            (RESOURCE_INFO, res as u32),
            (FILE_FORMAT, format as u32),
            (base, 0x8200_0000),
        ] {
            x.extend(k.to_be_bytes());
            x.extend(v.to_be_bytes());
        }
        x.resize(header_size as usize, 0);
        x[res..res + 4].copy_from_slice(&20u32.to_be_bytes());
        x[res + 4..res + 12].copy_from_slice(b"12AB34CD");
        x[res + 12..res + 16].copy_from_slice(&0x8200_0010u32.to_be_bytes());
        x[res + 16..res + 20].copy_from_slice(&(db.len() as u32).to_be_bytes());
        x[format..format + 4].copy_from_slice(&8u32.to_be_bytes());
        x[format + 4..format + 6].copy_from_slice(&u16::from(encrypted).to_be_bytes());
        let load = security + SECURITY_LOAD_ADDRESS;
        x[load..load + 4].copy_from_slice(&0x8200_0000u32.to_be_bytes());
        x.extend([0; 0x10]);
        x.extend(db);
        x
    }

    #[test]
    fn name_and_icon_from_a_plain_executable() {
        let icon = b"\x89PNG not really".to_vec();
        let db = xdbf(" Test Title One ", &icon);
        let want = Title {
            name: Some("Test Title One".into()),
            icon: Some(icon.clone()),
        };
        assert_eq!(parse_xdbf(&db), Some(want.clone()));
        let dir = crate::tests::temp("title");
        let path = dir.join("a.xex");
        std::fs::write(&path, xex(&db, false)).unwrap();
        assert_eq!(read(&path), Some(want));
        // No base address header: the security info's load address.
        std::fs::write(&path, xex_with(&db, false, false)).unwrap();
        assert_eq!(
            read(&path).and_then(|t| t.name).as_deref(),
            Some("Test Title One")
        );
        // Counts far beyond the bytes: a quick None, not billions of steps.
        let mut huge = db.clone();
        huge[8..16].copy_from_slice(&[0xff; 8]);
        let t = std::time::Instant::now();
        let _ = parse_xdbf(&huge);
        assert!(t.elapsed() < std::time::Duration::from_secs(1));
        // Encrypted: not read.
        std::fs::write(&path, xex(&db, true)).unwrap();
        assert_eq!(read(&path), None);
        // Not an executable, cut short, or missing: nothing, no panic.
        std::fs::write(&path, b"XEX2\0\0").unwrap();
        assert_eq!(read(&path), None);
        let x = xex(&db, false);
        std::fs::write(&path, &x[..x.len() - 10]).unwrap();
        assert_eq!(read(&path), None);
        assert_eq!(read(&dir.join("missing.xex")), None);
        // An icon that is not a PNG is left out; the name stays.
        let t = parse_xdbf(&xdbf("N", b"GIF8")).unwrap();
        assert_eq!((t.name.as_deref(), t.icon), (Some("N"), None));
        // A real PNG decodes; junk does not.
        let png = png_bytes(2, 1);
        let i = decode_png(&png).unwrap();
        assert_eq!((i.w, i.h, i.rgba.len()), (2, 1, 8));
        assert_eq!(&i.rgba[..4], [10, 20, 30, 255]);
        assert_eq!(decode_png(&icon), None);
        // Any cut of the database: no panic.
        for n in 0..db.len() {
            let _ = parse_xdbf(&db[..n]);
        }
    }
}

//! A tiny ISO 9660 writer, just enough for a cloud-init seed disc.
//!
//! cloud-init's NoCloud source looks for a disc labelled `CIDATA` holding three files: `user-data`, `meta-data` and
//! `network-config`. Tools such as `genisoimage` or `xorriso` usually make it, but needing one more program installed
//! for three small files is a poor trade, so Betty writes the disc itself.
//!
//! Plain ISO 9660 only allows upper-case names in the 8.3 form, and Linux shows such a name in lower case without its
//! version (`USERDATA.;1` becomes `userdata.`), with no way to spell the hyphen cloud-init wants. So the disc also
//! carries a Joliet directory (Microsoft's extension, which Linux reads by default and prefers when present), where
//! names are UCS-2 text and `user-data` can be written as it is. Both directories point at the same file data.
//!
//! The layout is fixed and simple, with every structure in its own 2,048-byte sector:
//!
//! | sector | what |
//! |---|---|
//! | 0-15 | the system area, left empty |
//! | 16 | the primary volume descriptor |
//! | 17 | the Joliet (supplementary) volume descriptor |
//! | 18 | the descriptor set terminator |
//! | 19, 20 | the primary path tables (little- and big-endian) |
//! | 21, 22 | the Joliet path tables |
//! | 23 | the primary root directory |
//! | 24 | the Joliet root directory |
//! | 25 on | the files' data, each starting on a new sector |
//!
//! Only a root directory with a handful of small files is supported, which is all a seed needs.

/// The size of one sector.
const SECTOR: usize = 2048;
const PRIMARY_VD: usize = 16;
const JOLIET_VD: usize = 17;
const TERMINATOR: usize = 18;
const PRIMARY_PATH_L: usize = 19;
const PRIMARY_PATH_M: usize = 20;
const JOLIET_PATH_L: usize = 21;
const JOLIET_PATH_M: usize = 22;
const PRIMARY_ROOT: usize = 23;
const JOLIET_ROOT: usize = 24;
const FIRST_DATA: usize = 25;

/// A file to put on the disc: its name (lower-case letters, digits, `-`, `_` and `.`) and its contents.
pub struct IsoFile<'a> {
    pub name: &'a str,
    pub data: &'a [u8],
}

/// A date and time, in UTC, for the disc's records.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl Stamp {
    /// The time now.
    pub fn now() -> Stamp {
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Stamp::from_unix(secs)
    }

    /// The time `secs` seconds after the start of 1970, UTC.
    pub fn from_unix(secs: u64) -> Stamp {
        let days = (secs / 86_400) as i64;
        let rem = secs % 86_400;
        // Howard Hinnant's civil-from-days algorithm.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let day = (doy - (153 * mp + 2) / 5 + 1) as u8;
        let month = if mp < 10 { mp + 3 } else { mp - 9 } as u8;
        let year = (yoe + era * 400 + i64::from(month <= 2)) as u16;
        Stamp {
            year,
            month,
            day,
            hour: (rem / 3600) as u8,
            minute: (rem / 60 % 60) as u8,
            second: (rem % 60) as u8,
        }
    }

    /// The seven-byte form used in directory records.
    fn record(self) -> [u8; 7] {
        [
            (self.year.saturating_sub(1900)).min(255) as u8,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
            0,
        ]
    }

    /// The seventeen-byte text form used in volume descriptors.
    fn descriptor(self) -> [u8; 17] {
        let text = format!(
            "{:04}{:02}{:02}{:02}{:02}{:02}00",
            self.year, self.month, self.day, self.hour, self.minute, self.second
        );
        let mut out = [0u8; 17];
        out[..16].copy_from_slice(text.as_bytes());
        out
    }
}

/// Build the disc image: a volume labelled `label` (upper-case letters, digits and `_`, at most 16 characters)
/// holding `files` in its root folder.
pub fn build(label: &str, files: &[IsoFile<'_>], stamp: Stamp) -> Vec<u8> {
    // Each file starts on a fresh sector; an empty file still gets its sector number, but takes no space.
    let mut extents = Vec::with_capacity(files.len());
    let mut next = FIRST_DATA;
    for f in files {
        extents.push(next);
        next += f.data.len().div_ceil(SECTOR);
    }
    let total_sectors = next;
    let mut img = vec![0u8; total_sectors * SECTOR];

    // The directories list files in order of their names, as the standard asks.
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by(|&a, &b| files[a].name.cmp(files[b].name));

    let primary_root = directory(PRIMARY_ROOT, files, &extents, &order, stamp, primary_name);
    let joliet_root = directory(JOLIET_ROOT, files, &extents, &order, stamp, joliet_name);
    put(&mut img, PRIMARY_ROOT, &primary_root);
    put(&mut img, JOLIET_ROOT, &joliet_root);

    put(&mut img, PRIMARY_PATH_L, &path_table(PRIMARY_ROOT, false));
    put(&mut img, PRIMARY_PATH_M, &path_table(PRIMARY_ROOT, true));
    put(&mut img, JOLIET_PATH_L, &path_table(JOLIET_ROOT, false));
    put(&mut img, JOLIET_PATH_M, &path_table(JOLIET_ROOT, true));

    let primary = Descriptor {
        kind: 1,
        label,
        joliet: false,
        total_sectors,
        path_l: PRIMARY_PATH_L,
        path_m: PRIMARY_PATH_M,
        root: PRIMARY_ROOT,
        stamp,
    };
    put(&mut img, PRIMARY_VD, &primary.bytes());
    let joliet = Descriptor {
        kind: 2,
        joliet: true,
        path_l: JOLIET_PATH_L,
        path_m: JOLIET_PATH_M,
        root: JOLIET_ROOT,
        ..primary
    };
    put(&mut img, JOLIET_VD, &joliet.bytes());

    let mut term = [0u8; 7];
    term[0] = 255;
    term[1..6].copy_from_slice(b"CD001");
    term[6] = 1;
    put(&mut img, TERMINATOR, &term);

    for (f, &extent) in files.iter().zip(&extents) {
        put(&mut img, extent, f.data);
    }
    img
}

/// Copy `bytes` into the image at the start of `sector`.
fn put(img: &mut [u8], sector: usize, bytes: &[u8]) {
    let at = sector * SECTOR;
    img[at..at + bytes.len()].copy_from_slice(bytes);
}

/// A 16-bit number written both ways, little-endian first, as ISO 9660 does.
fn both16(n: u16) -> [u8; 4] {
    let mut out = [0u8; 4];
    out[..2].copy_from_slice(&n.to_le_bytes());
    out[2..].copy_from_slice(&n.to_be_bytes());
    out
}

/// A 32-bit number written both ways.
fn both32(n: u32) -> [u8; 8] {
    let mut out = [0u8; 8];
    out[..4].copy_from_slice(&n.to_le_bytes());
    out[4..].copy_from_slice(&n.to_be_bytes());
    out
}

/// A file's name in the primary directory: upper case, cut to the 8.3 form, `-` turned into `_`, with `;1` on the
/// end. Linux reads the Joliet name instead, so this one only has to be valid.
fn primary_name(name: &str) -> Vec<u8> {
    let clean: String = name
        .chars()
        .map(|c| match c {
            'a'..='z' => c.to_ascii_uppercase(),
            'A'..='Z' | '0'..='9' | '.' => c,
            _ => '_',
        })
        .collect();
    let (stem, ext) = match clean.rsplit_once('.') {
        Some((s, e)) => (s.replace('.', "_"), e.to_string()),
        None => (clean.clone(), String::new()),
    };
    let stem: String = stem.chars().take(8).collect();
    let ext: String = ext.chars().take(3).collect();
    format!("{stem}.{ext};1").into_bytes()
}

/// A file's name in the Joliet directory: UCS-2, big-endian, as written.
fn joliet_name(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(u16::to_be_bytes).collect()
}

/// One directory record: where the entry's data is, how long it is, and its name.
fn record(extent: usize, len: usize, dir: bool, name: &[u8], stamp: Stamp) -> Vec<u8> {
    let mut r = vec![0u8; 33];
    r[2..10].copy_from_slice(&both32(extent as u32));
    r[10..18].copy_from_slice(&both32(len as u32));
    r[18..25].copy_from_slice(&stamp.record());
    r[25] = if dir { 2 } else { 0 };
    r[28..32].copy_from_slice(&both16(1));
    r[32] = name.len() as u8;
    r.extend_from_slice(name);
    if r.len() % 2 == 1 {
        r.push(0);
    }
    r[0] = r.len() as u8;
    r
}

/// The root directory: `.` and `..` (both the root itself), then each file.
fn directory(
    at: usize,
    files: &[IsoFile<'_>],
    extents: &[usize],
    order: &[usize],
    stamp: Stamp,
    name: fn(&str) -> Vec<u8>,
) -> Vec<u8> {
    let mut d = record(at, SECTOR, true, &[0], stamp);
    d.extend(record(at, SECTOR, true, &[1], stamp));
    for &i in order {
        d.extend(record(
            extents[i],
            files[i].data.len(),
            false,
            &name(files[i].name),
            stamp,
        ));
    }
    assert!(d.len() <= SECTOR, "a seed disc's root folder must fit in one sector");
    d
}

/// A path table with only the root in it, little-endian (the L table) or big-endian (the M table).
fn path_table(root: usize, big_endian: bool) -> Vec<u8> {
    let mut t = vec![1u8, 0];
    let root = root as u32;
    t.extend_from_slice(&if big_endian {
        root.to_be_bytes()
    } else {
        root.to_le_bytes()
    });
    t.extend_from_slice(&if big_endian {
        1u16.to_be_bytes()
    } else {
        1u16.to_le_bytes()
    });
    t.extend_from_slice(&[0, 0]);
    t
}

/// The size of a path table holding only the root.
const PATH_TABLE_LEN: u32 = 10;

/// A volume descriptor: the primary one, or the Joliet one, which differs in its kind, its escape sequence, its
/// text being UCS-2, and the tables and root it points at.
#[derive(Clone, Copy)]
struct Descriptor<'a> {
    kind: u8,
    label: &'a str,
    joliet: bool,
    total_sectors: usize,
    path_l: usize,
    path_m: usize,
    root: usize,
    stamp: Stamp,
}

impl Descriptor<'_> {
    fn bytes(&self) -> Vec<u8> {
        let mut d = vec![0u8; SECTOR];
        d[0] = self.kind;
        d[1..6].copy_from_slice(b"CD001");
        d[6] = 1;
        self.text(&mut d[8..40], "");
        self.text(&mut d[40..72], self.label);
        d[80..88].copy_from_slice(&both32(self.total_sectors as u32));
        if self.joliet {
            // UCS-2 level 3.
            d[88..91].copy_from_slice(b"%/E");
        }
        d[120..124].copy_from_slice(&both16(1));
        d[124..128].copy_from_slice(&both16(1));
        d[128..132].copy_from_slice(&both16(SECTOR as u16));
        d[132..140].copy_from_slice(&both32(PATH_TABLE_LEN));
        d[140..144].copy_from_slice(&(self.path_l as u32).to_le_bytes());
        d[148..152].copy_from_slice(&(self.path_m as u32).to_be_bytes());
        let root = record(self.root, SECTOR, true, &[0], self.stamp);
        d[156..156 + root.len()].copy_from_slice(&root);
        for range in [190..318, 318..446, 446..574, 574..702, 702..739, 739..776, 776..813] {
            self.text(&mut d[range], "");
        }
        let stamp = self.stamp.descriptor();
        d[813..830].copy_from_slice(&stamp);
        d[830..847].copy_from_slice(&stamp);
        d[847..863].copy_from_slice(b"0000000000000000");
        d[864..880].copy_from_slice(b"0000000000000000");
        d[881] = 1;
        d
    }

    /// Fill a text field, padded with spaces: plain ASCII in the primary descriptor, UCS-2 in the Joliet one.
    fn text(&self, field: &mut [u8], value: &str) {
        if self.joliet {
            let mut units: Vec<u8> = value.encode_utf16().flat_map(u16::to_be_bytes).collect();
            units.truncate(field.len() & !1);
            while units.len() + 2 <= field.len() {
                units.extend_from_slice(&[0, b' ']);
            }
            field[..units.len()].copy_from_slice(&units);
        } else {
            field.fill(b' ');
            let n = value.len().min(field.len());
            field[..n].copy_from_slice(&value.as_bytes()[..n]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal reader for the discs [`build`] writes, written from the standard rather than from the writer, so the
    /// two check each other.
    struct Reader<'a>(&'a [u8]);

    impl<'a> Reader<'a> {
        fn sector(&self, n: usize) -> &'a [u8] {
            &self.0[n * SECTOR..(n + 1) * SECTOR]
        }
        fn le32(b: &[u8]) -> usize {
            u32::from_le_bytes(b[..4].try_into().unwrap()) as usize
        }
        fn be32(b: &[u8]) -> usize {
            u32::from_be_bytes(b[..4].try_into().unwrap()) as usize
        }
        /// The volume descriptors, from sector 16 to the terminator.
        fn descriptors(&self) -> Vec<&'a [u8]> {
            let mut out = Vec::new();
            for n in 16.. {
                let s = self.sector(n);
                assert_eq!(&s[1..6], b"CD001", "sector {n} isn't a volume descriptor");
                if s[0] == 255 {
                    break;
                }
                out.push(s);
            }
            out
        }
        /// The files in the root folder a descriptor points at, as (name bytes, data).
        fn root_files(&self, vd: &[u8]) -> Vec<(Vec<u8>, &'a [u8])> {
            let root = &vd[156..190];
            let extent = Self::le32(&root[2..]);
            assert_eq!(extent, Self::be32(&root[6..]), "both-endian extent disagrees");
            let len = Self::le32(&root[10..]);
            let dir = &self.0[extent * SECTOR..extent * SECTOR + len];
            let mut out = Vec::new();
            let mut at = 0;
            while at < dir.len() && dir[at] != 0 {
                let r = &dir[at..at + dir[at] as usize];
                let name_len = r[32] as usize;
                let name = r[33..33 + name_len].to_vec();
                if r[25] & 2 == 0 {
                    let ext = Self::le32(&r[2..]);
                    let size = Self::le32(&r[10..]);
                    assert_eq!(size, Self::be32(&r[14..]), "both-endian size disagrees");
                    out.push((name, &self.0[ext * SECTOR..ext * SECTOR + size]));
                }
                at += r.len();
            }
            out
        }
    }

    fn sample() -> Vec<u8> {
        build(
            "CIDATA",
            &[
                IsoFile {
                    name: "user-data",
                    data: b"#cloud-config\n",
                },
                IsoFile {
                    name: "meta-data",
                    data: &[b'x'; 3000],
                },
                IsoFile {
                    name: "network-config",
                    data: b"version: 2\n",
                },
            ],
            Stamp::from_unix(1_766_275_200),
        )
    }

    #[test]
    fn dates_are_worked_out_from_unix_time() {
        assert_eq!(
            Stamp::from_unix(0),
            Stamp {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0
            }
        );
        // 2024-02-29 12:34:56 UTC, a leap day.
        assert_eq!(
            Stamp::from_unix(1_709_210_096),
            Stamp {
                year: 2024,
                month: 2,
                day: 29,
                hour: 12,
                minute: 34,
                second: 56
            }
        );
    }

    #[test]
    fn the_disc_has_a_primary_and_a_joliet_descriptor_with_the_label() {
        let img = sample();
        assert_eq!(img.len() % SECTOR, 0);
        let r = Reader(&img);
        let vds = r.descriptors();
        assert_eq!(vds.len(), 2);
        assert_eq!(vds[0][0], 1);
        assert_eq!(&vds[0][40..46], b"CIDATA");
        assert_eq!(vds[0][46], b' ');
        assert_eq!(vds[1][0], 2);
        assert_eq!(&vds[1][88..91], b"%/E");
        let label: Vec<u16> = vds[1][40..72]
            .chunks(2)
            .map(|c| u16::from_be_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&label).unwrap().trim_end(), "CIDATA");
        // The volume size matches the image.
        assert_eq!(Reader::le32(&vds[0][80..]) * SECTOR, img.len());
    }

    #[test]
    fn joliet_names_are_the_real_names_and_point_at_the_data() {
        let img = sample();
        let r = Reader(&img);
        let vds = r.descriptors();
        let files: Vec<(String, Vec<u8>)> = r
            .root_files(vds[1])
            .into_iter()
            .map(|(name, data)| {
                let units: Vec<u16> = name.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
                (String::from_utf16(&units).unwrap(), data.to_vec())
            })
            .collect();
        let names: Vec<&str> = files.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, ["meta-data", "network-config", "user-data"]);
        assert_eq!(files[2].1, b"#cloud-config\n");
        assert_eq!(files[0].1, vec![b'x'; 3000]);
    }

    #[test]
    fn primary_names_are_valid_8_3_names_for_the_same_data() {
        let img = sample();
        let r = Reader(&img);
        let vds = r.descriptors();
        let files = r.root_files(vds[0]);
        let names: Vec<String> = files
            .iter()
            .map(|(n, _)| String::from_utf8(n.clone()).unwrap())
            .collect();
        assert_eq!(names, ["META_DAT.;1", "NETWORK_.;1", "USER_DAT.;1"]);
        for n in &names {
            assert!(
                n.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || "_.;".contains(c))
            );
        }
        assert_eq!(files[2].1, b"#cloud-config\n");
    }

    #[test]
    fn path_tables_point_at_the_roots() {
        let img = sample();
        let r = Reader(&img);
        let vds = r.descriptors();
        for vd in vds {
            let l = Reader::le32(&vd[140..]);
            let m = Reader::be32(&vd[148..]);
            let root = Reader::le32(&vd[156 + 2..]);
            assert_eq!(Reader::le32(&r.sector(l)[2..]), root);
            assert_eq!(Reader::be32(&r.sector(m)[2..]), root);
        }
    }
}

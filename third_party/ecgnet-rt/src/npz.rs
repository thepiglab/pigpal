//! Minimal reader for the `.npz` files `np.savez` writes: a zip archive of stored (uncompressed) `.npy` members, with
//! zip64 extra fields (numpy opens every member with `force_zip64=True`). Arrays are decoded to owned vectors and the
//! archive bytes can be dropped right after, so a loaded model holds its weights once.

use std::collections::HashMap;

use crate::Error;

/// Element data of one array.
#[derive(Debug, Clone)]
pub enum Data {
    F32(Vec<f32>),
    F64(Vec<f64>),
    I64(Vec<i64>),
    U8(Vec<u8>),
    Str(String),
}

#[derive(Debug, Clone)]
pub struct Array {
    pub shape: Vec<usize>,
    pub data: Data,
}

impl Array {
    pub fn len(&self) -> usize {
        self.shape.iter().product()
    }
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// Values as f32 (f64 and integers are converted).
    pub fn to_f32(&self) -> Result<Vec<f32>, Error> {
        Ok(match &self.data {
            Data::F32(v) => v.clone(),
            Data::F64(v) => v.iter().map(|&x| x as f32).collect(),
            Data::I64(v) => v.iter().map(|&x| x as f32).collect(),
            Data::U8(v) => v.iter().map(|&x| x as f32).collect(),
            Data::Str(_) => return Err(Error::Format("string array where numbers were expected".into())),
        })
    }
    pub fn into_f32(self) -> Result<Vec<f32>, Error> {
        match self.data {
            Data::F32(v) => Ok(v),
            _ => self.to_f32(),
        }
    }
    pub fn to_f64(&self) -> Result<Vec<f64>, Error> {
        Ok(match &self.data {
            Data::F32(v) => v.iter().map(|&x| x as f64).collect(),
            Data::F64(v) => v.clone(),
            Data::I64(v) => v.iter().map(|&x| x as f64).collect(),
            Data::U8(v) => v.iter().map(|&x| x as f64).collect(),
            Data::Str(_) => return Err(Error::Format("string array where numbers were expected".into())),
        })
    }
    pub fn to_i64(&self) -> Result<Vec<i64>, Error> {
        Ok(match &self.data {
            Data::I64(v) => v.clone(),
            Data::U8(v) => v.iter().map(|&x| x as i64).collect(),
            Data::F32(v) => v.iter().map(|&x| x as i64).collect(),
            Data::F64(v) => v.iter().map(|&x| x as i64).collect(),
            Data::Str(_) => return Err(Error::Format("string array where integers were expected".into())),
        })
    }
    pub fn as_str(&self) -> Option<&str> {
        match &self.data {
            Data::Str(s) => Some(s),
            _ => None,
        }
    }
}

fn u16le(b: &[u8], o: usize) -> Result<u16, Error> {
    b.get(o..o + 2).map(|s| u16::from_le_bytes([s[0], s[1]])).ok_or_else(|| Error::Format("truncated zip".into()))
}
fn u32le(b: &[u8], o: usize) -> Result<u32, Error> {
    b.get(o..o + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| Error::Format("truncated zip".into()))
}
fn u64le(b: &[u8], o: usize) -> Result<u64, Error> {
    b.get(o..o + 8)
        .map(|s| u64::from_le_bytes(s.try_into().unwrap()))
        .ok_or_else(|| Error::Format("truncated zip".into()))
}

/// Member name -> byte range of its (stored) contents.
pub fn zip_members(b: &[u8]) -> Result<Vec<(String, std::ops::Range<usize>)>, Error> {
    // end of central directory: last occurrence of PK\5\6 (a comment may follow it)
    if b.len() < 22 {
        return Err(Error::Format("not a zip file".into()));
    }
    let mut eocd = None;
    let lo = b.len().saturating_sub(22 + 65535);
    let mut i = b.len() - 22;
    loop {
        if &b[i..i + 4] == b"PK\x05\x06" {
            eocd = Some(i);
            break;
        }
        if i == lo {
            break;
        }
        i -= 1;
    }
    let e = eocd.ok_or_else(|| Error::Format("zip end record not found".into()))?;
    let mut n_entries = u16le(b, e + 10)? as u64;
    let mut cd_off = u32le(b, e + 16)? as u64;
    if (n_entries == 0xFFFF || cd_off == 0xFFFF_FFFF) && e >= 20 && &b[e - 20..e - 16] == b"PK\x06\x07" {
        let z64 = u64le(b, e - 12)? as usize; // zip64 end of central directory record
        if b.get(z64..z64 + 4) != Some(b"PK\x06\x06") {
            return Err(Error::Format("bad zip64 end record".into()));
        }
        n_entries = u64le(b, z64 + 32)?;
        cd_off = u64le(b, z64 + 48)?;
    }
    let mut out = Vec::with_capacity(n_entries as usize);
    let mut p = cd_off as usize;
    for _ in 0..n_entries {
        if b.get(p..p + 4) != Some(b"PK\x01\x02") {
            return Err(Error::Format("bad zip central directory".into()));
        }
        let method = u16le(b, p + 10)?;
        let mut csize = u32le(b, p + 20)? as u64;
        let mut usize_ = u32le(b, p + 24)? as u64;
        let nlen = u16le(b, p + 28)? as usize;
        let xlen = u16le(b, p + 30)? as usize;
        let clen = u16le(b, p + 32)? as usize;
        let mut loff = u32le(b, p + 42)? as u64;
        let name = String::from_utf8_lossy(b.get(p + 46..p + 46 + nlen).ok_or_else(|| Error::Format("truncated zip".into()))?)
            .into_owned();
        // zip64 extra: the 0xFFFFFFFF fields in order uncompressed, compressed, offset
        let mut x = p + 46 + nlen;
        let xend = x + xlen;
        while x + 4 <= xend {
            let id = u16le(b, x)?;
            let sz = u16le(b, x + 2)? as usize;
            if id == 1 {
                let mut q = x + 4;
                if usize_ == 0xFFFF_FFFF {
                    usize_ = u64le(b, q)?;
                    q += 8;
                }
                if csize == 0xFFFF_FFFF {
                    csize = u64le(b, q)?;
                    q += 8;
                }
                if loff == 0xFFFF_FFFF {
                    loff = u64le(b, q)?;
                }
            }
            x += 4 + sz;
        }
        if method != 0 {
            return Err(Error::Format(format!("{name}: compressed zip member (use np.savez, not savez_compressed)")));
        }
        if csize != usize_ {
            return Err(Error::Format(format!("{name}: stored member with differing sizes")));
        }
        let l = loff as usize;
        if b.get(l..l + 4) != Some(b"PK\x03\x04") {
            return Err(Error::Format(format!("{name}: bad local header")));
        }
        let start = l + 30 + u16le(b, l + 26)? as usize + u16le(b, l + 28)? as usize;
        let end = start + csize as usize;
        if end > b.len() {
            return Err(Error::Format(format!("{name}: truncated")));
        }
        out.push((name, start..end));
        p += 46 + nlen + xlen + clen;
    }
    Ok(out)
}

fn header_field<'a>(h: &'a str, key: &str) -> Option<&'a str> {
    let k = format!("'{key}'");
    let i = h.find(&k)? + k.len();
    let rest = h[i..].trim_start().strip_prefix(':')?.trim_start();
    Some(rest)
}

/// Decode one `.npy` file (version 1 to 3, C order, little endian).
pub fn parse_npy(b: &[u8]) -> Result<Array, Error> {
    if b.len() < 10 || &b[..6] != b"\x93NUMPY" {
        return Err(Error::Format("not an npy array".into()));
    }
    let (hlen, hstart) = if b[6] == 1 { (u16le(b, 8)? as usize, 10) } else { (u32le(b, 8)? as usize, 12) };
    let h = std::str::from_utf8(b.get(hstart..hstart + hlen).ok_or_else(|| Error::Format("truncated npy".into()))?)
        .map_err(|_| Error::Format("npy header not utf-8".into()))?;
    let descr = header_field(h, "descr").ok_or_else(|| Error::Format("npy header without descr".into()))?;
    let descr = descr.trim_start_matches(['\'', '"']);
    let descr = &descr[..descr.find(['\'', '"']).unwrap_or(descr.len())];
    let fortran = header_field(h, "fortran_order").map(|s| s.starts_with("True")).unwrap_or(false);
    let shp = header_field(h, "shape").ok_or_else(|| Error::Format("npy header without shape".into()))?;
    let shp = &shp[1..shp.find(')').ok_or_else(|| Error::Format("bad npy shape".into()))?];
    let shape: Vec<usize> = shp
        .split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse::<usize>().map_err(|_| Error::Format(format!("bad npy shape {shp}"))))
        .collect::<Result<_, _>>()?;
    let n: usize = shape.iter().product();
    if fortran && shape.len() > 2 {
        return Err(Error::Format("Fortran-order arrays of more than 2 dimensions are not supported".into()));
    }
    let d = &b[hstart + hlen..];
    let need = |w: usize| -> Result<&[u8], Error> {
        d.get(..n * w).ok_or_else(|| Error::Format("npy data truncated".into()))
    };
    let data = match descr {
        "<f4" => Data::F32(need(4)?.chunks_exact(4).map(|c| f32::from_le_bytes(c.try_into().unwrap())).collect()),
        "<f8" => Data::F64(need(8)?.chunks_exact(8).map(|c| f64::from_le_bytes(c.try_into().unwrap())).collect()),
        "<f2" => Data::F32(
            need(2)?.chunks_exact(2).map(|c| crate::f16::f16_bits_to_f32(u16::from_le_bytes([c[0], c[1]]))).collect(),
        ),
        "<i8" => Data::I64(need(8)?.chunks_exact(8).map(|c| i64::from_le_bytes(c.try_into().unwrap())).collect()),
        "<i4" => Data::I64(need(4)?.chunks_exact(4).map(|c| i32::from_le_bytes(c.try_into().unwrap()) as i64).collect()),
        "<u4" => Data::I64(need(4)?.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap()) as i64).collect()),
        "<i2" => Data::I64(need(2)?.chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]]) as i64).collect()),
        "|u1" | "<u1" | "|b1" => Data::U8(need(1)?.to_vec()),
        "|i1" => Data::I64(need(1)?.iter().map(|&c| c as i8 as i64).collect()),
        s if s.starts_with("<U") => {
            let w: usize = s[2..].parse().map_err(|_| Error::Format(format!("bad dtype {s}")))?;
            let raw = need(4 * w)?;
            let mut out = String::new();
            for c in raw.chunks_exact(4) {
                let u = u32::from_le_bytes(c.try_into().unwrap());
                if u == 0 {
                    break;
                }
                out.push(char::from_u32(u).unwrap_or('\u{fffd}'));
            }
            Data::Str(out)
        }
        s => return Err(Error::Format(format!("unsupported npy dtype {s}"))),
    };
    let data = if fortran && shape.len() == 2 { transpose_f(data, shape[0], shape[1]) } else { data };
    Ok(Array { shape, data })
}

/// Column-major [r, c] data to row-major.
fn transpose_f(d: Data, r: usize, c: usize) -> Data {
    fn t<T: Copy>(v: Vec<T>, r: usize, c: usize) -> Vec<T> {
        (0..r * c).map(|k| v[(k % c) * r + k / c]).collect()
    }
    match d {
        Data::F32(v) => Data::F32(t(v, r, c)),
        Data::F64(v) => Data::F64(t(v, r, c)),
        Data::I64(v) => Data::I64(t(v, r, c)),
        Data::U8(v) => Data::U8(t(v, r, c)),
        s => s,
    }
}

/// All arrays of an `.npz` (member names without the `.npy` suffix).
pub fn read_npz(bytes: &[u8]) -> Result<HashMap<String, Array>, Error> {
    let mut out = HashMap::new();
    for (name, r) in zip_members(bytes)? {
        let key = name.strip_suffix(".npy").unwrap_or(&name).to_string();
        out.insert(key, parse_npy(&bytes[r])?);
    }
    Ok(out)
}

/// Write arrays as an `.npz` numpy can read (stored members, used for test fixtures and outputs).
pub fn write_npz(arrays: &[(&str, &[usize], &[f32])]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, shape, data) in arrays {
        let shp = match shape.len() {
            0 => "()".to_string(),
            1 => format!("({},)", shape[0]),
            _ => format!("({})", shape.iter().map(|s| s.to_string()).collect::<Vec<_>>().join(", ")),
        };
        let mut h = format!("{{'descr': '<f4', 'fortran_order': False, 'shape': {shp}, }}");
        while (10 + h.len() + 1) % 64 != 0 {
            h.push(' ');
        }
        h.push('\n');
        let mut body = b"\x93NUMPY\x01\x00".to_vec();
        body.extend_from_slice(&(h.len() as u16).to_le_bytes());
        body.extend_from_slice(h.as_bytes());
        for v in data.iter() {
            body.extend_from_slice(&v.to_le_bytes());
        }
        let fname = format!("{name}.npy");
        let crc = crc32(&body);
        let off = out.len() as u32;
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&(fname.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(fname.as_bytes());
        out.extend_from_slice(&body);
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&[20, 0, 20, 0, 0, 0, 0, 0, 0, 0, 0x21, 0]);
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&(body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(body.len() as u32).to_le_bytes());
        central.extend_from_slice(&(fname.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0u8; 12]);
        central.extend_from_slice(&off.to_le_bytes());
        central.extend_from_slice(fname.as_bytes());
    }
    let cd_off = out.len() as u32;
    let n = arrays.len() as u16;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_off.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn crc32(b: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &x in b {
        c ^= x as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
        }
    }
    !c
}

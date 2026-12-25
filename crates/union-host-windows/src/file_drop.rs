//! Bounded DROPFILES packing. A Windows adapter owns the HGLOBAL and the
//! clipboard; these functions know only the DROPFILES byte format.
const HEADER: usize = 20;
const MAX_PATH_UNITS: usize = 32_767;
pub(crate) const MAX_DROP_BYTES: usize = 8 * 1024 * 1024;
const MAX_FILES: usize = union_core::transfer::Limits::ENTRIES;

pub(crate) fn decode(buf: &[u8]) -> Option<Vec<String>> {
    if !(HEADER..=MAX_DROP_BYTES).contains(&buf.len()) {
        return None;
    }
    let start = u32::from_le_bytes(buf[..4].try_into().ok()?) as usize;
    // No ACP conversion. Explorer's native list uses wide DROPFILES.
    if start < HEADER || !start.is_multiple_of(2) || buf[16..20] == [0; 4] {
        return None;
    }
    let mut paths = Vec::new();
    let mut path = Vec::new();
    for units in buf.get(start..)?.chunks_exact(2) {
        let unit = u16::from_le_bytes(units.try_into().ok()?);
        if unit != 0 {
            if path.len() == MAX_PATH_UNITS {
                return None;
            }
            path.push(unit);
        } else if path.is_empty() {
            return (!paths.is_empty()).then_some(paths);
        } else {
            if paths.len() == MAX_FILES {
                return None;
            }
            paths.push(String::from_utf16(&path).ok()?);
            path.clear();
        }
    }
    None
}

pub(crate) fn encode<'a>(paths: impl ExactSizeIterator<Item = &'a str>) -> Option<Vec<u8>> {
    if !(1..=MAX_FILES).contains(&paths.len()) {
        return None;
    }
    let mut out = vec![0; HEADER];
    out[..4].copy_from_slice(&(HEADER as u32).to_le_bytes());
    out[16] = 1;
    for path in paths {
        if path.is_empty() || path.contains('\0') {
            return None;
        }
        for (i, u) in path.encode_utf16().enumerate() {
            if i == MAX_PATH_UNITS || out.len() > MAX_DROP_BYTES - 6 {
                return None;
            }
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&[0; 2]);
    }
    out.extend_from_slice(&[0; 2]);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn file_clipboard_dropfiles_preserves_unicode_and_requires_terminated_list() {
        let names = [r"C:\Synthetic\你好.txt", r"D:\Synthetic\résumé"];
        let mut bytes = encode(names.into_iter()).unwrap();
        assert_eq!(decode(&bytes).unwrap(), names);
        bytes.truncate(bytes.len() - 2);
        assert!(decode(&bytes).is_none());
        let mut bad = encode(names.into_iter()).unwrap();
        bad[16] = 0;
        assert!(decode(&bad).is_none());
        bad[0] = HEADER as u8 - 2;
        bad[16] = 1;
        assert!(decode(&bad).is_none());
        assert!(encode(["embedded\0nul"].into_iter()).is_none());
    }
}

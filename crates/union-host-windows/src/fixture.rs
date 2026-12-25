//! Synthetic fixture policy and exclusive local export; no native capture types.
use crate::codec::{self, ParsedH264};
#[cfg(any(windows, test))]
use std::fs::File;
use std::io;
#[cfg(any(windows, test))]
use std::io::Write;
use std::path::{Path, PathBuf};

#[cfg(windows)]
#[path = "fixture_windows_path.rs"]
pub(crate) mod windows_path;
#[cfg(all(windows, target_arch = "aarch64"))]
pub(crate) use windows_path::BenchmarkDir;

pub const SOURCE: &str = "WINDOWS_SYNTHETIC_TEXT_CARD";
pub const WIDTH: u32 = 1920;
pub const HEIGHT: u32 = 1080;
pub const MAX_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FixturePath(PathBuf);

impl FixturePath {
    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        let error = "--synthetic-fixture needs an unambiguous local .h264 path (no device names, network paths or streams)";
        let path = Path::new(raw);
        if raw.starts_with(['-', '\\'])
            || raw.starts_with("//")
            || raw.trim() != raw
            || raw.ends_with("/.")
            || raw.ends_with("\\.")
        {
            return Err(error);
        }
        // Accept an ordinary absolute drive path or a relative path on Windows.
        // Do not let Win32 normalize a device, stream or ambiguous component.
        let rest = match raw.as_bytes() {
            [letter, b':', b'\\' | b'/', ..] if cfg!(windows) && letter.is_ascii_alphabetic() => {
                &raw[3..]
            }
            _ if !cfg!(windows) => raw.strip_prefix('/').unwrap_or(raw),
            _ => raw,
        };
        if rest
            .split(['/', '\\'])
            .any(|part| part != "." && !unambiguous_component(part))
            || !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("h264"))
        {
            return Err(error);
        }
        Ok(Self(path.to_owned()))
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

fn unambiguous_component(part: &str) -> bool {
    let base = part
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    !part.is_empty()
        && !part.ends_with(['.', ' '])
        && !part
            .chars()
            .any(|ch| ch.is_control() || "\\/<>:\"|?*".contains(ch))
        && !matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        )
        && !base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|suffix| {
                matches!(
                    suffix,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
}

/// The known one-picture export subset: optional AUD/SEI, exactly one SPS then
/// one PPS, and one IDR NAL. This validates framing, not a decoded picture.
pub fn canonical_nal_order(nals: &[u8]) -> bool {
    let nals = nals.strip_prefix(&[9]).unwrap_or(nals);
    matches!(nals, [7, 8, 5] | [6, 7, 8, 5] | [7, 8, 6, 5])
}

pub fn validate_size(len: usize) -> Result<(), &'static str> {
    if !(1..=MAX_BYTES).contains(&len) {
        return Err("synthetic H.264 sample must be nonempty and at most 4 MiB");
    }
    Ok(())
}

pub fn validate_parsed(parsed: &ParsedH264<'_>) -> Result<(), &'static str> {
    if parsed.layout != "annex_b" {
        return Err("synthetic export requires original Annex B; AVCC is unsupported");
    }
    let ([sps], [pps], Some(idr)) = (
        parsed.sps.as_slice(),
        parsed.pps.as_slice(),
        parsed.first_idr,
    ) else {
        return Err("synthetic export requires actual in-band SPS, PPS and IDR");
    };
    if !canonical_nal_order(&parsed.nal_types)
        || !(5..=4096).contains(&sps.len())
        || !(2..=4096).contains(&pps.len())
    {
        return Err(
            "synthetic export requires one in-band SPS then PPS before a single IDR; no bitstream reconstruction",
        );
    }
    validate_picture_prefix(sps, pps, idr)
        .ok_or("synthetic SPS/PPS/first IDR slice headers are invalid or disagree")
}

fn validate_picture_prefix(sps: &[u8], pps: &[u8], idr: &[u8]) -> Option<()> {
    if [sps, pps, idr].iter().any(|nal| nal[0] & 0x60 == 0) {
        return None;
    }
    // The configured Baseline profile plus its two fixed bytes precede the
    // SPS ID. Nonzero profile_idc makes this an unambiguous prefix.
    if sps[1] != 66 {
        return None;
    }
    let sps_id = PrefixBits::new(sps.get(4..)?)?.ue(31)?;
    let mut pps = PrefixBits::new(pps.get(1..)?)?;
    let pps_id = pps.ue(255)?;
    if pps.ue(31)? != sps_id {
        return None;
    }
    let mut slice = PrefixBits::new(idr.get(1..)?)?;
    (slice.ue(0)? == 0 && slice.ue(9)? % 5 == 2 && slice.ue(255)? == pps_id).then_some(())
}

/// Only inspect the bounded RBSP prefix needed for the parameter-set IDs
/// and first I-slice fields. The receiving decoder verifies the picture.
struct PrefixBits {
    bytes: [u8; 5],
    len: usize,
    bit: usize,
}

impl PrefixBits {
    fn new(encoded: &[u8]) -> Option<Self> {
        let mut prefix = Self {
            bytes: [0; 5],
            len: 0,
            bit: 0,
        };
        let mut zeros = 0;
        for (index, &byte) in encoded.iter().enumerate() {
            if zeros == 2 && byte == 3 {
                if *encoded.get(index + 1)? > 3 {
                    return None;
                }
                zeros = 0;
                continue;
            }
            prefix.bytes[prefix.len] = byte;
            prefix.len += 1;
            if prefix.len == prefix.bytes.len() {
                break;
            }
            zeros = if byte == 0 { zeros + 1 } else { 0 };
        }
        Some(prefix)
    }

    fn bit(&mut self) -> Option<u32> {
        if self.bit >= self.len * 8 {
            return None;
        }
        let value = (self.bytes[self.bit / 8] >> (7 - self.bit % 8)) & 1;
        self.bit += 1;
        Some(u32::from(value))
    }

    fn ue(&mut self, max: u32) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
            if (1 << zeros) - 1 > max {
                return None;
            }
        }
        let mut suffix = 0;
        for _ in 0..zeros {
            suffix = (suffix << 1) | self.bit()?;
        }
        let value = (1 << zeros) - 1 + suffix;
        (value <= max).then_some(value)
    }
}

pub fn validate_bytes(bytes: &[u8]) -> Result<ParsedH264<'_>, &'static str> {
    validate_size(bytes.len())?;
    let parsed = codec::parse_h264(bytes, None)?;
    validate_parsed(&parsed)?;
    Ok(parsed)
}

#[cfg(any(windows, test))]
fn write_checked(file: &mut File, bytes: &[u8]) -> io::Result<()> {
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(
            "new fixture destination is not a regular file",
        ));
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    if file.metadata()?.len() != bytes.len() as u64 {
        return Err(io::Error::other("written fixture length mismatch"));
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn raw_volume_root(mapping: &[u16]) -> Option<String> {
    // Accept one ordinary kernel disk-volume target, never a redirector,
    // SUBST path, or a target with extra components.
    let nul = mapping.iter().position(|&w| w == 0)?;
    if mapping[nul..].iter().any(|&w| w != 0) {
        return None;
    }
    let mut target = String::from_utf16(&mapping[..nul]).ok()?;
    let volume_number = target.strip_prefix(r"\Device\HarddiskVolume")?;
    if volume_number.is_empty() || !volume_number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    target.push('\\'); // Open the file-system root directory, not the raw volume.
    Some(target)
}

#[cfg(any(windows, test))]
fn with_verified_parent<D, T>(
    open_root: impl FnOnce() -> io::Result<D>,
    verify_root: impl FnOnce(&D) -> io::Result<()>,
    directories: &[&str],
    open_plain_child: impl Fn(&D, &str) -> io::Result<D>,
    use_parent: impl FnOnce(&D) -> io::Result<T>,
) -> io::Result<T> {
    let root = open_root()?;
    verify_root(&root)?;
    // Keep every ancestor pinned through creation, writing and cleanup.
    let mut handles = vec![root];
    for name in directories {
        let child = open_plain_child(handles.last().unwrap(), name)?;
        handles.push(child);
    }
    use_parent(handles.last().unwrap())
}

#[cfg(any(windows, test))]
fn write_new(
    mut file: File,
    remove_owned: impl FnOnce(&File) -> io::Result<()>,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    if let Err(error) = write(&mut file) {
        return Err(after_cleanup(error, remove_owned(&file)));
    }
    Ok(())
}

#[cfg(any(windows, test))]
fn after_cleanup(error: io::Error, cleanup: io::Result<()>) -> io::Error {
    match cleanup {
        Ok(()) => error,
        Err(cleanup) => io::Error::other(format!(
            "{error}; cleanup of owned partial file failed: {cleanup}"
        )),
    }
}

#[cfg(all(test, not(windows)))]
fn write_fixture(path: &Path, write: impl FnOnce(&mut File) -> io::Result<()>) -> io::Result<()> {
    // This path-based implementation is only for freshly owned test scratch.
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    write_new(file, |_| std::fs::remove_file(path), write)
}

#[cfg(windows)]
use windows_path::write_fixture;

pub fn publish(path: &FixturePath, bytes: &[u8]) -> io::Result<()> {
    #[cfg(any(windows, test))]
    {
        // The supervisor has already validated the H.264 framing and report.
        validate_size(bytes.len()).map_err(io::Error::other)?;
        write_fixture(path.as_path(), |file| write_checked(file, bytes))
    }
    #[cfg(not(any(windows, test)))]
    {
        let _ = (path, bytes);
        Err(io::Error::other(
            "fixture publishing requires Windows ARM64",
        ))
    }
}

// Framing/header probes only. Never claim these arrays are decodable video.
#[cfg(test)]
pub const TEST_ANNEX_B: &[u8] = &[
    0, 0, 0, 1, 0x09, 0x10, // AUD
    0, 0, 0, 1, 0x67, 66, 0, 40, 0xa0, // SPS id=0
    0, 0, 1, 0x68, 0xe0, // PPS id=0, SPS id=0
    0, 0, 1, 0x65, 0xb8, 0xff, 0x0a, // first MB=0, I slice, PPS id=0
];

#[cfg(test)]
pub struct TestDirectory(PathBuf);

#[cfg(test)]
impl TestDirectory {
    pub fn new() -> Self {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        #[cfg(not(windows))]
        let scratch = std::env::temp_dir();
        #[cfg(windows)]
        let scratch = {
            let scratch = std::env::current_dir().unwrap().join("target");
            std::fs::create_dir_all(&scratch).unwrap();
            scratch
        };
        let path = scratch.join(format!(
            "union-fixture-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    pub fn child(&self, name: &str) -> FixturePath {
        FixturePath::parse(self.0.join(name).to_str().unwrap()).unwrap()
    }
}

#[cfg(test)]
impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn volume_mapping_requires_one_direct_disk_root() {
        let wide = |s: &str| s.encode_utf16().collect::<Vec<_>>();
        assert_eq!(
            raw_volume_root(&wide("\\Device\\HarddiskVolume3\0\0")).as_deref(),
            Some(r"\Device\HarddiskVolume3\")
        );
        for bad in [
            "\\Device\\HarddiskVolume3",
            "\\Device\\HarddiskVolume\0",
            "\\Device\\HarddiskVolume3\\dir\0",
            "\\Device\\HarddiskVolume3\0\\Device\\HarddiskVolume4\0\0",
            "\\Device\\HarddiskVolumeShadowCopy3\0",
            "\\Device\\LanmanRedirector\0",
            "\\??\\C:\\dir\0",
        ] {
            assert!(raw_volume_root(&wide(bad)).is_none(), "accepted {bad:?}");
        }
        assert!(raw_volume_root(&[0xD800, 0]).is_none());
    }

    #[test]
    fn creation_receives_only_the_parent_reached_from_the_verified_root() {
        let events = RefCell::new(Vec::new());
        let result = with_verified_parent(
            || {
                events.borrow_mut().push("open root");
                Ok(10)
            },
            |root| {
                assert_eq!(*root, 10);
                events.borrow_mut().push("verify opened root");
                Ok(())
            },
            &["outer", "inner"],
            |parent, name| {
                let event = match name {
                    "outer" => {
                        assert_eq!(*parent, 10);
                        "outer"
                    }
                    "inner" => {
                        assert_eq!(*parent, 11);
                        "inner"
                    }
                    _ => panic!("unexpected component"),
                };
                events.borrow_mut().push(event);
                Ok(parent + 1)
            },
            |parent| {
                assert_eq!(*parent, 12);
                events.borrow_mut().push("create relative leaf");
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(
            events.into_inner(),
            [
                "open root",
                "verify opened root",
                "outer",
                "inner",
                "create relative leaf"
            ]
        );
    }

    #[test]
    fn rejected_root_or_directory_stops_before_file_creation() {
        for (root_passes, expected) in [(false, "not local"), (true, "not a plain directory")] {
            let result = with_verified_parent(
                || Ok(10),
                |_| {
                    if root_passes {
                        Ok(())
                    } else {
                        Err(io::Error::other(expected))
                    }
                },
                &["outer", "inner"],
                |parent, name| {
                    assert!(root_passes);
                    assert_eq!((*parent, name), (10, "outer"));
                    Err(io::Error::other(expected))
                },
                |_| -> io::Result<()> { panic!("attempted file creation") },
            );
            assert_eq!(result.unwrap_err().to_string(), expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_relative_leaf_is_created_once_in_the_nested_directory() {
        let dir = TestDirectory::new();
        std::fs::create_dir(dir.0.join("nested")).unwrap();
        let path = dir.child("nested/card.h264");
        let sibling = dir.child("card.h264");
        std::fs::write(sibling.as_path(), b"sibling").unwrap();
        publish(&path, TEST_ANNEX_B).unwrap();
        assert_eq!(std::fs::read(path.as_path()).unwrap(), TEST_ANNEX_B);
        let mut replacement = TEST_ANNEX_B.to_vec();
        replacement.push(0x55);
        assert!(validate_bytes(&replacement).is_ok());
        assert_eq!(
            publish(&path, &replacement).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(std::fs::read(path.as_path()).unwrap(), TEST_ANNEX_B);
        assert_eq!(std::fs::read(sibling.as_path()).unwrap(), b"sibling");
    }

    #[test]
    fn fixture_path_rejects_ambiguous_destinations() {
        for bad in [
            "",
            "--new.h264",
            "file.mp4",
            "file.h264 ",
            "path./file.h264",
            "path/../file.h264",
            "file.h264/",
            "file.h264/.",
            "file:stream.h264",
            r"C:file.h264",
            r"\file.h264",
            r"\\server\share\file.h264",
            r"\\?\C:\file.h264",
            r"\\.\pipe\file.h264",
            "nul.h264",
            "COM¹.h264",
            "NUL .h264",
            "a\0.h264",
        ] {
            assert!(FixturePath::parse(bad).is_err(), "accepted {bad:?}");
        }
        for good in [
            "new.h264",
            "./new text card.h264",
            "plain/directory/new.H264",
        ] {
            assert_eq!(
                FixturePath::parse(good).unwrap().as_path().as_os_str(),
                good
            );
        }
        #[cfg(windows)]
        assert!(FixturePath::parse(r"C:\Users\Public\new.h264").is_ok());
    }

    #[test]
    fn annex_b_fixture_requires_matching_sps_pps_and_first_idr_headers() {
        let parsed = validate_bytes(TEST_ANNEX_B).unwrap();
        assert_eq!(parsed.nal_types, [9, 7, 8, 5]);
        for nals in [
            &[9, 7, 5][..],
            &[9, 8, 7, 5],
            &[7, 8, 1],
            &[5, 7, 8],
            &[7, 8, 5, 5],
            &[7, 8, 5, 9],
        ] {
            assert!(!canonical_nal_order(nals));
        }
        for (index, replacement) in [
            (14, 0x40),
            (19, 0x50),
            (23, 0x05),
            (24, 0x58),
            (24, 0xb4),
            (24, 0xe0),
        ] {
            let mut mutated = TEST_ANNEX_B.to_vec();
            mutated[index] = replacement;
            assert!(
                validate_bytes(&mutated).is_err(),
                "accepted mutation at {index}"
            );
        }
        let avcc = [0, 0, 0, 2, 0x65, 0xb8];
        assert!(validate_bytes(&avcc).is_err());
        assert!(validate_parsed(&codec::parse_h264(&avcc, Some(4)).unwrap()).is_err());
        assert!(validate_bytes(&TEST_ANNEX_B[20..]).is_err()); // IDR without real in-band sets
        assert!(validate_bytes(&TEST_ANNEX_B[..24]).is_err()); // header only
    }

    #[test]
    fn payload_cap_is_exact_and_checked_before_parsing() {
        let mut bytes = TEST_ANNEX_B.to_vec();
        bytes.resize(MAX_BYTES, 0x55);
        assert!(validate_bytes(&bytes).is_ok());
        bytes.push(0x55);
        assert!(validate_bytes(&bytes).unwrap_err().contains("4 MiB"));
        assert!(validate_bytes(&[]).is_err());
    }

    #[test]
    fn exclusive_write_preserves_existing_files_and_directories() {
        let dir = TestDirectory::new();
        let path = dir.child("new.h264");
        publish(&path, TEST_ANNEX_B).unwrap();
        assert_eq!(std::fs::read(path.as_path()).unwrap(), TEST_ANNEX_B);
        assert!(publish(&path, b"overwrite").is_err());
        assert_eq!(std::fs::read(path.as_path()).unwrap(), TEST_ANNEX_B);
        let occupied = dir.child("directory.h264");
        std::fs::create_dir(occupied.as_path()).unwrap();
        assert!(publish(&occupied, TEST_ANNEX_B).is_err());
        assert!(occupied.as_path().is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn exclusive_write_never_follows_existing_or_dangling_symlinks() {
        let dir = TestDirectory::new();
        let path = dir.child("link.h264");
        let target = dir.child("target.h264");
        std::os::unix::fs::symlink(target.as_path(), path.as_path()).unwrap();
        assert!(publish(&path, TEST_ANNEX_B).is_err());
        assert!(!target.as_path().exists());
        std::fs::write(target.as_path(), b"original").unwrap();
        assert!(publish(&path, TEST_ANNEX_B).is_err());
        assert_eq!(std::fs::read(target.as_path()).unwrap(), b"original");
        assert!(
            std::fs::symlink_metadata(path.as_path())
                .unwrap()
                .is_symlink()
        );
    }

    #[test]
    fn write_failure_removes_only_the_owned_partial_file() {
        let dir = TestDirectory::new();
        let path = dir.child("partial.h264");
        let unrelated = dir.child("other.h264");
        std::fs::write(unrelated.as_path(), b"original").unwrap();
        let error = write_fixture(path.as_path(), |file| {
            file.write_all(&TEST_ANNEX_B[..8])?;
            Err(io::Error::other("injected failure after short write"))
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "injected failure after short write");
        assert!(!path.as_path().exists());
        assert_eq!(std::fs::read(unrelated.as_path()).unwrap(), b"original");
    }
}

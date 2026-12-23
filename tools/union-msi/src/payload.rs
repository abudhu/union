use std::collections::HashSet;
use std::error::Error;
use std::fs::{self, File, Metadata};
use std::path::Path;

use embala_msi::FileSpec;
use object::read::pe::{ImageNtHeaders, optional_header_magic};
use object::read::{ReadCache, ReadRef};
use object::{LittleEndian as LE, pe};

pub(super) const LAUNCHER: &str = "UI/Union.exe";
pub(super) const CONSENT: &str = "union-consent.exe";
const HOST: &str = "union-host.exe";
const CONTROLLER: &str = "union-desktop.exe";
const REQUIRED: &[&str] = &[
    HOST,
    CONTROLLER,
    LAUNCHER,
    "UI/Union.dll",
    "UI/Union.ico",
    "UI/Union.deps.json",
    "UI/Union.runtimeconfig.json",
    "UI/hostfxr.dll",
    "UI/hostpolicy.dll",
    "UI/coreclr.dll",
    "UI/System.Private.CoreLib.dll",
    "UI/Microsoft.WinUI.dll",
    "UI/Microsoft.Windows.SDK.NET.dll",
    "UI/WinRT.Runtime.dll",
    "UI/Microsoft.InteractiveExperiences.Projection.dll",
    "UI/Microsoft.Windows.Storage.Pickers.Projection.dll",
    "UI/Microsoft.UI.Xaml.dll",
    "UI/Microsoft.UI.Xaml.Controls.dll",
    "UI/Microsoft.UI.Xaml.Controls.pri",
    "UI/resources.pri",
    "UI/Microsoft.Internal.FrameworkUdk.dll",
    "UI/Microsoft.WindowsAppRuntime.dll",
];

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

// Read headers only. Native executables must have the specified subsystem;
// DLLs may also be AnyCPU assemblies (including WinUI's managed projection).
fn validate_image(path: &Path, size: u64, subsystem: Option<u16>) -> Result<()> {
    let data = ReadCache::new(File::open(path)?);
    let dos = pe::ImageDosHeader::parse(&data)?;
    let mut offset = u64::from(dos.nt_headers_offset());
    if offset < size_of::<pe::ImageDosHeader>() as u64 {
        return Err("PE header overlaps DOS header".into());
    }
    let (header, sections) = if subsystem.is_none()
        && optional_header_magic(&data)? == pe::IMAGE_NT_OPTIONAL_HDR32_MAGIC
    {
        let (nt, dirs) = pe::ImageNtHeaders32::parse(&data, &mut offset)?;
        let sections = nt.sections(&data, offset)?;
        let clr = dirs
            .get(pe::IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR)
            .ok_or("expected a CLR header in PE32 DLL")?;
        let (start, len) = clr.file_range(&sections)?;
        let cor = data
            .read_at::<pe::ImageCor20Header>(u64::from(start))
            .map_err(|_| "invalid CLR header")?;
        let mask = pe::COMIMAGE_FLAGS_ILONLY | pe::COMIMAGE_FLAGS_32BITREQUIRED;
        if nt.file_header.machine.get(LE) != pe::IMAGE_FILE_MACHINE_I386
            || (len as usize) < size_of::<pe::ImageCor20Header>()
            || cor.flags.get(LE) & mask != pe::COMIMAGE_FLAGS_ILONLY
        {
            return Err("expected an AnyCPU assembly".into());
        }
        (&nt.file_header, sections)
    } else {
        let (nt, dirs) = pe::ImageNtHeaders64::parse(&data, &mut offset)?;
        if nt.file_header.machine.get(LE) != pe::IMAGE_FILE_MACHINE_ARM64 {
            return Err("expected an ARM64 image".into());
        }
        if subsystem.is_some_and(|expected| nt.optional_header.subsystem.get(LE) != expected) {
            return Err(
                "wrong executable subsystem (GUI for Union.exe, console for helpers)".into(),
            );
        }
        let sections = nt.sections(&data, offset)?;
        if path.extension().is_some_and(|ext| ext == "dll") && subsystem.is_some() {
            // A .NET WinExe has a native apphost and a managed GUI *executable*
            // named Union.dll. Unlike a class library it has a CLR entry point.
            let (start, len) = dirs
                .get(pe::IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR)
                .ok_or("missing managed entry assembly")?
                .file_range(&sections)?;
            let cor = data
                .read_at::<pe::ImageCor20Header>(u64::from(start))
                .map_err(|_| "invalid CLR header")?;
            if (len as usize) < size_of::<pe::ImageCor20Header>()
                || cor.flags.get(LE) & pe::COMIMAGE_FLAGS_ILONLY == 0
                || cor.entry_point_token_or_rva.get(LE) == 0
            {
                return Err("expected a managed GUI entry point".into());
            }
        }
        (&nt.file_header, sections)
    };
    let flags = header.characteristics.get(LE);
    if flags & pe::IMAGE_FILE_EXECUTABLE_IMAGE == 0
        || (flags & pe::IMAGE_FILE_DLL != 0) != subsystem.is_none()
        || header.number_of_sections.get(LE) == 0
    {
        return Err("invalid PE image or DLL/executable mismatch".into());
    }
    for section in sections.iter() {
        let start = u64::from(section.pointer_to_raw_data.get(LE));
        if start + u64::from(section.size_of_raw_data.get(LE)) > size {
            return Err("truncated PE section".into());
        }
    }
    Ok(())
}

fn validate_file(src: &Path, dest: &str, size: u64) -> Result<()> {
    if size == 0 {
        return Err("empty file".into());
    }
    match dest {
        HOST | CONTROLLER | CONSENT | "UI/createdump.exe" => {
            validate_image(src, size, Some(pe::IMAGE_SUBSYSTEM_WINDOWS_CUI))
        }
        LAUNCHER | "UI/Union.dll" => {
            validate_image(src, size, Some(pe::IMAGE_SUBSYSTEM_WINDOWS_GUI))
        }
        "UI/Union.ico"
        | "UI/Union.deps.json"
        | "UI/Union.runtimeconfig.json"
        | "UI/Microsoft.UI.Xaml/Assets/NoiseAsset_256x256_PNG.png" => Ok(()),
        _ if dest.starts_with("UI/") => match src.extension().and_then(|s| s.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("dll") => validate_image(src, size, None),
            Some("pri") => Ok(()),
            Some("mui") if dest.ends_with(".dll.mui") => Ok(()),
            _ => Err("unexpected file in the WinUI publish tree".into()),
        },
        _ => Err("unexpected file at payload root".into()),
    }
}

fn is_link(metadata: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        // Reject junctions and other reparse points as well as symlinks.
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    metadata.is_symlink()
}

// The build host can accept names Windows aliases, interprets as devices,
// or treats as paths. Keep the publish tree in the SDK's ASCII subset.
fn valid_name(lower: &str) -> bool {
    let stem = lower.split('.').next().unwrap();
    !stem.is_empty()
        && !lower.ends_with('.')
        && lower
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && !matches!(stem, "con" | "prn" | "aux" | "nul")
        && !matches!(
            stem.as_bytes(),
            [b'c', b'o', b'm', b'0'..=b'9'] | [b'l', b'p', b't', b'0'..=b'9']
        )
}

fn collect(dir: &Path, prefix: &str, files: &mut Vec<FileSpec>, remaining: &mut u64) -> Result<()> {
    let mut siblings = HashSet::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let src = entry.path();
        let name = entry.file_name();
        let name = name.to_str().ok_or("invalid filename encoding")?;
        let lower = name.to_ascii_lowercase();
        if !valid_name(&lower) || !siblings.insert(lower) {
            return Err(format!("invalid or duplicate Windows name: {}", src.display()).into());
        }
        let dest = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        // MSI uses MAX_PATH, including the terminating NUL. This also keeps
        // embala's short|long names within their 255-character columns.
        if r"C:\Program Files\Union\".len() + dest.len() >= 260 {
            return Err(format!("install path too long: {dest}").into());
        }
        let metadata = entry.metadata()?; // does not follow symlinks
        if is_link(&metadata) {
            return Err(format!("links are not allowed: {dest}").into());
        }
        if metadata.is_dir() && (!prefix.is_empty() || name == "UI") {
            collect(&src, &dest, files, remaining)?;
        } else if metadata.is_file() {
            *remaining = remaining
                .checked_sub(metadata.len())
                .ok_or("payload exceeds the single-folder cabinet limit")?;
            validate_file(&src, &dest, metadata.len()).map_err(|e| format!("{dest}: {e}"))?;
            files.push(FileSpec { src, dest });
        } else {
            return Err(format!("unexpected payload entry: {dest}").into());
        }
    }
    if siblings.is_empty() {
        return Err(format!("empty payload directory: {}", dir.display()).into());
    }
    Ok(())
}

pub(super) fn files(root: &Path, consent: bool) -> Result<Vec<FileSpec>> {
    let root = root.components().as_path();
    let metadata = fs::symlink_metadata(root)?;
    if is_link(&metadata) || !metadata.is_dir() {
        return Err("expected a non-link payload directory".into());
    }
    let mut files = Vec::new();
    // embala writes one MSZIP folder: a 16-bit count of 32 KiB blocks.
    let mut remaining = u64::from(u16::MAX) * 32768;
    collect(root, "", &mut files, &mut remaining)?;
    for required in REQUIRED {
        if !files.iter().any(|f| f.dest.eq_ignore_ascii_case(required)) {
            return Err(format!("missing required payload file: {required}").into());
        }
    }
    if files.iter().any(|f| f.dest == CONSENT) != consent {
        return Err(format!("{CONSENT} and --consent-service must be used together").into());
    }
    Ok(files)
}

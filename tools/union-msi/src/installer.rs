use std::error::Error;
use std::fs::{self, File};
use std::path::Path;

use embala_msi::{FileSpec, MsiArch, MsiSpec};
use msi::{Expr, Package, Update, Value};
use object::read::ReadCache;
use object::read::pe::ImageNtHeaders;
use object::{LittleEndian as LE, pe};
use tempfile::NamedTempFile;
use uuid::Uuid;

const LAUNCHER: &str = "Union.exe";
const HOST: &str = "union-host.exe";

fn validate_image(path: &Path, subsystem: u16) -> Result<(), Box<dyn Error>> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_file() {
        return Err("expected a regular file".into());
    }
    // Parse PE32+ headers without loading the executable or reading its code.
    let data = ReadCache::new(File::open(path)?);
    let dos = pe::ImageDosHeader::parse(&data)?;
    let mut offset = u64::from(dos.nt_headers_offset());
    if offset < size_of::<pe::ImageDosHeader>() as u64 {
        return Err("PE header overlaps DOS header".into());
    }
    let (nt, _) = pe::ImageNtHeaders64::parse(&data, &mut offset)?;
    let header = &nt.file_header;
    let flags = header.characteristics.get(LE);
    if header.machine.get(LE) != pe::IMAGE_FILE_MACHINE_ARM64
        || flags & pe::IMAGE_FILE_EXECUTABLE_IMAGE == 0
        || flags & pe::IMAGE_FILE_DLL != 0
        || header.number_of_sections.get(LE) == 0
    {
        return Err("expected an ARM64 executable".into());
    }
    if nt.optional_header.subsystem.get(LE) != subsystem {
        return Err("expected GUI subsystem for Union.exe and console for union-host.exe".into());
    }
    for section in nt.sections(&data, offset)?.iter() {
        let start = u64::from(section.pointer_to_raw_data.get(LE));
        let size = u64::from(section.size_of_raw_data.get(LE));
        if start + size > metadata.len() {
            return Err("truncated PE section".into());
        }
    }
    Ok(())
}

fn finalize(staged: &mut File) -> std::io::Result<()> {
    let mut package = Package::open(staged)?;
    // embala 0.17.1 defaults to schema 200. Arm64 requires Windows Installer 5.0.
    let summary = package.summary_info_mut();
    summary.set_page_count(500);
    // PackageCode must change even for different builds of the same ProductCode.
    summary.set_uuid(Uuid::new_v4());

    // The non-advertised shortcut's sole registry marker defaults to HKCU.
    // Root -1 follows ALLUSERS (HKLM here), including on another user's uninstall.
    package.update_rows(
        Update::table("Registry")
            .set("Root", Value::Int(-1))
            .with(Expr::col("Registry").eq(Expr::string("ShortcutRegistry"))),
    )?;
    // Remove the old version inside the transaction, before any script
    // generation. A failed replacement must not strand the old install.
    package.update_rows(
        Update::table("InstallExecuteSequence")
            .set("Sequence", Value::Int(1501))
            .with(Expr::col("Action").eq(Expr::string("RemoveExistingProducts"))),
    )?;
    package.flush()
}

pub(super) fn build(payload: &Path, output: &Path) -> Result<(), Box<dyn Error>> {
    if !output
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
    {
        return Err("output must have an .msi extension".into());
    }
    if output.try_exists()? {
        return Err(format!("refusing to overwrite {}", output.display()).into());
    }

    let mut files = Vec::with_capacity(2);
    for (name, subsystem) in [
        (LAUNCHER, pe::IMAGE_SUBSYSTEM_WINDOWS_GUI),
        (HOST, pe::IMAGE_SUBSYSTEM_WINDOWS_CUI),
    ] {
        let src = payload.join(name);
        validate_image(&src, subsystem).map_err(|error| format!("{}: {error}", src.display()))?;
        files.push(FileSpec {
            src,
            dest: name.into(),
        });
    }
    let spec = MsiSpec {
        name: "Union".into(),
        display_name: "Union".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        // Permanent seed for the UpgradeCode and per-file component GUIDs.
        identifier: "org.union-remote-desktop.Union.windows.arm64".into(),
        publisher: "Union".into(),
        description: "Union remote desktop host".into(),
        homepage: None,
        arch: MsiArch::Aarch64,
        main_executable: LAUNCHER.into(),
        files,
        service: None,
        add_to_path: false,
        registry: vec![],
    };

    // embala writes by path and truncates its output. Publish only a complete
    // package and never replace a file created during the build.
    let parent = output.parent().unwrap(); // .msi extension implies a file name
    fs::create_dir_all(parent)?;
    let mut staged = NamedTempFile::new_in(parent)?;
    embala_msi::build(&spec, staged.path())?;
    finalize(staged.as_file_mut())?;
    staged.persist_noclobber(output)?;
    Ok(())
}

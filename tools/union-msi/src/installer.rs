use std::error::Error;
use std::fs::{self, File};
use std::path::Path;

use embala_msi::{MsiArch, MsiSpec, ServiceSpec, ServiceStart};
use msi::{Expr, Insert, Package, Select, Update, Value};
use tempfile::NamedTempFile;
use uuid::Uuid;

use crate::payload;

fn finalize(staged: &mut File) -> std::io::Result<()> {
    let mut package = Package::open(staged)?;
    // embala 0.17.1 defaults to schema 200. Arm64 requires Windows Installer 5.0.
    let summary = package.summary_info_mut();
    summary.set_page_count(500);
    // PackageCode must change even for different builds of the same ProductCode.
    summary.set_uuid(Uuid::new_v4());

    // embala targets the right file but always starts it in INSTALLDIR.
    // Its directory IDs are generated from the full set of destinations.
    let ui = package
        .select_rows(Select::table("Directory"))?
        .find(|row| {
            row["Directory_Parent"].as_str() == Some("INSTALLDIR")
                && row["DefaultDir"]
                    .as_str()
                    .is_some_and(|s| s.ends_with("|UI"))
        })
        .ok_or_else(|| std::io::Error::other("missing MSI directory for the Union UI"))?;
    package.update_rows(Update::table("Shortcut").set("WkDir", ui["Directory"].clone()))?;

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
    // Always write every file. Windows ranks the installed WinUI DLLs above
    // identical packaged ones, so the default skips them, and removing the old
    // version then deletes the only copies. Union could not start after that.
    package.insert_rows(
        Insert::into("Property").row(vec![Value::from("REINSTALLMODE"), Value::from("amus")]),
    )?;
    // Only an older ProductVersion may be removed. Reject equal versions
    // with a different ProductCode as well as downgrades. Windows Installer
    // excludes the current ProductCode from FindRelatedProducts (maintenance).
    for (property, flags) in [("OLDPRODUCTFOUND", 1), ("NEWERVERSIONDETECTED", 0x102)] {
        package.update_rows(
            Update::table("Upgrade")
                .set("Attributes", Value::Int(flags))
                .with(Expr::col("ActionProperty").eq(Expr::string(property))),
        )?;
    }
    package.update_rows(
        Update::table("LaunchCondition")
            .set(
                "Description",
                Value::Str(
                    "The same or a newer version of [ProductName] is already installed.".into(),
                ),
            )
            .with(Expr::col("Condition").eq(Expr::string("NOT NEWERVERSIONDETECTED"))),
    )?;
    package.flush()
}

pub(super) fn build(payload: &Path, output: &Path, consent: bool) -> Result<(), Box<dyn Error>> {
    if !output
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("msi"))
    {
        return Err("output must have an .msi extension".into());
    }
    if output.try_exists()? {
        return Err(format!("refusing to overwrite {}", output.display()).into());
    }

    let version = env!("CARGO_PKG_VERSION");
    let mut parts = version.split('.');
    for max in [255, 255, 65_535] {
        let valid = parts.next().is_some_and(|part| {
            part.bytes().all(|byte| byte.is_ascii_digit())
                && (part.len() == 1 || !part.starts_with('0'))
                && part.parse::<u16>().is_ok_and(|num| num <= max)
        });
        if !valid {
            return Err("package version must be a canonical Windows Installer version".into());
        }
    }
    if parts.next().is_some() {
        return Err("package version must have exactly three fields".into());
    }

    let spec = MsiSpec {
        name: "Union".into(),
        display_name: "Union".into(),
        // Distinct ProductCodes, same numeric ProductVersion and UpgradeCode.
        version: if consent {
            format!("{version}+consent")
        } else {
            version.into()
        },
        // Permanent seed for the UpgradeCode and per-file component GUIDs.
        identifier: "org.union-remote-desktop.Union.windows.arm64".into(),
        publisher: "Union".into(),
        description: "Union remote desktop host".into(),
        homepage: None,
        arch: MsiArch::Aarch64,
        main_executable: payload::LAUNCHER.into(),
        files: payload::files(payload, consent)?,
        // Starts now and with Windows, stops and goes with the package.
        service: consent.then(|| ServiceSpec {
            name: "UnionConsent".into(),
            display_name: Some("Union permission prompts".into()),
            description: Some(
                "Shows Windows permission prompts in a Union session so that you can answer them."
                    .into(),
            ),
            start: ServiceStart::Auto,
            arguments: None,
            executable: Some(payload::CONSENT.into()),
        }),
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

use std::fs::{self, File};
use std::io::Read;
use std::path::Path;
use std::process::{Command, Output};

use msi::{Package, Row, Select, Value};
use object::pe;

// Small PE32+ headers and one section; these fixtures are never executed.
fn image(subsystem: u16) -> [u8; 1024] {
    let mut data = [0; 1024];
    data[..2].copy_from_slice(b"MZ");
    data[0x3c] = 0x80;
    let nt = &mut data[0x80..];
    nt[..4].copy_from_slice(b"PE\0\0");
    nt[4..6].copy_from_slice(&pe::IMAGE_FILE_MACHINE_ARM64.to_le_bytes());
    nt[6] = 1; // section count
    nt[20] = 240; // optional header size
    nt[22] = pe::IMAGE_FILE_EXECUTABLE_IMAGE as u8;
    let optional = &mut nt[24..];
    optional[..2].copy_from_slice(&pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC.to_le_bytes());
    optional[16..20].copy_from_slice(&0x1000_u32.to_le_bytes()); // entry point
    optional[68..70].copy_from_slice(&subsystem.to_le_bytes());
    optional[108] = 16; // data directories
    let text = &mut optional[240..];
    text[..5].copy_from_slice(b".text");
    text[8..12].copy_from_slice(&512_u32.to_le_bytes());
    text[12..16].copy_from_slice(&0x1000_u32.to_le_bytes());
    text[16..20].copy_from_slice(&512_u32.to_le_bytes());
    text[20..24].copy_from_slice(&512_u32.to_le_bytes());
    text[36..40].copy_from_slice(&0x6000_0020_u32.to_le_bytes());
    data
}

fn payload() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, subsystem) in [
        ("Union.exe", pe::IMAGE_SUBSYSTEM_WINDOWS_GUI),
        ("union-host.exe", pe::IMAGE_SUBSYSTEM_WINDOWS_CUI),
    ] {
        fs::write(dir.path().join(name), image(subsystem)).unwrap();
    }
    dir
}

fn build(dir: &Path, output: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_union-msi"))
        .arg(dir)
        .arg(output)
        .output()
        .unwrap()
}

fn rows(package: &mut Package<File>, table: &str) -> Vec<Row> {
    package.select_rows(Select::table(table)).unwrap().collect()
}

fn only_row(package: &mut Package<File>, table: &str) -> Row {
    let mut rows = package.select_rows(Select::table(table)).unwrap();
    assert_eq!(rows.len(), 1, "expected exactly one {table} row");
    rows.next().unwrap()
}

fn find<'a>(rows: &'a [Row], column: &str, value: &str) -> &'a Row {
    rows.iter()
        .find(|row| row[column].as_str() == Some(value))
        .unwrap_or_else(|| panic!("missing {column} = {value}"))
}

#[test]
fn installs_only_the_two_arm64_images_and_links_the_gui() {
    let dir = payload();
    fs::write(dir.path().join("private.union-peer"), b"not a payload").unwrap();
    let out = dir.path().join("Union.msi");
    let result = build(dir.path(), &out);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let mut package = msi::open(out).unwrap();
    let summary = package.summary_info();
    assert_eq!(summary.arch(), Some("Arm64"));
    assert_eq!(summary.page_count(), Some(500));
    assert_eq!(summary.word_count(), Some(2));
    for table in [
        "CustomAction",
        "ServiceInstall",
        "ServiceControl",
        "Environment",
    ] {
        assert!(!package.has_table(table));
    }
    let dirs = rows(&mut package, "Directory");
    let install = find(&dirs, "Directory", "INSTALLDIR");
    assert_eq!(
        install["Directory_Parent"].as_str(),
        Some("ProgramFiles64Folder")
    );
    assert!(install["DefaultDir"].as_str().unwrap().ends_with("|Union"));
    let shortcut = only_row(&mut package, "Shortcut");
    assert_eq!(shortcut["Directory_"].as_str(), Some("ProgramMenuFolder"));
    assert!(shortcut["Name"].as_str().unwrap().ends_with("|Union"));
    assert_eq!(shortcut["Arguments"], Value::Null);
    let marker = only_row(&mut package, "Registry");
    assert_eq!(marker["Root"], Value::Int(-1)); // machine scope with ALLUSERS=1
    assert_eq!(marker["Component_"], shortcut["Component_"]);

    let media = only_row(&mut package, "Media");
    let stream = media["Cabinet"]
        .as_str()
        .unwrap()
        .strip_prefix('#')
        .unwrap();
    assert!(package.streams().eq([stream]));
    let mut cab = cab::Cabinet::new(package.read_stream(stream).unwrap()).unwrap();
    let members = cab
        .folder_entries()
        .flat_map(|folder| folder.file_entries())
        .map(|member| member.name());
    let components = rows(&mut package, "Component");
    let mut files = rows(&mut package, "File");
    files.sort_by_key(|file| file["Sequence"].as_int());
    assert_eq!(files.len(), 2);
    assert!(members.eq(files.iter().map(|file| file["File"].as_str().unwrap())));
    for name in ["Union.exe", "union-host.exe"] {
        let suffix = format!("|{name}");
        let file = files
            .iter()
            .find(|row| row["FileName"].as_str().unwrap().ends_with(&suffix))
            .unwrap();
        let component = find(&components, "Component", file["Component_"].as_str().unwrap());
        assert_eq!(component["Attributes"], Value::Int(256)); // 64-bit file key path
        assert_eq!(component["Directory_"].as_str(), Some("INSTALLDIR"));
        assert_eq!(component["KeyPath"], file["File"]);
        let id = file["File"].as_str().unwrap();
        if name == "Union.exe" {
            assert_eq!(shortcut["Target"], Value::Str(format!("[#{id}]")));
        }
        let mut bytes = Vec::new();
        cab.read_file(id).unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, fs::read(dir.path().join(name)).unwrap());
    }
}

#[test]
fn machine_install_can_be_removed_or_upgraded_but_not_downgraded() {
    let dir = payload();
    let out = dir.path().join("Union.msi");
    assert!(build(dir.path(), &out).status.success());
    let mut package = msi::open(out).unwrap();
    let props = rows(&mut package, "Property");
    let value = |key| find(&props, "Property", key)["Value"].as_str().unwrap();
    assert_eq!(value("ALLUSERS"), "1");
    assert_eq!(value("ProductName"), "Union");
    assert_eq!(value("ProductVersion"), env!("CARGO_PKG_VERSION"));
    assert_eq!(
        value("UpgradeCode"),
        "{7A74680A-4A3E-5E0F-919E-33905CA19850}"
    );
    let secure = value("SecureCustomProperties");
    for property in ["OLDPRODUCTFOUND", "NEWERVERSIONDETECTED"] {
        assert!(secure.split(';').any(|name| name == property));
    }
    let upgrades = rows(&mut package, "Upgrade");
    for row in &upgrades {
        assert_eq!(row["UpgradeCode"].as_str(), Some(value("UpgradeCode")));
    }
    let newer = find(&upgrades, "ActionProperty", "NEWERVERSIONDETECTED");
    assert_eq!(newer["Attributes"], Value::Int(2)); // detect only, exclusive lower bound
    assert_eq!(newer["VersionMin"].as_str(), Some(value("ProductVersion")));
    assert_eq!(newer["VersionMax"], Value::Null);
    let older = find(&upgrades, "ActionProperty", "OLDPRODUCTFOUND");
    assert_eq!(older["VersionMax"].as_str(), Some(value("ProductVersion")));
    assert_eq!(older["Attributes"].as_int().unwrap() & 2, 0);
    let conditions = rows(&mut package, "LaunchCondition");
    find(&conditions, "Condition", "NOT NEWERVERSIONDETECTED");
    let actions = rows(&mut package, "InstallExecuteSequence");
    let seq = |name| find(&actions, "Action", name)["Sequence"].as_int().unwrap();
    assert!(seq("FindRelatedProducts") < seq("LaunchConditions"));
    assert!(seq("LaunchConditions") < seq("RemoveExistingProducts"));
    assert!(seq("InstallInitialize") < seq("RemoveExistingProducts"));
    assert!(seq("RemoveExistingProducts") < seq("ProcessComponents"));
    for action in [
        "RegisterProduct",
        "RemoveRegistryValues",
        "RemoveShortcuts",
        "RemoveFiles",
        "RemoveFolders",
    ] {
        assert!(seq(action) < seq("InstallFinalize"));
    }
}

#[test]
fn refuses_existing_output_and_bad_images_without_publishing() {
    let dir = payload();
    let out = dir.path().join("existing.msi");
    fs::write(&out, b"keep").unwrap();
    assert!(!build(dir.path(), &out).status.success());
    assert_eq!(fs::read(&out).unwrap(), b"keep");
    let out = dir.path().join("new.msi");
    let gui = image(pe::IMAGE_SUBSYSTEM_WINDOWS_GUI);
    let mut x64 = gui;
    x64[0x84..0x86].copy_from_slice(&pe::IMAGE_FILE_MACHINE_AMD64.to_le_bytes());
    let mut pe32 = gui;
    pe32[0x98..0x9a].copy_from_slice(&pe::IMAGE_NT_OPTIONAL_HDR32_MAGIC.to_le_bytes());
    for bad in [
        &x64[..],
        &pe32,
        &gui[..200],
        &gui[..1023],
        &image(pe::IMAGE_SUBSYSTEM_WINDOWS_CUI),
    ] {
        fs::write(dir.path().join("Union.exe"), bad).unwrap();
        assert!(!build(dir.path(), &out).status.success());
        assert!(!out.exists());
    }
    fs::write(dir.path().join("Union.exe"), gui).unwrap();
    fs::write(dir.path().join("union-host.exe"), gui).unwrap();
    assert!(!build(dir.path(), &out).status.success());
    assert!(!out.exists());
}

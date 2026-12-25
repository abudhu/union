use std::collections::HashSet;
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

fn dll() -> [u8; 1024] {
    let mut data = image(pe::IMAGE_SUBSYSTEM_WINDOWS_CUI);
    data[0x96..0x98]
        .copy_from_slice(&(pe::IMAGE_FILE_EXECUTABLE_IMAGE | pe::IMAGE_FILE_DLL).to_le_bytes());
    data
}

// AnyCPU projections use PE32/i386 with an IL-only CLR header, not ARM64.
fn projection(flags: u32) -> [u8; 1024] {
    let mut data = dll();
    data[0x84..0x86].copy_from_slice(&pe::IMAGE_FILE_MACHINE_I386.to_le_bytes());
    let optional = &mut data[0x98..];
    optional[..2].copy_from_slice(&pe::IMAGE_NT_OPTIONAL_HDR32_MAGIC.to_le_bytes());
    optional[92] = 16;
    let clr = 96 + pe::IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR * 8;
    optional[clr..clr + 4].copy_from_slice(&0x1000_u32.to_le_bytes());
    optional[clr + 4] = 72;
    data[512] = 72;
    data[528..532].copy_from_slice(&flags.to_le_bytes());
    data
}

const NATIVE: &[&str] = &[
    "UI/coreclr.dll",
    "UI/hostpolicy.dll",
    "UI/hostfxr.dll",
    "UI/System.Private.CoreLib.dll",
    "UI/Microsoft.ui.xaml.dll",
    "UI/Microsoft.UI.Xaml.Controls.dll",
    "UI/Microsoft.Internal.FrameworkUdk.dll",
    "UI/Microsoft.Windows.SDK.NET.dll",
    "UI/WinRT.Runtime.dll",
    "UI/Microsoft.InteractiveExperiences.Projection.dll",
    "UI/Microsoft.Windows.Storage.Pickers.Projection.dll",
    "UI/Microsoft.WindowsAppRuntime.dll",
];

const RESOURCES: &[(&str, &[u8])] = &[
    ("UI/Union.ico", b"icon"),
    ("UI/Union.deps.json", b"{}"),
    ("UI/Union.runtimeconfig.json", b"{}"),
    ("UI/Microsoft.UI.Xaml.Controls.pri", b"controls"),
    ("UI/resources.pri", b"merged"),
    ("UI/Microsoft.UI.pri", b"ui"),
    ("UI/Microsoft.WindowsAppRuntime.pri", b"runtime"),
    ("UI/en-US/Microsoft.ui.xaml.dll.mui", b"English"),
    ("UI/fr-FR/Microsoft.ui.xaml.dll.mui", b"French"),
    (
        "UI/Microsoft.UI.Xaml/Assets/NoiseAsset_256x256_PNG.png",
        b"noise",
    ),
];

fn payload() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("UI")).unwrap();
    for (name, subsystem) in [
        ("UI/Union.exe", pe::IMAGE_SUBSYSTEM_WINDOWS_GUI),
        ("union-host.exe", pe::IMAGE_SUBSYSTEM_WINDOWS_CUI),
        ("union-desktop.exe", pe::IMAGE_SUBSYSTEM_WINDOWS_CUI),
        ("UI/createdump.exe", pe::IMAGE_SUBSYSTEM_WINDOWS_CUI),
    ] {
        fs::write(root.join(name), image(subsystem)).unwrap();
    }
    for name in NATIVE {
        fs::write(root.join(name), dll()).unwrap();
    }
    let mut managed = image(pe::IMAGE_SUBSYSTEM_WINDOWS_GUI);
    let clr = 0x98 + 112 + pe::IMAGE_DIRECTORY_ENTRY_COM_DESCRIPTOR * 8;
    managed[clr..clr + 4].copy_from_slice(&0x1000_u32.to_le_bytes());
    managed[clr + 4..clr + 8].copy_from_slice(&72u32.to_le_bytes());
    managed[512] = 72;
    managed[528] = pe::COMIMAGE_FLAGS_ILONLY as u8;
    managed[532..536].copy_from_slice(&0x0600_0001_u32.to_le_bytes());
    fs::write(root.join("UI/Union.dll"), managed).unwrap();
    fs::write(
        root.join("UI/Microsoft.WinUI.dll"),
        projection(pe::COMIMAGE_FLAGS_ILONLY),
    )
    .unwrap();
    for (name, data) in RESOURCES {
        let path = root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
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

fn long_name(value: &Value) -> &str {
    value.as_str().unwrap().split_once('|').unwrap().1
}

fn install_path(dirs: &[Row], directory: &Value, name: &str) -> String {
    let mut segments = vec![name];
    let mut id = directory;
    while id.as_str() != Some("INSTALLDIR") {
        let dir = find(dirs, "Directory", id.as_str().unwrap());
        segments.push(long_name(&dir["DefaultDir"]));
        id = &dir["Directory_Parent"];
    }
    segments.reverse();
    segments.join("/")
}

#[test]
fn installs_the_complete_runtime_tree_and_links_only_the_gui() {
    let dir = payload();
    let long = format!(
        "UI/runtimes/win-arm64/native/{}/Library.dll",
        "a".repeat(120)
    );
    let path = dir.path().join(&long);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut library = Vec::from(dll());
    library.resize(70_000, 0xa5); // span multiple MSZIP blocks
    fs::write(path, library).unwrap();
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
        "RemoveFile",
        "RemoveRegistry",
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
    let features = rows(&mut package, "FeatureComponents");
    let mut files = rows(&mut package, "File");
    files.sort_by_key(|file| file["Sequence"].as_int());
    let mut expected: HashSet<_> = [
        "union-host.exe",
        "union-desktop.exe",
        "UI/Union.exe",
        "UI/createdump.exe",
        "UI/Union.dll",
        "UI/Microsoft.WinUI.dll",
        &long,
    ]
    .into_iter()
    .chain(NATIVE.iter().copied())
    .chain(RESOURCES.iter().map(|(name, _)| *name))
    .collect();
    assert_eq!(files.len(), expected.len());
    assert_eq!(media["LastSequence"].as_int(), Some(files.len() as i32));
    assert!(members.eq(files.iter().map(|file| file["File"].as_str().unwrap())));
    assert_eq!(components.len(), files.len() + 1);
    let mut guids = HashSet::new();
    for component in &components {
        assert!(guids.insert(component["ComponentId"].as_str().unwrap()));
        find(
            &features,
            "Component_",
            component["Component"].as_str().unwrap(),
        );
    }
    for file in files {
        let component = find(
            &components,
            "Component",
            file["Component_"].as_str().unwrap(),
        );
        assert_eq!(component["Attributes"], Value::Int(256)); // 64-bit file key path
        assert_eq!(component["KeyPath"], file["File"]);
        let path = install_path(
            &dirs,
            &component["Directory_"],
            long_name(&file["FileName"]),
        );
        assert!(expected.remove(path.as_str()), "unexpected file {path}");
        let id = file["File"].as_str().unwrap();
        if path == "UI/Union.exe" {
            assert_eq!(shortcut["Target"], Value::Str(format!("[#{id}]")));
            assert_eq!(shortcut["WkDir"], component["Directory_"]);
            // Moving the launcher from the 0.2.0 root changes its key path.
            assert_ne!(
                component["ComponentId"].as_str(),
                Some("{239A7213-0AB0-5D8A-85E8-E0902FC73B8A}")
            );
        } else if path == "union-host.exe" {
            assert_eq!(
                component["ComponentId"].as_str(),
                Some("{E5249B38-3B45-5F18-A872-7ED395DD0BFB}")
            );
        }
        let mut bytes = Vec::new();
        cab.read_file(id).unwrap().read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, fs::read(dir.path().join(path)).unwrap());
    }
}

#[test]
fn consent_service_needs_both_the_program_and_the_explicit_option() {
    let build = |dir: &Path, output: &Path| {
        Command::new(env!("CARGO_BIN_EXE_union-msi"))
            .arg(dir)
            .arg(output)
            .arg("--consent-service")
            .output()
            .unwrap()
    };
    let dir = payload();
    let out = dir.path().join("Union.msi");
    assert!(!build(dir.path(), &out).status.success(), "no program");
    let program = dir.path().join("union-consent.exe");
    fs::write(&program, image(pe::IMAGE_SUBSYSTEM_WINDOWS_GUI)).unwrap();
    assert!(!build(dir.path(), &out).status.success(), "not a service");
    fs::write(&program, image(pe::IMAGE_SUBSYSTEM_WINDOWS_CUI)).unwrap();
    assert!(!self::build(dir.path(), &out).status.success(), "no option");
    assert!(!out.exists());
    assert!(build(dir.path(), &out).status.success());

    let mut package = msi::open(out).unwrap();
    let service = only_row(&mut package, "ServiceInstall");
    assert_eq!(service["Name"].as_str(), Some("UnionConsent"));
    assert_eq!(service["ServiceType"], Value::Int(16)); // own process, not interactive
    assert_eq!(service["StartType"], Value::Int(2)); // with Windows
    assert_eq!(service["StartName"], Value::Null); // LocalSystem
    assert_eq!(service["Arguments"], Value::Null);
    let control = only_row(&mut package, "ServiceControl");
    assert_eq!(control["Name"].as_str(), Some("UnionConsent"));
    // Start on install; stop on both; delete on uninstall.
    assert_eq!(control["Event"], Value::Int(1 | 2 | 0x20 | 0x80));
    let components = rows(&mut package, "Component");
    let files = rows(&mut package, "File");
    for row in [&service, &control] {
        let id = row["Component_"].as_str().unwrap();
        let key = &find(&components, "Component", id)["KeyPath"];
        let file = find(&files, "File", key.as_str().unwrap());
        assert_eq!(long_name(&file["FileName"]), "union-consent.exe");
    }
    assert!(!package.has_table("CustomAction"));

    // Different products in one upgrade family. Neither variant can
    // replace the other without first advancing ProductVersion.
    let dir = payload();
    let plain = dir.path().join("Union.msi");
    assert!(self::build(dir.path(), &plain).status.success());
    let mut other = msi::open(plain).unwrap();
    for candidate in [&mut package, &mut other] {
        let upgrades = rows(candidate, "Upgrade");
        let blocked = find(&upgrades, "ActionProperty", "NEWERVERSIONDETECTED");
        assert_eq!(blocked["Attributes"], Value::Int(0x102));
        assert_eq!(
            blocked["VersionMin"].as_str(),
            Some(env!("CARGO_PKG_VERSION"))
        );
    }
    let [with, without] = [&mut package, &mut other].map(|package| rows(package, "Property"));
    for (name, same) in [
        ("ProductCode", false),
        ("ProductVersion", true),
        ("UpgradeCode", true),
    ] {
        let [a, b] = [&with, &without].map(|rows| &find(rows, "Property", name)["Value"]);
        assert_eq!(a == b, same, "{name}");
    }
}

#[test]
fn machine_install_can_be_removed_or_upgraded_but_not_downgraded() {
    let dir = payload();
    let out = dir.path().join("Union.msi");
    assert!(build(dir.path(), &out).status.success());
    let mut package = msi::open(out).unwrap();
    let package_code = package.summary_info().uuid().unwrap();
    let props = rows(&mut package, "Property");
    let value = |key| find(&props, "Property", key)["Value"].as_str().unwrap();
    // Without "a", replacing a version deletes DLLs that it chose not to copy.
    assert_eq!(value("REINSTALLMODE"), "amus");
    assert_eq!(value("ALLUSERS"), "1");
    assert_eq!(value("ProductName"), "Union");
    assert_eq!(value("ProductVersion"), env!("CARGO_PKG_VERSION"));
    let version = value("ProductVersion")
        .split('.')
        .map(|part| part.parse::<u16>().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(version.len(), 3);
    assert!(
        version.as_slice() > [0, 3, 0].as_slice(),
        "must upgrade the installed 0.3.0"
    );
    assert_ne!(
        value("ProductCode"),
        "{FDEE2723-28A5-565E-B2A3-50E7DC0EE5EC}"
    ); // 0.3.0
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
    assert_eq!(newer["Attributes"], Value::Int(0x102)); // detect only, inclusive lower bound
    assert_eq!(newer["VersionMin"].as_str(), Some(value("ProductVersion")));
    assert_eq!(newer["VersionMax"], Value::Null);
    let older = find(&upgrades, "ActionProperty", "OLDPRODUCTFOUND");
    assert_eq!(older["VersionMax"].as_str(), Some(value("ProductVersion")));
    assert_eq!(older["VersionMin"], Value::Null);
    assert_eq!(older["Remove"], Value::Null);
    assert_eq!(older["Attributes"], Value::Int(1)); // migrate; exclusive upper bound
    let conditions = rows(&mut package, "LaunchCondition");
    find(&conditions, "Condition", "NOT NEWERVERSIONDETECTED");
    let actions = rows(&mut package, "InstallExecuteSequence");
    let seq = |name| find(&actions, "Action", name)["Sequence"].as_int().unwrap();
    assert!(seq("FindRelatedProducts") < seq("LaunchConditions"));
    let ui_actions = rows(&mut package, "InstallUISequence");
    let ui_seq = |name| {
        find(&ui_actions, "Action", name)["Sequence"]
            .as_int()
            .unwrap()
    };
    assert!(ui_seq("FindRelatedProducts") < ui_seq("LaunchConditions"));
    assert!(ui_seq("LaunchConditions") < ui_seq("ExecuteAction"));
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

    let second = tempfile::tempdir().unwrap();
    let rebuilt = second.path().join("Union.msi");
    assert!(build(payload().path(), &rebuilt).status.success());
    let mut rebuilt = msi::open(rebuilt).unwrap();
    assert_ne!(rebuilt.summary_info().uuid(), Some(package_code));
    let properties = rows(&mut rebuilt, "Property");
    assert_eq!(
        find(&properties, "Property", "ProductCode")["Value"].as_str(),
        Some(value("ProductCode"))
    );
}

#[test]
fn refuses_existing_output_and_bad_images_without_publishing() {
    let dir = payload();
    let out = dir.path().join("existing.msi");
    fs::write(&out, b"keep").unwrap();
    assert!(!build(dir.path(), &out).status.success());
    assert_eq!(fs::read(&out).unwrap(), b"keep");
    let out = dir.path().join("new.msi");
    fs::remove_file(dir.path().join("existing.msi")).unwrap();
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
        fs::write(dir.path().join("UI/Union.exe"), bad).unwrap();
        assert!(!build(dir.path(), &out).status.success());
        assert!(!out.exists());
    }
    fs::write(dir.path().join("UI/Union.exe"), gui).unwrap();
    for name in ["union-desktop.exe", "union-host.exe"] {
        let path = dir.path().join(name);
        fs::write(&path, gui).unwrap();
        assert!(!build(dir.path(), &out).status.success());
        assert!(!out.exists());
        fs::write(path, image(pe::IMAGE_SUBSYSTEM_WINDOWS_CUI)).unwrap();
    }
    let managed = dir.path().join("UI/Union.dll");
    let correct = fs::read(&managed).unwrap();
    fs::write(&managed, gui).unwrap();
    assert!(
        !build(dir.path(), &out).status.success(),
        "native file instead of managed entry point"
    );
    fs::write(managed, correct).unwrap();
    let path = dir.path().join("UI/Microsoft.WinUI.dll");
    for bad in [gui, projection(pe::COMIMAGE_FLAGS_32BITREQUIRED)] {
        fs::write(&path, bad).unwrap();
        assert!(!build(dir.path(), &out).status.success());
        assert!(!out.exists());
    }
}

#[test]
fn refuses_incomplete_runtime_or_unrelated_files() {
    let dir = payload();
    let root = dir.path();
    let out = root.join("Union.msi");
    for name in NATIVE.iter().copied().chain([
        "UI/Union.dll",
        "UI/Union.runtimeconfig.json",
        "UI/Union.deps.json",
        "UI/Microsoft.WinUI.dll",
        "UI/Microsoft.UI.Xaml.Controls.pri",
        "UI/resources.pri",
        "union-desktop.exe",
    ]) {
        let path = root.join(name);
        let saved = fs::read(&path).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(!build(root, &out).status.success(), "missing {name}");
        assert!(!out.exists());
        fs::write(path, saved).unwrap();
    }
    for name in [
        "Union.exe",
        "private.union-peer",
        "UI/private.json",
        "UI/Union.pdb",
        "UI/unexpected.exe",
        "UI/fr-FR/Union Desktop.json",
        "UI/en-US/private.dll",
        #[cfg(unix)]
        "UI/CON.pri",
        "UI/.hidden.pri",
    ] {
        let path = root.join(name);
        fs::write(&path, b"not runtime data").unwrap();
        assert!(!build(root, &out).status.success(), "unexpected {name}");
        assert!(!out.exists());
        fs::remove_file(path).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn refuses_windows_path_aliases_and_too_long_installed_paths() {
    let dir = payload();
    let root = dir.path();
    let out = root.join("Union.msi");
    let long = format!("UI/{}.pri", "r".repeat(235));
    for name in ["UI/..\\outside.pri", "UI/info:stream.pri", &long] {
        let path = root.join(name);
        fs::write(&path, b"resource").unwrap();
        assert!(!build(root, &out).status.success(), "invalid path {name}");
        assert!(!out.exists());
        fs::remove_file(path).unwrap();
    }
}

#[cfg(unix)]
#[test]
fn never_follows_symlinks_into_or_inside_the_publish_tree() {
    use std::os::unix::fs::symlink;

    let dir = payload();
    let root = dir.path();
    let outside = tempfile::tempdir().unwrap();
    let out = outside.path().join("Union.msi");
    let link = outside.path().join("payload");
    symlink(root, &link).unwrap();
    assert!(!build(&link, &out).status.success());
    for name in ["UI", "UI/Union.dll", "UI/fr-FR", "union-host.exe"] {
        let path = root.join(name);
        let saved = outside.path().join("saved");
        fs::rename(&path, &saved).unwrap();
        symlink(&saved, &path).unwrap();
        assert!(!build(root, &out).status.success(), "symlink {name}");
        assert!(!out.exists());
        fs::remove_file(&path).unwrap();
        fs::rename(saved, path).unwrap();
    }
}

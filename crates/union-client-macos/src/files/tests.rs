use super::*;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::atomic::{AtomicU64, Ordering},
};
use union_net::files::{Entry, tree};

#[derive(Clone, Copy)]
struct Scratch(u64);
impl Scratch {
    fn create() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let value = Self(NEXT.fetch_add(1, Ordering::Relaxed));
        fs::create_dir(value.path()).unwrap();
        value
    }
    fn path(self) -> PathBuf {
        fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("union-files-{}-{}", std::process::id(), self.0))
    }
}
struct Clean(Scratch);
impl Drop for Clean {
    fn drop(&mut self) {
        fs::remove_dir_all(self.0.path()).unwrap();
    }
}
impl NativeTree for Scratch {
    fn absolute(self, p: &Path) -> io::Result<File> {
        Mac.absolute(p)
    }
    fn inbox(self) -> io::Result<(PathBuf, File)> {
        let p = self.path().join("inbox");
        Ok((p.clone(), Mac.absolute(&p)?))
    }
    fn child(self, d: &File, n: &str, o: Open) -> io::Result<File> {
        Mac.child(d, n, o)
    }
    fn stat(self, f: &File) -> io::Result<Stat> {
        Mac.stat(f)
    }
    fn names(self, d: &File, n: usize) -> io::Result<Vec<String>> {
        Mac.names(d, n)
    }
    fn remove(self, d: &File, n: &str, k: Kind) -> io::Result<()> {
        Mac.remove(d, n, k)
    }
}

#[test]
fn file_clipboard_mac_native_no_follow_exclusive_create_and_mutation() {
    let t = Scratch::create();
    let _cleanup = Clean(t);
    let root = t.path();
    fs::create_dir(root.join("inbox")).unwrap();
    let source = root.join("résumé");
    fs::create_dir(&source).unwrap();
    let bytes = source.join("資料");
    fs::write(&bytes, b"alpha").unwrap();
    fs::set_permissions(&bytes, fs::Permissions::from_mode(0o400)).unwrap();
    let picked = tree::select(t, vec![source.clone()]).unwrap();
    let mut body = Vec::new();
    let mut file = picked.open(2).unwrap();
    std::io::Read::read_to_end(&mut file, &mut body).unwrap();
    assert_eq!(body, b"alpha");
    file.verify().unwrap();
    assert_eq!(
        fs::metadata(&bytes).unwrap().permissions().mode() & 0o777,
        0o400
    );
    fs::set_permissions(&bytes, fs::Permissions::from_mode(0o600)).unwrap();
    fs::write(&bytes, b"omega").unwrap();
    assert!(file.verify().is_err());
    assert!(picked.verify().is_err());
    let link = source.join("link");
    symlink(root.join("inbox"), &link).unwrap();
    assert!(tree::select(t, vec![source]).is_err());
    assert!(Mac.absolute(&link).is_err());

    let mut stage = tree::stage(t).unwrap();
    let e = Entry {
        id: 1,
        parent: 0,
        name: "not overwritten".into(),
        kind: Kind::File,
        bytes: 0,
    };
    stage.create_file(&e).unwrap().durable_close().unwrap();
    assert!(stage.create_file(&e).is_err());
    drop(stage);
    assert!(fs::read_dir(root.join("inbox")).unwrap().next().is_none());
}

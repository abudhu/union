//! Shared selection and staging traversal. Native implementations supply
//! handle-relative, no-follow opens, enumeration, exclusive creation and removal.
use std::{
    fs::File,
    io::{self, Read},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use super::{
    Destination, Entry, FileError, Kind, Limits, Manifest, ReadSource, Source, WriteDestination,
};
use union_core::transfer::safe_component;

#[derive(Clone, Copy)]
pub enum Open {
    Read,
    NewDirectory,
    NewFile,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub struct Stat {
    pub kind: Kind,
    pub bytes: u64,
    pub identity: u128,
    pub volume: u64,
    pub modified: i128,
    pub changed: i128,
}

pub trait NativeTree: Send + Copy + 'static {
    /// Open an absolute path by walking from the volume root, without links.
    fn absolute(self, path: &Path) -> io::Result<File>;
    /// Local application support, creating only missing app-owned components.
    fn inbox(self) -> io::Result<(PathBuf, File)>;
    fn child(self, dir: &File, name: &str, mode: Open) -> io::Result<File>;
    fn stat(self, file: &File) -> io::Result<Stat>;
    /// Only basenames; reject non-Unicode entries, stop at `limit` or fail.
    fn names(self, dir: &File, limit: usize) -> io::Result<Vec<String>>;
    fn remove(self, dir: &File, name: &str, kind: Kind) -> io::Result<()>;
}

struct Selection<T> {
    tree: T,
    manifest: Manifest,
    roots: Vec<PathBuf>,
    root_for: Vec<usize>,
    stats: Vec<Stat>,
}

/// Snapshot an actual local selection. This does not modify the sources or open
/// a single path named by the peer. Drag supplies paths from its native object.
pub fn select<T: NativeTree>(tree: T, paths: Vec<PathBuf>) -> Result<Box<dyn Source>, FileError> {
    if paths.is_empty() || paths.len() > Limits::ENTRIES {
        return Err(super::ManifestError::Limits.into());
    }
    let mut scan = Scan {
        tree,
        entries: Vec::new(),
        root_for: Vec::new(),
        stats: Vec::new(),
        total: 0,
    };
    for (index, path) in paths.iter().enumerate() {
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or(super::ManifestError::Name)?;
        scan.visit(tree.absolute(path)?, name.to_owned(), 0, 1, index)?;
    }
    let manifest = Manifest::validate(scan.entries, scan.total)?;
    Ok(Box::new(Selection {
        tree,
        manifest,
        roots: paths,
        root_for: scan.root_for,
        stats: scan.stats,
    }))
}

struct Scan<T> {
    tree: T,
    entries: Vec<Entry>,
    root_for: Vec<usize>,
    stats: Vec<Stat>,
    total: u64,
}
impl<T: NativeTree> Scan<T> {
    fn visit(
        &mut self,
        file: File,
        name: String,
        parent: u32,
        depth: usize,
        root: usize,
    ) -> Result<(), FileError> {
        if !safe_component(&name) {
            return Err(super::ManifestError::Name.into());
        }
        if depth > Limits::DEPTH || self.entries.len() == Limits::ENTRIES {
            return Err(super::ManifestError::Limits.into());
        }
        let stat = self.tree.stat(&file)?;
        let bytes = if stat.kind == Kind::File {
            stat.bytes
        } else {
            0
        };
        if bytes > Limits::BYTES - self.total {
            return Err(super::ManifestError::Limits.into());
        }
        self.total += bytes;
        let id = self.entries.len() as u32 + 1;
        self.entries.push(Entry {
            id,
            parent,
            name,
            kind: stat.kind,
            bytes,
        });
        self.root_for.push(root);
        self.stats.push(stat);
        if stat.kind == Kind::Directory {
            let names = self
                .tree
                .names(&file, Limits::ENTRIES - self.entries.len())?;
            for name in names {
                if !safe_component(&name) {
                    return Err(super::ManifestError::Name.into());
                }
                let child = self.tree.child(&file, &name, Open::Read)?;
                self.visit(child, name, id, depth + 1, root)?;
            }
        }
        unchanged(self.tree.stat(&file)?, stat)?;
        Ok(())
    }
}

fn changed() -> io::Error {
    io::Error::other("source changed or has been replaced")
}
fn unchanged(current: Stat, expected: Stat) -> io::Result<()> {
    if current == expected {
        Ok(())
    } else {
        Err(changed())
    }
}

impl<T: NativeTree> Selection<T> {
    fn reopen(&self, id: u32) -> io::Result<(File, Stat)> {
        let index = id.checked_sub(1).ok_or_else(changed)? as usize;
        let root = *self.root_for.get(index).ok_or_else(changed)?;
        let entries = self.manifest.entries();
        let mut entry = &entries[index];
        let mut branch = Vec::new();
        while entry.parent != 0 {
            branch.push(entry);
            entry = &entries[(entry.parent - 1) as usize];
        }
        let mut file = self.tree.absolute(&self.roots[root])?;
        let mut stat = self.stats[(entry.id - 1) as usize];
        unchanged(self.tree.stat(&file)?, stat)?;
        for entry in branch.into_iter().rev() {
            file = self.tree.child(&file, &entry.name, Open::Read)?;
            stat = self.stats[(entry.id - 1) as usize];
            unchanged(self.tree.stat(&file)?, stat)?;
        }
        Ok((file, stat))
    }
}

impl<T: NativeTree> Source for Selection<T> {
    fn manifest(&self) -> &Manifest {
        &self.manifest
    }
    fn open(&self, file: u32) -> io::Result<Box<dyn ReadSource>> {
        let (file, stat) = self.reopen(file)?;
        if stat.kind != Kind::File {
            return Err(changed());
        }
        Ok(Box::new(Reader {
            tree: self.tree,
            file,
            stat,
        }))
    }
    fn verify(&self) -> io::Result<()> {
        for entry in self.manifest.entries() {
            self.reopen(entry.id)?;
        }
        Ok(())
    }
}

struct Reader<T> {
    tree: T,
    file: File,
    stat: Stat,
}
impl<T> Read for Reader<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}
impl<T: NativeTree> ReadSource for Reader<T> {
    fn verify(&self) -> io::Result<()> {
        unchanged(self.tree.stat(&self.file)?, self.stat)
    }
}

/// Call only from the local approval callback of `FileEngine::accept`.
pub fn stage<T: NativeTree>(tree: T) -> io::Result<Box<dyn Destination>> {
    static SEQUENCE: AtomicU64 = AtomicU64::new(0);
    let (inbox_path, inbox) = tree.inbox()?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let serial = SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let name = format!("Copy-{now:032x}-{:08x}-{serial:016x}", std::process::id());
    let root = tree.child(&inbox, &name, Open::NewDirectory)?;
    Ok(Box::new(Stage {
        tree,
        inbox_path,
        inbox,
        name,
        root: Some(root),
        created: Vec::new(),
        committed: false,
    }))
}

struct Stage<T: NativeTree> {
    tree: T,
    inbox_path: PathBuf,
    inbox: File,
    name: String,
    root: Option<File>,
    created: Vec<(Entry, Stat)>,
    committed: bool,
}

impl<T: NativeTree> Stage<T> {
    fn parent(&self, mut id: u32) -> io::Result<File> {
        let mut names = Vec::new();
        let mut last = self.created.len() as u32 + 1;
        while id != 0 {
            // Entries can be interleaved with files. All recorded IDs are dense.
            if id >= last {
                return Err(io::Error::other("stage parent missing"));
            }
            last = id;
            let (e, identity) = &self.created[(id - 1) as usize];
            if e.kind != Kind::Directory {
                return Err(io::Error::other("stage parent is not a directory"));
            }
            names.push((e.name.as_str(), *identity));
            id = e.parent;
        }
        let mut dir = self.root.as_ref().unwrap().try_clone()?;
        for (name, expected) in names.into_iter().rev() {
            dir = self.tree.child(&dir, name, Open::Read)?;
            if !same_node(self.tree.stat(&dir)?, expected) {
                return Err(changed());
            }
        }
        Ok(dir)
    }

    fn add(&mut self, entry: &Entry, mode: Open) -> io::Result<File> {
        let parent = self.parent(entry.parent)?;
        let file = self.tree.child(&parent, &entry.name, mode)?;
        let stat = match self.tree.stat(&file) {
            Ok(stat) => stat,
            Err(error) => {
                drop(file);
                let _ = self.tree.remove(&parent, &entry.name, entry.kind);
                return Err(error);
            }
        };
        self.created.push((entry.clone(), stat));
        Ok(file)
    }
}

impl<T: NativeTree> Destination for Stage<T> {
    fn create_directory(&mut self, entry: &Entry) -> io::Result<()> {
        self.add(entry, Open::NewDirectory).map(drop)
    }
    fn create_file(&mut self, entry: &Entry) -> io::Result<Box<dyn WriteDestination>> {
        Ok(Box::new(self.add(entry, Open::NewFile)?))
    }
    fn commit(mut self: Box<Self>) -> io::Result<Vec<PathBuf>> {
        let path = self.inbox_path.join(&self.name);
        let root = self.tree.stat(self.root.as_ref().unwrap())?;
        let published = self.tree.stat(&self.tree.absolute(&path)?)?;
        if !same_node(root, published) {
            return Err(io::Error::other("staging directory was replaced"));
        }
        for (entry, expected) in &self.created {
            let file = self
                .tree
                .child(&self.parent(entry.parent)?, &entry.name, Open::Read)?;
            let current = self.tree.stat(&file)?;
            if !same_node(current, *expected)
                || (entry.kind == Kind::File && current.bytes != entry.bytes)
            {
                return Err(changed());
            }
        }
        let paths = self
            .created
            .iter()
            .filter(|(e, _)| e.parent == 0)
            .map(|(e, _)| path.join(&e.name))
            .collect();
        self.committed = true;
        Ok(paths)
    }
}

fn same_node(a: Stat, b: Stat) -> bool {
    a.identity == b.identity && a.volume == b.volume && a.kind == b.kind
}

impl<T: NativeTree> Stage<T> {
    fn remove_current(&self, dir: &File, name: &str, expected: Stat) {
        if self
            .tree
            .child(dir, name, Open::Read)
            .and_then(|file| self.tree.stat(&file))
            .is_ok_and(|found| same_node(found, expected))
        {
            let _ = self.tree.remove(dir, name, expected.kind);
        }
    }
}
impl<T: NativeTree> Drop for Stage<T> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        while let Some((e, expected)) = self.created.pop() {
            if let Ok(parent) = self.parent(e.parent) {
                self.remove_current(&parent, &e.name, expected);
            }
        }
        let expected = self.root.take().and_then(|root| self.tree.stat(&root).ok());
        if let Some(expected) = expected {
            self.remove_current(&self.inbox, &self.name, expected);
        }
    }
}

//! Portable file offer policy. These checks never grant filesystem access.
use std::collections::HashSet;

pub struct Limits;
impl Limits {
    pub const ENTRIES: usize = 1024;
    pub const DEPTH: usize = 32;
    pub const BYTES: u64 = 1024 * 1024 * 1024;
    pub const NAME: usize = 240;
    // Application stop-and-wait keeps one record below reverse QUIC credit.
    pub const CHUNK: usize = 8 * 1024;
}

pub fn safe_component(name: &str) -> bool {
    if name.is_empty()
        || name.len() > Limits::NAME
        || name.ends_with(['.', ' '])
        || name.chars().any(|c| {
            c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*')
        })
    {
        return false;
    }
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    !matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) && !["COM", "LPT"].iter().any(|p| {
        matches!(
            base.strip_prefix(*p),
            Some("0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
        )
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Directory,
    File,
}

#[derive(Clone, Debug)]
pub struct Entry {
    /// One-based, contiguous ID; 0 names the virtual parent of all roots.
    pub id: u32,
    pub parent: u32,
    pub name: String,
    pub kind: Kind,
    pub bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ManifestError {
    Limits,
    Hierarchy,
    Name,
    Collision,
    Totals,
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Limits => "file offer exceeds entry, depth, or byte limits",
            Self::Hierarchy => "file offer has an invalid hierarchy or ID",
            Self::Name => "file offer has a nonportable name",
            Self::Collision => "file offer has colliding sibling names",
            Self::Totals => "file offer totals disagree",
        })
    }
}
impl std::error::Error for ManifestError {}

pub struct Manifest {
    entries: Vec<Entry>,
    bytes: u64,
}

impl Manifest {
    pub fn validate(entries: Vec<Entry>, bytes: u64) -> Result<Self, ManifestError> {
        if entries.is_empty() || entries.len() > Limits::ENTRIES || bytes > Limits::BYTES {
            return Err(ManifestError::Limits);
        }
        let mut depths = Vec::with_capacity(entries.len());
        let mut names = HashSet::with_capacity(entries.len());
        let mut total = 0;
        for (i, entry) in entries.iter().enumerate() {
            if entry.id as usize != i + 1 || entry.parent >= entry.id {
                return Err(ManifestError::Hierarchy);
            }
            if !safe_component(&entry.name) {
                return Err(ManifestError::Name);
            }
            // Native exclusive creates separately reject normalization and any
            // further aliases on the receiving filesystem.
            if !names.insert((entry.parent, entry.name.to_lowercase())) {
                return Err(ManifestError::Collision);
            }
            let depth = if entry.parent == 0 {
                1
            } else {
                let parent = (entry.parent - 1) as usize;
                if entries[parent].kind != Kind::Directory {
                    return Err(ManifestError::Hierarchy);
                }
                depths[parent] + 1
            };
            if depth > Limits::DEPTH {
                return Err(ManifestError::Limits);
            }
            depths.push(depth);
            if entry.kind == Kind::Directory && entry.bytes != 0 {
                return Err(ManifestError::Totals);
            }
            if entry.bytes > Limits::BYTES - total {
                return Err(ManifestError::Limits);
            }
            total += entry.bytes;
        }
        if total != bytes {
            return Err(ManifestError::Totals);
        }
        Ok(Self { entries, bytes })
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }
    pub fn bytes(&self) -> u64 {
        self.bytes
    }
    pub fn entry(&self, id: u32) -> Option<&Entry> {
        self.entries.get(id.checked_sub(1)? as usize)
    }
    pub fn components(&self, mut id: u32) -> Option<Vec<&str>> {
        let mut names = Vec::new();
        while id != 0 {
            let entry = self.entry(id)?;
            names.push(entry.name.as_str());
            id = entry.parent;
        }
        names.reverse();
        Some(names)
    }
}

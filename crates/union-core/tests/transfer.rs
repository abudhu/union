use union_core::transfer::{Entry, Kind, Limits, Manifest, ManifestError, safe_component};

fn entry(id: u32, parent: u32, name: &str, kind: Kind, bytes: u64) -> Entry {
    Entry {
        id,
        parent,
        name: name.into(),
        kind,
        bytes,
    }
}

#[test]
fn file_transfer_names_are_portable_without_rewriting() {
    for name in ["résumé.md", "你好.txt", ".hidden", "COM10", "x y"] {
        assert!(safe_component(name), "{name:?}");
    }
    for name in [
        "",
        ".",
        "..",
        "../x",
        "x/y",
        "x\\y",
        "C:foo",
        "x:stream",
        "NUL",
        "con.txt",
        "COM1",
        "LPT9.txt",
        "COM¹.txt",
        "NUL .txt",
        "x.",
        "x ",
        "x\0y",
        "x\ny",
        "x?y",
    ] {
        assert!(!safe_component(name), "{name:?}");
    }
    assert!(!safe_component(&"é".repeat(121)));
}

#[test]
fn validated_file_transfer_manifest_requires_exact_totals_and_tree() {
    let directory = entry(1, 0, "alpha", Kind::Directory, 0);
    let data = entry(2, 1, "data", Kind::File, 12);
    let empty = entry(3, 1, "empty", Kind::File, 0);
    let manifest =
        Manifest::validate(vec![directory.clone(), data.clone(), empty.clone()], 12).unwrap();
    assert_eq!(manifest.components(2).unwrap(), ["alpha", "data"]);
    for (entries, total, error) in [
        (
            vec![directory.clone(), data.clone()],
            11,
            ManifestError::Totals,
        ),
        (
            vec![directory.clone(), data.clone(), data.clone()],
            24,
            ManifestError::Hierarchy,
        ),
        (
            vec![
                directory.clone(),
                data.clone(),
                entry(3, 2, "x", Kind::File, 0),
            ],
            12,
            ManifestError::Hierarchy,
        ),
        (
            vec![data.clone(), directory.clone()],
            12,
            ManifestError::Hierarchy,
        ),
        (
            vec![
                directory.clone(),
                data.clone(),
                entry(3, 1, "DATA", Kind::File, 0),
            ],
            12,
            ManifestError::Collision,
        ),
        (
            vec![entry(1, 0, "bad", Kind::Directory, 1)],
            1,
            ManifestError::Totals,
        ),
        (
            vec![entry(1, 0, "big", Kind::File, Limits::BYTES + 1)],
            Limits::BYTES + 1,
            ManifestError::Limits,
        ),
    ] {
        assert_eq!(Manifest::validate(entries, total).err(), Some(error));
    }
}

#[test]
fn file_transfer_depth_and_count_do_not_truncate() {
    let nested: Vec<_> = (1..=Limits::DEPTH + 1)
        .map(|i| entry(i as u32, (i - 1) as u32, "d", Kind::Directory, 0))
        .collect();
    assert!(Manifest::validate(nested[..Limits::DEPTH].to_vec(), 0).is_ok());
    assert_eq!(
        Manifest::validate(nested, 0).err(),
        Some(ManifestError::Limits)
    );
    let wide: Vec<_> = (1..=Limits::ENTRIES + 1)
        .map(|i| entry(i as u32, 0, &i.to_string(), Kind::File, 0))
        .collect();
    assert!(Manifest::validate(wide[..Limits::ENTRIES].to_vec(), 0).is_ok());
    assert_eq!(
        Manifest::validate(wide, 0).err(),
        Some(ManifestError::Limits)
    );
}

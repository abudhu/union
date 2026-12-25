//! Windows fixture destinations: select a volume once, then use file handles.
use super::{
    after_cleanup, raw_volume_root, unambiguous_component, with_verified_parent, write_new,
};
use std::fs::File;
use std::io;
use std::os::windows::fs::MetadataExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, Prefix};
use windows::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows::Wdk::Storage::FileSystem::{
    FILE_CREATE, FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, FileFsDeviceInformation, NtCreateFile,
    NtQueryVolumeInformationFile,
};
use windows::Wdk::System::SystemServices::{
    FILE_FLOPPY_DISKETTE, FILE_FS_DEVICE_INFORMATION, FILE_READ_ONLY_DEVICE, FILE_REMOTE_DEVICE,
    FILE_REMOTE_DEVICE_VSMB, FILE_REMOVABLE_MEDIA, FILE_VIRTUAL_VOLUME,
};
use windows::Win32::Foundation::{
    HANDLE, NTSTATUS, OBJ_CASE_INSENSITIVE, OBJ_DONT_REPARSE, RtlNtStatusToDosError,
    STATUS_PENDING, STATUS_SUCCESS, UNICODE_STRING,
};
use windows::Win32::Storage::FileSystem::{
    DELETE, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_DEVICE_DISK,
    FILE_DISPOSITION_INFO, FILE_FLAGS_AND_ATTRIBUTES, FILE_GENERIC_READ, FILE_GENERIC_WRITE,
    FILE_READ_ATTRIBUTES, FILE_SHARE_NONE, FILE_SHARE_READ, FILE_TRAVERSE, FileDispositionInfo,
    QueryDosDeviceW, SYNCHRONIZE, SetFileInformationByHandle,
};
use windows::Win32::System::IO::IO_STATUS_BLOCK;
use windows::Win32::System::Ioctl::FILE_DEVICE_DISK_FILE_SYSTEM;
use windows::Win32::System::WindowsProgramming::{FILE_CREATED, FILE_OPENED};
use windows::core::{PCWSTR, PWSTR};

pub(super) fn write_fixture(
    path: &Path,
    write: impl FnOnce(&mut File) -> io::Result<()>,
) -> io::Result<()> {
    with_parent(path, |parent, leaf| {
        write_new(open_native(leaf, Open::Leaf(parent))?, remove_owned, write)
    })
}

#[cfg(target_arch = "aarch64")]
pub(crate) struct BenchmarkDir(File);

#[cfg(target_arch = "aarch64")]
impl BenchmarkDir {
    pub(crate) fn create(path: &Path) -> io::Result<Self> {
        with_parent(path, |parent, leaf| {
            let directory = open_native(leaf, Open::NewDirectory(parent))?;
            verify_plain_directory(&directory)?;
            Ok(Self(directory))
        })
    }

    pub(crate) fn create_file(&self, name: &str) -> io::Result<File> {
        open_native(name, Open::Leaf(&self.0))
    }

    pub(crate) fn publish(&self, name: &str, bytes: &[u8]) -> io::Result<()> {
        write_new(self.create_file(name)?, remove_owned, |file| {
            super::write_checked(file, bytes)
        })
    }
}

fn with_parent<T>(
    path: &Path,
    operation: impl FnOnce(&File, &str) -> io::Result<T>,
) -> io::Result<T> {
    let absolute;
    let path = if path.is_absolute() {
        path
    } else {
        absolute = std::env::current_dir()?.join(path);
        &absolute
    };
    let mut parts = path.components();
    let (Some(Component::Prefix(prefix)), Some(Component::RootDir)) = (parts.next(), parts.next())
    else {
        return Err(not_local());
    };
    let Prefix::Disk(letter) = prefix.kind() else {
        return Err(not_local());
    };
    let parts: Vec<_> = parts
        .map(|part| match part {
            // Validate CWD-derived components too, not just the CLI input.
            Component::Normal(name) => name
                .to_str()
                .filter(|name| unambiguous_component(name))
                .ok_or_else(not_local),
            _ => Err(not_local()),
        })
        .collect::<io::Result<_>>()?;
    let (leaf, directories) = parts.split_last().ok_or_else(not_local)?;

    with_verified_parent(
        || open_native(&volume_root(letter)?, Open::Root),
        verify_local_root,
        directories,
        |parent, name| {
            let child = open_native(name, Open::Child(parent))?;
            verify_plain_directory(&child)?;
            Ok(child)
        },
        |parent| operation(parent, leaf),
    )
}

fn not_local() -> io::Error {
    io::Error::other(
        "fixture destination must be on a fixed local drive without reparse directories",
    )
}

fn volume_root(letter: u8) -> io::Result<String> {
    let letter = [u16::from(letter), u16::from(b':'), 0];
    let mut mapping = [0; 256];
    // SAFETY: the name is NUL-terminated and the writable buffer has the given capacity.
    let count = unsafe { QueryDosDeviceW(PCWSTR(letter.as_ptr()), Some(&mut mapping)) };
    if count == 0 {
        return Err(io::Error::last_os_error());
    }
    raw_volume_root(mapping.get(..count as usize).ok_or_else(not_local)?).ok_or_else(not_local)
}

fn verify_local_root(root: &File) -> io::Result<()> {
    verify_plain_directory(root)?;
    let mut info = FILE_FS_DEVICE_INFORMATION::default();
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: the live root handle is synchronous and the output buffers have
    // the layout/size specified for FileFsDeviceInformation.
    let status = unsafe {
        NtQueryVolumeInformationFile(
            HANDLE(root.as_raw_handle()),
            &mut iosb,
            std::ptr::from_mut(&mut info).cast(),
            size_of::<FILE_FS_DEVICE_INFORMATION>() as u32,
            FileFsDeviceInformation,
        )
    };
    if status != STATUS_SUCCESS {
        return Err(nt_error("query fixture volume", status));
    }
    if iosb.Information != size_of::<FILE_FS_DEVICE_INFORMATION>()
        || (info.DeviceType != FILE_DEVICE_DISK.0
            && info.DeviceType != FILE_DEVICE_DISK_FILE_SYSTEM)
        || info.Characteristics
            & (FILE_REMOTE_DEVICE
                | FILE_REMOTE_DEVICE_VSMB
                | FILE_REMOVABLE_MEDIA
                | FILE_FLOPPY_DISKETTE
                | FILE_READ_ONLY_DEVICE
                | FILE_VIRTUAL_VOLUME)
            != 0
    {
        return Err(not_local());
    }
    Ok(())
}

fn verify_plain_directory(file: &File) -> io::Result<()> {
    let meta = file.metadata()?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(not_local());
    }
    Ok(())
}

enum Open<'a> {
    Root,
    Child(&'a File),
    NewDirectory(&'a File),
    Leaf(&'a File),
    #[cfg(target_arch = "aarch64")]
    Tree(&'a File, TreeOpen),
}

fn open_native(name: &str, how: Open<'_>) -> io::Result<File> {
    let parent = match how {
        Open::Root => HANDLE::default(),
        Open::Child(parent) | Open::Leaf(parent) | Open::NewDirectory(parent) => {
            HANDLE(parent.as_raw_handle())
        }
        #[cfg(target_arch = "aarch64")]
        Open::Tree(parent, _) => HANDLE(parent.as_raw_handle()),
    };
    if !matches!(how, Open::Root) && (parent.is_invalid() || !unambiguous_component(name)) {
        return Err(not_local());
    }
    let leaf = matches!(how, Open::Leaf(_));
    let new_directory = matches!(how, Open::NewDirectory(_));
    let parameters = || {
        if leaf {
            // Share nothing until write/flush/length checks or owned deletion finish.
            (
                FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES | DELETE,
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_NONE,
                FILE_CREATE,
                FILE_NON_DIRECTORY_FILE,
                FILE_CREATED,
            )
        } else {
            (
                SYNCHRONIZE | FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
                FILE_FLAGS_AND_ATTRIBUTES(0),
                FILE_SHARE_READ, // No share-delete: retain each ancestor's name.
                if new_directory {
                    FILE_CREATE
                } else {
                    FILE_OPEN
                },
                FILE_DIRECTORY_FILE,
                if new_directory {
                    FILE_CREATED
                } else {
                    FILE_OPENED
                },
            )
        }
    };
    #[cfg(target_arch = "aarch64")]
    let (access, attributes, share, disposition, options, expected) = match how {
        Open::Tree(_, mode) => {
            let (access, disposition, options, expected) = match mode {
                TreeOpen::Read => (
                    FILE_GENERIC_READ,
                    FILE_OPEN,
                    Default::default(),
                    FILE_OPENED,
                ),
                TreeOpen::Directory => (
                    FILE_GENERIC_READ,
                    FILE_CREATE,
                    FILE_DIRECTORY_FILE,
                    FILE_CREATED,
                ),
                TreeOpen::File => (
                    FILE_GENERIC_WRITE | FILE_READ_ATTRIBUTES,
                    FILE_CREATE,
                    FILE_NON_DIRECTORY_FILE,
                    FILE_CREATED,
                ),
                TreeOpen::Delete(directory) => (
                    DELETE | FILE_READ_ATTRIBUTES | SYNCHRONIZE,
                    FILE_OPEN,
                    if directory {
                        FILE_DIRECTORY_FILE
                    } else {
                        FILE_NON_DIRECTORY_FILE
                    },
                    FILE_OPENED,
                ),
            };
            (
                access,
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ,
                disposition,
                options,
                expected,
            )
        }
        _ => parameters(),
    };
    #[cfg(not(target_arch = "aarch64"))]
    let (access, attributes, share, disposition, options, expected) = parameters();
    let mut utf16: Vec<_> = name.encode_utf16().collect();
    let len = u16::try_from(size_of_val(utf16.as_slice())).map_err(|_| not_local())?;
    let name = UNICODE_STRING {
        Length: len,
        MaximumLength: len,
        Buffer: PWSTR(utf16.as_mut_ptr()),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent,
        ObjectName: &name,
        Attributes: OBJ_CASE_INSENSITIVE | OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let mut handle = HANDLE::default();
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: all pointers describe live objects or writable outputs. A nonnull
    // RootDirectory is a borrowed live directory handle; the name is exactly one
    // component in that case. No inheritable handle or asynchronous I/O.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            access,
            &object,
            &mut iosb,
            None,
            attributes,
            share,
            disposition,
            options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            None,
            0,
        )
    };
    if status.0 < 0 || status == STATUS_PENDING {
        return Err(nt_error("open fixture path component", status));
    }
    if handle.is_invalid() {
        return Err(io::Error::other(
            "fixture open did not return a valid handle",
        ));
    }
    // SAFETY: a completed successful open returned a new owned handle. File
    // takes sole responsibility for closing it, including on rejected results.
    let file = unsafe { File::from_raw_handle(handle.0) };
    if iosb.Information != expected as usize {
        return Err(io::Error::other("unexpected fixture open disposition"));
    }
    if status != STATUS_SUCCESS {
        let error = nt_error("open fixture path component", status);
        // Only delete when the create result explicitly says this file is new.
        return Err(if leaf {
            after_cleanup(error, remove_owned(&file))
        } else {
            error
        });
    }
    Ok(file)
}

#[cfg(target_arch = "aarch64")]
#[derive(Clone, Copy)]
pub(crate) enum TreeOpen {
    Read,
    Directory,
    File,
    Delete(bool),
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn tree_root(letter: u8) -> io::Result<File> {
    let root = open_native(&volume_root(letter)?, Open::Root)?;
    verify_local_root(&root)?;
    Ok(root)
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn tree_child(parent: &File, name: &str, mode: TreeOpen) -> io::Result<File> {
    if !union_core::transfer::safe_component(name) {
        return Err(io::Error::other("not a plain file transfer component"));
    }
    let file = open_native(name, Open::Tree(parent, mode))?;
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err(io::Error::other("reparse file transfer component"));
    }
    Ok(file)
}

#[cfg(target_arch = "aarch64")]
pub(crate) fn tree_remove(parent: &File, name: &str, directory: bool) -> io::Result<()> {
    remove_owned(&tree_child(parent, name, TreeOpen::Delete(directory))?)
}
fn nt_error(operation: &str, status: NTSTATUS) -> io::Error {
    if status.0 < 0 {
        // SAFETY: this conversion accepts arbitrary NTSTATUS values.
        let error = unsafe { RtlNtStatusToDosError(status) };
        if error != 0 {
            return io::Error::from_raw_os_error(error as i32);
        }
    }
    io::Error::other(format!(
        "{operation}: unexpected NTSTATUS {:#010x}",
        status.0 as u32
    ))
}

fn remove_owned(file: &File) -> io::Result<()> {
    let delete = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: this live, exclusively opened handle has DELETE access, and the
    // pointer describes exactly the documented FILE_DISPOSITION_INFO layout.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            std::ptr::from_ref(&delete).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    }
    .map_err(io::Error::other)
}

use std::{
    ffi::{CStr, CString, c_char, c_void},
    fs::File,
    io,
    os::{
        fd::{AsRawFd, FromRawFd, IntoRawFd},
        unix::{ffi::OsStrExt, fs::MetadataExt},
    },
    path::{Component, Path, PathBuf},
    ptr::NonNull,
    thread::JoinHandle,
};

use union_net::files::{
    FileLane, FilePermit, Kind, Limits,
    operator::{self, Command, Controls},
    tree::{NativeTree, Open, Stat},
};

#[derive(Clone, Copy)]
struct Mac;

#[cfg(test)]
mod tests;

fn invalid() -> io::Error {
    io::Error::other("not a plain local transfer path")
}

fn open(dir: i32, name: &CStr, flags: i32) -> io::Result<File> {
    // SAFETY: the name is NUL-terminated; dir is a live borrowed descriptor or AT_FDCWD.
    let fd = unsafe {
        libc::openat(
            dir,
            name.as_ptr(),
            flags | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK,
            0o600 as libc::c_int,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: successful open returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn c_name(name: &[u8]) -> io::Result<CString> {
    CString::new(name).map_err(|_| invalid())
}

impl NativeTree for Mac {
    fn absolute(self, path: &Path) -> io::Result<File> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(invalid());
        }
        let mut file = open(libc::AT_FDCWD, c"/", libc::O_RDONLY | libc::O_DIRECTORY)?;
        for part in parts {
            let Component::Normal(name) = part else {
                return Err(invalid());
            };
            file = open(file.as_raw_fd(), &c_name(name.as_bytes())?, libc::O_RDONLY)?;
            self.stat(&file)?;
        }
        Ok(file)
    }

    fn inbox(self) -> io::Result<(PathBuf, File)> {
        let mut path = std::env::home_dir()
            .ok_or_else(invalid)?
            .join("Library/Application Support");
        let mut dir = self.absolute(&path)?;
        for name in ["Union", "Received Files"] {
            dir = match self.child(&dir, name, Open::NewDirectory) {
                Ok(child) => child,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    self.child(&dir, name, Open::Read)?
                }
                Err(e) => return Err(e),
            };
            if self.stat(&dir)?.kind != Kind::Directory {
                return Err(invalid());
            }
            path.push(name);
        }
        let meta = dir.metadata()?;
        // SAFETY: geteuid takes no arguments and returns the current identity.
        if meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(invalid());
        }
        Ok((path, dir))
    }

    fn child(self, dir: &File, name: &str, mode: Open) -> io::Result<File> {
        if !union_core::transfer::safe_component(name) {
            return Err(invalid());
        }
        let name = c_name(name.as_bytes())?;
        let fd = dir.as_raw_fd();
        let flags = match mode {
            Open::Read => libc::O_RDONLY,
            Open::NewDirectory => {
                // SAFETY: mkdirat creates exactly one component relative to the open parent.
                if unsafe { libc::mkdirat(fd, name.as_ptr(), 0o700) } != 0 {
                    return Err(io::Error::last_os_error());
                }
                libc::O_RDONLY | libc::O_DIRECTORY
            }
            Open::NewFile => libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
        };
        let res = open(fd, &name, flags);
        if res.is_err() && matches!(mode, Open::NewDirectory) {
            // SAFETY: restricted to the empty directory this call just created.
            let _ = unsafe { libc::unlinkat(fd, name.as_ptr(), libc::AT_REMOVEDIR) };
        }
        let file = res?;
        self.stat(&file)?;
        Ok(file)
    }

    fn stat(self, file: &File) -> io::Result<Stat> {
        let meta = file.metadata()?;
        let kind = if meta.is_dir() {
            Kind::Directory
        } else if meta.is_file() {
            Kind::File
        } else {
            return Err(invalid());
        };
        let mut fs = std::mem::MaybeUninit::<libc::statfs>::uninit();
        // SAFETY: borrows a live fd; success initializes statfs.
        if unsafe { libc::fstatfs(file.as_raw_fd(), fs.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful fstatfs initialized the output struct.
        if unsafe { fs.assume_init() }.f_flags & (libc::MNT_LOCAL as u32) == 0 {
            return Err(invalid());
        }
        let time = |seconds: i64, ns: i64| i128::from(seconds) * 1_000_000_000 + i128::from(ns);
        Ok(Stat {
            kind,
            volume: meta.dev(),
            identity: meta.ino().into(),
            bytes: meta.size(),
            modified: time(meta.mtime(), meta.mtime_nsec()),
            changed: time(meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn names(self, dir: &File, limit: usize) -> io::Result<Vec<String>> {
        struct Dir(*mut libc::DIR);
        impl Drop for Dir {
            fn drop(&mut self) {
                // SAFETY: owns the successful fdopendir result.
                unsafe { libc::closedir(self.0) };
            }
        }
        let fd = open(dir.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY)?.into_raw_fd();
        // SAFETY: owns a freshly opened directory descriptor; transfers only on success.
        let stream = unsafe { libc::fdopendir(fd) };
        if stream.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: fdopendir failed and did not acquire the descriptor.
            unsafe { libc::close(fd) };
            return Err(error);
        }
        let stream = Dir(stream);
        let mut names = Vec::new();
        loop {
            // SAFETY: errno is thread-local; readdir borrows the live stream.
            let entry = unsafe {
                *libc::__error() = 0;
                libc::readdir(stream.0)
            };
            let Some(entry) = NonNull::new(entry) else {
                // SAFETY: errno is thread-local and was cleared before this call.
                let errno = unsafe { *libc::__error() };
                return if errno == 0 {
                    Ok(names)
                } else {
                    Err(io::Error::from_raw_os_error(errno))
                };
            };
            // SAFETY: d_name is a NUL-terminated basename, valid until next readdir.
            let name = unsafe { CStr::from_ptr((*entry.as_ptr()).d_name.as_ptr()) }
                .to_str()
                .map_err(|_| invalid())?;
            if matches!(name, "." | "..") {
                continue;
            }
            if names.len() == limit {
                return Err(io::Error::other("file offer exceeds entry limit"));
            }
            names.push(name.to_owned());
        }
    }

    fn remove(self, dir: &File, name: &str, kind: Kind) -> io::Result<()> {
        if !union_core::transfer::safe_component(name) {
            return Err(invalid());
        }
        let name = c_name(name.as_bytes())?;
        // SAFETY: unlinkat operates on the leaf only and never follows it.
        if unsafe {
            libc::unlinkat(
                dir.as_raw_fd(),
                name.as_ptr(),
                if kind == Kind::Directory {
                    libc::AT_REMOVEDIR
                } else {
                    0
                },
            )
        } != 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

unsafe extern "C" {
    fn union_files_panel() -> *mut c_void;
    fn union_files_panel_close(panel: *mut c_void);
    fn union_files_panel_action(panel: *mut c_void) -> u32;
    fn union_files_panel_update(panel: *mut c_void, label: *const c_char, buttons: u32);
    fn union_files_begin_read(panel: *mut c_void, board: *mut c_void) -> bool;
    fn union_files_finish_read(
        panel: *mut c_void,
        accept: bool,
        callback: extern "C" fn(*mut c_void, *const c_char) -> bool,
        ctx: *mut c_void,
    ) -> u32;
    fn union_files_publish(
        board: *mut c_void,
        paths: *const *const c_char,
        count: usize,
        allowed: extern "C" fn(*const c_void) -> bool,
        context: *const c_void,
    ) -> bool;
}

pub(crate) struct Panel {
    raw: NonNull<c_void>,
    controls: Controls,
    permit: FilePermit,
    worker: Option<JoinHandle<()>>,
    displayed_offer: Option<u64>,
    displayed_paths: Option<std::sync::Arc<[PathBuf]>>,
    local_error: bool,
}

impl Panel {
    pub(crate) fn start(lane: FileLane) -> Option<Self> {
        let permit = lane.permit();
        let (controls, owner) = operator::channel();
        // SAFETY: called on the same AppKit main thread as the viewer.
        let raw = NonNull::new(unsafe { union_files_panel() })?;
        let worker = std::thread::Builder::new()
            .name("union-file-copy".into())
            .spawn(move || {
                if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                    .enable_time()
                    .build()
                {
                    runtime.block_on(owner.run(lane, Mac, || true));
                }
            });
        match worker {
            Ok(worker) => Some(Self {
                raw,
                controls,
                permit,
                worker: Some(worker),
                displayed_offer: None,
                displayed_paths: None,
                local_error: false,
            }),
            Err(_) => {
                // SAFETY: release the exclusively owned AppKit object on this main thread.
                unsafe { union_files_panel_close(raw.as_ptr()) };
                None
            }
        }
    }

    pub(crate) fn tick(&mut self, allowed: bool) {
        // SAFETY: main-thread synchronous read of pending panel actions only.
        let action = unsafe { union_files_panel_action(self.raw.as_ptr()) };
        if action == 6 {
            self.stop();
        }
        let view = self.controls.view();
        let live = self.permit.is_live() && allowed && !view.unavailable;
        let read_allowed = live && view.directions.is_some_and(|d| d.send);
        if let Some(result) = finish_read(self.raw, read_allowed) {
            self.local_error = result.is_none_or(|paths| {
                !self.permit.is_live() || !self.controls.command(Command::Send(paths))
            });
        }
        if live && let Some(dirs) = view.directions {
            match action {
                1 if dirs.send && operator::can_send(view.upload.phase) => {
                    // SAFETY: new asynchronous, self-contained read on behalf
                    // of this exact user gesture; no Rust pointer is borrowed.
                    self.local_error =
                        !unsafe { union_files_begin_read(self.raw.as_ptr(), std::ptr::null_mut()) };
                }
                2 if dirs.receive => {
                    if let Some(id) = self.displayed_offer {
                        self.controls.command(Command::Accept(id));
                    }
                }
                3 => {
                    self.controls.command(Command::CancelUpload);
                }
                4 => {
                    self.controls.command(Command::CancelDownload);
                }
                5 if dirs.receive => {
                    if let Some(paths) = &self.displayed_paths
                        && view
                            .received
                            .as_ref()
                            .is_some_and(|v| std::sync::Arc::ptr_eq(paths, v))
                    {
                        self.local_error = !publish(paths, &self.permit);
                        if !self.local_error {
                            self.controls.command(Command::Published);
                        }
                    }
                }
                _ => (),
            }
        }
        self.displayed_offer = live.then_some(view.offer).flatten().map(|o| o.id);
        self.displayed_paths = if live { view.received.clone() } else { None };
        let (label, buttons) =
            operator::label(&view, allowed && self.permit.is_live(), self.local_error);
        let label = CString::new(label).expect("status has no embedded NUL");
        // SAFETY: borrowed NUL-terminated text for this synchronous main-thread update.
        unsafe { union_files_panel_update(self.raw.as_ptr(), label.as_ptr(), buttons) };
    }

    pub(crate) fn stop(&self) {
        self.permit.revoke();
        self.controls.stop();
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.stop();
        // SAFETY: owned panel is always closed on the main thread.
        unsafe { union_files_panel_close(self.raw.as_ptr()) };
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn finish_read(panel: NonNull<c_void>, allowed: bool) -> Option<Option<Vec<PathBuf>>> {
    extern "C" fn item(ctx: *mut c_void, path: *const c_char) -> bool {
        if path.is_null() {
            return false;
        }
        // SAFETY: the bridge passes a borrowed valid path and the exact Vec pointer for this synchronous call.
        let (path, paths) = unsafe { (CStr::from_ptr(path), &mut *ctx.cast::<Vec<PathBuf>>()) };
        if paths.len() == Limits::ENTRIES || path.to_bytes().len() >= libc::PATH_MAX as usize {
            return false;
        }
        paths.push(PathBuf::from(std::ffi::OsStr::from_bytes(path.to_bytes())));
        true
    }
    let mut paths = Vec::new();
    // SAFETY: stack output stays alive; callback is non-panicking and never retained.
    match unsafe { union_files_finish_read(panel.as_ptr(), allowed, item, (&raw mut paths).cast()) }
    {
        0 => None,
        1 if !paths.is_empty() => Some(Some(paths)),
        _ => Some(None),
    }
}

fn publish(paths: &[PathBuf], permit: &FilePermit) -> bool {
    extern "C" fn allowed(context: *const c_void) -> bool {
        // SAFETY: context borrows a live FilePermit for this one native call.
        unsafe { (&*context.cast::<FilePermit>()).is_live() }
    }
    let strings: io::Result<Vec<_>> = paths
        .iter()
        .map(|p| c_name(p.as_os_str().as_bytes()))
        .collect();
    let Ok(strings) = strings else {
        return false;
    };
    let raw: Vec<_> = strings.iter().map(|s| s.as_ptr()).collect();
    // SAFETY: the array and NUL-terminated strings remain live for the synchronous call.
    unsafe {
        union_files_publish(
            std::ptr::null_mut(),
            raw.as_ptr(),
            raw.len(),
            allowed,
            std::ptr::from_ref(permit).cast(),
        )
    }
}

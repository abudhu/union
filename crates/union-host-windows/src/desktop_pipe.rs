include!("desktop_wire.rs");
use std::{
    io::{self, Write},
    sync::LazyLock,
};

pub static MANAGED: LazyLock<bool> =
    LazyLock::new(|| std::env::args_os().nth(1).is_some_and(|arg| arg == FLAG));

pub fn notify(tag: u8) -> io::Result<()> {
    let mut out = io::stdout().lock();
    out.write_all(&[tag])?;
    out.flush()
}

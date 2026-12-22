use std::env;
use std::error::Error;
use std::path::Path;
use std::process::ExitCode;

mod installer;
mod payload;

fn run() -> Result<(), Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let (Some(payload), Some(output), None) = (args.next(), args.next(), args.next()) else {
        return Err("usage: union-msi <payload-dir> <new-output.msi>".into());
    };
    installer::build(Path::new(&payload), Path::new(&output))
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("union-msi: {error}");
            ExitCode::FAILURE
        }
    }
}

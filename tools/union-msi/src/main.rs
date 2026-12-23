use std::env;
use std::error::Error;
use std::path::Path;
use std::process::ExitCode;

mod installer;
mod payload;

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    let (payload, output, consent) = match args.as_slice() {
        [payload, output] => (payload, output, false),
        // Installs a LocalSystem service, so never inferred from the payload.
        [payload, output, flag] if flag == "--consent-service" => (payload, output, true),
        _ => {
            return Err(
                "usage: union-msi <payload-dir> <new-output.msi> [--consent-service]".into(),
            );
        }
    };
    installer::build(Path::new(payload), Path::new(output), consent)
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

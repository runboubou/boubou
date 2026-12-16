#[cfg(not(any(
    target_os = "macos",
    target_os = "linux",
    all(windows, target_arch = "x86_64", target_env = "msvc")
)))]
compile_error!("Boubou supports macOS, Linux and Windows x64 MSVC.");

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    boubou::run_cli();
}

#[cfg(any(windows, test))]
#[path = "../../modular/windows/mod.rs"]
mod windows;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use clap::Parser;
    use std::{io::Write, path::PathBuf, process::ExitCode};

    #[derive(Parser)]
    #[command(name = "boubou", bin_name = "boubou", version)]
    enum Cli {
        /// Check an unpacked Windows T1 runner offline.
        Verify {
            runner: PathBuf,
            index: PathBuf,
            /// SHA-256 of the index from a trusted source.
            #[arg(long, value_name = "DIGEST")]
            index_sha256: String,
        },
    }

    let Cli::Verify {
        runner,
        index,
        index_sha256,
    } = match Cli::try_parse() {
        Ok(args) => args,
        Err(help) if !help.use_stderr() => help.exit(),
        Err(_) => {
            // Parser errors can include the argument that failed.
            let _ = writeln!(
                std::io::stderr(),
                "Usage: boubou verify <RUNNER> <INDEX> --index-sha256 <DIGEST>"
            );
            return ExitCode::from(2);
        }
    };
    match windows::verify::runner(&runner, &index, &index_sha256) {
        Ok(count) => {
            let _ = writeln!(std::io::stdout(), "Verified {count} T1 runner files.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            let _ = writeln!(std::io::stderr(), "boubou: {error}");
            ExitCode::FAILURE
        }
    }
}

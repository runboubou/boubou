#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("Boubou supports macOS and Linux.");

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() {
    boubou::run_cli();
}

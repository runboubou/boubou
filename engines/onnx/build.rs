fn main() {
    // Only the Linux installer uses the private Microsoft CPU library. Keep
    // the launcher's and the other workers' search paths unchanged.
    println!("cargo:rerun-if-env-changed=ORT_PREFER_DYNAMIC_LINK");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("linux")
        && std::env::var("ORT_PREFER_DYNAMIC_LINK").as_deref() == Ok("1")
    {
        println!("cargo:rustc-link-arg=-Wl,-rpath,$ORIGIN/lib");
    }
}

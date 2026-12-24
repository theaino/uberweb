//! Finds libcef.so at runtime where the build found it: in the CEF build
//! that CEF_PATH names, which the flake sets.

fn main() {
    println!("cargo::rerun-if-env-changed=CEF_PATH");
    if let Ok(cef) = std::env::var("CEF_PATH") {
        println!("cargo::rustc-link-arg-bins=-Wl,-rpath,{cef}");
    }
}

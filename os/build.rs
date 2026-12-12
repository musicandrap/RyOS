use std::env;

fn main() {
    for key in [
        "RYOS_SCAN_DEPTH",
        "RYOS_SCAN_SCRIPT_DEPTH",
        "RYOS_SCAN_ENTRY_LIMIT",
        "RYOS_SCAN_SCRIPT_LIMIT",
        "RYOS_SCAN_FILE_LIMIT",
    ] {
        println!("cargo:rerun-if-env-changed={key}");
        if let Ok(value) = env::var(key) {
            println!("cargo:rustc-env={key}={value}");
        }
    }
}

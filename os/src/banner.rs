//! RyOS Banner

use hal::println;

/// Banner ASCII
#[allow(unused)]
const BANNER1: &str = r#"
 ____         ___  ____
|  _ \ _   _ / _ \/ ___|
| |_) | | | | | | \___ \
|  _ <| |_| | |_| |___) |
|_| \_\\__, |\___/|____/
       |___/
"#;

/// proudly print our banner
pub fn print_banner() {
    println!("\x1b[1;95;5m{}\x1b[0m", BANNER1);
}

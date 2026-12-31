#[path = "../adb.rs"]
#[allow(dead_code)]
mod adb;
#[path = "../mcp.rs"]
mod mcp;
#[path = "../scrcpy.rs"]
#[allow(dead_code)]
mod scrcpy;
#[path = "../ui_automator.rs"]
#[allow(dead_code)]
mod ui_automator;

fn main() {
    mcp::run_stdio_server();
}

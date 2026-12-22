#[path = "control_stop/dialogue.rs"]
pub mod dialogue;
#[path = "control_stop/evidence.rs"]
mod evidence;
#[path = "control_stop/logical.rs"]
mod logical;
#[path = "control_stop/pilot.rs"]
mod pilot;
#[path = "control_stop/visual.rs"]
pub mod visual;
#[cfg(windows)]
#[path = "control_stop/windows.rs"]
mod windows;

fn main() {
    if let Err(error) = evidence::entry() {
        eprintln!("Incomplete control-stop pilot: {error}");
        std::process::exit(1);
    }
}

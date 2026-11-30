fn main() {
    if let Err(error) = autopilot::cli::run() {
        let label = autopilot::ui::paint(autopilot::ui::RED.bold(), "error:");
        anstream::eprintln!("{label} {error:#}");
        std::process::exit(1);
    }
}

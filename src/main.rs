fn main() {
    if let Err(error) = autopilot::cli::run() {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

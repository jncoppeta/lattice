fn main() -> Result<(), Box<dyn std::error::Error>> {
    latticed::cli::run_cli(std::env::args_os())
}

mod cli;
mod export;
mod images;

use cli::Cli;
use std::process;

fn main() {
    // Parse the arguments or exit gracefully with the error/help message
    let config = Cli::parse().unwrap_or_else(|err| {
        eprintln!("{}", err);
        process::exit(1);
    });

    if config.verbose {
        println!("Starting preprocessor...");
        println!("Input: {}", config.input_dir);
        println!("Output: {}", config.output_dir);
    }

    // Pass the config into processing pipeline...
}

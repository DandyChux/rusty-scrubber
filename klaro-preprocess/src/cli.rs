use std::env;
use std::process;

// Define the struct that will hold your parsed configuration
#[derive(Debug)]
pub struct Cli {
    pub input_dir: String,
    pub output_dir: String,
    pub verbose: bool,
}

impl Cli {
    // A constructor that handles the parsing logic
    pub fn parse() -> Result<Cli, String> {
        // We skip(1) because the first argument is always the path to the executable itself
        let mut args = env::args().skip(1);

        let mut input_dir = None;
        let mut output_dir = None;
        let mut verbose = false;

        // Iterate through the arguments
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "-i" | "--input" => {
                    // Grab the next item in the iterator as the value
                    input_dir = Some(args.next().ok_or("Error: Missing value for --input")?);
                }
                "-o" | "--output" => {
                    output_dir = Some(args.next().ok_or("Error: Missing value for --output")?);
                }
                "-v" | "--verbose" => {
                    verbose = true;
                }
                "-h" | "--help" => {
                    return Err(Self::print_help());
                }
                _ => return Err(format!("Error: Unknown argument '{}'", arg)),
            }
        }

        // Validate that required fields were provided
        let input_dir = input_dir.ok_or("Error: Missing required argument '--input'")?;
        let output_dir = output_dir.ok_or("Error: Missing required argument '--output'")?;

        Ok(Cli {
            input_dir,
            output_dir,
            verbose,
        })
    }

    fn print_help() -> String {
        "\nUsage: klaro-preprocess [OPTIONS]

Options:
    -i, --input <DIR>     Directory containing raw .hea/.csv records
    -o, --output <DIR>    Directory to output cleaned Parquet files
    -v, --verbose         Enable verbose logging
    -h, --help            Print help information
\n"
        .to_string()
    }
}

// Clap version:
// use clap::Parser;

// AI-Ready Pre-processor for Clinical Bio-Data
// Converts raw physiological exports (.hea, .csv) into ML-ready Parquet tensors.
// #[derive(Parser, Debug)]
// #[command(author, version, about, long_about = None)]
// pub struct Cli {
//     /// Directory containing raw .hea/.csv records
//     #[arg(short, long)]
//     pub input: String,

//     /// Directory to output cleaned Parquet files
//     #[arg(short, long)]
//     pub output: String,

//     /// Enable verbose logging
//     #[arg(short, long, default_value_t = false)]
//     pub verbose: bool,

//     /// Window size for time-series chunking (in seconds)
//     #[arg(short = 'w', long, default_value_t = 10)]
//     pub window_size: u32,
// }

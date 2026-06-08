A Terminal User Interface acting as the "Vim of Clinical Data." It allows researchers to instantly peek into multi-gigabyte physiological datasets, view missing data clusters, and perform rapid filtering without crashing their machines.
Key Dependencies

Add these to klaro-tui/Cargo.toml:

    ratatui = "0.25" (The standard for building complex terminal UIs in Rust)

    crossterm = "0.27" (Cross-platform terminal manipulation and input handling)

    polars = { version = "0.36", features = ["lazy", "csv", "parquet"] } (Lightning-fast DataFrame operations using lazy evaluation)

    pii_scrubber = { path = "../../core/pii_scrubber" }

Implementation Steps

    Terminal Setup: Configure crossterm to enter alternate screen mode and enable raw mode to capture individual keypresses.

    State Management: Create an App struct holding the UI state (current view, selected file, scroll position) and the underlying data schema.

    Lazy Data Loading: Use polars::prelude::LazyCsvReader to scan massive files. Instead of .collect(), use .fetch() to pull only the first 100 rows for the preview window, keeping memory usage near zero.

    Render Loop: Implement the ratatui drawing logic. Split the screen using Layout: a top bar for file metadata (.hea parsing), a main table for data, and a bottom bar for command inputs (e.g., :scrub, :export parquet).

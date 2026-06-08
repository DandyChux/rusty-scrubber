bio-workspace/
├── Cargo.toml                   # Workspace definition (members = [...])
├── README.md                    # The integration doc we just generated
│
├── core/
│   └── pii_scrubber/
│       ├── Cargo.toml
│       └── src/
│           ├── lib.rs           # Public API (exposes `pub fn scrub(...)`)
│           ├── patterns.rs      # Your regex/matching rules for PHI/names/dates
│           └── cleaner.rs       # Core logic for iterating and masking strings
│
├── apps/
│   ├── klaro-watcher/
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs          # Tokio async runtime setup and app entry
│   │       ├── watcher.rs       # The `notify` loop that monitors the folder
│   │       ├── processor.rs     # Routes incoming files to the pii_scrubber
│   │       └── tray.rs          # System tray UI initialization
│   │
│   ├── klaro-tui/
│   │   ├── Cargo.toml
│   │   └── src/
│   │       ├── main.rs          # Terminal setup/teardown and main loop
│   │       ├── app.rs           # App State (scroll position, selected file, modes)
│   │       ├── ui.rs            # `ratatui` drawing functions (tables, charts, text)
│   │       ├── events.rs        # Keypress routing (handling :q, arrows, etc.)
│   │       └── lazy_data.rs     # `polars` logic to fetch chunks without eating RAM
│   │
│   └── klaro-preprocess/
│       ├── Cargo.toml
│       └── src/
│           ├── main.rs          # CLI entry point and thread-pool initialization
│           ├── cli.rs           # Command line argument parsing logic
│           ├── windowing.rs     # ECG/Waveform time-series chunking logic
│           ├── images.rs        # .png grayscale and resizing logic
│           └── export.rs        # DuckDB/Parquet serialization

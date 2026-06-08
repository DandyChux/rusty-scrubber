An automated, zero-click ETL background daemon. It monitors a designated "Drop" folder, automatically scrubs PII from incoming files, standardizes their formats, and saves them to an "Output" folder.
Key Dependencies

Add these to klaro-watcher/Cargo.toml:

    notify = "6.1" (Cross-platform, async filesystem event monitoring)

    tokio = { version = "1.35", features = ["full"] } (Async runtime for non-blocking file I/O)

    calamine = "0.22" (Fast Excel .xlsx parsing without relying on MS Office)

    tray-item = "0.9" (System tray integration for headless operation)

    pii_scrubber = { path = "../../core/pii_scrubber" }

Implementation Steps

    Initialize the Watcher: Use notify::recommended_watcher to hook into OS-level file creation events.

    Async Event Loop: Set up a tokio::mpsc channel to receive file events and spawn tasks to process them without blocking the main watcher thread.

    Routing & Parsing: Implement a match block on file extensions. Route .xlsx to calamine, text/CSV to standard readers, and pass text/headers through the pii_scrubber.

    Tray Integration: Initialize tray-item on startup to provide a simple native menu (Start, Stop, Open Drop Folder, Quit) so researchers don't need to keep a terminal open.
    also my brother says hi :)

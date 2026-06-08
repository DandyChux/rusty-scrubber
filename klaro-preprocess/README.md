A high-throughput ETL pipeline that converts raw physiological and imaging data into ML-ready formats (like Apache Parquet and normalized tensors), bridging the gap between raw medical exports and PyTorch/TensorFlow.
Key Dependencies

Add these to klaro-preprocess/Cargo.toml:

    polars = { version = "0.36", features = ["lazy", "parquet"] } (For dataframe manipulations and Parquet export)

    image = "0.24" (For fast .png resizing, grayscale conversion, and pixel manipulation)

    rayon = "1.8" (Data-parallelism for processing thousands of files concurrently)

    ndarray = "0.15" (For windowing and tensor-like mathematical operations on waveform arrays)

Implementation Steps

    Batch Ingestion: Use rayon to iterate over a directory of thousands of patient records concurrently.

    Waveform Windowing: For ECG .csv files, implement a sliding window algorithm to chunk continuous time-series data into fixed-size segments (e.g., 10-second windows based on the sample rate defined in the .hea file).

    Normalization: Apply z-score normalization or Min-Max scaling to the voltage channels using ndarray or polars.

    Label Alignment: Parse the .qrs files to align arrhythmia annotations with the corresponding time windows.

    AI Export: Write the final structured, cleaned data out as chunked Apache Parquet files, optimized for rapid batch loading in Python.

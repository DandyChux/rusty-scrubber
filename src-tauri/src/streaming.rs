use crate::license::VersionLimits;
use crate::ner::is_ner_available;
use crate::pii_detector::{NER_BATCH_SIZE, PiiDetector, PiiMatch};
use crate::scrubber::Scrubber;
use luxpool::ThreadPool;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize)]
pub struct ProcessingProgress {
    pub bytes_processed: u64,
    pub total_bytes: u64,
    pub rows_processed: usize,
    pub pii_found: usize,
    pub current_phase: String,
    pub percent_complete: f32,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ProcessingStats {
    pub rows_processed: usize,
    pub rows_affected: usize,
    pub cells_affected: usize,
    pub total_pii_found: usize,
}

#[derive(Debug)]
pub enum ProcessError {
    Io(std::io::Error),
    Csv(csv::Error),
    LimitExceeded(String),
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcessError::Io(e) => write!(f, "IO error: {}", e),
            ProcessError::Csv(e) => write!(f, "CSV error: {}", e),
            ProcessError::LimitExceeded(msg) => write!(f, "{}", msg),
        }
    }
}

impl From<std::io::Error> for ProcessError {
    fn from(e: std::io::Error) -> Self {
        ProcessError::Io(e)
    }
}

impl From<csv::Error> for ProcessError {
    fn from(e: csv::Error) -> Self {
        ProcessError::Csv(e)
    }
}

/// Simple temp file helper using std
pub struct TempFile {
    path: PathBuf,
}

impl TempFile {
    pub fn new(extension: &str) -> std::io::Result<Self> {
        let temp_dir = std::env::temp_dir();
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let random: u64 = rand::rng().random();

        let filename = format!(
            "rusty_scrubber_{}_{}_{}.{}",
            std::process::id(),
            timestamp,
            random,
            extension
        );
        let path = temp_dir.join(filename);

        // Create empty file to reserve the path
        File::create(&path)?;

        Ok(Self { path })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        // Clean up temp file when done
        let _ = fs::remove_file(&self.path);
    }
}

pub struct StreamingProcessor {
    detector: PiiDetector,
    scrubber: Scrubber,
    limits: VersionLimits,
    chunk_size: usize,
}

impl StreamingProcessor {
    pub fn new(detector: PiiDetector, scrubber: Scrubber, limits: VersionLimits) -> Self {
        Self {
            detector,
            scrubber,
            limits,
            chunk_size: 64 * 1024, // 64KB chunks for better I/O performance
        }
    }

    /// Process a CSV file in streaming mode - never loads entire file into memory
    pub fn process_csv_streaming(
        &self,
        input_path: &Path,
        output_path: &Path,
        progress_tx: Option<Sender<ProcessingProgress>>,
        pool: &ThreadPool,
    ) -> Result<ProcessingStats, ProcessError> {
        let separator = " | ";
        let ner_enabled = self.detector.uses_ner() && is_ner_available();

        let file = File::open(input_path)?;
        let file_size = file.metadata()?.len();

        // Check file size limit
        self.limits
            .check_file_size(file_size)
            .map_err(|e| ProcessError::LimitExceeded(e.to_string()))?;

        let reader = BufReader::with_capacity(self.chunk_size, file);
        let output_file = File::create(output_path)?;
        let writer = BufWriter::with_capacity(self.chunk_size, output_file);

        let mut csv_reader = csv::ReaderBuilder::new()
            .flexible(true)
            .has_headers(true)
            .from_reader(reader);

        let mut csv_writer = csv::Writer::from_writer(writer);
        let mut stats = ProcessingStats::default();

        // Process headers
        if let Ok(headers) = csv_reader.headers() {
            let scrubbed_headers: Vec<String> = headers
                .iter()
                .map(|h| {
                    let matches = self.detector.detect(&[h]);
                    stats.total_pii_found += matches.len();
                    self.scrubber.scrub_text(h, &matches)
                })
                .collect();
            csv_writer.write_record(&scrubbed_headers)?;
        }

        // Create the communication channels
        // The reader queue is bounded to 50 chunks (backpressure so we don't blow up RAM)
        let (tx_work, rx_work) = mpsc::sync_channel::<(usize, Vec<csv::StringRecord>)>(8);
        let shared_rx_work = Arc::new(Mutex::new(rx_work));

        // Workers can get at most 4 chunks ahead of the writer
        // If the writer is stuck waiting for an out-of-order chunk,
        // workers will automatically pause once this buffer fills up
        let (tx_result, rx_result) =
            mpsc::sync_channel::<(usize, Vec<Vec<String>>, ProcessingStats)>(4);

        let num_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);

        // Scope blocks until both the workers and writer finish draining
        pool.scope(|s| {
            let writer_progress_tx = progress_tx.clone();
            // ==========================================
            // THREAD: THE WRITER
            // ==========================================
            let writer_handle = s.spawn(move || {
                let mut expected_chunk_idx = 0;
                let mut out_of_order_buffer = BTreeMap::new();
                let mut writer_stats = ProcessingStats::default();

                for (chunk_idx, scrubbed_rows, local_stats) in rx_result {
                    out_of_order_buffer.insert(chunk_idx, (scrubbed_rows, local_stats));

                    while let Some((rows, chunk_stats)) =
                        out_of_order_buffer.remove(&expected_chunk_idx)
                    {
                        for row in rows {
                            csv_writer.write_record(&row).unwrap();
                        }

                        writer_stats.rows_processed += chunk_stats.rows_processed;
                        writer_stats.rows_affected += chunk_stats.rows_affected;
                        writer_stats.cells_affected += chunk_stats.cells_affected;
                        writer_stats.total_pii_found += chunk_stats.total_pii_found;

                        if let Some(ref tx) = writer_progress_tx {
                            let est = (writer_stats.rows_processed as f32
                                / (writer_stats.rows_processed + 1000) as f32)
                                .min(0.99);
                            let _ = tx.send(ProcessingProgress {
                                bytes_processed: (file_size as f32 * est) as u64,
                                total_bytes: file_size,
                                rows_processed: writer_stats.rows_processed,
                                pii_found: writer_stats.total_pii_found,
                                current_phase: "Processing rows...".to_string(),
                                percent_complete: est * 100.0,
                            });
                        }
                        expected_chunk_idx += 1;
                    }
                }
                csv_writer.flush().unwrap();
                writer_stats
            });

            // ==========================================
            // THREADS: THE WORKERS
            // ==========================================
            for _ in 0..num_workers {
                let worker_rx = Arc::clone(&shared_rx_work);
                let worker_tx = tx_result.clone();
                // Both inherently borrowed across the pool bounds!
                let detector = &self.detector;
                let scrubber = &self.scrubber;

                s.spawn(move || {
                    loop {
                        let work = {
                            let lock = worker_rx.lock().unwrap();
                            lock.recv()
                        };

                        match work {
                            Ok((chunk_idx, rows)) => {
                                let mut local_stats = ProcessingStats::default();
                                let mut all_regex = Vec::with_capacity(rows.len());
                                let mut joined_strings = Vec::with_capacity(rows.len());
                                let mut all_offsets = Vec::with_capacity(rows.len());

                                for record in &rows {
                                    let cell_regex: Vec<Vec<crate::pii_detector::PiiMatch>> =
                                        record
                                            .iter()
                                            .map(|cell| detector.detect_regex(cell))
                                            .collect();
                                    all_regex.push(cell_regex);

                                    if ner_enabled {
                                        let mut joined = String::new();
                                        let mut offsets = Vec::new();
                                        for (idx, cell) in record.iter().enumerate() {
                                            if idx > 0 {
                                                joined.push_str(separator);
                                            }
                                            let start = joined.len();
                                            joined.push_str(cell);
                                            offsets.push((start, joined.len()));
                                        }
                                        joined_strings.push(joined);
                                        all_offsets.push(offsets);
                                    }
                                }

                                let ner_results = if ner_enabled {
                                    let refs: Vec<&str> =
                                        joined_strings.iter().map(|s| s.as_str()).collect();
                                    detector.detect_ner(&refs)
                                } else {
                                    vec![Vec::new(); rows.len()]
                                };

                                let mut scrubbed_rows = Vec::with_capacity(rows.len());
                                for (i, record) in rows.iter().enumerate() {
                                    let mut row_had_pii = false;
                                    let scrubbed_row: Vec<String> = record
                                        .iter()
                                        .enumerate()
                                        .map(|(cell_idx, cell)| {
                                            let mut matches = all_regex[i][cell_idx].clone();

                                            if ner_enabled && cell_idx < all_offsets[i].len() {
                                                let (cell_start, cell_end) =
                                                    all_offsets[i][cell_idx];
                                                for nm in &ner_results[i] {
                                                    if nm.start >= cell_start && nm.end <= cell_end
                                                    {
                                                        matches.push(
                                                            crate::pii_detector::PiiMatch {
                                                                pii_type: nm.pii_type.clone(),
                                                                value: nm.value.clone(),
                                                                start: nm.start - cell_start,
                                                                end: nm.end - cell_start,
                                                            },
                                                        );
                                                    }
                                                }
                                            }

                                            matches.sort_by_key(|m| m.start);
                                            let matches =
                                                crate::pii_detector::PiiDetector::dedup_overlapping(
                                                    matches,
                                                );

                                            if !matches.is_empty() {
                                                row_had_pii = true;
                                                local_stats.total_pii_found += matches.len();
                                                local_stats.cells_affected += 1;
                                            }

                                            scrubber.scrub_text(cell, &matches)
                                        })
                                        .collect();

                                    if row_had_pii {
                                        local_stats.rows_affected += 1;
                                    }
                                    local_stats.rows_processed += 1;
                                    scrubbed_rows.push(scrubbed_row);
                                }
                                let _ = worker_tx.send((chunk_idx, scrubbed_rows, local_stats));
                            }
                            Err(_) => break,
                        }
                    }
                });
            }

            // Drop main thread's tx_result so writer knows workers are finished
            drop(tx_result);

            // ==========================================
            // MAIN THREAD: THE READER
            // ==========================================
            let mut chunk_idx = 0;
            let mut row_buffer = Vec::with_capacity(128);
            let mut global_row_idx = 0;

            for result in csv_reader.records() {
                if let Some(max_rows) = self.limits.max_rows_per_file {
                    if global_row_idx >= max_rows {
                        break;
                    }
                }

                row_buffer.push(result.unwrap());
                global_row_idx += 1;

                if row_buffer.len() >= 128 {
                    tx_work
                        .send((chunk_idx, std::mem::take(&mut row_buffer)))
                        .unwrap();
                    chunk_idx += 1;
                    row_buffer.reserve(128);
                }
            }

            if !row_buffer.is_empty() {
                tx_work.send((chunk_idx, row_buffer)).unwrap();
            }

            // Tell workers to stop blocking locks and finish
            drop(tx_work);

            // We safely join the writer out of the loop
            let final_writer_stats = writer_handle.join();
            stats.rows_processed += final_writer_stats.rows_processed;
            stats.rows_affected += final_writer_stats.rows_affected;
            stats.cells_affected += final_writer_stats.cells_affected;
            stats.total_pii_found += final_writer_stats.total_pii_found;
        });

        if let Some(ref tx) = progress_tx {
            let _ = tx.send(ProcessingProgress {
                bytes_processed: file_size,
                total_bytes: file_size,
                rows_processed: stats.rows_processed,
                pii_found: stats.total_pii_found,
                current_phase: "Complete".to_string(),
                percent_complete: 100.0,
            });
        }

        Ok(stats)
    }

    /// Process a text file line by line using a parallel reader→workers→writer pipeline
    pub fn process_text_streaming(
        &self,
        input_path: &Path,
        output_path: &Path,
        progress_tx: Option<Sender<ProcessingProgress>>,
        pool: &ThreadPool,
    ) -> Result<ProcessingStats, ProcessError> {
        let ner_enabled = self.detector.uses_ner() && is_ner_available();

        let file = File::open(input_path)?;
        let file_size = file.metadata()?.len();

        self.limits
            .check_file_size(file_size)
            .map_err(|e| ProcessError::LimitExceeded(e.to_string()))?;

        let reader = BufReader::with_capacity(self.chunk_size, file);
        let output_file = File::create(output_path)?;
        let mut writer = BufWriter::with_capacity(self.chunk_size, output_file);

        let mut stats = ProcessingStats::default();

        // Bounded work channel: reader → workers
        let (tx_work, rx_work) = mpsc::sync_channel::<(usize, Vec<String>)>(8);
        let shared_rx_work = Arc::new(Mutex::new(rx_work));

        // Bounded result channel: workers → writer
        let (tx_result, rx_result) = mpsc::sync_channel::<(usize, Vec<String>, ProcessingStats)>(4);

        let num_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);

        pool.scope(|s| {
            let writer_progress_tx = progress_tx.clone();

            // ==========================================
            // THREAD: THE WRITER
            // ==========================================
            let writer_handle = s.spawn(move || {
                let mut expected_chunk_idx = 0;
                let mut out_of_order_buffer = BTreeMap::new();
                let mut writer_stats = ProcessingStats::default();

                for (chunk_idx, scrubbed_lines, local_stats) in rx_result {
                    out_of_order_buffer.insert(chunk_idx, (scrubbed_lines, local_stats));

                    while let Some((lines, chunk_stats)) =
                        out_of_order_buffer.remove(&expected_chunk_idx)
                    {
                        for line in lines {
                            writeln!(writer, "{}", line).unwrap();
                        }

                        writer_stats.rows_processed += chunk_stats.rows_processed;
                        writer_stats.rows_affected += chunk_stats.rows_affected;
                        writer_stats.cells_affected += chunk_stats.cells_affected;
                        writer_stats.total_pii_found += chunk_stats.total_pii_found;

                        if let Some(ref tx) = writer_progress_tx {
                            let est = (writer_stats.rows_processed as f32
                                / (writer_stats.rows_processed + 1000) as f32)
                                .min(0.99);
                            let _ = tx.send(ProcessingProgress {
                                bytes_processed: (file_size as f32 * est) as u64,
                                total_bytes: file_size,
                                rows_processed: writer_stats.rows_processed,
                                pii_found: writer_stats.total_pii_found,
                                current_phase: "Processing lines...".to_string(),
                                percent_complete: est * 100.0,
                            });
                        }
                        expected_chunk_idx += 1;
                    }
                }
                writer.flush().unwrap();
                writer_stats
            });

            // ==========================================
            // THREADS: THE WORKERS
            // ==========================================
            for _ in 0..num_workers {
                let worker_rx = Arc::clone(&shared_rx_work);
                let worker_tx = tx_result.clone();
                let detector = &self.detector;
                let scrubber = &self.scrubber;

                s.spawn(move || {
                    loop {
                        let work = {
                            let lock = worker_rx.lock().unwrap();
                            lock.recv()
                        };

                        match work {
                            Ok((chunk_idx, lines)) => {
                                let mut local_stats = ProcessingStats::default();

                                // Regex per line
                                let regex_matches: Vec<Vec<PiiMatch>> = lines
                                    .iter()
                                    .map(|line| detector.detect_regex(line))
                                    .collect();

                                // Batch NER
                                let ner_matches = if ner_enabled {
                                    let refs: Vec<&str> =
                                        lines.iter().map(|s| s.as_str()).collect();
                                    detector.detect_ner(&refs)
                                } else {
                                    vec![Vec::new(); lines.len()]
                                };

                                // Merge + scrub
                                let mut scrubbed_lines = Vec::with_capacity(lines.len());
                                for (i, line) in lines.iter().enumerate() {
                                    let mut all = regex_matches[i].clone();
                                    all.extend(ner_matches[i].clone());
                                    all.sort_by_key(|m| m.start);
                                    let all = PiiDetector::dedup_overlapping(all);

                                    if !all.is_empty() {
                                        local_stats.total_pii_found += all.len();
                                        local_stats.rows_affected += 1;
                                    }

                                    let scrubbed = scrubber.scrub_text(line, &all);
                                    scrubbed_lines.push(scrubbed);
                                    local_stats.rows_processed += 1;
                                }

                                let _ = worker_tx.send((chunk_idx, scrubbed_lines, local_stats));
                            }
                            Err(_) => break,
                        }
                    }
                });
            }

            // Drop main thread's tx_result so writer knows workers are finished
            drop(tx_result);

            // ==========================================
            // MAIN THREAD: THE READER
            // ==========================================
            let mut chunk_idx = 0;
            let mut line_buffer: Vec<String> = Vec::with_capacity(NER_BATCH_SIZE);

            for line_result in reader.lines() {
                line_buffer.push(line_result.unwrap());

                if line_buffer.len() >= NER_BATCH_SIZE {
                    tx_work
                        .send((chunk_idx, std::mem::take(&mut line_buffer)))
                        .unwrap();
                    chunk_idx += 1;
                    line_buffer.reserve(NER_BATCH_SIZE);
                }
            }

            if !line_buffer.is_empty() {
                tx_work.send((chunk_idx, line_buffer)).unwrap();
            }

            // Tell workers to stop blocking locks and finish
            drop(tx_work);

            // We safely join the writer out of the loop
            let final_writer_stats = writer_handle.join();
            stats.rows_processed += final_writer_stats.rows_processed;
            stats.rows_affected += final_writer_stats.rows_affected;
            stats.cells_affected += final_writer_stats.cells_affected;
            stats.total_pii_found += final_writer_stats.total_pii_found;
        });

        if let Some(ref tx) = progress_tx {
            let _ = tx.send(ProcessingProgress {
                bytes_processed: file_size,
                total_bytes: file_size,
                rows_processed: stats.rows_processed,
                pii_found: stats.total_pii_found,
                current_phase: "Complete".to_string(),
                percent_complete: 100.0,
            });
        }

        Ok(stats)
    }
}

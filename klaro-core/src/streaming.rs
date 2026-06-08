use crate::license::VersionLimits;
use crate::ner::is_ner_available;
use crate::pii_detector::{NER_BATCH_SIZE, PiiDetector, PiiMatch};
use crate::scrubber::Scrubber;
use crossbeam::channel::{Receiver, RecvTimeoutError, SendTimeoutError, Sender, bounded};
use luxpool::ThreadPool;
use rand::Rng;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(50);
const MAX_TEXT_SEGMENT_BYTES: usize = 16 * 1024;
const TEXT_STREAM_BATCH_SEGMENTS: usize = 16;
const TEXT_STREAM_BATCH_BYTES: usize = 512 * 1024;
const READER_PROGRESS_WEIGHT: f32 = 10.0;

fn is_cancelled(cancel_flag: &AtomicBool) -> bool {
    cancel_flag.load(Ordering::SeqCst)
}

fn recv_or_cancel<T>(
    rx: &Receiver<T>,
    cancel_flag: &AtomicBool,
) -> Result<Option<T>, ProcessError> {
    loop {
        if is_cancelled(cancel_flag) {
            return Err(ProcessError::Cancelled);
        }

        match rx.recv_timeout(CANCEL_POLL_INTERVAL) {
            Ok(value) => return Ok(Some(value)),
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => return Ok(None),
        }
    }
}

fn send_or_cancel<T>(
    tx: &Sender<T>,
    mut value: T,
    cancel_flag: &AtomicBool,
) -> Result<(), ProcessError> {
    loop {
        if is_cancelled(cancel_flag) {
            return Err(ProcessError::Cancelled);
        }

        match tx.send_timeout(value, CANCEL_POLL_INTERVAL) {
            Ok(()) => return Ok(()),
            Err(SendTimeoutError::Timeout(v)) => value = v,
            Err(SendTimeoutError::Disconnected(_)) => {
                return Err(ProcessError::Cancelled);
            }
        }
    }
}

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
    Cancelled,
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ProcessError::Io(e) => write!(f, "IO error: {}", e),
            ProcessError::Csv(e) => write!(f, "CSV error: {}", e),
            ProcessError::LimitExceeded(msg) => write!(f, "{}", msg),
            ProcessError::Cancelled => write!(f, "Processing cancelled"),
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

    /// Process a CSV file in streaming mode using a 4-stage pipeline:
    /// Reader → Regex Workers → NER Thread (single) → Scrub Workers → Writer
    pub fn process_csv_streaming(
        &self,
        input_path: &Path,
        output_path: &Path,
        progress_tx: Option<Sender<ProcessingProgress>>,
        pool: &ThreadPool,
        cancel_flag: &AtomicBool,
    ) -> Result<ProcessingStats, ProcessError> {
        let ner_enabled = self.detector.uses_ner() && is_ner_available();

        let file = File::open(input_path)?;
        let file_size = file.metadata()?.len();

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
        let mut ner_candidate_cols: Option<Vec<usize>> = None;

        if let Ok(headers) = csv_reader.headers() {
            csv_writer.write_record(headers)?;
            let raw_headers: Vec<String> = headers.iter().map(|s| s.to_string()).collect();

            // Identify columns worth sending to NER
            const NER_COL_KEYWORDS: [&str; 15] = [
                "name",
                "first",
                "last",
                "full name",
                "guest",
                "visitor",
                "person",
                "member",
                "address",
                "street",
                "city",
                "state",
                "zip",
                "company",
                "organization",
            ];

            let mut cols = Vec::new();
            for (idx, h) in raw_headers.iter().enumerate() {
                let lower = h.to_lowercase();
                if NER_COL_KEYWORDS.iter().any(|k| lower.contains(k)) {
                    cols.push(idx);
                }
            }

            if !cols.is_empty() {
                ner_candidate_cols = Some(cols);
            }
        }

        // ============================================================
        // Pipeline data types
        // ============================================================
        struct RegexDone {
            chunk_idx: usize,
            rows: Vec<csv::StringRecord>,
            all_regex: Vec<Vec<Vec<PiiMatch>>>,
            cells_for_ner: Vec<(usize, usize, String)>, // (row_in_chunk, col_idx, text)
        }

        struct NerDone {
            chunk_idx: usize,
            rows: Vec<csv::StringRecord>,
            all_regex: Vec<Vec<Vec<PiiMatch>>>,
            all_ner: Vec<Vec<Vec<PiiMatch>>>, // NER matches per cell
        }

        // ============================================================
        // Thread allocation
        // ============================================================
        let num_pool_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        // Reserve 2 for NER + Writer, split remainder between regex and scrub
        let regex_workers = ((num_pool_threads.saturating_sub(2)) / 2).max(1);
        let scrub_workers = (num_pool_threads
            .saturating_sub(2)
            .saturating_sub(regex_workers))
        .max(1);

        // ============================================================
        // Channels (all bounded for backpressure)
        // ============================================================
        // Stage 1→2: Reader → Regex Workers
        let (tx_work, rx_work) = bounded::<(usize, Vec<csv::StringRecord>)>(8);

        // Stage 2→3: Regex Workers → NER Thread
        let (tx_regex, rx_regex) = bounded::<RegexDone>(8);

        // Stage 3→4: NER Thread → Scrub Workers
        let (tx_ner, rx_ner) = bounded::<NerDone>(4);

        // Stage 4→5: Scrub Workers → Writer
        let (tx_result, rx_result) = bounded::<(usize, Vec<Vec<String>>, ProcessingStats)>(4);

        // ============================================================
        // Pipeline (scope blocks until all stages drain)
        // ============================================================
        let mut cancelled = false;

        pool.scope(|s| {
            let writer_progress_tx = progress_tx.clone();

            // ==========================================
            // STAGE 5: WRITER (spawn first)
            // ==========================================
            let writer_handle = s.spawn(move || {
                let mut expected_chunk_idx = 0;
                let mut out_of_order_buffer = BTreeMap::new();
                let mut writer_stats = ProcessingStats::default();
                // TRACK APPROXIMATE BYTES
                let mut approx_bytes_processed = 0u64;

                loop {
                    let Some((chunk_idx, scrubbed_rows, local_stats)) =
                        (match recv_or_cancel(&rx_result, cancel_flag) {
                            Ok(v) => v,
                            Err(ProcessError::Cancelled) => break,
                            Err(_) => break,
                        })
                    else {
                        break;
                    };

                    out_of_order_buffer.insert(chunk_idx, (scrubbed_rows, local_stats));

                    while let Some((rows, chunk_stats)) =
                        out_of_order_buffer.remove(&expected_chunk_idx)
                    {
                        if is_cancelled(cancel_flag) {
                            break;
                        }

                        for row in rows {
                            for cell in &row {
                                // Roughly calculate bytes including separator
                                approx_bytes_processed += cell.len() as u64 + 1;
                            }
                            csv_writer.write_record(&row).unwrap();
                        }

                        writer_stats.rows_processed += chunk_stats.rows_processed;
                        writer_stats.rows_affected += chunk_stats.rows_affected;
                        writer_stats.cells_affected += chunk_stats.cells_affected;
                        writer_stats.total_pii_found += chunk_stats.total_pii_found;

                        if let Some(ref tx) = writer_progress_tx {
                            // Calculate accurate byte-based estimate!
                            let est = (approx_bytes_processed as f32 / file_size as f32).min(0.99);
                            let _ = tx.send(ProcessingProgress {
                                bytes_processed: approx_bytes_processed,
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
            // STAGE 4: SCRUB WORKERS
            // ==========================================
            for _ in 0..scrub_workers {
                let worker_rx = rx_ner.clone();
                let worker_tx = tx_result.clone();
                let scrubber = &self.scrubber;

                s.spawn(move || {
                    loop {
                        let ner_done = match recv_or_cancel(&worker_rx, cancel_flag) {
                            Ok(Some(v)) => v,
                            Ok(None) => break,
                            Err(ProcessError::Cancelled) => break,
                            Err(_) => break,
                        };

                        let mut local_stats = ProcessingStats::default();
                        let mut scrubbed_rows = Vec::with_capacity(ner_done.rows.len());

                        // Consume the outer vectors into iterators so I don't have to clone
                        let mut rows_regex = ner_done.all_regex.into_iter();
                        let mut rows_ner = ner_done.all_ner.into_iter();

                        for record in ner_done.rows {
                            if is_cancelled(cancel_flag) {
                                return;
                            }

                            let mut row_regex = rows_regex.next().unwrap().into_iter();
                            let mut row_ner = rows_ner.next().unwrap().into_iter();
                            let mut row_had_pii = false;

                            let scrubbed_row: Vec<String> = record
                                .iter()
                                .map(|cell| {
                                    let mut matches = row_regex.next().unwrap();
                                    matches.append(&mut row_ner.next().unwrap());

                                    matches.sort_by_key(|m| m.start);
                                    let matches = PiiDetector::dedup_overlapping(matches);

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

                        if send_or_cancel(
                            &worker_tx,
                            (ner_done.chunk_idx, scrubbed_rows, local_stats),
                            cancel_flag,
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                });
            }

            // Drop main thread's tx_result so writer exits when scrub workers finish
            drop(tx_result);

            // ==========================================
            // STAGE 3: NER THREAD (single, dedicated)
            // ==========================================
            let ner_detector = &self.detector;
            s.spawn(move || {
                loop {
                    let regex_done = match recv_or_cancel(&rx_regex, cancel_flag) {
                        Ok(Some(v)) => v,
                        Ok(None) => break,
                        Err(ProcessError::Cancelled) => break,
                        Err(_) => break,
                    };

                    if is_cancelled(cancel_flag) {
                        break;
                    }

                    let mut all_ner: Vec<Vec<Vec<PiiMatch>>> = regex_done
                        .rows
                        .iter()
                        .map(|r| vec![Vec::new(); r.len()])
                        .collect();

                    if ner_enabled && !regex_done.cells_for_ner.is_empty() {
                        let mut positions_by_text: HashMap<&str, Vec<(usize, usize)>> =
                            HashMap::new();

                        for (row, col, text) in &regex_done.cells_for_ner {
                            positions_by_text
                                .entry(text.as_str())
                                .or_default()
                                .push((*row, *col));
                        }

                        let unique_texts: Vec<&str> = positions_by_text.keys().copied().collect();
                        let ner_results = ner_detector.detect_ner(&unique_texts);

                        for (text, matches) in unique_texts.iter().zip(ner_results.into_iter()) {
                            if let Some(positions) = positions_by_text.get(text) {
                                for &(row, col) in positions {
                                    all_ner[row][col] = matches.clone();
                                }
                            }
                        }
                    }

                    if send_or_cancel(
                        &tx_ner,
                        NerDone {
                            chunk_idx: regex_done.chunk_idx,
                            rows: regex_done.rows,
                            all_regex: regex_done.all_regex,
                            all_ner,
                        },
                        cancel_flag,
                    )
                    .is_err()
                    {
                        break;
                    }
                }
            });

            // ==========================================
            // STAGE 2: REGEX WORKERS
            // ==========================================
            let ner_candidate_cols = Arc::new(ner_candidate_cols);
            for _ in 0..regex_workers {
                let worker_rx = rx_work.clone();
                let worker_tx = tx_regex.clone();
                let detector = &self.detector;
                let ner_candidate_cols: Arc<Option<Vec<usize>>> = Arc::clone(&ner_candidate_cols);

                s.spawn(move || {
                    loop {
                        let (chunk_idx, rows) = match recv_or_cancel(&worker_rx, cancel_flag) {
                            Ok(Some(v)) => v,
                            Ok(None) => break,
                            Err(ProcessError::Cancelled) => break,
                            Err(_) => break,
                        };

                        let mut all_regex = Vec::with_capacity(rows.len());
                        let mut cells_for_ner = Vec::new();

                        for (row_idx, record) in rows.iter().enumerate() {
                            if is_cancelled(cancel_flag) {
                                return;
                            }

                            let mut cell_regex: Vec<Vec<PiiMatch>> =
                                Vec::with_capacity(record.len());

                            for (col_idx, cell) in record.iter().enumerate() {
                                cell_regex.push(detector.detect_regex(cell)); // regex detection unchanged

                                let should_consider_for_ner =
                                    if let Some(ref cols) = *ner_candidate_cols {
                                        cols.contains(&col_idx)
                                    } else {
                                        cell.chars().any(|c| c.is_alphabetic())
                                    };

                                // Collect cell for NER if enabled and length is within bounds (3..200)
                                if ner_enabled
                                    && should_consider_for_ner
                                    && cell.len() >= 3
                                    && cell.len() <= 200
                                    && !cell.chars().any(|c| c.is_ascii_digit())
                                {
                                    cells_for_ner.push((row_idx, col_idx, cell.to_string()));
                                }
                            }
                            all_regex.push(cell_regex);
                        }

                        if send_or_cancel(
                            &worker_tx,
                            RegexDone {
                                chunk_idx,
                                rows,
                                all_regex,
                                cells_for_ner,
                            },
                            cancel_flag,
                        )
                        .is_err()
                        {
                            break;
                        }
                    }
                });
            }

            // Drop main thread's tx_regex so NER thread exits when regex workers finish
            drop(tx_regex);

            // ==========================================
            // STAGE 1: READER (main thread)
            // ==========================================
            let mut chunk_idx = 0;
            let mut row_buffer = Vec::with_capacity(NER_BATCH_SIZE);
            let mut global_row_idx = 0;

            for line in csv_reader.records() {
                if is_cancelled(cancel_flag) {
                    cancelled = true;
                    break;
                }

                if let Some(max_rows) = self.limits.max_rows_per_file {
                    if global_row_idx >= max_rows {
                        break;
                    }
                }

                row_buffer.push(line.unwrap());
                global_row_idx += 1;

                if row_buffer.len() >= NER_BATCH_SIZE {
                    if send_or_cancel(
                        &tx_work,
                        (chunk_idx, std::mem::take(&mut row_buffer)),
                        cancel_flag,
                    )
                    .is_err()
                    {
                        cancelled = true;
                        break;
                    }

                    chunk_idx += 1;
                    row_buffer.reserve(NER_BATCH_SIZE);
                }
            }

            if !cancelled && !row_buffer.is_empty() {
                if send_or_cancel(&tx_work, (chunk_idx, row_buffer), cancel_flag).is_err() {
                    cancelled = true;
                }
            }

            // Signal regex workers to stop
            drop(tx_work);

            // Join writer and collect final stats
            let final_writer_stats = writer_handle.join();
            stats.rows_processed += final_writer_stats.rows_processed;
            stats.rows_affected += final_writer_stats.rows_affected;
            stats.cells_affected += final_writer_stats.cells_affected;
            stats.total_pii_found += final_writer_stats.total_pii_found;
        });

        if cancelled || is_cancelled(cancel_flag) {
            return Err(ProcessError::Cancelled);
        }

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

    /// Process a text file using a 4-stage pipeline:
    /// Reader → Regex Workers → NER Thread (single) → Scrub Workers → Writer
    pub fn process_text_streaming(
        &self,
        input_path: &Path,
        output_path: &Path,
        progress_tx: Option<Sender<ProcessingProgress>>,
        pool: &ThreadPool,
        cancel_flag: &AtomicBool,
    ) -> Result<ProcessingStats, ProcessError> {
        let ner_enabled = self.detector.uses_ner() && is_ner_available();

        let file = File::open(input_path)?;
        let file_size = file.metadata()?.len();

        self.limits
            .check_file_size(file_size)
            .map_err(|e| ProcessError::LimitExceeded(e.to_string()))?;

        let mut reader = BufReader::with_capacity(self.chunk_size, file);
        let output_file = File::create(output_path)?;
        let writer = BufWriter::with_capacity(self.chunk_size, output_file);

        let mut stats = ProcessingStats::default();

        // ============================================================
        // Pipeline data types
        // ============================================================
        struct TextRegexDone {
            chunk_idx: usize,
            segments: Vec<String>,
            regex_matches: Vec<Vec<PiiMatch>>,
        }

        struct TextNerDone {
            chunk_idx: usize,
            segments: Vec<String>,
            regex_matches: Vec<Vec<PiiMatch>>,
            ner_matches: Vec<Vec<PiiMatch>>,
        }

        // ============================================================
        // Thread allocation
        // ============================================================
        let num_pool_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let regex_workers = ((num_pool_threads.saturating_sub(2)) / 2).max(1);
        let scrub_workers = (num_pool_threads
            .saturating_sub(2)
            .saturating_sub(regex_workers))
        .max(1);

        // ============================================================
        // Channels
        // ============================================================
        let (tx_work, rx_work) = bounded::<(usize, Vec<String>)>(8);

        let (tx_regex, rx_regex) = bounded::<TextRegexDone>(8);

        let (tx_ner, rx_ner) = bounded::<TextNerDone>(4);

        let (tx_result, rx_result) = bounded::<(usize, Vec<String>, ProcessingStats)>(4);

        // ============================================================
        // Pipeline
        // ============================================================
        let mut cancelled = false;
        let mut reader_error: Option<ProcessError> = None;

        pool.scope(|s| {
            let writer_progress_tx = progress_tx.clone();

            // ==========================================
            // STAGE 5: WRITER
            // ==========================================
            let writer_handle = s.spawn(move || {
                let mut expected_chunk_idx = 0;
                let mut out_of_order_buffer = BTreeMap::new();
                let mut writer_stats = ProcessingStats::default();
                let mut writer = writer;
                // TRACK APPROXIMATE BYTES
                let mut approx_bytes_processed = 0u64;

                loop {
                    let Some((chunk_idx, scrubbed_lines, local_stats)) =
                        (match recv_or_cancel(&rx_result, cancel_flag) {
                            Ok(v) => v,
                            Err(ProcessError::Cancelled) => break,
                            Err(_) => break,
                        })
                    else {
                        break;
                    };

                    out_of_order_buffer.insert(chunk_idx, (scrubbed_lines, local_stats));

                    while let Some((lines, chunk_stats)) =
                        out_of_order_buffer.remove(&expected_chunk_idx)
                    {
                        if is_cancelled(cancel_flag) {
                            break;
                        }

                        for segment in lines {
                            approx_bytes_processed += segment.len() as u64;
                            writer.write_all(segment.as_bytes()).unwrap();
                        }

                        writer_stats.rows_processed += chunk_stats.rows_processed;
                        writer_stats.rows_affected += chunk_stats.rows_affected;
                        writer_stats.total_pii_found += chunk_stats.total_pii_found;

                        if let Some(ref tx) = writer_progress_tx {
                            // Calculate accurate byte-based estimate!
                            let est = 10.0
                                + ((approx_bytes_processed as f32 / file_size as f32) * 89.0)
                                    .min(89.0);
                            let _ = tx.send(ProcessingProgress {
                                bytes_processed: approx_bytes_processed,
                                total_bytes: file_size,
                                rows_processed: writer_stats.rows_processed,
                                pii_found: writer_stats.total_pii_found,
                                current_phase: "Processing lines...".to_string(),
                                percent_complete: est,
                            });
                        }
                        expected_chunk_idx += 1;
                    }
                }
                writer.flush().unwrap();
                writer_stats
            });

            // ==========================================
            // STAGE 4: SCRUB WORKERS
            // ==========================================
            for _ in 0..scrub_workers {
                let worker_rx = rx_ner.clone();
                let worker_tx = tx_result.clone();
                let scrubber = &self.scrubber;

                s.spawn(move || {
                    loop {
                        let ner_done = match recv_or_cancel(&worker_rx, cancel_flag) {
                            Ok(Some(v)) => v,
                            Ok(None) => break,
                            Err(ProcessError::Cancelled) => break,
                            Err(_) => break,
                        };

                        let mut local_stats = ProcessingStats::default();
                        let mut scrubbed_lines = Vec::with_capacity(ner_done.segments.len());

                        let mut lines_regex = ner_done.regex_matches.into_iter();
                        let mut lines_ner = ner_done.ner_matches.into_iter();

                        for line in ner_done.segments {
                            if is_cancelled(cancel_flag) {
                                return;
                            }

                            let mut matches = lines_regex.next().unwrap_or_default();
                            matches.append(&mut lines_ner.next().unwrap_or_default());

                            matches.sort_by_key(|m| m.start);
                            let matches = PiiDetector::dedup_overlapping(matches);

                            if !matches.is_empty() {
                                local_stats.total_pii_found += matches.len();
                                local_stats.rows_affected += 1;
                            }

                            scrubbed_lines.push(scrubber.scrub_text(line.as_str(), &matches));
                            local_stats.rows_processed += 1;
                        }

                        if send_or_cancel(
                            &worker_tx,
                            (ner_done.chunk_idx, scrubbed_lines, local_stats),
                            cancel_flag,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                });
            }

            drop(tx_result);

            // ==========================================
            // STAGE 3: NER THREAD (single, dedicated)
            // ==========================================
            let ner_detector = &self.detector;
            s.spawn(move || {
                loop {
                    let regex_done = match recv_or_cancel(&rx_regex, cancel_flag) {
                        Ok(Some(v)) => v,
                        Ok(None) => break,
                        Err(ProcessError::Cancelled) => break,
                        Err(_) => break,
                    };

                    if is_cancelled(cancel_flag) {
                        break;
                    }

                    let ner_matches = if ner_enabled && !regex_done.segments.is_empty() {
                        let refs: Vec<&str> =
                            regex_done.segments.iter().map(|s| s.as_str()).collect();
                        ner_detector.detect_ner(&refs)
                    } else {
                        vec![Vec::new(); regex_done.segments.len()]
                    };

                    if send_or_cancel(
                        &tx_ner,
                        TextNerDone {
                            chunk_idx: regex_done.chunk_idx,
                            segments: regex_done.segments,
                            regex_matches: regex_done.regex_matches,
                            ner_matches,
                        },
                        cancel_flag,
                    )
                    .is_err()
                    {
                        return;
                    }
                }
            });

            // ==========================================
            // STAGE 2: REGEX WORKERS
            // ==========================================
            for _ in 0..regex_workers {
                let worker_rx = rx_work.clone();
                let worker_tx = tx_regex.clone();
                let detector = &self.detector;

                s.spawn(move || {
                    loop {
                        let (chunk_idx, segments) = match recv_or_cancel(&worker_rx, cancel_flag) {
                            Ok(Some(v)) => v,
                            Ok(None) => break,
                            Err(ProcessError::Cancelled) => break,
                            Err(_) => break,
                        };

                        let mut regex_matches = Vec::with_capacity(segments.len());

                        for segment in &segments {
                            if is_cancelled(cancel_flag) {
                                return;
                            }

                            regex_matches.push(detector.detect_regex(segment));
                        }

                        if send_or_cancel(
                            &worker_tx,
                            TextRegexDone {
                                chunk_idx,
                                segments,
                                regex_matches,
                            },
                            cancel_flag,
                        )
                        .is_err()
                        {
                            return;
                        }
                    }
                });
            }

            drop(tx_regex);

            // ==========================================
            // STAGE 1: READER (main thread)
            // ==========================================
            let mut chunk_idx = 0;
            let mut segment_buffer: Vec<String> = Vec::with_capacity(TEXT_STREAM_BATCH_SEGMENTS);
            let mut buffered_segment_bytes = 0usize;
            let mut pending: Vec<u8> = Vec::new();
            let mut bytes_read = 0u64;

            loop {
                if is_cancelled(cancel_flag) {
                    cancelled = true;
                    break;
                }

                let buf = match reader.fill_buf() {
                    Ok(buf) => buf,
                    Err(e) => {
                        reader_error = Some(ProcessError::Io(e));
                        break;
                    }
                };

                if buf.is_empty() {
                    break;
                }

                bytes_read += buf.len() as u64;
                pending.extend_from_slice(buf);
                let consumed = buf.len();
                reader.consume(consumed);

                if let Some(ref tx) = progress_tx {
                    let percent = ((bytes_read as f32 / file_size as f32) * READER_PROGRESS_WEIGHT)
                        .min(READER_PROGRESS_WEIGHT);

                    let _ = tx.send(ProcessingProgress {
                        bytes_processed: bytes_read,
                        total_bytes: file_size,
                        rows_processed: 0,
                        pii_found: 0,
                        current_phase: "Reading text...".to_string(),
                        percent_complete: percent,
                    });
                }

                loop {
                    if is_cancelled(&cancel_flag) {
                        break;
                    }

                    let search_len = pending.len().min(MAX_TEXT_SEGMENT_BYTES);

                    if let Some(pos) = pending[..search_len].iter().position(|b| *b == b'\n') {
                        let bytes: Vec<u8> = pending.drain(..=pos).collect();
                        let segment = String::from_utf8_lossy(&bytes).into_owned();
                        buffered_segment_bytes += segment.len();
                        segment_buffer.push(segment);
                    } else if pending.len() >= MAX_TEXT_SEGMENT_BYTES {
                        let split_at = pending[..MAX_TEXT_SEGMENT_BYTES]
                            .iter()
                            .rposition(|b| matches!(*b, b' ' | b'\t' | b',' | b'}' | b']'))
                            .unwrap_or(MAX_TEXT_SEGMENT_BYTES);

                        let bytes: Vec<u8> = pending.drain(..split_at).collect();
                        let segment = String::from_utf8_lossy(&bytes).into_owned();
                        buffered_segment_bytes += segment.len();
                        segment_buffer.push(segment);
                    } else {
                        break;
                    }

                    if segment_buffer.len() >= TEXT_STREAM_BATCH_SEGMENTS
                        || buffered_segment_bytes >= TEXT_STREAM_BATCH_BYTES
                    {
                        if send_or_cancel(
                            &tx_work,
                            (chunk_idx, std::mem::take(&mut segment_buffer)),
                            cancel_flag,
                        )
                        .is_err()
                        {
                            cancelled = true;
                            break;
                        }

                        chunk_idx += 1;
                        buffered_segment_bytes = 0;
                        segment_buffer = Vec::with_capacity(TEXT_STREAM_BATCH_SEGMENTS);
                    }
                }

                if cancelled {
                    break;
                }
            }

            if !cancelled && !pending.is_empty() {
                let segment = String::from_utf8_lossy(&pending).into_owned();
                buffered_segment_bytes += segment.len();
                segment_buffer.push(segment);
            }

            if !cancelled && !segment_buffer.is_empty() {
                if send_or_cancel(&tx_work, (chunk_idx, segment_buffer), cancel_flag).is_err() {
                    cancelled = true;
                }
            }

            drop(tx_work);

            let final_writer_stats = writer_handle.join();
            stats.rows_processed += final_writer_stats.rows_processed;
            stats.rows_affected += final_writer_stats.rows_affected;
            stats.total_pii_found += final_writer_stats.total_pii_found;
        });

        if let Some(err) = reader_error {
            return Err(err);
        }

        if cancelled || is_cancelled(cancel_flag) {
            return Err(ProcessError::Cancelled);
        }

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

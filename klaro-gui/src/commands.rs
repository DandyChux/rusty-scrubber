use base64::{Engine, engine::general_purpose::STANDARD};
use crossbeam::channel::unbounded;
use klaro_core::file_parser::{FileContent, FileParser, TabularData, content_to_csv};
use klaro_core::license::VersionLimits;
use klaro_core::pii_detector::{PiiDetector, PiiMatch, PiiType};
use klaro_core::scrubber::{ScrubConfig, ScrubMethod, Scrubber};
use klaro_core::streaming::{ProcessingProgress, StreamingProcessor, TempFile};
use luxpool::{DynamicQueue, ThreadPool};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::BufReader;
use std::os::unix::fs::MetadataExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tauri::{Emitter, Manager};

// Use in-memoty for small/medium files (< 50MB), streaming for huge ones
// const STREAMING_THRESHOLD: usize = 50 * 1024 * 1024;
const STREAMING_THRESHOLD: usize = 50_000_000; // 50 MB

// Global cancellation flag - set by cancel_operation, checked during row loops
static CANCEL_FLAG: AtomicBool = AtomicBool::new(false);

// ============================================================================
// Request/Response Types
// ============================================================================

#[derive(Debug, Serialize, Deserialize)]
pub struct ProcessRequest {
    pub file_path: String,
    pub file_name: String,
    pub pii_types: Vec<String>,
    pub scrub_method: String,
    pub regex_only: Option<bool>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ProcessResult {
    pub success: bool,
    pub scrubbed_data: Option<String>, // Base64 encoded (small files)
    pub scrubbed_path: Option<String>, // Path to scrubbed file on disk (large files)
    pub scrubbed_preview: Option<String>,
    pub file_name: String,
    pub file_type: String,
    pub stats: ScrubStats,
    pub error: Option<String>,
    pub limit_warning: Option<String>,
    pub used_streaming: bool,
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct ScrubStats {
    pub total_pii_found: usize,
    pub pii_by_type: HashMap<String, usize>,
    pub rows_affected: usize,
    pub rows_processed: usize,
    pub cells_affected: usize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PiiTypeInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub available_in_lite: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SupportedFormat {
    pub extension: String,
    pub name: String,
    pub mime_type: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct FileInfo {
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppVersionInfo {
    pub version_name: String,
    pub is_trial: bool,
    pub limits: VersionLimits,
    pub features: VersionFeatures,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionFeatures {
    pub max_file_size_display: String,
    pub max_rows_display: String,
    pub max_files_display: String,
    pub available_pii_types: Vec<String>,
    pub all_pii_types: Vec<String>,
}

/// Payload emitted to the frontend via Tauri events during processing
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProgressPayload {
    pub phase: String,
    pub rows_processed: usize,
    pub total_rows: usize,
    pub pii_found: usize,
    pub percent: f32,
}

// ============================================================================
// Helper Functions
// ============================================================================

fn is_cancelled() -> bool {
    CANCEL_FLAG.load(Ordering::SeqCst)
}

fn parse_pii_types(types: &[String], limits: &VersionLimits) -> Result<Vec<PiiType>, String> {
    let available_pii_types = limits
        .allowed_pii_types
        .as_ref()
        .map(|v| v.clone())
        .unwrap_or_default();
    let mut result = Vec::new();

    for t in types {
        let pii_type = match t.to_lowercase().as_str() {
            "email" => Some(PiiType::Email),
            "phone" => Some(PiiType::Phone),
            "ssn" => Some(PiiType::SSN),
            "creditcard" | "credit_card" => Some(PiiType::CreditCard),
            "ipaddress" | "ip_address" | "ip" => Some(PiiType::IPAddress),
            "dateofbirth" | "date_of_birth" | "dob" => Some(PiiType::DateOfBirth),
            "address" => Some(PiiType::Address),
            "name" => Some(PiiType::Name),
            "passport" => Some(PiiType::Passport),
            "driverslicense" | "drivers_license" => Some(PiiType::DriversLicense),
            "bankaccount" | "bank_account" => Some(PiiType::BankAccount),
            "organization" | "org" => Some(PiiType::Organization),
            _ => None,
        };

        if let Some(pii) = pii_type {
            // Check if allowed in current version
            if limits.is_trial && !available_pii_types.contains(&t) {
                return Err(format!(
                    "PII type '{}' is not available in Lite version. Upgrade to Pro for all PII types.",
                    t
                ));
            }
            result.push(pii);
        }
    }

    Ok(result)
}

fn parse_scrub_method(method: &str) -> ScrubMethod {
    match method.to_lowercase().as_str() {
        "remove" => ScrubMethod::Remove,
        "hash" => ScrubMethod::Hash,
        "fake" => ScrubMethod::Fake,
        "mask" => ScrubMethod::Mask,
        _ => ScrubMethod::Mask,
    }
}

fn generate_output_filename(original: &str) -> String {
    let path = std::path::Path::new(original);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("csv");

    let lowercase_ext = ext.to_lowercase();
    let output_ext = match lowercase_ext.as_str() {
        "xlsx" | "xls" => "csv",
        other => other,
    };

    format!("{}_scrubbed.{}", stem, output_ext)
}

fn get_file_extension(filename: &str) -> String {
    std::path::Path::new(filename)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("txt")
        .to_lowercase()
}

fn process_tabular(
    detector: &PiiDetector,
    scrubber: &Scrubber,
    data: &TabularData,
    app_handle: Option<&tauri::AppHandle>,
) -> Result<(FileContent, ScrubStats), String> {
    let total_rows = data.rows.len();
    let ner_enabled = detector.uses_ner();

    let num_workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4);

    let mut stats = ScrubStats::default();
    let mut pii_counts: HashMap<String, usize> = HashMap::new();

    // Process headers (regex only — headers aren't PII names/addresses)
    let scrubbed_headers = data.headers.as_ref().map(|headers| {
        headers
            .iter()
            .map(|h| {
                let matches = detector.detect_regex(h);
                update_stats(&matches, &mut stats, &mut pii_counts);
                scrubber.scrub_text(h, &matches)
            })
            .collect()
    });

    if total_rows == 0 {
        stats.pii_by_type = pii_counts;
        return Ok((
            FileContent::Tabular(TabularData {
                headers: scrubbed_headers,
                rows: Vec::new(),
                sheet_name: data.sheet_name.clone(),
            }),
            stats,
        ));
    }

    // Create header-to-column-index map (first column per header is used if duplicated)
    let mut col_idx_map = HashMap::new();
    if let Some(headers) = &data.headers {
        for (i, h) in headers.iter().enumerate() {
            // Store the last index seen for each header name (so it wins if there are duplicates)
            col_idx_map.insert(h.clone(), i);
        }
    }

    // ================================================================
    // Candidate Column Detection for NER
    // ================================================================

    const NAME_COL_KEYWORDS: [&str; 8] = [
        "name",
        "first name",
        "last name",
        "full name",
        "guest",
        "visitor",
        "person",
        "member",
    ];

    let mut candidate_name_col_indices = Vec::new();
    if let Some(headers) = &data.headers {
        for h in headers.iter() {
            let h_string = h.to_lowercase();
            let h_lower: Vec<_> = h_string.split_whitespace().collect();
            let lower_str = h_lower.join(" ");

            if NAME_COL_KEYWORDS.iter().any(|k| lower_str.contains(*k)) {
                // Look up the column index for this header
                if let Some(&idx) = col_idx_map.get(h) {
                    candidate_name_col_indices.push(idx);
                }
            }
        }
    }

    // Remove duplicates and sort by index
    candidate_name_col_indices.sort_unstable();
    candidate_name_col_indices.dedup();

    println!(
        "Detected {} candidate name columns (by header): {:?}",
        candidate_name_col_indices.len(),
        candidate_name_col_indices
    );

    // ================================================================
    // Phase 1: Parallel regex detection + NER row preparation
    // ================================================================

    struct RowPrep {
        cell_regex_matches: Vec<Vec<PiiMatch>>,
    }

    let pool = app_handle
        .expect("AppHandle required for luxpool pool")
        .state::<ThreadPool>()
        .inner();

    let phase1_start = std::time::Instant::now();
    println!(
        "Starting Phase 1: Regex detection for {} rows...",
        total_rows
    );

    let separator = " | ";

    let chunk_size = 500;
    let mut batch_indices = Vec::new();
    for start in (0..total_rows).step_by(chunk_size) {
        let end = (start + chunk_size).min(total_rows);
        batch_indices.push((start, end));
    }

    let queue = Arc::new(DynamicQueue::new(batch_indices));
    let (tx, rx) = unbounded();

    pool.scope(|s| {
        for _ in 0..num_workers {
            let queue_clone = Arc::clone(&queue);
            let tx_clone = tx.clone();

            // Let the scope handle natural borrowing!
            s.spawn(move || {
                while let Some((start, end)) = queue_clone.pop() {
                    let mut preps = Vec::with_capacity(end - start);

                    for row in &data.rows[start..end] {
                        let cell_regex_matches: Vec<Vec<PiiMatch>> =
                            row.iter().map(|cell| detector.detect_regex(cell)).collect();

                        preps.push(RowPrep { cell_regex_matches });
                    }

                    let _ = tx_clone.send((start, preps));
                }
            });
        }
    });

    drop(tx);

    let mut chunks: Vec<(usize, Vec<RowPrep>)> = rx.iter().collect();
    chunks.sort_by_key(|(start_idx, _)| *start_idx);
    let row_preps: Vec<RowPrep> = chunks.into_iter().flat_map(|(_, preps)| preps).collect();

    println!("Phase 1 complete! Took: {:?}", phase1_start.elapsed());

    if is_cancelled() {
        return Err("Processing cancelled".to_string());
    }

    if let Some(handle) = app_handle {
        let _ = handle.emit(
            "processing-progress",
            ProgressPayload {
                phase: "regex_complete".to_string(),
                rows_processed: total_rows,
                total_rows,
                pii_found: 0,
                percent: 25.0,
            },
        );
    }

    // ================================================================
    // Phase 2: Batched NER inference
    // ================================================================

    let mut unique_cells = std::collections::HashSet::new();

    if candidate_name_col_indices.is_empty() {
        // Fallback to all cells if no headers matched
        for row in &data.rows {
            for cell in row {
                let cell_str = cell.as_str();
                if cell_str.len() >= 3
                    && cell_str.len() <= 200
                    && cell_str.chars().any(|c| c.is_alphabetic())
                {
                    unique_cells.insert(cell_str);
                }
            }
        }
    } else {
        // Only sample candidate columns
        for row in &data.rows {
            for col_idx in &candidate_name_col_indices {
                if *col_idx < row.len() {
                    let cell_str = row[*col_idx].as_str();
                    if cell_str.len() >= 3
                        && cell_str.len() <= 200
                        && cell_str.chars().any(|c| c.is_alphabetic())
                    {
                        unique_cells.insert(cell_str);
                    }
                }
            }
        }
    }

    let unique_cells_vec: Vec<&str> = unique_cells.into_iter().collect();
    let total_unique = unique_cells_vec.len();

    const NER_PROGRESS_CHUNK: usize = 256;
    for chunk in unique_cells_vec.chunks(NER_PROGRESS_CHUNK) {
        let _ = detector.detect_ner(chunk);
    }

    if is_cancelled() {
        return Err("Processing cancelled".to_string());
    }

    if let Some(handle) = app_handle {
        let _ = handle.emit(
            "processing-progress",
            ProgressPayload {
                phase: "ner_complete".to_string(),
                rows_processed: total_unique,
                total_rows: total_unique,
                pii_found: 0,
                percent: 57.0, // Moved from 25+25 to indicate NER complete
            },
        );
    }

    // ================================================================
    // Phase 3: Parallel merge + scrub (threaded with channels)
    // ================================================================

    struct ChunkResult {
        chunk_start: usize,
        scrubbed_rows: Vec<Vec<String>>,
        total_pii_found: usize,
        pii_counts: HashMap<String, usize>,
        rows_affected: usize,
        cells_affected: usize,
    }

    // Create the micro-batch indices again
    let mut phase3_indices = Vec::new();
    for start in (0..total_rows).step_by(chunk_size) {
        let end = (start + chunk_size).min(total_rows);
        phase3_indices.push((start, end));
    }

    // Setup Queue and Channel
    let scrub_queue = Arc::new(DynamicQueue::new(phase3_indices));
    let (tx_scrub, rx_scrub) = unbounded::<ChunkResult>();

    // Dispatch the workers
    pool.scope(|s| {
        for _ in 0..num_workers {
            let queue_clone = Arc::clone(&scrub_queue);
            let tx_clone = tx_scrub.clone();

            // We borrow the local buffers cleanly into the scoped threads
            let rows_ref = &data.rows;
            let preps_ref: &[RowPrep] = &row_preps;

            s.spawn(move || {
                while let Some((start, end)) = queue_clone.pop() {
                    let mut scrubbed_rows = Vec::with_capacity(end - start);
                    let mut local_pii_found = 0usize;
                    let mut local_pii_counts: HashMap<String, usize> = HashMap::new();
                    let mut local_rows_affected = 0usize;
                    let mut local_cells_affected = 0usize;

                    for (row, prep) in rows_ref[start..end]
                        .iter()
                        .zip(preps_ref[start..end].iter())
                    {
                        let mut cell_ner: Vec<Vec<PiiMatch>> = vec![Vec::new(); row.len()];
                        if ner_enabled {
                            for (ci, cell) in row.iter().enumerate() {
                                cell_ner[ci] = detector.get_cached_ner(cell);
                            }
                        }

                        let mut row_had_pii = false;
                        let scrubbed_row: Vec<String> = row
                            .iter()
                            .enumerate()
                            .map(|(ci, cell)| {
                                let mut all = prep.cell_regex_matches[ci].clone();
                                all.extend(cell_ner[ci].clone());
                                all.sort_by_key(|m| m.start);
                                let all = PiiDetector::dedup_overlapping(all);

                                if !all.is_empty() {
                                    row_had_pii = true;
                                    local_cells_affected += 1;
                                }
                                local_pii_found += all.len();
                                for m in &all {
                                    *local_pii_counts
                                        .entry(m.pii_type.display_name().to_string())
                                        .or_insert(0) += 1;
                                }
                                scrubber.scrub_text(cell, &all)
                            })
                            .collect();

                        if row_had_pii {
                            local_rows_affected += 1;
                        }
                        scrubbed_rows.push(scrubbed_row);
                    }

                    let _ = tx_clone.send(ChunkResult {
                        chunk_start: start,
                        scrubbed_rows,
                        total_pii_found: local_pii_found,
                        pii_counts: local_pii_counts,
                        rows_affected: local_rows_affected,
                        cells_affected: local_cells_affected,
                    });
                }
            });
        }
    });

    drop(tx_scrub);

    // Reassemble the final results
    let mut scrub_chunks: Vec<ChunkResult> = rx_scrub.iter().collect();
    scrub_chunks.sort_by_key(|c| c.chunk_start);

    // Reassemble results in order
    let mut scrubbed_rows: Vec<Vec<String>> = Vec::with_capacity(total_rows);
    for chunk in scrub_chunks {
        scrubbed_rows.extend(chunk.scrubbed_rows);
        stats.total_pii_found += chunk.total_pii_found;
        stats.rows_affected += chunk.rows_affected;
        for (k, v) in chunk.pii_counts {
            *pii_counts.entry(k).or_insert(0) += v;
        }
    }

    if let Some(handle) = app_handle {
        let _ = handle.emit(
            "processing-progress",
            ProgressPayload {
                phase: "scrubbing".to_string(),
                rows_processed: total_rows,
                total_rows,
                pii_found: stats.total_pii_found,
                percent: 100.0,
            },
        );
    }

    Ok((
        FileContent::Tabular(TabularData {
            headers: scrubbed_headers,
            rows: scrubbed_rows,
            sheet_name: data.sheet_name.clone(),
        }),
        stats,
    ))
}

fn process_text(
    detector: &PiiDetector,
    scrubber: &Scrubber,
    text: &str,
    app_handle: Option<&tauri::AppHandle>,
) -> Result<(FileContent, ScrubStats), String> {
    if is_cancelled() {
        return Err("Processing cancelled".to_string());
    }

    let mut stats = ScrubStats::default();
    let ner_enabled = detector.uses_ner();
    let line_count = text.lines().count();

    // ----------------------------------------------------------------
    // Choose serial vs parallel based on line count + app_handle
    // ----------------------------------------------------------------
    let should_use_serial = app_handle.is_none() || (line_count <= 500 && text.len() <= 1_000_000);
    if should_use_serial {
        // ============================================================
        // Serial path (small texts or no app_handle)
        // ============================================================
        let mut pii_counts: HashMap<String, usize> = HashMap::new();

        // Emit initial progress
        if let Some(handle) = app_handle {
            let _ = handle.emit(
                "processing-progress",
                ProgressPayload {
                    phase: "scanning".to_string(),
                    rows_processed: 0,
                    total_rows: 1,
                    pii_found: 0,
                    percent: 10.0,
                },
            );
        }

        // Phase 1: Regex detection
        let mut matches = detector.detect_regex(text);

        if is_cancelled() {
            return Err("Processing cancelled".to_string());
        }

        if let Some(handle) = app_handle {
            let _ = handle.emit(
                "processing-progress",
                ProgressPayload {
                    phase: "regex_complete".to_string(),
                    rows_processed: 1,
                    total_rows: 1,
                    pii_found: matches.len(),
                    percent: 40.0,
                },
            );
        }

        // Phase 2: NER detection (if enabled)
        if ner_enabled {
            if let Some(handle) = app_handle {
                let _ = handle.emit(
                    "processing-progress",
                    ProgressPayload {
                        phase: "ner_scanning".to_string(),
                        rows_processed: 0,
                        total_rows: 1,
                        pii_found: matches.len(),
                        percent: 50.0,
                    },
                );
            }

            let ner_results = detector.detect_ner(&[text]);
            if !ner_results.is_empty() {
                matches.extend(ner_results.into_iter().next().unwrap_or_default());
            }

            // Sort and deduplicate overlapping matches
            matches.sort_by_key(|m| m.start);
            matches = PiiDetector::dedup_overlapping(matches);
        }

        if is_cancelled() {
            return Err("Processing cancelled".to_string());
        }

        // Phase 3: Update stats and scrub
        update_stats(&matches, &mut stats, &mut pii_counts);

        if !matches.is_empty() {
            stats.rows_affected = 1;
            stats.cells_affected = 1;
        }

        stats.rows_processed = 1;
        stats.pii_by_type = pii_counts;

        let scrubbed_text = scrubber.scrub_text(text, &matches);

        if let Some(handle) = app_handle {
            let _ = handle.emit(
                "processing-progress",
                ProgressPayload {
                    phase: "scrubbing".to_string(),
                    rows_processed: 1,
                    total_rows: 1,
                    pii_found: stats.total_pii_found,
                    percent: 100.0,
                },
            );
        }

        Ok((FileContent::Text(scrubbed_text), stats))
    } else {
        // ============================================================
        // Parallel path (> 500 lines, app_handle is Some)
        // ============================================================
        let pool = app_handle.unwrap().state::<ThreadPool>().inner();
        let num_workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();
        let chunk_size = 128;

        // Emit initial progress
        if let Some(handle) = app_handle {
            let _ = handle.emit(
                "processing-progress",
                ProgressPayload {
                    phase: "scanning".to_string(),
                    rows_processed: 0,
                    total_rows: total_lines,
                    pii_found: 0,
                    percent: 5.0,
                },
            );
        }

        // Build chunk indices
        let mut chunk_indices = Vec::new();
        for start in (0..total_lines).step_by(chunk_size) {
            let end = (start + chunk_size).min(total_lines);
            chunk_indices.push((start, end));
        }

        struct ChunkResult {
            chunk_start: usize,
            scrubbed_lines: Vec<String>,
            total_pii_found: usize,
            pii_counts: HashMap<String, usize>,
            rows_affected: usize,
            cells_affected: usize,
        }

        let queue = Arc::new(DynamicQueue::new(chunk_indices));
        let (tx, rx) = unbounded::<ChunkResult>();

        pool.scope(|s| {
            for _ in 0..num_workers {
                let queue_clone = Arc::clone(&queue);
                let tx_clone = tx.clone();

                let lines = &lines;

                s.spawn(move || {
                    while let Some((start, end)) = queue_clone.pop() {
                        let chunk_lines = &lines[start..end];

                        // Regex per line
                        let regex_matches: Vec<Vec<PiiMatch>> = chunk_lines
                            .iter()
                            .map(|line| detector.detect_regex(line))
                            .collect();

                        // Batch NER
                        let ner_matches = if ner_enabled {
                            detector.detect_ner(chunk_lines)
                        } else {
                            vec![Vec::new(); chunk_lines.len()]
                        };

                        // Merge + scrub
                        let mut local_pii_found = 0usize;
                        let mut local_pii_counts: HashMap<String, usize> = HashMap::new();
                        let mut local_rows_affected = 0usize;
                        let mut local_cells_affected = 0usize;

                        let scrubbed_lines: Vec<String> = chunk_lines
                            .iter()
                            .enumerate()
                            .map(|(i, line)| {
                                let mut all = regex_matches[i].clone();
                                all.extend(ner_matches[i].clone());
                                all.sort_by_key(|m| m.start);
                                let all = PiiDetector::dedup_overlapping(all);

                                if !all.is_empty() {
                                    local_rows_affected += 1;
                                    local_cells_affected += 1;
                                    local_pii_found += all.len();
                                    for m in &all {
                                        *local_pii_counts
                                            .entry(m.pii_type.display_name().to_string())
                                            .or_insert(0) += 1;
                                    }
                                }

                                scrubber.scrub_text(line, &all)
                            })
                            .collect();

                        let _ = tx_clone.send(ChunkResult {
                            chunk_start: start,
                            scrubbed_lines,
                            total_pii_found: local_pii_found,
                            pii_counts: local_pii_counts,
                            rows_affected: local_rows_affected,
                            cells_affected: local_cells_affected,
                        });
                    }
                });
            }
        });

        drop(tx);

        // Collect and reassemble in order
        let mut chunks: Vec<ChunkResult> = rx.iter().collect();
        chunks.sort_by_key(|c| c.chunk_start);

        let mut pii_counts: HashMap<String, usize> = HashMap::new();
        let mut scrubbed_lines: Vec<String> = Vec::with_capacity(total_lines);

        for chunk in chunks {
            scrubbed_lines.extend(chunk.scrubbed_lines);
            stats.total_pii_found += chunk.total_pii_found;
            stats.rows_affected += chunk.rows_affected;
            stats.cells_affected += chunk.cells_affected;
            for (k, v) in chunk.pii_counts {
                *pii_counts.entry(k).or_insert(0) += v;
            }
        }

        stats.rows_processed = total_lines;
        stats.pii_by_type = pii_counts;

        // Reassemble text, preserving trailing newline
        let mut scrubbed_text = scrubbed_lines.join("\n");
        if text.ends_with('\n') {
            scrubbed_text.push('\n');
        }

        // Final progress
        if let Some(handle) = app_handle {
            let _ = handle.emit(
                "processing-progress",
                ProgressPayload {
                    phase: "scrubbing".to_string(),
                    rows_processed: total_lines,
                    total_rows: total_lines,
                    pii_found: stats.total_pii_found,
                    percent: 100.0,
                },
            );
        }

        Ok((FileContent::Text(scrubbed_text), stats))
    }
}

fn update_stats(
    matches: &[PiiMatch],
    stats: &mut ScrubStats,
    pii_counts: &mut HashMap<String, usize>,
) {
    stats.total_pii_found += matches.len();
    for m in matches {
        *pii_counts
            .entry(m.pii_type.display_name().to_string())
            .or_insert(0) += 1;
    }
}

fn make_error_result(file_name: String, file_type: &str, error: String) -> ProcessResult {
    ProcessResult {
        success: false,
        scrubbed_data: None,
        scrubbed_path: None,
        scrubbed_preview: None,
        file_name,
        file_type: file_type.to_string(),
        stats: ScrubStats::default(),
        error: Some(error),
        limit_warning: None,
        used_streaming: false,
    }
}

// ============================================================================
// Tauri Commands
// ============================================================================

#[tauri::command]
pub fn cancel_operation() {
    CANCEL_FLAG.store(true, Ordering::SeqCst);
}

#[tauri::command]
pub fn get_version_info() -> AppVersionInfo {
    let limits = VersionLimits::current();
    let all_types = vec![
        "email",
        "phone",
        "ssn",
        "credit_card",
        "ip_address",
        "date_of_birth",
        "address",
        "name",
        "passport",
        "drivers_license",
        "bank_account",
    ];

    let available_pii_types = limits
        .allowed_pii_types
        .as_ref()
        .map(|v| v.clone())
        .unwrap_or_default();

    let features = VersionFeatures {
        max_file_size_display: match limits.max_file_size_bytes {
            Some(bytes) => format!("{} MB", bytes / (1024 * 1024)),
            None => "Unlimited".to_string(),
        },
        max_rows_display: match limits.max_rows_per_file {
            Some(rows) => format!("{} rows", rows),
            None => "Unlimited".to_string(),
        },
        max_files_display: match limits.max_files_per_batch {
            Some(files) => format!("{} files", files),
            None => "Unlimited".to_string(),
        },
        available_pii_types,
        all_pii_types: all_types.iter().map(|s| s.to_string()).collect(),
    };

    AppVersionInfo {
        version_name: limits.version_name.clone(),
        is_trial: limits.is_trial,
        limits,
        features,
    }
}

#[tauri::command]
pub fn validate_files(file_sizes: Vec<u64>, file_count: usize) -> Result<(), String> {
    let limits = VersionLimits::current();
    limits
        .check_batch_size(file_count)
        .map_err(|e| e.to_string())?;
    for size in file_sizes {
        limits.check_file_size(size).map_err(|e| e.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn process_file(app_handle: tauri::AppHandle, request: ProcessRequest) -> ProcessResult {
    // Reset cancellation flag at the start of each run
    CANCEL_FLAG.store(false, Ordering::SeqCst);

    let limits = VersionLimits::current();

    // Emit initial progress event
    let _ = app_handle.emit(
        "processing-progress",
        ProgressPayload {
            phase: "preparing".to_string(),
            rows_processed: 0,
            total_rows: 0,
            pii_found: 0,
            percent: 0.0,
        },
    );

    let result = tauri::async_runtime::spawn_blocking(move || {
        let file_size = match std::fs::metadata(&request.file_path) {
            Ok(m) => m.len(),
            Err(e) => {
                return make_error_result(
                    request.file_name,
                    "unknown",
                    format!("Failed to read file metadata: {}", e),
                );
            }
        };

        if let Err(e) = limits.check_file_size(file_size) {
            return make_error_result(request.file_name, "unknown", e.to_string());
        }

        // 2. Setup PII detector
        let mut pii_types = match parse_pii_types(&request.pii_types, &limits) {
            Ok(types) if types.is_empty() => PiiType::all(),
            Ok(types) => types,
            Err(e) => return make_error_result(request.file_name, "unknown", e),
        };

        if request.regex_only.unwrap_or(false) {
            pii_types.retain(|t| !t.uses_ner());
        }

        let detector = PiiDetector::new(pii_types);
        let scrubber = Scrubber::new(ScrubConfig {
            method: parse_scrub_method(&request.scrub_method),
            preserve_format: true,
        });

        let file_extension = get_file_extension(&request.file_name);
        let use_streaming = file_size > STREAMING_THRESHOLD as u64
            && matches!(
                file_extension.as_str(),
                "csv" | "txt" | "json" | "xlsx" | "xls"
            );

        if use_streaming {
            process_file_streaming(
                &app_handle,
                request,
                detector,
                scrubber,
                limits,
                file_extension,
            )
        } else {
            let file_bytes = match std::fs::read(&request.file_path) {
                Ok(bytes) => bytes,
                Err(e) => {
                    return make_error_result(
                        request.file_name,
                        "unknown",
                        format!("Failed to decode file data: {}", e),
                    );
                }
            };
            process_file_in_memory(&app_handle, request, file_bytes, detector, scrubber, limits)
        }
    })
    .await
    .unwrap_or_else(|e| {
        make_error_result(
            "unknown".to_string(),
            "unknown",
            format!("Processing thread panicked: {}", e),
        )
    });

    result
}

fn process_file_streaming(
    app_handle: &tauri::AppHandle,
    request: ProcessRequest,
    detector: PiiDetector,
    scrubber: Scrubber,
    limits: VersionLimits,
    file_extension: String,
) -> ProcessResult {
    let pool = app_handle.state::<ThreadPool>().inner();
    let processor = StreamingProcessor::new(detector, scrubber, limits.clone());

    let (progress_tx, progress_rx) = unbounded::<ProcessingProgress>();
    let progress_handle = app_handle.clone();

    std::thread::spawn(move || {
        loop {
            match progress_rx.recv_timeout(Duration::from_millis(10)) {
                Ok(progress) => {
                    // Update UI with this batch
                    let _ = progress_handle.emit(
                        "processing-progress",
                        ProgressPayload {
                            phase: progress.current_phase,
                            rows_processed: progress.rows_processed,
                            total_rows: 0,
                            pii_found: progress.pii_found,
                            percent: progress.percent_complete,
                        },
                    );
                }
                Err(crossbeam::channel::RecvTimeoutError::Timeout) => {
                    // No message yet - keep polling
                    std::thread::yield_now();
                }
                Err(crossbeam::channel::RecvTimeoutError::Disconnected) => break,
            }
        }
    });

    // Create an output temp file that will live on disk
    let output_temp = match TempFile::new(&file_extension) {
        Ok(f) => f,
        Err(e) => {
            return make_error_result(
                request.file_name,
                &file_extension,
                format!("Failed to create temp file: {}", e),
            );
        }
    };

    // Process directly from the input path to the output path
    // The file is NEVER fully loaded into RAM!
    let input_path = std::path::Path::new(&request.file_path);
    let output_path = output_temp.path();

    let stats = match file_extension.as_str() {
        "csv" => processor.process_csv_streaming(
            input_path,
            output_path,
            Some(progress_tx),
            pool,
            &CANCEL_FLAG,
        ),
        "txt" | "json" => processor.process_text_streaming(
            input_path,
            output_path,
            Some(progress_tx),
            pool,
            &CANCEL_FLAG,
        ),
        _ => processor.process_text_streaming(
            input_path,
            output_path,
            Some(progress_tx),
            pool,
            &CANCEL_FLAG,
        ),
    };

    match stats {
        Ok(stats) => {
            if is_cancelled() {
                return make_error_result(
                    request.file_name,
                    &file_extension,
                    "Processing cancelled".to_string(),
                );
            }

            // Generate a preview from just the first 2000 bytes of the output file
            let preview = {
                let file = std::fs::File::open(output_path).ok();
                file.map(|f| {
                    let mut reader = BufReader::new(f);
                    let mut preview_buf = vec![0u8; 2000];
                    let bytes_read =
                        std::io::Read::read(&mut reader, &mut preview_buf).unwrap_or(0);
                    preview_buf.truncate(bytes_read);
                    let text = String::from_utf8_lossy(&preview_buf).to_string();
                    let output_size = std::fs::metadata(output_path).map(|m| m.len()).unwrap_or(0);
                    if output_size > 2000 {
                        format!("{}...\n\n[Truncated - {} total bytes]", text, output_size)
                    } else {
                        text
                    }
                })
            };

            // Keep the output file on disk and send its path to the frontend
            // We leak the TempFile so it doesn't get cleaned up on drop.
            let output_path_string = output_path.to_string_lossy().to_string();
            std::mem::forget(output_temp);

            ProcessResult {
                success: true,
                scrubbed_data: None,
                scrubbed_path: Some(output_path_string),
                scrubbed_preview: preview,
                file_name: generate_output_filename(&request.file_name),
                file_type: file_extension,
                stats: ScrubStats {
                    total_pii_found: stats.total_pii_found,
                    pii_by_type: HashMap::new(),
                    rows_affected: stats.rows_affected,
                    rows_processed: stats.rows_processed,
                    cells_affected: stats.cells_affected,
                },
                error: None,
                limit_warning: if limits.is_trial {
                    Some("You're using Klaro Lite. Upgrade to Pro for unlimited file sizes and features.".to_string())
                } else {
                    None
                },
                used_streaming: true,
            }
        }
        Err(e) => make_error_result(request.file_name, &file_extension, e.to_string()),
    }
}

/// Process smaller files in memory (faster for small files)
fn process_file_in_memory(
    app_handle: &tauri::AppHandle,
    request: ProcessRequest,
    file_bytes: Vec<u8>,
    detector: PiiDetector,
    scrubber: Scrubber,
    limits: VersionLimits,
) -> ProcessResult {
    // Parse the file
    let parsed = match FileParser::parse_from_bytes(&file_bytes, &request.file_name) {
        Ok(p) => p,
        Err(e) => {
            return make_error_result(
                request.file_name,
                "unknown",
                format!("Failed to parse file: {}", e),
            );
        }
    };

    // Check row limits for tabular data
    if let FileContent::Tabular(ref data) = parsed.content {
        if let Err(e) = limits.check_row_count(data.rows.len()) {
            return make_error_result(
                request.file_name,
                &parsed.file_type.extension(),
                e.to_string(),
            );
        }
    }

    // Process content
    let process_result = match &parsed.content {
        FileContent::Tabular(data) => process_tabular(&detector, &scrubber, data, Some(app_handle)),
        FileContent::Text(text) => process_text(&detector, &scrubber, text, Some(app_handle)),
    };

    let (scrubbed_content, stats) = match process_result {
        Ok(r) => r,
        Err(e) => {
            return make_error_result(request.file_name, &parsed.file_type.extension(), e);
        }
    };

    // Convert to output format
    let output_data = match content_to_csv(&scrubbed_content) {
        Ok(data) => data,
        Err(e) => {
            return make_error_result(
                request.file_name,
                &parsed.file_type.extension(),
                format!("Failed to generate output: {}", e),
            );
        }
    };

    // Generate preview
    let preview = if output_data.len() > 2000 {
        format!(
            "{}...\n\n[Truncated - {} total characters]",
            &output_data[..2000],
            output_data.len()
        )
    } else {
        output_data.clone()
    };

    ProcessResult {
        success: true,
        scrubbed_data: Some(STANDARD.encode(output_data.as_bytes())),
        scrubbed_path: None,
        scrubbed_preview: Some(preview),
        file_name: generate_output_filename(&request.file_name),
        file_type: parsed.file_type.extension().to_string(),
        stats,
        error: None,
        limit_warning: if limits.is_trial {
            Some(
                "You're using Klaro Lite. Upgrade to Pro for unlimited file sizes and features."
                    .to_string(),
            )
        } else {
            None
        },
        used_streaming: false,
    }
}

#[tauri::command]
pub fn get_supported_formats() -> Vec<SupportedFormat> {
    vec![
        SupportedFormat {
            extension: "csv".to_string(),
            name: "CSV (Comma-Separated Values)".to_string(),
            mime_type: "text/csv".to_string(),
        },
        SupportedFormat {
            extension: "xlsx".to_string(),
            name: "Excel Workbook".to_string(),
            mime_type: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
                .to_string(),
        },
        SupportedFormat {
            extension: "xls".to_string(),
            name: "Excel 97-2003 Workbook".to_string(),
            mime_type: "application/vnd.ms-excel".to_string(),
        },
        SupportedFormat {
            extension: "txt".to_string(),
            name: "Plain Text".to_string(),
            mime_type: "text/plain".to_string(),
        },
        SupportedFormat {
            extension: "json".to_string(),
            name: "JSON".to_string(),
            mime_type: "application/json".to_string(),
        },
    ]
}

#[tauri::command]
pub fn get_pii_types() -> Vec<PiiTypeInfo> {
    let limits = VersionLimits::current();
    let available_pii_types = limits
        .allowed_pii_types
        .as_ref()
        .map(|v| v.clone())
        .unwrap_or_default();

    vec![
        (
            "email",
            "Email Address",
            "Email addresses (e.g., john.doe@example.com)",
        ),
        ("phone", "Phone Number", "Phone numbers in various formats"),
        (
            "ssn",
            "Social Security Number",
            "US Social Security Numbers (XXX-XX-XXXX)",
        ),
        (
            "credit_card",
            "Credit Card Number",
            "Credit/debit card numbers (Visa, MasterCard, Amex, etc.)",
        ),
        ("ip_address", "IP Address", "IPv4 addresses"),
        (
            "date_of_birth",
            "Date of Birth",
            "Dates that may represent birth dates",
        ),
        ("address", "Street Address", "Physical street addresses"),
        (
            "name",
            "Person Name",
            "Names with common titles (Mr., Mrs., Dr., etc.)",
        ),
        (
            "passport",
            "Passport Number",
            "Passport identification numbers",
        ),
        (
            "drivers_license",
            "Driver's License",
            "Driver's license numbers",
        ),
        ("bank_account", "Bank Account", "Bank account numbers"),
    ]
    .into_iter()
    .map(|(id, name, desc)| PiiTypeInfo {
        id: id.to_string(),
        name: name.to_string(),
        description: desc.to_string(),
        // Available if: it's a lite type, OR we're running Pro version
        available_in_lite: available_pii_types.contains(&id.to_string()) || !limits.is_trial,
    })
    .collect()
}

#[derive(Clone, Serialize)]
pub struct SaveProgress {
    pub processed: u64,
    pub total: u64,
}

#[tauri::command]
pub fn save_scrubbed_file(
    window: tauri::Window,
    source_path: String,
    destination_path: String,
    compress: Option<bool>,
) -> Result<(), String> {
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::fs::File;
    use std::io::{BufWriter, Read, Write};

    // Read the scrubbed content
    let mut input_file =
        File::open(&source_path).map_err(|e| format!("Failed to open source file: {}", e))?;

    let total_size = input_file
        .metadata()
        .map_err(|e| format!("Failed to get metadata: {}", e))?
        .len();

    let should_compress = destination_path.ends_with(".gz")
        || destination_path.ends_with(".zip")
        || compress.unwrap_or(false);

    let output_file = File::create(&destination_path)
        .map_err(|e| format!("Failed to create output file: {}", e))?;

    // Write to output_file file
    let mut writer: Box<dyn Write> = if should_compress {
        Box::new(DeflateEncoder::new(output_file, Compression::default()))
    } else {
        Box::new(BufWriter::new(output_file))
    };

    // Stream the file in 64KB chunks
    let mut buffer = [0u8; 65536];
    let mut processed_bytes: u64 = 0;

    loop {
        let bytes_read = input_file
            .read(&mut buffer)
            .map_err(|e| format!("Failed to read source file: {}", e))?;

        if bytes_read == 0 {
            break;
        }

        writer
            .write_all(&buffer[..bytes_read])
            .map_err(|e| format!("Failed to write output file: {}", e))?;

        processed_bytes += bytes_read as u64;

        let _ = window.emit(
            "save-progress",
            SaveProgress {
                processed: processed_bytes,
                total: total_size,
            },
        );
    }

    writer
        .flush()
        .map_err(|e| format!("Failed to flush output file: {}", e))?;

    // Clean up the temp file after successful copy
    let _ = std::fs::remove_file(&source_path);

    Ok(())
}

#[tauri::command]
pub fn get_file_info(file_path: String) -> Result<FileInfo, String> {
    let metadata =
        std::fs::metadata(&file_path).map_err(|e| format!("Failed to read file info: {}", e))?;
    Ok(FileInfo {
        size: metadata.len(),
    })
}

use anyhow::{Context, Result};
use clap::Parser;
use colored::Colorize;
use dialoguer::{FuzzySelect, theme::ColorfulTheme};
use futures::stream::{self, StreamExt};
use indicatif::{MultiProgress, ProgressBar, ProgressStyle};
use regex::Regex;
use reqwest::{
    Client, StatusCode,
    header::{CONTENT_RANGE, RANGE},
};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;
use tokio::fs::{self, OpenOptions};
use tokio::io::AsyncWriteExt;
use tokio::time::sleep;

const BASE_URL: &str = "https://mokuro.moe/mokuro-reader";
const API_URL: &str = "https://mokuro.moe/catalog/api/library";
const MAX_DOWNLOAD_RETRIES: usize = 3;
const RETRY_BASE_DELAY_SECS: u64 = 1;

/// mokuro-dl — download CBZ volumes from mokuro.moe
#[derive(Parser, Debug)]
#[command(author, version, about)]
struct Args {
    /// Manga folder name or title as it appears on mokuro.moe
    manga: String,

    /// Base output directory (default: current directory). A subfolder for the series will be created here.
    #[arg(short, long, default_value = ".")]
    output: PathBuf,

    /// Specific volumes to download (e.g., "1-5", "72", "70-", "-5", "1,3,5") (1-indexed)
    #[arg(short = 'v', long)]
    volumes: Option<String>,

    /// Max concurrent downloads
    #[arg(short, long, default_value_t = 4)]
    jobs: usize,

    /// Only probe — list available volumes without downloading
    #[arg(long)]
    list: bool,

    /// Disable aria2c and use the built-in HTTP downloader instead
    #[arg(long)]
    no_aria2c: bool,

    /// Keep the original volume filenames from mokuro instead of dynamically renaming them to "Volume X"
    #[arg(long)]
    keep_names: bool,

    /// Dry run: show what would be downloaded and renamed without writing any files
    #[arg(long)]
    dry_run: bool,
}

#[derive(Deserialize, Debug, Clone)]
struct Library {
    series: Vec<Series>,
}

#[derive(Deserialize, Debug, Clone)]
struct Series {
    name: String,
    path: String,
    volumes: Vec<Volume>,
}

#[derive(Deserialize, Debug, Clone)]
struct Volume {
    name: String,
}

enum DownloadStatus {
    Success,
    Skipped,
    Failed(String),
}

/// Percent-encode a string for use in a URL path
fn url_encode(s: &str) -> String {
    let mut encoded = String::new();
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b'(' | b')' => {
                encoded.push(byte as char);
            }
            b' ' => encoded.push_str("%20"),
            _ => {
                encoded.push_str(&format!("%{:02X}", byte));
            }
        }
    }
    encoded
}

fn build_cbz_url(manga_folder: &str, vol_name: &str) -> String {
    let filename = format!("{}.cbz", vol_name);
    format!(
        "{}/{}/{}",
        BASE_URL,
        url_encode(manga_folder),
        url_encode(&filename)
    )
}

async fn fetch_library(client: &Client) -> Result<Library> {
    let resp = client
        .get(API_URL)
        .send()
        .await
        .context("Failed to connect to Mokuro API")?
        .error_for_status()
        .context("Mokuro API returned an error")?;

    let library = resp
        .json::<Library>()
        .await
        .context("Failed to parse API JSON response")?;
    Ok(library)
}

fn normalize_search_text(text: &str) -> String {
    let mut normalized = String::new();
    let mut last_was_space = true;

    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lower in ch.to_lowercase() {
                normalized.push(lower);
            }
            last_was_space = false;
        } else if !last_was_space {
            normalized.push(' ');
            last_was_space = true;
        }
    }

    normalized.trim().to_string()
}

fn score_text_match(query: &str, target: &str, query_tokens: &[&str]) -> i32 {
    if query.is_empty() || target.is_empty() {
        return 0;
    }

    let mut score = 0;

    if target == query {
        score += 1400;
    }
    if target.starts_with(query) {
        score += 700;
    }
    if target.contains(query) {
        score += 380;
    }

    let mut matched_tokens = 0;
    for token in query_tokens {
        if target.contains(token) {
            matched_tokens += 1;
            score += 120;
        }
    }

    if !query_tokens.is_empty() && matched_tokens == query_tokens.len() {
        score += 240;
    }

    let length_gap = target.len().saturating_sub(query.len()) as i32;
    score - length_gap.min(120)
}

fn rank_series_matches(library: &Library, query: &str, limit: usize) -> Vec<(usize, i32)> {
    let normalized_query = normalize_search_text(query);
    if normalized_query.is_empty() {
        return Vec::new();
    }

    let query_tokens: Vec<&str> = normalized_query
        .split_whitespace()
        .filter(|token| token.len() >= 2)
        .collect();

    let mut ranked = library
        .series
        .iter()
        .enumerate()
        .filter_map(|(idx, series)| {
            let name = normalize_search_text(&series.name);
            let path = normalize_search_text(&series.path);

            let score = score_text_match(&normalized_query, &name, &query_tokens)
                .max(score_text_match(&normalized_query, &path, &query_tokens));

            if score > 0 { Some((idx, score)) } else { None }
        })
        .collect::<Vec<_>>();

    ranked.sort_by(|(a_idx, a_score), (b_idx, b_score)| {
        b_score
            .cmp(a_score)
            .then_with(|| {
                library.series[*a_idx]
                    .name
                    .len()
                    .cmp(&library.series[*b_idx].name.len())
            })
            .then_with(|| {
                library.series[*a_idx]
                    .name
                    .cmp(&library.series[*b_idx].name)
            })
    });

    ranked.truncate(limit);
    ranked
}

fn build_series_label(series: &Series) -> String {
    format!(
        "{} | path: {} | {} volume(s)",
        series.name,
        series.path,
        series.volumes.len()
    )
}

fn parse_volume_ranges(range_str: &str, max_len: usize) -> HashSet<usize> {
    let mut indices = HashSet::new();
    for part in range_str.split(',') {
        let part = part.trim();
        if part.is_empty() {
            continue;
        }
        if part.contains('-') {
            let mut bounds = part.splitn(2, '-');
            let start_str = bounds.next().unwrap_or("").trim();
            let end_str = bounds.next().unwrap_or("").trim();

            let start = if start_str.is_empty() {
                1
            } else {
                start_str.parse::<usize>().unwrap_or(1).max(1)
            };

            let end = if end_str.is_empty() {
                max_len
            } else {
                end_str.parse::<usize>().unwrap_or(max_len).min(max_len)
            };

            for i in start..=end {
                if i > 0 && i <= max_len {
                    indices.insert(i - 1); // convert to 0-based
                }
            }
        } else if let Ok(idx) = part.parse::<usize>() {
            if idx > 0 && idx <= max_len {
                indices.insert(idx - 1);
            }
        }
    }
    indices
}

/// Strip illegal OS characters from filenames and directory names
fn sanitize_filename(name: &str) -> String {
    let invalid_chars = ['<', '>', ':', '"', '/', '\\', '|', '?', '*'];
    let mut result = String::new();
    for c in name.chars() {
        if invalid_chars.contains(&c) {
            result.push('_');
        } else {
            result.push(c);
        }
    }
    result.trim().to_string()
}

/// Checks if aria2c is installed and available in PATH
async fn check_aria2c() -> bool {
    match tokio::process::Command::new("aria2c")
        .arg("-v")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
    {
        Ok(status) => status.success(),
        Err(_) => false,
    }
}

fn parse_total_size_from_content_range(header_value: &str) -> Option<u64> {
    header_value.rsplit('/').next()?.trim().parse::<u64>().ok()
}

fn retry_delay_secs(retry_index: usize) -> u64 {
    RETRY_BASE_DELAY_SECS.saturating_mul(1_u64 << retry_index.min(8))
}

async fn download_with_aria2c_once(
    url: &str,
    out_dir: &PathBuf,
    filename: &str,
    mp: &MultiProgress,
    attempt: usize,
    total_attempts: usize,
) -> Result<()> {
    let pb = mp.add(ProgressBar::new_spinner());
    pb.set_style(
        ProgressStyle::default_spinner()
            .template("{spinner:.cyan} {msg}")
            .unwrap(),
    );
    pb.enable_steady_tick(Duration::from_millis(100));

    if total_attempts > 1 {
        pb.set_message(format!(
            "Downloading {} with aria2c (attempt {}/{})...",
            filename, attempt, total_attempts
        ));
    } else {
        pb.set_message(format!("Downloading {} with aria2c...", filename));
    }

    let status = tokio::process::Command::new("aria2c")
        .arg("-c") // continue
        .arg("-x")
        .arg("4") // max connections per server
        .arg("-d")
        .arg(out_dir)
        .arg("-o")
        .arg(filename)
        .arg(url)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await
        .context("Failed to execute aria2c")?;

    if !status.success() {
        pb.finish_with_message(format!(
            "{} {}",
            "❌".red(),
            format!(
                "{} failed with aria2c on attempt {}/{}",
                filename, attempt, total_attempts
            )
            .red()
        ));
        anyhow::bail!("aria2c exited with status {}", status);
    }

    pb.finish_with_message(format!("{} {}", "✅".green(), filename.green().bold()));
    Ok(())
}

async fn download_with_reqwest_once(
    client: &Client,
    url: &str,
    out_dir: &PathBuf,
    filename: &str,
    mp: &MultiProgress,
) -> Result<()> {
    let dest = out_dir.join(filename);
    let part_dest = out_dir.join(format!("{}.part", filename));

    let existing_bytes = match fs::metadata(&part_dest).await {
        Ok(metadata) => metadata.len(),
        Err(_) => 0,
    };

    let mut resumed = false;
    let mut resume_from = 0_u64;

    let resp = if existing_bytes > 0 {
        let range_resp = client
            .get(url)
            .header(RANGE, format!("bytes={}-", existing_bytes))
            .send()
            .await
            .context("Failed to send GET request")?;

        match range_resp.status() {
            StatusCode::PARTIAL_CONTENT => {
                resumed = true;
                resume_from = existing_bytes;
                range_resp
            }
            StatusCode::RANGE_NOT_SATISFIABLE => {
                let remote_total = range_resp
                    .headers()
                    .get(CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .and_then(parse_total_size_from_content_range);

                if let Some(total) = remote_total {
                    if total > 0 && total == existing_bytes {
                        fs::rename(&part_dest, &dest)
                            .await
                            .context("Failed to finalize completed partial download")?;
                        return Ok(());
                    }
                }

                client
                    .get(url)
                    .send()
                    .await
                    .context("Failed to restart GET request")?
            }
            _ => range_resp,
        }
    } else {
        client
            .get(url)
            .send()
            .await
            .context("Failed to send GET request")?
    };

    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("HTTP request failed with status {}", status);
    }

    let total = if resumed {
        resume_from + resp.content_length().unwrap_or(0)
    } else {
        resp.content_length().unwrap_or(0)
    };

    let pb = mp.add(ProgressBar::new(total));
    pb.set_style(
        ProgressStyle::default_bar()
            .template("{msg:30} [{bar:35.cyan/dim}] {bytes}/{total_bytes} ({eta})")
            .unwrap()
            .progress_chars("█▓░"),
    );

    if resumed {
        pb.set_message(format!("{} (resuming)", filename));
        pb.set_position(resume_from);
    } else {
        pb.set_message(filename.to_string());
    }

    let mut file = if resumed {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&part_dest)
            .await
            .context("Failed to open temporary file for resuming")?
    } else {
        fs::File::create(&part_dest)
            .await
            .context("Failed to create temporary output file")?
    };

    let mut stream = resp.bytes_stream();
    while let Some(chunk_result) = stream.next().await {
        let chunk = match chunk_result {
            Ok(chunk) => chunk,
            Err(err) => {
                pb.finish_with_message(format!(
                    "{} {}",
                    "❌".red(),
                    format!("{} failed while reading response.", filename).red()
                ));
                return Err(anyhow::anyhow!("Failed to read chunk: {}", err));
            }
        };

        if let Err(err) = file.write_all(&chunk).await {
            pb.finish_with_message(format!(
                "{} {}",
                "❌".red(),
                format!("{} failed while writing to disk.", filename).red()
            ));
            return Err(anyhow::anyhow!("Failed to write chunk: {}", err));
        }

        pb.inc(chunk.len() as u64);
    }

    if let Err(err) = file.flush().await {
        pb.finish_with_message(format!(
            "{} {}",
            "❌".red(),
            format!("{} failed while flushing to disk.", filename).red()
        ));
        return Err(anyhow::anyhow!("Failed to flush output file: {}", err));
    }

    if let Err(err) = fs::rename(&part_dest, &dest).await {
        pb.finish_with_message(format!(
            "{} {}",
            "❌".red(),
            format!("{} failed while finalizing output file.", filename).red()
        ));
        return Err(anyhow::anyhow!("Failed to rename temporary file: {}", err));
    }

    pb.finish_with_message(format!("{} {}", "✅".green(), filename.green().bold()));
    Ok(())
}

async fn download_volume(
    client: &Client,
    url: String,
    out_dir: PathBuf,
    filename: String,
    mp: MultiProgress,
    use_aria2c: bool,
) -> Result<DownloadStatus> {
    let dest = out_dir.join(&filename);

    if dest.exists() {
        let pb = mp.add(ProgressBar::new(0));
        pb.set_style(ProgressStyle::default_bar().template("{msg}").unwrap());
        pb.finish_with_message(format!(
            "{} {}",
            "⏭ ".yellow(),
            format!("{} already exists, skipping.", filename).dimmed()
        ));
        return Ok(DownloadStatus::Skipped);
    }

    let total_attempts = MAX_DOWNLOAD_RETRIES + 1;
    for attempt in 1..=total_attempts {
        let result = if use_aria2c {
            download_with_aria2c_once(&url, &out_dir, &filename, &mp, attempt, total_attempts).await
        } else {
            download_with_reqwest_once(client, &url, &out_dir, &filename, &mp).await
        };

        match result {
            Ok(()) => return Ok(DownloadStatus::Success),
            Err(err) => {
                if attempt == total_attempts {
                    anyhow::bail!(
                        "Failed to download {} after {} attempts: {}",
                        filename,
                        total_attempts,
                        err
                    );
                }

                let wait_secs = retry_delay_secs(attempt - 1);
                let retry_pb = mp.add(ProgressBar::new_spinner());
                retry_pb.set_style(
                    ProgressStyle::default_spinner()
                        .template("{spinner:.yellow} {msg}")
                        .unwrap(),
                );
                retry_pb.enable_steady_tick(Duration::from_millis(100));
                retry_pb.set_message(format!(
                    "{} failed on attempt {}/{}: {}. Retrying in {}s...",
                    filename, attempt, total_attempts, err, wait_secs
                ));

                sleep(Duration::from_secs(wait_secs)).await;
                retry_pb.finish_and_clear();
            }
        }
    }

    anyhow::bail!("Unreachable retry state while downloading {}", filename)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();

    let client = Client::builder()
        .user_agent("Mozilla/5.0 (X11; Linux x86_64) mokuro-dl")
        .build()
        .context("Failed to build HTTP client")?;

    println!(
        "{} {}",
        "🔍".cyan(),
        "Fetching catalog from mokuro.moe...".bold()
    );
    let library = fetch_library(&client).await?;

    // Resolve the requested series by scoring both display name and path.
    let ranked_matches = rank_series_matches(&library, &args.manga, 25);
    let normalized_query = normalize_search_text(&args.manga);
    let mut target_series_opt: Option<Series> = None;

    if let Some((best_idx, best_score)) = ranked_matches.first().copied() {
        let second_score = ranked_matches.get(1).map(|(_, score)| *score).unwrap_or(0);
        let best_series = &library.series[best_idx];

        let is_exact = normalize_search_text(&best_series.name) == normalized_query
            || normalize_search_text(&best_series.path) == normalized_query;

        let confident_match = is_exact
            || ranked_matches.len() == 1
            || (best_score >= 900 && (best_score - second_score) >= 250);

        if confident_match {
            if !is_exact {
                println!(
                    "{} {}",
                    "✅".green(),
                    format!(
                        "Best match for '{}' was resolved to '{}'.",
                        args.manga, best_series.name
                    )
                    .green()
                );
            }
            target_series_opt = Some(best_series.clone());
        }
    }

    if target_series_opt.is_none() {
        if ranked_matches.is_empty() {
            println!(
                "{}",
                format!("❌ Series '{}' was not found by direct match.", args.manga).red()
            );
        } else {
            println!(
                "{}",
                format!("🔎 Multiple close matches found for '{}'.", args.manga).yellow()
            );
        }

        let (picker_items, picker_to_series_idx): (Vec<String>, Vec<usize>) =
            if ranked_matches.is_empty() {
                (
                    library.series.iter().map(build_series_label).collect(),
                    (0..library.series.len()).collect(),
                )
            } else {
                let mut labels = Vec::new();
                let mut index_map = Vec::new();

                for (series_idx, _) in &ranked_matches {
                    labels.push(build_series_label(&library.series[*series_idx]));
                    index_map.push(*series_idx);
                }

                (labels, index_map)
            };

        let selection = FuzzySelect::with_theme(&ColorfulTheme::default())
            .with_prompt("Select a series")
            .default(0)
            .items(&picker_items)
            .interact_opt()?;

        if let Some(item_idx) = selection {
            let series_idx = picker_to_series_idx[item_idx];
            target_series_opt = Some(library.series[series_idx].clone());
        } else {
            println!("{}", "Canceled by user.".yellow());
            return Ok(());
        }
    }

    let target_series = target_series_opt.unwrap();

    if target_series.volumes.is_empty() {
        println!(
            "{} {}",
            "❌".red(),
            format!(
                "Series '{}' found, but it has no volumes.",
                target_series.name
            )
            .red()
        );
        return Ok(());
    }

    let mut all_volumes = target_series.volumes.clone();

    // Filter by volume range if specified
    if let Some(range_str) = &args.volumes {
        let indices = parse_volume_ranges(range_str, all_volumes.len());
        let mut filtered = Vec::new();
        for (i, vol) in all_volumes.into_iter().enumerate() {
            if indices.contains(&i) {
                filtered.push(vol);
            }
        }
        all_volumes = filtered;

        if all_volumes.is_empty() {
            println!("{}", "❌ No volumes matched the specified range.".red());
            return Ok(());
        }
    }

    println!(
        "\n{} Found {} volume(s) to download for '{}':",
        "📚".blue(),
        all_volumes.len().to_string().cyan(),
        target_series.name.bold()
    );

    let mut download_tasks = Vec::new();
    let mut used_names = HashSet::new();

    // Compile regex to smartly extract volume numbers (looking for digits near the end of the filename)
    let re = Regex::new(r"0*(\d+(?:\.\d+)?)\D*$").context("Failed to compile volume regex")?;

    for (i, vol) in all_volumes.iter().enumerate() {
        let url = build_cbz_url(&target_series.path, &vol.name);

        let raw_name = if args.keep_names {
            vol.name.clone()
        } else if let Some(caps) = re.captures(&vol.name) {
            format!("Volume {}", &caps[1])
        } else {
            // Fallback if no number could be parsed
            format!("Volume {}", i + 1)
        };

        let sanitized_name = sanitize_filename(&raw_name);

        // Deduplicate filename if multiple volumes map to the same name
        let mut final_name = sanitized_name.clone();
        let mut counter = 2;
        while used_names.contains(&final_name) {
            final_name = format!("{} ({})", sanitized_name, counter);
            counter += 1;
        }
        used_names.insert(final_name.clone());

        let filename = format!("{}.cbz", final_name);

        let display_idx = i + 1; // 1-indexed for display
        println!(
            "   {} {} → {}",
            format!("[{}]", display_idx).dimmed(),
            filename.cyan(),
            url.dimmed()
        );
        download_tasks.push((url, filename));
    }

    if args.list {
        return Ok(());
    }

    // Set output directory to be nested inside the requested folder with a safe Series Name
    let safe_series_name = sanitize_filename(&target_series.name);
    let target_dir = args.output.join(&safe_series_name);

    if args.dry_run {
        println!(
            "\n{} {}",
            "🏜️ ".yellow(),
            "Dry run enabled. No files will be downloaded or created."
                .bold()
                .yellow()
        );
        println!(
            "   Output directory would be: {}",
            target_dir.display().to_string().cyan()
        );
        return Ok(());
    }

    fs::create_dir_all(&target_dir)
        .await
        .context("Failed to create output directory")?;

    let mut use_aria2c = !args.no_aria2c;
    if use_aria2c {
        if !check_aria2c().await {
            println!(
                "\n{} {}",
                "⚠️ Warning:".yellow().bold(),
                "aria2c is not installed or not in PATH. Falling back to built-in reqwest downloader.".yellow()
            );
            use_aria2c = false;
        }
    }

    let download_method = if use_aria2c { "aria2c" } else { "reqwest" };
    println!(
        "\n{} Downloading {} volume(s) to '{}' ({} at a time using {})...\n",
        "⬇".green(),
        download_tasks.len().to_string().cyan(),
        target_dir.display().to_string().yellow(),
        args.jobs.to_string().yellow(),
        download_method.magenta()
    );

    let mp = MultiProgress::new();

    let results = stream::iter(download_tasks)
        .map(|(url, filename)| {
            let client = client.clone();
            let out_dir = target_dir.clone();
            let mp = mp.clone();
            async move {
                let res =
                    download_volume(&client, url, out_dir, filename.clone(), mp, use_aria2c).await;

                let status = match res {
                    Ok(s) => s,
                    Err(e) => DownloadStatus::Failed(e.to_string()),
                };

                (filename, status)
            }
        })
        .buffer_unordered(args.jobs)
        .collect::<Vec<_>>()
        .await;

    // Build the final summary
    let mut success = 0;
    let mut skipped = 0;
    let mut failed = Vec::new();

    for (file, status) in results {
        match status {
            DownloadStatus::Success => success += 1,
            DownloadStatus::Skipped => skipped += 1,
            DownloadStatus::Failed(err) => failed.push((file, err)),
        }
    }

    println!(
        "\n{} {}",
        "📊".cyan(),
        "Download Summary".bold().underline()
    );
    println!("   {} {}", "Successful:".green(), success);
    println!("   {} {}", "Skipped:   ".yellow(), skipped);
    println!("   {} {}", "Failed:    ".red(), failed.len());

    if !failed.is_empty() {
        println!("\n{}", "Failed Volumes:".red().bold());
        for (file, err) in &failed {
            println!("   {} {} - {}", "❌".red(), file.red(), err.dimmed());
        }
    }

    if failed.is_empty() {
        println!("\n{} {}", "🎉".green(), "All done!".green().bold());
    } else {
        println!(
            "\n{} {}",
            "⚠️".yellow(),
            "Finished with errors.".yellow().bold()
        );
    }

    Ok(())
}

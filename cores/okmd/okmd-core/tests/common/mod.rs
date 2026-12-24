//! What the tests with SingleStepTests' vectors share.

use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;

/// The text of the tests in a file, cut after its last whole one or its `limit`th.
fn whole_tests(text: &str, limit: usize) -> String {
    let starts: Vec<usize> = text.match_indices(r#""name""#).map(|(i, _)| i).collect();
    let complete = text.trim_end().ends_with(']') && serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok();
    let keep = if complete { starts.len() } else { starts.len().saturating_sub(1) };
    if complete && keep <= limit {
        return text.to_owned();
    }
    let Some(&end) = starts.get(keep.min(limit)) else { return "[]".to_owned() };
    // Back over the brace that opens the test after the last one kept, and the comma.
    let body = text[..end].trim_end().trim_end_matches('{').trim_end().trim_end_matches(',');
    if body.ends_with('[') { format!("{body}]") } else { format!("{}]", body.trim_end()) }
}

/// Runs the tests of every file in `dir`, below the external test ROMs: `run` gives a test's
/// name and what differs, if anything.
pub fn single_step<T: DeserializeOwned>(dir: &str, run: impl Fn(&T) -> (String, Option<String>) + Sync) {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/roms/external").join(dir);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("skipping: {} not found (run scripts/fetch-test-roms.sh)", dir.display());
        return;
    };
    let limit: usize = std::env::var("OKMD_SST_LIMIT").ok().and_then(|v| v.parse().ok()).unwrap_or(usize::MAX);
    let filter = std::env::var("OKMD_SST_FILTER").unwrap_or_default();
    let mut files: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
    files.retain(|p| p.file_stem().is_some_and(|n| n.to_string_lossy().starts_with(&filter)));
    files.sort();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results = std::sync::Mutex::new((0usize, Vec::new()));
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let text = whole_tests(&std::fs::read_to_string(path).unwrap(), limit);
                    let tests: Vec<T> =
                        serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
                    let failures: Vec<(String, String)> =
                        tests.iter().map(&run).filter_map(|(name, diff)| Some((name, diff?))).collect();
                    let mut results = results.lock().unwrap();
                    results.0 += tests.len();
                    if let Some((name, diff)) = failures.first() {
                        let file = path.file_stem().unwrap().to_string_lossy().into_owned();
                        let count = (failures.len(), tests.len());
                        results.1.push(format!("{file}: {} of {} failed; {name}\n  {diff}", count.0, count.1));
                    }
                }
            });
        }
    });
    let (count, mut failed) = results.into_inner().unwrap();
    failed.sort();
    println!("{count} instructions in {} files, {} files with failures", files.len(), failed.len());
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

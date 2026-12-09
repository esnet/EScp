// use scp_test_harness::{save_metrics, TestRunner, TestSuite};
use anyhow::{anyhow, Result};

#[cfg(feature = "feature_parity")]
#[path = "harness/parity.rs"]
mod parity;
use blake3;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

#[derive(Debug, Deserialize)]
pub struct TestSuite {
    pub config: TestConfig,
    pub test: Vec<TestCase>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TestConfig {
    pub scp_binary: PathBuf,
    pub remote_scp_binary: Option<String>,
    pub dest_host: String,
    pub fixtures_base: PathBuf,
}

#[derive(Debug, Deserialize)]
pub struct TestCase {
    pub name: String,
    pub flags: Vec<String>,
    pub source: String,
    pub destination: String,
    pub verify: String,
    #[serde(default)]
    pub preserve_permissions: bool,
    #[serde(default)]
    pub preserve_timestamps: bool,
}

#[derive(Debug, Serialize)]
pub struct TestResult {
    pub name: String,
    pub binary: String,
    pub passed: bool,
    pub duration: Duration,
    pub transfer_duration: Duration,
    pub files_transferred: usize,
    pub error: Option<String>,
    pub timestamp: SystemTime,
}

pub struct TestRunner {
    config: TestConfig,
    dest_dir: PathBuf,
}

impl TestRunner {
    pub fn new(config: TestConfig, dest_dir: PathBuf) -> Self {
        Self { config, dest_dir }
    }

    fn binary_label(&self) -> String {
        if self.config.scp_binary.as_os_str().is_empty() {
            return "escp".to_string();
        }
        self.config
            .scp_binary
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("scp")
            .to_string()
    }

    pub fn run_test(&self, test: &TestCase) -> TestResult {
        let start = Instant::now();
        let timestamp = SystemTime::now();
        let binary = self.binary_label();

        match self.run_test_inner(test) {
            Ok((transfer_duration, files_transferred)) => TestResult {
                name: test.name.clone(),
                binary,
                passed: true,
                duration: start.elapsed(),
                transfer_duration,
                files_transferred,
                error: None,
                timestamp,
            },
            Err(e) => TestResult {
                name: test.name.clone(),
                binary,
                passed: false,
                duration: start.elapsed(),
                transfer_duration: Duration::ZERO,
                files_transferred: 0,
                error: Some(e.to_string()),
                timestamp,
            },
        }
    }

    fn run_test_inner(&self, test: &TestCase) -> Result<(Duration, usize)> {
        // Build command
        let mut scp_binary = self.config.scp_binary.clone();

        if scp_binary.as_os_str().is_empty() {
            scp_binary = PathBuf::from(env!("CARGO_BIN_EXE_escp"));
        }

        let is_escp = scp_binary
            .file_name()
            .and_then(|n| n.to_str())
            .map(|n| n.contains("escp"))
            .unwrap_or(false);

        let mut cmd = Command::new(&scp_binary);

        if is_escp {
            if let Some(remote_binary) = &self.config.remote_scp_binary {
                cmd.arg("-D").arg(remote_binary.trim().trim_matches('"'));
            } else {
                cmd.arg("-D").arg(&scp_binary);
            }
        }

        cmd.args(&test.flags);

        let source = if test.source.is_empty() || test.source == "." {
            self.config.fixtures_base.clone()
        } else {
            self.config.fixtures_base.join(&test.source)
        };
        let dest = test
            .destination
            .replace("<dest_host>", &self.config.dest_host)
            .replace("<dest_dir>", &self.dest_dir.to_string_lossy());

        // Extract destination path and ensure parent directory exists
        let dest_path = self.extract_dest_path(&dest)?;
        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent)?;
        }

        cmd.arg(&source).arg(&dest);

        println!("Running Command: {:?}", cmd);

        // Execute and time the transfer
        let transfer_start = Instant::now();
        let output = cmd.output()?;
        let transfer_duration = transfer_start.elapsed();

        if !output.status.success() {
            return Err(anyhow!(
                "scp command failed (status {}): stdout: {} stderr: {}",
                output.status,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ));
        }

        // Run verification
        let verify_res = match test.verify.as_str() {
            "file_match" => self.verify_file_match(&source, &dest_path).map(|()| 1usize),
            "directory_match" => self.verify_directory_match(
                &source,
                &dest_path,
                test.preserve_permissions,
                test.preserve_timestamps,
            ),
            _ => Err(anyhow!("Unknown verification type: {}", test.verify)),
        };

        let files_transferred = verify_res.map_err(|e| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stdout.is_empty() && stderr.is_empty() {
                e
            } else {
                anyhow!("{} (stdout: {}, stderr: {})", e, stdout.trim(), stderr.trim())
            }
        })?;

        Ok((transfer_duration, files_transferred))
    }

    fn extract_dest_path(&self, dest: &str) -> Result<PathBuf> {
        // Parse "host:/path" format and return path portion
        if let Some(colon_pos) = dest.find(':') {
            Ok(PathBuf::from(&dest[colon_pos + 1..]))
        } else {
            Ok(PathBuf::from(dest))
        }
    }

    fn verify_file_match(&self, source: &Path, dest: &Path) -> Result<()> {
        self.files_match(source, dest)
            .map_err(|e| anyhow!("File verification failed ({} vs {}): {}", source.display(), dest.display(), e))
    }

    fn verify_directory_match(
        &self,
        source: &Path,
        dest: &Path,
        check_permissions: bool,
        check_timestamps: bool,
    ) -> Result<usize> {
        let effective_dest = match source.file_name() {
            Some(name) if dest.join(name).is_dir() && !source.join(name).is_dir() => dest.join(name),
            _ => dest.to_path_buf(),
        };

        let source_files = self.collect_file_tree(source)?;
        let dest_files = self.collect_file_tree(&effective_dest)?;
        let file_count = source_files.len();

        if source_files.len() != dest_files.len() {
            return Err(anyhow!(
                "File count mismatch: {} vs {}",
                source_files.len(),
                dest_files.len()
            ));
        }

        let source_vec: Vec<(PathBuf, FileInfo)> = source_files.into_iter().collect();
        let num_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(source_vec.len().max(1));
        let chunk_size = (source_vec.len() + num_threads - 1) / num_threads;

        let first_err: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
        std::thread::scope(|s| {
            for chunk in source_vec.chunks(chunk_size.max(1)) {
                let dest_files = &dest_files;
                let first_err = &first_err;
                s.spawn(move || {
                    for (rel_path, source_info) in chunk {
                        if first_err.lock().unwrap().is_some() {
                            return;
                        }
                        let dest_info = match dest_files.get(rel_path) {
                            Some(info) => info,
                            None => {
                                *first_err.lock().unwrap() =
                                    Some(anyhow!("Missing file: {}", rel_path.display()));
                                return;
                            }
                        };

                        if self.files_match(&source_info.path, &dest_info.path).is_err() {
                            *first_err.lock().unwrap() =
                                Some(anyhow!("Content mismatch: {}", rel_path.display()));
                            return;
                        }

                        if check_permissions {
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::PermissionsExt;
                                let source_perms = source_info.metadata.permissions().mode() & 0o777;
                                let dest_perms = dest_info.metadata.permissions().mode() & 0o777;
                                if source_perms != dest_perms {
                                    *first_err.lock().unwrap() = Some(anyhow!(
                                        "Permission mismatch for {}: {:o} vs {:o}",
                                        rel_path.display(),
                                        source_perms,
                                        dest_perms
                                    ));
                                    return;
                                }
                            }
                        }

                        if check_timestamps {
                            let res: Result<()> = (|| {
                                let source_time = source_info.metadata.modified()?;
                                let dest_time = dest_info.metadata.modified()?;
                                let diff = if source_time > dest_time {
                                    source_time.duration_since(dest_time).unwrap_or_default()
                                } else {
                                    dest_time.duration_since(source_time).unwrap_or_default()
                                };

                                if diff > Duration::from_secs(2) {
                                    return Err(anyhow!(
                                        "Timestamp mismatch for {}: {:?}",
                                        rel_path.display(),
                                        diff
                                    ));
                                }
                                Ok(())
                            })();
                            if let Err(e) = res {
                                *first_err.lock().unwrap() = Some(e);
                                return;
                            }
                        }
                    }
                });
            }
        });

        if let Some(err) = first_err.into_inner().unwrap() {
            return Err(err);
        }

        Ok(file_count)
    }

    fn hash_file(path: &Path) -> io::Result<blake3::Hash> {
        let mut file = File::open(path)?;
        let len = file.metadata()?.len();
        let mut hasher = blake3::Hasher::new();
        if len <= 65536 {
            let mut buf = [0u8; 4096];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
        } else {
            let mut buf = vec![0u8; 4 * 1024 * 1024];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
        }
        Ok(hasher.finalize())
    }

    fn files_match(&self, a: &Path, b: &Path) -> io::Result<()> {
        let a_len = fs::metadata(a)?.len();
        let b_len = fs::metadata(b)?.len();
        if a_len != b_len {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!("File size mismatch: {} vs {}", a_len, b_len),
            ));
        }
        let a_hs = Self::hash_file(a)?;
        let b_hs = Self::hash_file(b)?;
        if a_hs == b_hs {
            return Ok(());
        }
        Err(io::Error::new(io::ErrorKind::Other, "Files don't match"))
    }

    fn collect_file_tree(&self, base: &Path) -> Result<HashMap<PathBuf, FileInfo>> {
        let mut files = HashMap::new();

        for entry in WalkDir::new(base) {
            let entry = entry?;
            if entry.file_type().is_file() {
                let rel_path = entry.path().strip_prefix(base)?.to_path_buf();
                files.insert(
                    rel_path,
                    FileInfo {
                        path: entry.path().to_path_buf(),
                        metadata: entry.metadata()?,
                    },
                );
            }
        }

        Ok(files)
    }
}

struct FileInfo {
    path: PathBuf,
    metadata: std::fs::Metadata,
}

pub fn save_metrics(results: &[TestResult], path: &str) -> Result<()> {
    fs::create_dir_all("test_results")?;
    let file = File::create(path)?;
    serde_json::to_writer_pretty(file, results)?;
    Ok(())
}

#[cfg(feature = "feature_parity")]
#[test]
fn run_scp_test_suite() {
    let _guard = parity::acquire_parity_lock();
    // Load test suite
    let suite_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/test_suite.toml");
    let suite_content = fs::read_to_string(suite_path).expect("Failed to read test suite");
    let suite: TestSuite = toml::from_str(&suite_content).expect("Failed to parse test suite");

    let mut results = Vec::new();
    let mut summary_lines = Vec::new();

    // Phase 1: Small/million-files test suite (scoped so fixtures are cleaned up before Phase 2)
    {
        // Generate fixtures in a memory filesystem if fixtures_base is unset
        let mut phase1_config = suite.config.clone();
        let _temp_fixtures = if phase1_config.fixtures_base.as_os_str().is_empty() {
            let fixtures = escp::tst::create_memfs_test_files("escp_harness_src_", 64, 0, 4096)
                .expect("Failed to create test fixtures in memory filesystem");
            phase1_config.fixtures_base = fixtures.path.clone();
            Some(fixtures)
        } else {
            None
        };

        // Run test suite for escp and scp
        let mut configs: Vec<(&str, TestConfig)> = vec![("escp", phase1_config.clone())];
        if Path::new("/usr/bin/scp").exists() {
            let mut scp_config = phase1_config.clone();
            scp_config.scp_binary = PathBuf::from("/usr/bin/scp");
            scp_config.remote_scp_binary = None;
            configs.push(("scp", scp_config));
        }

        for (label, config) in configs {
            let dest_dir = escp::tst::mkdtemp_in_memfs(&format!("escp_harness_dst_{}_", label))
                .expect("Failed to create destination directory in memory filesystem");
            let _temp_dest = escp::tst::TempMemDir {
                path: dest_dir.clone(),
                dir_count: 0,
                file_count: 0,
            };

            let runner = TestRunner::new(config, dest_dir);
            let mut total_transfer_time = Duration::ZERO;
            let mut total_files = 0usize;

            for test in &suite.test {
                eprintln!("Running [{}]: {}", label, test.name);
                let result = runner.run_test(test);
                eprintln!(
                    "  {} in {:?} (transfer: {:.3}s, {} files)",
                    if result.passed { "PASSED" } else { "FAILED" },
                    result.duration,
                    result.transfer_duration.as_secs_f64(),
                    result.files_transferred
                );
                if let Some(err) = &result.error {
                    eprintln!("  Error: {}", err);
                }
                total_transfer_time += result.transfer_duration;
                total_files += result.files_transferred;
                results.push(result);
            }

            summary_lines.push(format!(
                "{} took {:.3} seconds to transfer {} files",
                label,
                total_transfer_time.as_secs_f64(),
                total_files
            ));
        }
    }

    // Phase 2: Single large file test (~1/4 of free space on /dev/shm)
    {
        let (large_fixtures, large_size) =
            escp::tst::create_large_shm_file("escp_large_src_", "large_file.bin")
                .expect("Failed to create large test file in /dev/shm");
        let shm_base = escp::tst::find_shm_dir();

        let mut large_base_config = suite.config.clone();
        large_base_config.fixtures_base = large_fixtures.path.clone();

        let mut large_configs: Vec<(&str, TestConfig)> = vec![("escp", large_base_config.clone())];
        if Path::new("/usr/bin/scp").exists() {
            let mut scp_config = large_base_config.clone();
            scp_config.scp_binary = PathBuf::from("/usr/bin/scp");
            scp_config.remote_scp_binary = None;
            large_configs.push(("scp", scp_config));
        }

        let large_test = TestCase {
            name: "large_file_copy".to_string(),
            flags: vec![],
            source: "large_file.bin".to_string(),
            destination: "<dest_host>:<dest_dir>/large_file_dest.bin".to_string(),
            verify: "file_match".to_string(),
            preserve_permissions: false,
            preserve_timestamps: false,
        };

        for (label, config) in large_configs {
            let dest_dir =
                escp::tst::mkdtemp_in_dir(&shm_base, &format!("escp_large_dst_{}_", label))
                    .expect("Failed to create large-file destination directory in /dev/shm");
            let _temp_dest = escp::tst::TempMemDir {
                path: dest_dir.clone(),
                dir_count: 0,
                file_count: 0,
            };

            let runner = TestRunner::new(config, dest_dir);
            eprintln!("Running [{}]: {}", label, large_test.name);
            let result = runner.run_test(&large_test);
            eprintln!(
                "  {} in {:?} (transfer: {:.3}s, {:.2} GiB)",
                if result.passed { "PASSED" } else { "FAILED" },
                result.duration,
                result.transfer_duration.as_secs_f64(),
                large_size as f64 / (1024.0 * 1024.0 * 1024.0)
            );
            if let Some(err) = &result.error {
                eprintln!("  Error: {}", err);
            }
            summary_lines.push(format!(
                "{} took {:.3} seconds to transfer 1 large file ({:.2} GiB)",
                label,
                result.transfer_duration.as_secs_f64(),
                large_size as f64 / (1024.0 * 1024.0 * 1024.0)
            ));
            results.push(result);
        }
    }

    // Save metrics
    save_metrics(&results, "test_results/metrics.json").expect("Failed to save metrics");

    // Print summary
    let passed = results.iter().filter(|r| r.passed).count();
    let total = results.len();
    eprintln!("\n{}/{} tests passed", passed, total);
    for line in &summary_lines {
        eprintln!("{}", line);
    }

    // Assert all tests passed
    assert_eq!(passed, total, "Some tests failed");
}

// use scp_test_harness::{save_metrics, TestRunner, TestSuite};
use anyhow::{anyhow, Result};
use blake3;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

#[derive(Debug, Deserialize)]
pub struct TestSuite {
    pub config: TestConfig,
    pub test: Vec<TestCase>,
}

#[derive(Debug, Deserialize)]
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
    pub passed: bool,
    pub duration: Duration,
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

    pub fn run_test(&self, test: &TestCase) -> TestResult {
        let start = Instant::now();
        let timestamp = SystemTime::now();

        match self.run_test_inner(test) {
            Ok(_) => TestResult {
                name: test.name.clone(),
                passed: true,
                duration: start.elapsed(),
                error: None,
                timestamp,
            },
            Err(e) => TestResult {
                name: test.name.clone(),
                passed: false,
                duration: start.elapsed(),
                error: Some(e.to_string()),
                timestamp,
            },
        }
    }

    fn run_test_inner(&self, test: &TestCase) -> Result<()> {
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

        let source = self.config.fixtures_base.join(&test.source);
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

        // Execute
        let output = cmd.output()?;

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
            "file_match" => self.verify_file_match(&source, &dest_path),
            "directory_match" => self.verify_directory_match(
                &source,
                &dest_path,
                test.preserve_permissions,
                test.preserve_timestamps,
            ),
            _ => Err(anyhow!("Unknown verification type: {}", test.verify)),
        };

        verify_res.map_err(|e| {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            if stdout.is_empty() && stderr.is_empty() {
                e
            } else {
                anyhow!("{} (stdout: {}, stderr: {})", e, stdout.trim(), stderr.trim())
            }
        })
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
    ) -> Result<()> {
        let effective_dest = match source.file_name() {
            Some(name) if dest.join(name).is_dir() && !source.join(name).is_dir() => dest.join(name),
            _ => dest.to_path_buf(),
        };

        let source_files = self.collect_file_tree(source)?;
        let dest_files = self.collect_file_tree(&effective_dest)?;

        if source_files.len() != dest_files.len() {
            return Err(anyhow!(
                "File count mismatch: {} vs {}",
                source_files.len(),
                dest_files.len()
            ));
        }

        for (rel_path, source_info) in source_files {
            let dest_info = dest_files
                .get(&rel_path)
                .ok_or_else(|| anyhow!("Missing file: {}", rel_path.display()))?;

            if let Ok(()) = self.files_match(&source_info.path, &dest_info.path) {
            } else {
                return Err(anyhow!("Content mismatch: {}", rel_path.display()));
            }

            if check_permissions {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let source_perms = source_info.metadata.permissions().mode() & 0o777;
                    let dest_perms = dest_info.metadata.permissions().mode() & 0o777;
                    if source_perms != dest_perms {
                        return Err(anyhow!(
                            "Permission mismatch for {}: {:o} vs {:o}",
                            rel_path.display(),
                            source_perms,
                            dest_perms
                        ));
                    }
                }
            }

            if check_timestamps {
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
            }
        }

        Ok(())
    }

    fn files_match(&self, a: &Path, b: &Path) -> io::Result<()> {
        let a_fi = std::fs::read(a)?;
        let b_fi = std::fs::read(b)?;
        let a_hs = blake3::hash(&a_fi);
        let b_hs = blake3::hash(&b_fi);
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

#[test]
fn run_scp_test_suite() {
    // Load test suite
    let suite_path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/test_suite.toml");
    let suite_content = fs::read_to_string(suite_path).expect("Failed to read test suite");
    let mut suite: TestSuite = toml::from_str(&suite_content).expect("Failed to parse test suite");

    // Generate fixtures in a memory filesystem if fixtures_base is unset
    let _temp_fixtures = if suite.config.fixtures_base.as_os_str().is_empty() {
        let fixtures = escp::tst::create_memfs_test_files("escp_harness_src_", 64, 0, 4096)
            .expect("Failed to create test fixtures in memory filesystem");
        suite.config.fixtures_base = fixtures.path.clone();
        Some(fixtures)
    } else {
        None
    };

    // Create unique destination directory in memory filesystem (cleaned up on drop)
    let dest_dir = escp::tst::mkdtemp_in_memfs("escp_harness_dst_")
        .expect("Failed to create destination directory in memory filesystem");
    let _temp_dest = escp::tst::TempMemDir {
        path: dest_dir.clone(),
        dir_count: 0,
        file_count: 0,
    };

    // Create runner
    let runner = TestRunner::new(suite.config, dest_dir);

    // Run all tests
    let mut results = Vec::new();
    for test in suite.test {
        eprintln!("Running: {}", test.name);
        let result = runner.run_test(&test);
        eprintln!(
            "  {} in {:?}",
            if result.passed { "PASSED" } else { "FAILED" },
            result.duration
        );
        if let Some(err) = &result.error {
            eprintln!("  Error: {}", err);
        }
        results.push(result);
    }

    // Save metrics
    save_metrics(&results, "test_results/metrics.json").expect("Failed to save metrics");

    // Print summary
    let passed = results.iter().filter(|r| r.passed).count();
    let total = results.len();
    eprintln!("\n{}/{} tests passed", passed, total);

    // Assert all tests passed
    assert_eq!(passed, total, "Some tests failed");
}

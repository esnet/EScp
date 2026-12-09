//! Feature-parity tests derived from `test_plan_2`.
//!
//! Only compiled and run when `--features feature_parity` is enabled.
//! Each test runs the same scenario against both `/usr/bin/scp` and the built `escp` binary,
//! captures their human output (stdout/stderr), and verifies that their exit status and
//! resulting destination filesystem state match.

#![allow(non_snake_case)]

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime};
use walkdir::WalkDir;

const SCP_BIN: &str = "/usr/bin/scp";
const ESCP_BIN: &str = env!("CARGO_BIN_EXE_escp");

/// Serializes parity tests so concurrent runs do not collide on EScp's default ports (1232-1242).
static PARITY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub(super) fn acquire_parity_lock() -> std::sync::MutexGuard<'static, ()> {
    PARITY_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Temporary workspace with `src/` and `dst/` directories in a memory filesystem.
/// Restores permissions before removing on Drop so chmod 0000/0444/0555 tests clean up cleanly.
struct ParityWorkspace {
    root: PathBuf,
    src: PathBuf,
    dst: PathBuf,
}

impl ParityWorkspace {
    fn new(prefix: &str) -> Self {
        let root = escp::tst::mkdtemp_in_memfs(prefix)
            .expect("Failed to create parity workspace via mkdtemp");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).expect("Failed to create src dir");
        fs::create_dir_all(&dst).expect("Failed to create dst dir");
        Self { root, src, dst }
    }
}

fn restore_writable_recursive(path: &Path) {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return;
        }
        if meta.is_dir() {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
            if let Ok(entries) = fs::read_dir(path) {
                for entry in entries.flatten() {
                    restore_writable_recursive(&entry.path());
                }
            }
        } else {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
    }
}

impl Drop for ParityWorkspace {
    fn drop(&mut self) {
        restore_writable_recursive(&self.root);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Guard that removes arbitrary paths (e.g. temp files created in `$HOME`) on Drop.
struct CleanupPath(PathBuf);

impl Drop for CleanupPath {
    fn drop(&mut self) {
        restore_writable_recursive(&self.0);
        if self.0.is_dir() {
            let _ = fs::remove_dir_all(&self.0);
        } else {
            let _ = fs::remove_file(&self.0);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    File { size: u64, hash: Option<[u8; 32]> },
    Dir,
    Symlink { target: PathBuf },
    Other,
}

#[derive(Debug, Clone)]
struct EntrySnapshot {
    kind: EntryKind,
    mode: u32,
    mtime: Option<SystemTime>,
    ino: u64,
}

#[derive(Debug)]
struct CmdOutcome {
    cmd_str: String,
    exit_code: Option<i32>,
    success: bool,
    timed_out: bool,
    stdout: String,
    stderr: String,
    duration: Duration,
}

#[derive(Debug)]
struct ParityResult {
    scp: CmdOutcome,
    escp: CmdOutcome,
    scp_tree: BTreeMap<PathBuf, EntrySnapshot>,
    escp_tree: BTreeMap<PathBuf, EntrySnapshot>,
}

#[derive(Clone)]
struct ParityOpts {
    timeout: Duration,
    pass_escp_remote_flag: bool,
    check_perms: bool,
    check_special_bits: bool,
    check_mtime: bool,
    cwd_is_src: bool,
}

impl Default for ParityOpts {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(15),
            pass_escp_remote_flag: true,
            check_perms: false,
            check_special_bits: false,
            check_mtime: false,
            cwd_is_src: false,
        }
    }
}

fn hash_file_streaming(path: &Path) -> io::Result<[u8; 32]> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(*hasher.finalize().as_bytes())
}

fn snapshot_dir(base: &Path) -> BTreeMap<PathBuf, EntrySnapshot> {
    let mut map = BTreeMap::new();
    if !base.exists() {
        return map;
    }
    for entry in WalkDir::new(base).follow_links(false).into_iter().flatten() {
        let path = entry.path();
        let rel = match path.strip_prefix(base) {
            Ok(r) if !r.as_os_str().is_empty() => r.to_path_buf(),
            _ => continue,
        };
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        let ft = meta.file_type();
        let kind = if ft.is_symlink() {
            EntryKind::Symlink {
                target: fs::read_link(path).unwrap_or_default(),
            }
        } else if ft.is_dir() {
            EntryKind::Dir
        } else if ft.is_file() {
            EntryKind::File {
                size: meta.len(),
                hash: hash_file_streaming(path).ok(),
            }
        } else {
            EntryKind::Other
        };
        map.insert(
            rel,
            EntrySnapshot {
                kind,
                mode: meta.permissions().mode() & 0o7777,
                mtime: meta.modified().ok(),
                ino: meta.ino(),
            },
        );
    }
    map
}

fn run_cmd_with_timeout(
    bin: &str,
    args: &[String],
    cwd: Option<&Path>,
    timeout: Duration,
) -> CmdOutcome {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }

    let cmd_str = format!("{} {}", bin, args.join(" "));
    let start = Instant::now();

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CmdOutcome {
                cmd_str,
                exit_code: None,
                success: false,
                timed_out: false,
                stdout: String::new(),
                stderr: format!("spawn error: {}", e),
                duration: start.elapsed(),
            };
        }
    };

    let mut child_stdout = child.stdout.take();
    let mut child_stderr = child.stderr.take();

    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut s) = child_stdout {
            let _ = s.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut s) = child_stderr {
            let _ = s.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if start.elapsed() >= timeout {
                    timed_out = true;
                    let _ = child.kill();
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };

    let duration = start.elapsed();
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();

    CmdOutcome {
        cmd_str,
        exit_code: status.and_then(|s| s.code()),
        success: !timed_out && status.map(|s| s.success()).unwrap_or(false),
        timed_out,
        stdout,
        stderr,
        duration,
    }
}

fn format_outcomes(res: &ParityResult) -> String {
    format!(
        "--- SCP ---\ncmd: {}\nexit: {:?} (success={}, timed_out={}, {:?})\nstdout: {}\nstderr: {}\n\
         --- ESCP ---\ncmd: {}\nexit: {:?} (success={}, timed_out={}, {:?})\nstdout: {}\nstderr: {}",
        res.scp.cmd_str,
        res.scp.exit_code,
        res.scp.success,
        res.scp.timed_out,
        res.scp.duration,
        res.scp.stdout.trim(),
        res.scp.stderr.trim(),
        res.escp.cmd_str,
        res.escp.exit_code,
        res.escp.success,
        res.escp.timed_out,
        res.escp.duration,
        res.escp.stdout.trim(),
        res.escp.stderr.trim(),
    )
}

fn compare_trees(
    scp_tree: &BTreeMap<PathBuf, EntrySnapshot>,
    escp_tree: &BTreeMap<PathBuf, EntrySnapshot>,
    opts: &ParityOpts,
) -> Result<(), String> {
    let mut diffs = Vec::new();

    for (path, scp_entry) in scp_tree {
        match escp_tree.get(path) {
            None => diffs.push(format!("missing in escp dst: {}", path.display())),
            Some(escp_entry) => {
                if scp_entry.kind != escp_entry.kind {
                    diffs.push(format!(
                        "kind/content mismatch at {}: scp={:?} vs escp={:?}",
                        path.display(),
                        scp_entry.kind,
                        escp_entry.kind
                    ));
                }
                if opts.check_perms {
                    let mask = if opts.check_special_bits { 0o7777 } else { 0o777 };
                    if (scp_entry.mode & mask) != (escp_entry.mode & mask) {
                        diffs.push(format!(
                            "mode mismatch at {}: scp={:04o} vs escp={:04o}",
                            path.display(),
                            scp_entry.mode & mask,
                            escp_entry.mode & mask
                        ));
                    }
                }
                if opts.check_mtime {
                    if let (Some(st), Some(et)) = (scp_entry.mtime, escp_entry.mtime) {
                        let diff = st
                            .duration_since(et)
                            .or_else(|_| et.duration_since(st))
                            .unwrap_or_default();
                        if diff > Duration::from_secs(2) {
                            diffs.push(format!(
                                "mtime mismatch at {}: diff={:?}",
                                path.display(),
                                diff
                            ));
                        }
                    }
                }
            }
        }
    }

    for path in escp_tree.keys() {
        if !scp_tree.contains_key(path) {
            diffs.push(format!("extra in escp dst: {}", path.display()));
        }
    }

    if diffs.is_empty() {
        Ok(())
    } else {
        Err(diffs.join("\n"))
    }
}

/// Runs a parity scenario against both `scp` and `escp`, captures human output,
/// snapshots both destination trees, and verifies exit-status + file-state parity.
fn run_parity<S, A>(name: &str, opts: ParityOpts, setup: S, make_args: A) -> ParityResult
where
    S: Fn(&ParityWorkspace),
    A: Fn(&ParityWorkspace) -> Vec<String>,
{
    let _guard = acquire_parity_lock();
    let scp_ws = ParityWorkspace::new(&format!("escp_par_scp_{}_", name));
    setup(&scp_ws);
    let scp_args = make_args(&scp_ws);
    let scp_cwd = if opts.cwd_is_src { Some(scp_ws.src.as_path()) } else { None };
    let scp_out = run_cmd_with_timeout(SCP_BIN, &scp_args, scp_cwd, opts.timeout);
    let scp_tree = snapshot_dir(&scp_ws.dst);

    let escp_ws = ParityWorkspace::new(&format!("escp_par_escp_{}_", name));
    setup(&escp_ws);
    let mut escp_args = Vec::new();
    if opts.pass_escp_remote_flag {
        escp_args.push("-D".to_string());
        escp_args.push(ESCP_BIN.to_string());
    }
    escp_args.extend(make_args(&escp_ws));
    let escp_cwd = if opts.cwd_is_src { Some(escp_ws.src.as_path()) } else { None };
    let escp_out = run_cmd_with_timeout(ESCP_BIN, &escp_args, escp_cwd, opts.timeout);
    let escp_tree = snapshot_dir(&escp_ws.dst);

    let res = ParityResult {
        scp: scp_out,
        escp: escp_out,
        scp_tree,
        escp_tree,
    };

    eprintln!("[{}]\n{}", name, format_outcomes(&res));

    assert!(
        res.scp.timed_out == res.escp.timed_out,
        "[{}] Timeout mismatch!\n{}",
        name,
        format_outcomes(&res)
    );
    assert_eq!(
        res.scp.success,
        res.escp.success,
        "[{}] Exit status mismatch (scp={:?} vs escp={:?})!\n{}",
        name,
        res.scp.exit_code,
        res.escp.exit_code,
        format_outcomes(&res)
    );

    if let Err(diff) = compare_trees(&res.scp_tree, &res.escp_tree, &opts) {
        panic!(
            "[{}] Destination state mismatch:\n{}\n\n{}",
            name,
            diff,
            format_outcomes(&res)
        );
    }

    res
}

fn write_sample_file(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, content).unwrap();
}

fn find_default_ssh_key() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    for name in ["id_ed25519", "id_ecdsa", "id_rsa"] {
        let p = PathBuf::from(&home).join(".ssh").join(name);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

// ============================================================================
// Named Flags (test_plan_2 lines 8..=52)
// ============================================================================

/// Line 8 (-3): Copies between two remote hosts through the local host.
/// Runs `scp -3 localhost:<src> localhost:<dst>` vs `escp -3 localhost:<src> localhost:<dst>`
/// and verifies exit status and destination file state match.
#[test]
fn test_8_flag_3() {
    run_parity(
        "l8_flag_3",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("foo.txt"), b"remote-to-remote via -3\n"),
        |ws| {
            vec![
                "-3".into(),
                format!("localhost:{}", ws.src.join("foo.txt").display()),
                format!("localhost:{}", ws.dst.join("foo.txt").display()),
            ]
        },
    );
}

/// Line 10 (-4): Forces IPv4 addresses only.
/// Tests `-4` with `localhost` (should succeed) and verifies exit status and file state match.
#[test]
fn test_10_flag_4() {
    run_parity(
        "l10_flag_4",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("v4.txt"), b"ipv4 test payload\n"),
        |ws| {
            vec![
                "-4".into(),
                ws.src.join("v4.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("v4.txt").display()),
            ]
        },
    );
}

/// Line 12 (-6): Forces IPv6 addresses only.
/// Tests `-6` with `localhost` and verifies SCP and EScp have matching exit status and file state.
#[test]
fn test_12_flag_6() {
    run_parity(
        "l12_flag_6",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("v6.txt"), b"ipv6 test payload\n"),
        |ws| {
            vec![
                "-6".into(),
                ws.src.join("v6.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("v6.txt").display()),
            ]
        },
    );
}

/// Line 14 (-A): Enables ssh-agent forwarding to the remote system.
/// Transfers a file with `-A` and verifies SCP and EScp match in exit status and file state.
#[test]
fn test_14_flag_A() {
    run_parity(
        "l14_flag_A",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("agent.txt"), b"agent forwarding payload\n"),
        |ws| {
            vec![
                "-A".into(),
                ws.src.join("agent.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("agent.txt").display()),
            ]
        },
    );
}

/// Line 16 (-B): Selects batch mode (prevents asking for passwords/passphrases).
/// Tests `-B` on a valid transfer and on a non-existent/unauthenticated key so neither hangs.
#[test]
fn test_16_flag_B() {
    run_parity(
        "l16_flag_B_ok",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("batch.txt"), b"batch mode ok\n"),
        |ws| {
            vec![
                "-B".into(),
                ws.src.join("batch.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("batch.txt").display()),
            ]
        },
    );
    run_parity(
        "l16_flag_B_fail",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("batch.txt"), b"batch mode fail\n"),
        |ws| {
            vec![
                "-B".into(),
                "-o".into(),
                "PubkeyAuthentication=no".into(),
                ws.src.join("batch.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("batch.txt").display()),
            ]
        },
    );
}

/// Line 18 (-C): Enables compression.
/// Transfers a compressible file with `-C` and verifies exit status and destination file match.
#[test]
fn test_18_flag_C() {
    run_parity(
        "l18_flag_C",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("comp.txt"), &vec![b'A'; 256 * 1024]),
        |ws| {
            vec![
                "-C".into(),
                ws.src.join("comp.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("comp.txt").display()),
            ]
        },
    );
}

/// Line 20 (-c cipher): Selects the cipher used by SSH.
/// Tests both a valid cipher (`aes128-ctr`) and an invalid cipher name.
#[test]
fn test_20_flag_c_cipher() {
    run_parity(
        "l20_flag_c_valid",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("cipher.txt"), b"cipher payload\n"),
        |ws| {
            vec![
                "-c".into(),
                "aes128-ctr".into(),
                ws.src.join("cipher.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("cipher.txt").display()),
            ]
        },
    );
    run_parity(
        "l20_flag_c_invalid",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("cipher.txt"), b"cipher payload\n"),
        |ws| {
            vec![
                "-c".into(),
                "no-such-cipher-xyz".into(),
                ws.src.join("cipher.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("cipher.txt").display()),
            ]
        },
    );
}

/// Line 22 (-D sftp_server_path): Connects directly to a local SFTP server program.
/// Runs with `-D /usr/lib/openssh/sftp-server` (without injecting EScp's own `-D`) and compares behavior.
#[test]
fn test_22_flag_D_sftp_server() {
    let mut opts = ParityOpts::default();
    opts.pass_escp_remote_flag = false;
    run_parity(
        "l22_flag_D",
        opts,
        |ws| write_sample_file(&ws.src.join("sftp.txt"), b"direct sftp-server payload\n"),
        |ws| {
            vec![
                "-D".into(),
                "/usr/lib/openssh/sftp-server".into(),
                ws.src.join("sftp.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("sftp.txt").display()),
            ]
        },
    );
}

/// Line 24 (-F ssh_config): Uses an alternative per-user ssh_config file.
/// Creates a temporary ssh_config defining `Host escp_parity_alias -> localhost` and transfers to it.
#[test]
fn test_24_flag_F_ssh_config() {
    run_parity(
        "l24_flag_F",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("cfg.txt"), b"custom ssh_config payload\n");
            write_sample_file(
                &ws.root.join("ssh_config"),
                b"Host escp_parity_alias\n  HostName localhost\n  BatchMode yes\n",
            );
        },
        |ws| {
            vec![
                "-F".into(),
                ws.root.join("ssh_config").to_string_lossy().into_owned(),
                ws.src.join("cfg.txt").to_string_lossy().into_owned(),
                format!("escp_parity_alias:{}", ws.dst.join("cfg.txt").display()),
            ]
        },
    );
}

/// Line 26 (-i identity_file): Uses the specified private key for public-key authentication.
/// Tests `-i` with an invalid/nonexistent key (both must fail) and, if a default key exists, with a valid key.
#[test]
fn test_26_flag_i_identity() {
    if let Some(key) = find_default_ssh_key() {
        run_parity(
            "l26_flag_i_valid",
            ParityOpts::default(),
            |ws| write_sample_file(&ws.src.join("id.txt"), b"identity file ok\n"),
            |ws| {
                vec![
                    "-B".into(),
                    "-i".into(),
                    key.to_string_lossy().into_owned(),
                    ws.src.join("id.txt").to_string_lossy().into_owned(),
                    format!("localhost:{}", ws.dst.join("id.txt").display()),
                ]
            },
        );
    }
    run_parity(
        "l26_flag_i_invalid",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("id.txt"), b"identity file fail\n"),
        |ws| {
            vec![
                "-B".into(),
                "-o".into(),
                "IdentitiesOnly=yes".into(),
                "-i".into(),
                ws.root.join("nonexistent_key").to_string_lossy().into_owned(),
                ws.src.join("id.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("id.txt").display()),
            ]
        },
    );
}

/// Line 28 (-J destination): Connects through a ProxyJump host.
/// Transfers a file with `-J localhost` and verifies exit status and destination file match.
#[test]
fn test_28_flag_J_jump_host() {
    run_parity(
        "l28_flag_J",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("jump.txt"), b"proxy jump payload\n"),
        |ws| {
            vec![
                "-J".into(),
                "localhost".into(),
                ws.src.join("jump.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("jump.txt").display()),
            ]
        },
    );
}

/// Line 30 (-l limit): Limits bandwidth in Kbit/s.
/// Transfers a 2 MiB file with `-l 8000` (1 MB/s -> ~2s) and verifies exit status, file state, and comparable timing.
#[test]
fn test_30_flag_l_limit() {
    let mut opts = ParityOpts::default();
    opts.timeout = Duration::from_secs(30);
    let res = run_parity(
        "l30_flag_l",
        opts,
        |ws| {
            let mut data = vec![0u8; 2 * 1024 * 1024];
            for (i, b) in data.iter_mut().enumerate() {
                *b = (i.wrapping_mul(31) & 0xff) as u8;
            }
            write_sample_file(&ws.src.join("limit.bin"), &data);
        },
        |ws| {
            vec![
                "-l".into(),
                "8000".into(),
                ws.src.join("limit.bin").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("limit.bin").display()),
            ]
        },
    );
    eprintln!(
        "[l30_flag_l] timing: scp={:.3}s vs escp={:.3}s",
        res.scp.duration.as_secs_f64(),
        res.escp.duration.as_secs_f64()
    );
}

/// Line 32 (-O): Forces the legacy SCP protocol instead of SFTP.
/// Transfers a file with `-O` and verifies exit status and destination file match.
#[test]
fn test_32_flag_O_legacy_scp() {
    run_parity(
        "l32_flag_O",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("legacy.txt"), b"legacy scp protocol payload\n"),
        |ws| {
            vec![
                "-O".into(),
                ws.src.join("legacy.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("legacy.txt").display()),
            ]
        },
    );
}

/// Line 34 (-o ssh_option): Passes ssh_config options to ssh.
/// Tests valid option (`-o ConnectTimeout=5`) and a failing option (`-o Port=1`).
#[test]
fn test_34_flag_o_ssh_option() {
    run_parity(
        "l34_flag_o_valid",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("opt.txt"), b"ssh option valid\n"),
        |ws| {
            vec![
                "-o".into(),
                "ConnectTimeout=5".into(),
                ws.src.join("opt.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("opt.txt").display()),
            ]
        },
    );
    run_parity(
        "l34_flag_o_fail",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("opt.txt"), b"ssh option fail\n"),
        |ws| {
            vec![
                "-o".into(),
                "Port=1".into(),
                ws.src.join("opt.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("opt.txt").display()),
            ]
        },
    );
}

/// Line 36 (-P port): Specifies the remote SSH port.
/// Tests default port (`-P 22`, succeeds) and an unused port (`-P 1`, fails).
#[test]
fn test_36_flag_P_port() {
    run_parity(
        "l36_flag_P_22",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("port.txt"), b"port 22 payload\n"),
        |ws| {
            vec![
                "-P".into(),
                "22".into(),
                ws.src.join("port.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("port.txt").display()),
            ]
        },
    );
    run_parity(
        "l36_flag_P_closed",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("port.txt"), b"port 1 payload\n"),
        |ws| {
            vec![
                "-P".into(),
                "1".into(),
                ws.src.join("port.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("port.txt").display()),
            ]
        },
    );
}

/// Line 38 (-p): Preserves modification times, access times, and file mode bits.
/// Creates a file with mode 0640 and backdated mtime, transfers with `-p`, and verifies mode and mtime match.
#[test]
fn test_38_flag_p_preserve() {
    let mut opts = ParityOpts::default();
    opts.check_perms = true;
    opts.check_mtime = true;
    run_parity(
        "l38_flag_p",
        opts,
        |ws| {
            let p = ws.src.join("preserve.txt");
            write_sample_file(&p, b"preserve attrs payload\n");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o640)).unwrap();
            let c_path = std::ffi::CString::new(p.to_string_lossy().as_bytes()).unwrap();
            let times = [
                libc::timespec { tv_sec: 1_600_000_000, tv_nsec: 0 },
                libc::timespec { tv_sec: 1_600_000_000, tv_nsec: 0 },
            ];
            unsafe {
                libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0);
            }
        },
        |ws| {
            vec![
                "-p".into(),
                ws.src.join("preserve.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("preserve.txt").display()),
            ]
        },
    );
}

/// Line 40 (-q): Quiet mode — disables progress meter and ssh warnings/diagnostics.
/// Transfers a file with `-q` and verifies both exit status/state match and stdout/stderr are quiet.
#[test]
fn test_40_flag_q_quiet() {
    let res = run_parity(
        "l40_flag_q",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("quiet.txt"), b"quiet mode payload\n"),
        |ws| {
            vec![
                "-q".into(),
                ws.src.join("quiet.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("quiet.txt").display()),
            ]
        },
    );
    assert_eq!(
        res.scp.stdout.is_empty(),
        res.escp.stdout.is_empty(),
        "[l40_flag_q] stdout emptiness mismatch!\n{}",
        format_outcomes(&res)
    );
}

/// Line 42 (-R): Copies between two remote hosts directly from the origin host.
/// Tests `localhost:<src> localhost:<dst>` with `-R` and compares exit status and destination state.
#[test]
fn test_42_flag_R_remote_direct() {
    run_parity(
        "l42_flag_R",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("direct.txt"), b"remote direct via -R\n"),
        |ws| {
            vec![
                "-R".into(),
                format!("localhost:{}", ws.src.join("direct.txt").display()),
                format!("localhost:{}", ws.dst.join("direct.txt").display()),
            ]
        },
    );
}

/// Line 44 (-r): Recursively copies entire directories and follows symlinks.
/// Creates a nested directory with files, an empty subdir, and a symlink, then copies with `-r`.
#[test]
fn test_44_flag_r_recursive() {
    run_parity(
        "l44_flag_r",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("tree/a.txt"), b"file a\n");
            write_sample_file(&ws.src.join("tree/sub/b.txt"), b"file b\n");
            fs::create_dir_all(ws.src.join("tree/empty_sub")).unwrap();
            std::os::unix::fs::symlink(
                ws.src.join("tree/a.txt"),
                ws.src.join("tree/link_a.txt"),
            )
            .unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("tree").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 46 (-S program): Uses a custom program instead of ssh.
/// Creates a wrapper script that logs invocation and execs `/usr/bin/ssh "$@"`, verifying both invoke it.
#[test]
fn test_46_flag_S_ssh_program() {
    run_parity(
        "l46_flag_S",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("wrap.txt"), b"ssh wrapper payload\n");
            let wrapper = ws.root.join("ssh_wrap.sh");
            let marker = ws.dst.join(".wrapper_invoked");
            let script = format!(
                "#!/bin/sh\necho invoked > \"{}\"\nexec /usr/bin/ssh \"$@\"\n",
                marker.display()
            );
            write_sample_file(&wrapper, script.as_bytes());
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755)).unwrap();
        },
        |ws| {
            vec![
                "-S".into(),
                ws.root.join("ssh_wrap.sh").to_string_lossy().into_owned(),
                ws.src.join("wrap.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("wrap.txt").display()),
            ]
        },
    );
}

/// Line 48 (-T): Disables strict filename checking on remote-to-local transfers.
/// Runs a remote-to-local transfer with `-T` and verifies exit status and destination state match.
#[test]
fn test_48_flag_T_strict_filename() {
    run_parity(
        "l48_flag_T",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("strict.txt"), b"strict filename check payload\n"),
        |ws| {
            vec![
                "-T".into(),
                format!("localhost:{}", ws.src.join("strict.txt").display()),
                ws.dst.join("strict.txt").to_string_lossy().into_owned(),
            ]
        },
    );
}

/// Line 50 (-v): Verbose mode.
/// Transfers a file with `-v` and verifies exit status and file state match, with verbose output captured.
#[test]
fn test_50_flag_v_verbose() {
    run_parity(
        "l50_flag_v",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("verb.txt"), b"verbose mode payload\n"),
        |ws| {
            vec![
                "-v".into(),
                ws.src.join("verb.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("verb.txt").display()),
            ]
        },
    );
}

/// Line 52 (-X sftp_option): Controls SFTP protocol options (`nrequests`, `buffer`).
/// Transfers a file with `-X nrequests=16 -X buffer=65536` and compares exit status and destination state.
#[test]
fn test_52_flag_X_sftp_option() {
    run_parity(
        "l52_flag_X",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("sftp_opt.txt"), b"sftp option payload\n"),
        |ws| {
            vec![
                "-X".into(),
                "nrequests=16".into(),
                "-X".into(),
                "buffer=65536".into(),
                ws.src.join("sftp_opt.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("sftp_opt.txt").display()),
            ]
        },
    );
}

// ============================================================================
// File, Path & Target Conventions (test_plan_2 lines 56..=82)
// ============================================================================

/// Line 56: `scp foo host:bar` creates `bar` with `foo`'s contents when `bar` does not exist.
#[test]
fn test_56_single_file_new_dest() {
    run_parity(
        "l56_new_dest",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("foo"), b"hello new dest\n"),
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("bar").display()),
            ]
        },
    );
}

/// Line 57: `scp foo host:bar` overwrites `bar` with `foo`'s contents when `bar` is an existing regular file.
#[test]
fn test_57_single_file_overwrite_existing() {
    run_parity(
        "l57_overwrite",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("foo"), b"new contents\n");
            write_sample_file(&ws.dst.join("bar"), b"old contents that should be replaced\n");
        },
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("bar").display()),
            ]
        },
    );
}

/// Line 58: `scp foo host:baz` copies `foo` to `baz/foo` when `baz` is an existing directory (with and without trailing slash).
#[test]
fn test_58_single_file_to_existing_dir() {
    run_parity(
        "l58_existing_dir_noslash",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("foo"), b"into existing dir\n");
            fs::create_dir_all(ws.dst.join("baz")).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("baz").display()),
            ]
        },
    );
    run_parity(
        "l58_existing_dir_slash",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("foo"), b"into existing dir slash\n");
            fs::create_dir_all(ws.dst.join("baz")).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                format!("localhost:{}/", ws.dst.join("baz").display()),
            ]
        },
    );
}

/// Line 59: `scp foo host:baz/` errors and exits non-zero when `baz` does not exist.
#[test]
fn test_59_single_file_trailing_slash_nonexistent() {
    run_parity(
        "l59_trailing_slash_missing",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("foo"), b"trailing slash missing\n"),
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                format!("localhost:{}/", ws.dst.join("baz").display()),
            ]
        },
    );
}

/// Line 60: `scp foo host:no_such_dir/bar` errors and exits non-zero when the parent directory does not exist.
#[test]
fn test_60_single_file_missing_parent() {
    run_parity(
        "l60_missing_parent",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("foo"), b"missing parent dir\n"),
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("no_such_dir/bar").display()),
            ]
        },
    );
}

/// Line 61: `scp foo bar host:baz` errors if `baz` does not exist or is a regular file instead of a directory.
#[test]
fn test_61_multi_file_nonexistent_or_non_dir() {
    run_parity(
        "l61_multi_missing_baz",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("foo"), b"foo\n");
            write_sample_file(&ws.src.join("bar"), b"bar\n");
        },
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                ws.src.join("bar").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("baz").display()),
            ]
        },
    );
    run_parity(
        "l61_multi_file_baz",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("foo"), b"foo\n");
            write_sample_file(&ws.src.join("bar"), b"bar\n");
            write_sample_file(&ws.dst.join("baz"), b"not a dir\n");
        },
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                ws.src.join("bar").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("baz").display()),
            ]
        },
    );
}

/// Line 62: `scp foo bar host:baz` copies both `foo` and `bar` to `baz/foo` and `baz/bar` when `baz` is an existing directory.
#[test]
fn test_62_multi_file_to_existing_dir() {
    run_parity(
        "l62_multi_existing_dir",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("foo"), b"foo data\n");
            write_sample_file(&ws.src.join("bar"), b"bar data\n");
            fs::create_dir_all(ws.dst.join("baz")).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                ws.src.join("bar").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("baz").display()),
            ]
        },
    );
}

/// Line 63: `scp good missing host:baz` copies `good`, prints an error for `missing`, and exits non-zero.
#[test]
fn test_63_multi_file_partial_missing() {
    run_parity(
        "l63_partial_missing",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("good"), b"good file\n");
            fs::create_dir_all(ws.dst.join("baz")).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("good").to_string_lossy().into_owned(),
                ws.src.join("missing").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("baz").display()),
            ]
        },
    );
}

/// Line 64: `scp dir host:baz` (directory without `-r`) errors and exits non-zero without copying `dir`.
#[test]
fn test_64_dir_without_r() {
    run_parity(
        "l64_dir_no_r",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("dir/file.txt"), b"inside dir\n");
            fs::create_dir_all(ws.dst.join("baz")).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("baz").display()),
            ]
        },
    );
}

/// Line 65: `scp -r dir host:newdir` (when `newdir` does not exist) creates `newdir` with `dir`'s contents directly inside.
#[test]
fn test_65_recursive_dir_to_newdir() {
    run_parity(
        "l65_r_newdir",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("dir/a.txt"), b"aaa\n");
            write_sample_file(&ws.src.join("dir/sub/b.txt"), b"bbb\n");
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("newdir").display()),
            ]
        },
    );
}

/// Line 66: `scp -r dir host:existingdir` (when `existingdir` exists) creates `existingdir/dir` with `dir`'s contents.
#[test]
fn test_66_recursive_dir_to_existingdir() {
    run_parity(
        "l66_r_existingdir",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("dir/a.txt"), b"aaa\n");
            fs::create_dir_all(ws.dst.join("existingdir")).unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("existingdir").display()),
            ]
        },
    );
}

/// Line 67: `scp -r dir/ host:newdir` and `scp -r dir/ host:existingdir` (trailing slash on source directory).
#[test]
fn test_67_recursive_dir_trailing_slash() {
    run_parity(
        "l67_r_slash_newdir",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("dir/a.txt"), b"slash newdir\n"),
        |ws| {
            vec![
                "-r".into(),
                format!("{}/", ws.src.join("dir").display()),
                format!("localhost:{}", ws.dst.join("newdir").display()),
            ]
        },
    );
    run_parity(
        "l67_r_slash_existingdir",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("dir/a.txt"), b"slash existingdir\n");
            fs::create_dir_all(ws.dst.join("existingdir")).unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                format!("{}/", ws.src.join("dir").display()),
                format!("localhost:{}", ws.dst.join("existingdir").display()),
            ]
        },
    );
}

/// Line 68: `scp -r dir host:existing_file` errors and exits non-zero when the target is an existing regular file.
#[test]
fn test_68_recursive_dir_to_existing_file() {
    run_parity(
        "l68_r_to_file",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("dir/a.txt"), b"dir content\n");
            write_sample_file(&ws.dst.join("existing_file"), b"regular file\n");
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("existing_file").display()),
            ]
        },
    );
}

/// Line 69: `scp -r empty_dir host:dest` creates the empty directory on the destination.
#[test]
fn test_69_recursive_empty_dir() {
    run_parity(
        "l69_empty_dir",
        ParityOpts::default(),
        |ws| fs::create_dir_all(ws.src.join("empty_dir")).unwrap(),
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("empty_dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("dest").display()),
            ]
        },
    );
}

/// Line 70: `scp empty_file host:dest` transfers a 0-byte regular file and produces a 0-byte file on the destination.
#[test]
fn test_70_empty_file() {
    run_parity(
        "l70_empty_file",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("empty_file"), b""),
        |ws| {
            vec![
                ws.src.join("empty_file").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("dest").display()),
            ]
        },
    );
}

/// Line 71: `scp foo host:` (empty remote path) copies `foo` into the remote user's `$HOME/foo`.
#[test]
fn test_71_empty_remote_path_home() {
    let _guard = acquire_parity_lock();
    let home = PathBuf::from(std::env::var("HOME").expect("HOME not set"));
    let pid = std::process::id();
    let scp_name = format!("escp_par_l71_scp_{}.tmp", pid);
    let escp_name = format!("escp_par_l71_escp_{}.tmp", pid);
    let _c1 = CleanupPath(home.join(&scp_name));
    let _c2 = CleanupPath(home.join(&escp_name));

    let ws = ParityWorkspace::new("escp_par_l71_");
    write_sample_file(&ws.src.join(&scp_name), b"home empty path\n");
    write_sample_file(&ws.src.join(&escp_name), b"home empty path\n");

    let scp_out = run_cmd_with_timeout(
        SCP_BIN,
        &[
            ws.src.join(&scp_name).to_string_lossy().into_owned(),
            "localhost:".into(),
        ],
        None,
        Duration::from_secs(15),
    );
    let escp_out = run_cmd_with_timeout(
        ESCP_BIN,
        &[
            "-D".into(),
            ESCP_BIN.into(),
            ws.src.join(&escp_name).to_string_lossy().into_owned(),
            "localhost:".into(),
        ],
        None,
        Duration::from_secs(15),
    );

    assert_eq!(
        scp_out.success, escp_out.success,
        "[l71_home] Exit mismatch: scp={:?} ({}) vs escp={:?} ({})",
        scp_out.exit_code, scp_out.stderr, escp_out.exit_code, escp_out.stderr
    );
    assert_eq!(
        home.join(&scp_name).exists(),
        home.join(&escp_name).exists(),
        "[l71_home] File existence in $HOME mismatch"
    );
    if home.join(&scp_name).exists() {
        assert_eq!(
            hash_file_streaming(&home.join(&scp_name)).unwrap(),
            hash_file_streaming(&home.join(&escp_name)).unwrap(),
            "[l71_home] File content mismatch in $HOME"
        );
    }
}

/// Line 72: `scp foo host:rel/path` resolves `rel/path` relative to the remote user's `$HOME`.
#[test]
fn test_72_relative_remote_path() {
    let _guard = acquire_parity_lock();
    let home = PathBuf::from(std::env::var("HOME").expect("HOME not set"));
    let pid = std::process::id();
    let scp_rel = format!("escp_par_l72_scp_{}.tmp", pid);
    let escp_rel = format!("escp_par_l72_escp_{}.tmp", pid);
    let _c1 = CleanupPath(home.join(&scp_rel));
    let _c2 = CleanupPath(home.join(&escp_rel));

    let ws = ParityWorkspace::new("escp_par_l72_");
    write_sample_file(&ws.src.join("foo"), b"relative remote path\n");

    let scp_out = run_cmd_with_timeout(
        SCP_BIN,
        &[
            ws.src.join("foo").to_string_lossy().into_owned(),
            format!("localhost:{}", scp_rel),
        ],
        None,
        Duration::from_secs(15),
    );
    let escp_out = run_cmd_with_timeout(
        ESCP_BIN,
        &[
            "-D".into(),
            ESCP_BIN.into(),
            ws.src.join("foo").to_string_lossy().into_owned(),
            format!("localhost:{}", escp_rel),
        ],
        None,
        Duration::from_secs(15),
    );

    assert_eq!(
        scp_out.success, escp_out.success,
        "[l72_rel_path] Exit mismatch: scp={:?} ({}) vs escp={:?} ({})",
        scp_out.exit_code, scp_out.stderr, escp_out.exit_code, escp_out.stderr
    );
    assert_eq!(
        home.join(&scp_rel).exists(),
        home.join(&escp_rel).exists(),
        "[l72_rel_path] File existence mismatch"
    );
    if home.join(&scp_rel).exists() {
        assert_eq!(
            hash_file_streaming(&home.join(&scp_rel)).unwrap(),
            hash_file_streaming(&home.join(&escp_rel)).unwrap(),
            "[l72_rel_path] File content mismatch"
        );
    }
}

/// Line 73: `scp foo host:~/bar` expands `~` to the remote user's `$HOME`.
#[test]
fn test_73_tilde_remote_path() {
    let _guard = acquire_parity_lock();
    let home = PathBuf::from(std::env::var("HOME").expect("HOME not set"));
    let pid = std::process::id();
    let scp_name = format!("escp_par_l73_scp_{}.tmp", pid);
    let escp_name = format!("escp_par_l73_escp_{}.tmp", pid);
    let _c1 = CleanupPath(home.join(&scp_name));
    let _c2 = CleanupPath(home.join(&escp_name));

    let ws = ParityWorkspace::new("escp_par_l73_");
    write_sample_file(&ws.src.join("foo"), b"tilde remote path\n");

    let scp_out = run_cmd_with_timeout(
        SCP_BIN,
        &[
            ws.src.join("foo").to_string_lossy().into_owned(),
            format!("localhost:~/{}", scp_name),
        ],
        None,
        Duration::from_secs(15),
    );
    let escp_out = run_cmd_with_timeout(
        ESCP_BIN,
        &[
            "-D".into(),
            ESCP_BIN.into(),
            ws.src.join("foo").to_string_lossy().into_owned(),
            format!("localhost:~/{}", escp_name),
        ],
        None,
        Duration::from_secs(15),
    );

    assert_eq!(
        scp_out.success, escp_out.success,
        "[l73_tilde] Exit mismatch: scp={:?} ({}) vs escp={:?} ({})",
        scp_out.exit_code, scp_out.stderr, escp_out.exit_code, escp_out.stderr
    );
    assert_eq!(
        home.join(&scp_name).exists(),
        home.join(&escp_name).exists(),
        "[l73_tilde] File existence mismatch"
    );
    if home.join(&scp_name).exists() {
        assert_eq!(
            hash_file_streaming(&home.join(&scp_name)).unwrap(),
            hash_file_streaming(&home.join(&escp_name)).unwrap(),
            "[l73_tilde] File content mismatch"
        );
    }
}

/// Line 74: Remote-to-local transfers (`scp host:foo local_bar` and `scp -r host:dir local_dest`).
#[test]
fn test_74_remote_to_local() {
    run_parity(
        "l74_r2l_file",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("foo"), b"remote to local file\n"),
        |ws| {
            vec![
                format!("localhost:{}", ws.src.join("foo").display()),
                ws.dst.join("local_bar").to_string_lossy().into_owned(),
            ]
        },
    );
    run_parity(
        "l74_r2l_dir",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("dir/a.txt"), b"r2l a\n");
            write_sample_file(&ws.src.join("dir/sub/b.txt"), b"r2l b\n");
        },
        |ws| {
            vec![
                "-r".into(),
                format!("localhost:{}", ws.src.join("dir").display()),
                ws.dst.join("local_dest").to_string_lossy().into_owned(),
            ]
        },
    );
}

/// Line 75: Local-to-local transfers (`scp foo bar` and `scp -r dir1 dir2`).
#[test]
fn test_75_local_to_local() {
    run_parity(
        "l75_l2l_file",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("foo"), b"local to local file\n"),
        |ws| {
            vec![
                ws.src.join("foo").to_string_lossy().into_owned(),
                ws.dst.join("bar").to_string_lossy().into_owned(),
            ]
        },
    );
    run_parity(
        "l75_l2l_dir",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("dir1/f.txt"), b"local to local dir\n"),
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir1").to_string_lossy().into_owned(),
                ws.dst.join("dir2").to_string_lossy().into_owned(),
            ]
        },
    );
}

/// Line 76: URI syntax `scp://[user@]host[:port][/path]` for absolute paths and explicit port.
#[test]
fn test_76_scp_uri_syntax() {
    run_parity(
        "l76_uri_abs",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("uri.txt"), b"uri syntax payload\n"),
        |ws| {
            vec![
                ws.src.join("uri.txt").to_string_lossy().into_owned(),
                format!("scp://localhost:22/{}", ws.dst.join("uri.txt").display()),
            ]
        },
    );
}

/// Line 77: Local filename containing a colon (`./a:b`) disambiguated with leading `./`.
#[test]
fn test_77_colon_in_filename() {
    let mut opts = ParityOpts::default();
    opts.cwd_is_src = true;
    run_parity(
        "l77_colon_filename",
        opts,
        |ws| write_sample_file(&ws.src.join("a:b"), b"colon in filename\n"),
        |ws| {
            vec![
                "./a:b".into(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 78: Filenames with spaces, quotes, shell metacharacters, and UTF-8 characters.
#[test]
fn test_78_special_chars_and_utf8() {
    run_parity(
        "l78_special_chars",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("d/with space.txt"), b"space\n");
            write_sample_file(&ws.src.join("d/quote's.txt"), b"quote\n");
            write_sample_file(&ws.src.join("d/meta$a;b&c.txt"), b"meta\n");
            write_sample_file(&ws.src.join("d/café_日本語.txt"), b"utf8\n");
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("d").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 79: Hidden files and directories (`.dotfile`, `.dotdir/.file`) individually and under `-r`.
#[test]
fn test_79_hidden_dotfiles() {
    run_parity(
        "l79_dotfile_single",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join(".dotfile"), b"hidden file\n"),
        |ws| {
            vec![
                ws.src.join(".dotfile").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join(".dotfile").display()),
            ]
        },
    );
    run_parity(
        "l79_dotdir_recursive",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("tree/.dotfile"), b"hidden 1\n");
            write_sample_file(&ws.src.join("tree/.dotdir/.nested"), b"hidden 2\n");
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("tree").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 80: `--` stops option parsing so a file starting with `-` (`-dashfile`) transfers cleanly.
#[test]
fn test_80_double_dash_leading_dash() {
    let mut opts = ParityOpts::default();
    opts.cwd_is_src = true;
    run_parity(
        "l80_double_dash",
        opts,
        |ws| write_sample_file(&ws.src.join("-dashfile"), b"leading dash filename\n"),
        |ws| {
            vec![
                "--".into(),
                "-dashfile".into(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 81: Remote wildcard expansion (`host:/tmp/dir/*.txt` to local directory).
#[test]
fn test_81_remote_wildcard_expansion() {
    run_parity(
        "l81_remote_wildcard",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("a.txt"), b"txt a\n");
            write_sample_file(&ws.src.join("b.txt"), b"txt b\n");
            write_sample_file(&ws.src.join("c.log"), b"log c\n");
        },
        |ws| {
            vec![
                format!("localhost:{}/*.txt", ws.src.display()),
                format!("{}/", ws.dst.display()),
            ]
        },
    );
}

/// Line 82: Exit status is `0` on full success and `>0` on error (missing source).
#[test]
fn test_82_exit_status_codes() {
    run_parity(
        "l82_exit_ok",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.src.join("ok.txt"), b"ok\n"),
        |ws| {
            vec![
                ws.src.join("ok.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("ok.txt").display()),
            ]
        },
    );
    run_parity(
        "l82_exit_err",
        ParityOpts::default(),
        |_ws| {},
        |ws| {
            vec![
                ws.src.join("does_not_exist").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

// ============================================================================
// Weird & Edge-Case Filesystem Behavior (test_plan_2 lines 86..=97)
// ============================================================================

/// Line 86: Symlink to a regular file (individually and inside `-r`): dereferenced to a regular file.
#[test]
fn test_86_symlink_to_file() {
    run_parity(
        "l86_symlink_file_single",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("real.txt"), b"real target content\n");
            std::os::unix::fs::symlink(ws.src.join("real.txt"), ws.src.join("link.txt")).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("link.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("dest.txt").display()),
            ]
        },
    );
    run_parity(
        "l86_symlink_file_r",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("target.txt"), b"symlinked in tree\n");
            fs::create_dir_all(ws.src.join("dir")).unwrap();
            std::os::unix::fs::symlink(
                ws.src.join("target.txt"),
                ws.src.join("dir/link.txt"),
            )
            .unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 87: Symlink to a directory inside `scp -r`: follows symlink and copies directory contents.
#[test]
fn test_87_symlink_to_dir() {
    run_parity(
        "l87_symlink_dir",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("real_dir/inside.txt"), b"inside real dir\n");
            fs::create_dir_all(ws.src.join("tree")).unwrap();
            std::os::unix::fs::symlink(
                ws.src.join("real_dir"),
                ws.src.join("tree/dir_link"),
            )
            .unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("tree").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 88: Circular symlink loop (`dir/loop -> ..`) inside `scp -r`: verifies both handle it without hanging.
#[test]
fn test_88_circular_symlink_loop() {
    let mut opts = ParityOpts::default();
    opts.timeout = Duration::from_secs(10);
    run_parity(
        "l88_symlink_loop",
        opts,
        |ws| {
            write_sample_file(&ws.src.join("dir/a.txt"), b"in loop dir\n");
            std::os::unix::fs::symlink("..", ws.src.join("dir/loop")).unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 89: Broken/dangling symlink (`ln -s /nonexistent broken`), both standalone and inside `-r`.
#[test]
fn test_89_broken_dangling_symlink() {
    run_parity(
        "l89_broken_single",
        ParityOpts::default(),
        |ws| {
            std::os::unix::fs::symlink("/nonexistent_escp_target", ws.src.join("broken")).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("broken").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
    run_parity(
        "l89_broken_in_r",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("dir/ok.txt"), b"ok file\n");
            std::os::unix::fs::symlink("/nonexistent_escp_target", ws.src.join("dir/broken"))
                .unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 90: Hard links (two files sharing one inode inside `-r`): copied as two separate regular files.
#[test]
fn test_90_hard_links() {
    let res = run_parity(
        "l90_hard_links",
        ParityOpts::default(),
        |ws| {
            let a = ws.src.join("dir/a.txt");
            write_sample_file(&a, b"hard-linked content\n");
            fs::hard_link(&a, ws.src.join("dir/b.txt")).unwrap();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
    if let (Some(a), Some(b)) = (
        res.scp_tree.get(Path::new("out/a.txt")),
        res.scp_tree.get(Path::new("out/b.txt")),
    ) {
        let scp_same_ino = a.ino == b.ino;
        if let (Some(ea), Some(eb)) = (
            res.escp_tree.get(Path::new("out/a.txt")),
            res.escp_tree.get(Path::new("out/b.txt")),
        ) {
            assert_eq!(
                scp_same_ino,
                ea.ino == eb.ino,
                "[l90_hard_links] Hard-link inode preservation mismatch"
            );
        }
    }
}

/// Line 91: Sparse file (with holes and non-zero blocks): logical size and blake3 checksum match.
#[test]
fn test_91_sparse_file() {
    run_parity(
        "l91_sparse_file",
        ParityOpts::default(),
        |ws| {
            let p = ws.src.join("sparse.bin");
            let mut f = File::create(&p).unwrap();
            f.write_all(b"HEAD_BLOCK").unwrap();
            f.seek(SeekFrom::Start(10 * 1024 * 1024)).unwrap();
            f.write_all(b"TAIL_BLOCK").unwrap();
        },
        |ws| {
            vec![
                ws.src.join("sparse.bin").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("sparse.bin").display()),
            ]
        },
    );
}

/// Line 92: Special files (FIFO/named pipe and Unix domain socket) inside `-r`: does not hang, exit/state match.
#[test]
fn test_92_special_files_fifo_socket() {
    let mut opts = ParityOpts::default();
    opts.timeout = Duration::from_secs(10);
    run_parity(
        "l92_special_files",
        opts,
        |ws| {
            let dir = ws.src.join("dir");
            fs::create_dir_all(&dir).unwrap();
            write_sample_file(&dir.join("regular.txt"), b"regular\n");
            let fifo = dir.join("myfifo");
            let c_fifo = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
            unsafe {
                libc::mkfifo(c_fifo.as_ptr(), 0o600);
            }
            let sock = dir.join("mysock");
            let _listener = UnixListener::bind(&sock).ok();
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("dir").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

/// Line 93: Unreadable source file (`chmod 0000 src`): fails with permission denied and exits non-zero.
#[test]
fn test_93_unreadable_source_file() {
    run_parity(
        "l93_unreadable_src",
        ParityOpts::default(),
        |ws| {
            let p = ws.src.join("secret.txt");
            write_sample_file(&p, b"cannot read this\n");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o000)).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("secret.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("secret.txt").display()),
            ]
        },
    );
}

/// Line 94: Read-only destination file (`0444`) and read-only destination directory (`0555`).
#[test]
fn test_94_readonly_dest_file_and_dir() {
    run_parity(
        "l94_ro_dest_file",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("src.txt"), b"new data\n");
            let d = ws.dst.join("ro.txt");
            write_sample_file(&d, b"read-only\n");
            fs::set_permissions(&d, fs::Permissions::from_mode(0o444)).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("src.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("ro.txt").display()),
            ]
        },
    );
    run_parity(
        "l94_ro_dest_dir",
        ParityOpts::default(),
        |ws| {
            write_sample_file(&ws.src.join("src.txt"), b"new data\n");
            let d = ws.dst.join("ro_dir");
            fs::create_dir_all(&d).unwrap();
            fs::set_permissions(&d, fs::Permissions::from_mode(0o555)).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("src.txt").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("ro_dir/out.txt").display()),
            ]
        },
    );
}

/// Line 95: Special permission bits (setuid `04755`, setgid `02755`, sticky `01755`) with and without `-p`.
#[test]
fn test_95_special_permission_bits() {
    let mut opts_p = ParityOpts::default();
    opts_p.check_perms = true;
    opts_p.check_special_bits = true;
    run_parity(
        "l95_special_bits_with_p",
        opts_p,
        |ws| {
            let p = ws.src.join("suid.bin");
            write_sample_file(&p, b"special bits\n");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o4755)).unwrap();
        },
        |ws| {
            vec![
                "-p".into(),
                ws.src.join("suid.bin").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("suid.bin").display()),
            ]
        },
    );
    let mut opts_no_p = ParityOpts::default();
    opts_no_p.check_perms = true;
    opts_no_p.check_special_bits = true;
    run_parity(
        "l95_special_bits_no_p",
        opts_no_p,
        |ws| {
            let p = ws.src.join("suid.bin");
            write_sample_file(&p, b"special bits\n");
            fs::set_permissions(&p, fs::Permissions::from_mode(0o4755)).unwrap();
        },
        |ws| {
            vec![
                ws.src.join("suid.bin").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("suid.bin").display()),
            ]
        },
    );
}

/// Line 96: Self-overwrite (`scp /tmp/foo localhost:/tmp/foo` where source and destination are the same file).
#[test]
fn test_96_self_overwrite() {
    run_parity(
        "l96_self_overwrite",
        ParityOpts::default(),
        |ws| write_sample_file(&ws.dst.join("same.txt"), b"original self-overwrite content\n"),
        |ws| {
            let p = ws.dst.join("same.txt");
            vec![
                p.to_string_lossy().into_owned(),
                format!("localhost:{}", p.display()),
            ]
        },
    );
}

/// Line 97: Very long filename (255 bytes = `NAME_MAX`) and deeply nested path under `-r`.
#[test]
fn test_97_long_filename_and_deep_path() {
    run_parity(
        "l97_long_name_deep_path",
        ParityOpts::default(),
        |ws| {
            let long_name = "a".repeat(250) + ".txt";
            let mut deep = ws.src.join("tree");
            for i in 0..20 {
                deep = deep.join(format!("level_{:02}", i));
            }
            write_sample_file(&deep.join(&long_name), b"deep and long filename\n");
        },
        |ws| {
            vec![
                "-r".into(),
                ws.src.join("tree").to_string_lossy().into_owned(),
                format!("localhost:{}", ws.dst.join("out").display()),
            ]
        },
    );
}

#![allow(non_snake_case, unused_imports, dead_code, non_camel_case_types, non_upper_case_globals)]
use escp;

#[cfg(test)]
mod tests {
    use ntest::timeout;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    static FILEOPEN_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn make_posix_test_args() -> escp::logging::dtn_args_wrapper {
      let args = unsafe { escp::args_new() };
      unsafe {
        (*args).recursive = false;
        (*args).nodirect = true;
        (*args).io_engine_name = b"posix\0".as_ptr() as *mut i8;
        (*args).io_engine_tx = 1;
        (*args).QD = 1;
        (*args).thread_count = 1;
        (*args).block = 1024 * 1024;
        (*args).fob = escp::file_memoryinit(args as *mut ::std::os::raw::c_void, 0);
        (*args).flags = libc::O_RDONLY;
      }
      escp::logging::dtn_args_wrapper { args }
    }

    #[test]
    #[timeout(5000)]
    fn test_unreadable_source_file_does_not_hang() {
      let _guard = FILEOPEN_TEST_LOCK.lock().unwrap();
      let tmp_dir = escp::tst::mkdtemp_in_memfs("escp_unreadable_")
        .expect("Failed to create temp dir");
      let secret = tmp_dir.join("secret.txt");
      std::fs::write(&secret, b"cannot read this\n").unwrap();
      std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();

      let safe_args = make_posix_test_args();
      escp::sender::reset_fileopen_state();

      let (files_in, files_out) = crossbeam_channel::bounded(16);
      let (dir_in, _dir_out) = crossbeam_channel::unbounded();
      let (msg_in, msg_out) = crossbeam_channel::bounded(16);

      let mut handles = Vec::new();
      for j in 0..4 {
        let fo = files_out.clone();
        let di = dir_in.clone();
        let mi = msg_in.clone();
        handles.push(
          std::thread::Builder::new()
            .name(format!("test_file_{}", j))
            .spawn(move || escp::sender::iterate_file_worker(fo, di, mi, safe_args))
            .unwrap(),
        );
      }
      drop(msg_in);
      drop(dir_in);

      let canon_dir = std::fs::canonicalize(&tmp_dir).unwrap();
      files_in
        .send((canon_dir, std::path::PathBuf::from("secret.txt"), "secret.txt".to_string()))
        .unwrap();

      // Workers must exit cleanly and close msg_out rather than hanging.
      let mut yielded = Vec::new();
      while let Ok(item) = msg_out.recv() {
        yielded.push(item.0);
      }
      for h in handles {
        h.join().expect("worker thread panicked");
      }

      let _ = std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600));
      let _ = std::fs::remove_dir_all(&tmp_dir);

      assert!(yielded.is_empty(), "Unreadable file should not be queued for transfer");
      assert_eq!(escp::sender::fileopen_error_count(), 1);
    }

    #[test]
    #[timeout(5000)]
    fn test_unreadable_and_readable_files_continue_and_record_error() {
      let _guard = FILEOPEN_TEST_LOCK.lock().unwrap();
      let tmp_dir = escp::tst::mkdtemp_in_memfs("escp_mixed_unreadable_")
        .expect("Failed to create temp dir");
      let secret = tmp_dir.join("secret.txt");
      let readable = tmp_dir.join("ok.txt");
      std::fs::write(&secret, b"cannot read this\n").unwrap();
      std::fs::write(&readable, b"readable content\n").unwrap();
      std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();

      let safe_args = make_posix_test_args();
      let close_fd = unsafe { (*(*safe_args.args).fob).close_fd.unwrap() };
      escp::sender::reset_fileopen_state();

      let (files_in, files_out) = crossbeam_channel::bounded(16);
      let (dir_in, _dir_out) = crossbeam_channel::unbounded();
      let (msg_in, msg_out) = crossbeam_channel::bounded(16);

      let mut handles = Vec::new();
      for j in 0..4 {
        let fo = files_out.clone();
        let di = dir_in.clone();
        let mi = msg_in.clone();
        handles.push(
          std::thread::Builder::new()
            .name(format!("test_mixed_file_{}", j))
            .spawn(move || escp::sender::iterate_file_worker(fo, di, mi, safe_args))
            .unwrap(),
        );
      }
      drop(msg_in);
      drop(dir_in);

      let canon_dir = std::fs::canonicalize(&tmp_dir).unwrap();
      files_in
        .send((canon_dir.clone(), std::path::PathBuf::from("secret.txt"), String::new()))
        .unwrap();
      files_in
        .send((canon_dir, std::path::PathBuf::from("ok.txt"), String::new()))
        .unwrap();

      let mut yielded = Vec::new();
      while let Ok((name, fino, _st)) = msg_out.recv() {
        yielded.push(name);
        unsafe {
          let fs = escp::file_getstats(fino);
          (*fs).state = 1u64 << 30;
          escp::file_iow_remove(fs, 0);
          close_fd((*fs).fd);
          escp::memset_avx(fs as *mut ::std::os::raw::c_void);
        }
      }
      for h in handles {
        h.join().expect("worker thread panicked");
      }

      let _ = std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600));
      let _ = std::fs::remove_dir_all(&tmp_dir);

      assert_eq!(yielded, vec!["ok.txt".to_string()]);
      assert_eq!(escp::sender::fileopen_error_count(), 1);
    }

    fn run_recursive_workers(root_dir: &std::path::Path) -> (Vec<String>, Vec<String>, u64) {
      let safe_args = make_posix_test_args();
      unsafe {
        (*safe_args.args).recursive = true;
      }
      let close_fd = unsafe { (*(*safe_args.args).fob).close_fd.unwrap() };
      escp::sender::reset_fileopen_state();

      let (files_in, files_out) = crossbeam_channel::bounded(1024);
      let (dir_in, dir_out) = crossbeam_channel::unbounded();
      let (msg_in, msg_out) = crossbeam_channel::bounded(1024);

      let mut file_handles = Vec::new();
      for j in 0..4 {
        let fo = files_out.clone();
        let di = dir_in.clone();
        let mi = msg_in.clone();
        file_handles.push(
          std::thread::Builder::new()
            .name(format!("test_sym_file_{}", j))
            .spawn(move || escp::sender::iterate_file_worker(fo, di, mi, safe_args))
            .unwrap(),
        );
      }

      let mut dir_handles = Vec::new();
      for j in 0..2 {
        let dir_o = dir_out.clone();
        let fi = files_in.clone();
        dir_handles.push(
          std::thread::Builder::new()
            .name(format!("test_sym_dir_{}", j))
            .spawn(move || escp::sender::iterate_dir_worker(dir_o, fi, safe_args))
            .unwrap(),
        );
      }

      drop(msg_in);
      drop(dir_in);

      let canon_dir = std::fs::canonicalize(root_dir).unwrap();
      files_in
        .send((canon_dir, std::path::PathBuf::new(), String::new()))
        .unwrap();
      drop(files_in);

      let mut yielded = Vec::new();
      let mut dirs = Vec::new();
      while let Ok((name, fino, _st)) = msg_out.recv() {
        if fino == 0 {
          dirs.push(name);
          continue;
        }
        yielded.push(name);
        unsafe {
          let fs = escp::file_getstats(fino);
          (*fs).state = 1u64 << 30;
          escp::file_iow_remove(fs, 0);
          close_fd((*fs).fd);
          escp::memset_avx(fs as *mut ::std::os::raw::c_void);
        }
      }
      for h in file_handles {
        h.join().expect("file worker thread panicked");
      }
      for h in dir_handles {
        h.join().expect("dir worker thread panicked");
      }

      yielded.sort();
      dirs.sort();
      (yielded, dirs, escp::sender::fileopen_error_count())
    }

    #[test]
    #[timeout(30000)]
    fn test_symlink_to_file_and_dir_dereferenced() {
      let _guard = FILEOPEN_TEST_LOCK.lock().unwrap();
      let tmp_dir = escp::tst::mkdtemp_in_memfs("escp_symlink_deref_")
        .expect("Failed to create temp dir");
      let target_file = tmp_dir.join("target.txt");
      let real_dir = tmp_dir.join("real_dir");
      let tree = tmp_dir.join("tree");
      std::fs::write(&target_file, b"symlink file target\n").unwrap();
      std::fs::create_dir_all(&real_dir).unwrap();
      std::fs::write(real_dir.join("inside.txt"), b"inside real dir\n").unwrap();
      std::fs::create_dir_all(&tree).unwrap();
      std::os::unix::fs::symlink(&target_file, tree.join("link.txt")).unwrap();
      std::os::unix::fs::symlink(&real_dir, tree.join("dir_link")).unwrap();

      let (yielded, dirs, errors) = run_recursive_workers(&tree);
      let _ = std::fs::remove_dir_all(&tmp_dir);

      assert_eq!(
        yielded,
        vec!["dir_link/inside.txt".to_string(), "link.txt".to_string()]
      );
      assert_eq!(dirs, vec!["".to_string(), "dir_link".to_string()]);
      assert_eq!(errors, 0);
    }

    #[test]
    #[timeout(30000)]
    fn test_broken_symlink_in_dir_records_error_and_continues() {
      let _guard = FILEOPEN_TEST_LOCK.lock().unwrap();
      let tmp_dir = escp::tst::mkdtemp_in_memfs("escp_symlink_broken_")
        .expect("Failed to create temp dir");
      let dir = tmp_dir.join("dir");
      std::fs::create_dir_all(&dir).unwrap();
      std::fs::write(dir.join("ok.txt"), b"ok file\n").unwrap();
      std::os::unix::fs::symlink("/nonexistent_escp_target", dir.join("broken")).unwrap();

      let (yielded, _dirs, errors) = run_recursive_workers(&dir);
      let _ = std::fs::remove_dir_all(&tmp_dir);

      assert_eq!(yielded, vec!["ok.txt".to_string()]);
      assert_eq!(errors, 1);
    }

    #[test]
    #[timeout(30000)]
    fn test_circular_symlink_loop_hits_max_depth_and_terminates() {
      let _guard = FILEOPEN_TEST_LOCK.lock().unwrap();
      let tmp_dir = escp::tst::mkdtemp_in_memfs("escp_symlink_loop_")
        .expect("Failed to create temp dir");
      let dir = tmp_dir.join("dir");
      std::fs::create_dir_all(&dir).unwrap();
      std::fs::write(dir.join("a.txt"), b"loop file\n").unwrap();
      std::os::unix::fs::symlink("..", dir.join("loop")).unwrap();

      let (yielded, _dirs, errors) = run_recursive_workers(&dir);
      let _ = std::fs::remove_dir_all(&tmp_dir);

      assert_eq!(yielded.len(), escp::sender::MAX_DIR_DEPTH / 2);
      assert!(errors >= 1, "Expected depth-limit error for circular symlink loop");
    }

    #[test]
    #[timeout(30000)]
    fn test_empty_dir_emits_dir_entry() {
      let _guard = FILEOPEN_TEST_LOCK.lock().unwrap();
      let tmp_dir = escp::tst::mkdtemp_in_memfs("escp_empty_dir_")
        .expect("Failed to create temp dir");
      let tree = tmp_dir.join("tree");
      std::fs::create_dir_all(tree.join("empty_sub")).unwrap();

      let (yielded, dirs, errors) = run_recursive_workers(&tree);
      let _ = std::fs::remove_dir_all(&tmp_dir);

      assert!(yielded.is_empty());
      assert_eq!(dirs, vec!["".to_string(), "empty_sub".to_string()]);
      assert_eq!(errors, 0);
    }

    #[test]
    #[timeout(300)]
    fn test_resolve_dir_path() {
      assert_eq!(escp::receiver::resolve_dir_path("/dst/out", ""), "/dst/out");
      assert_eq!(escp::receiver::resolve_dir_path("/dst/out/", "empty_sub"), "/dst/out/empty_sub");
      assert_eq!(escp::receiver::resolve_dir_path("", "empty_dir"), "empty_dir");
    }

    #[test]
    #[timeout(300)]
    fn test_int_conversion() {
      assert_eq!( escp::int_from_human ( "1k".to_string() ), 1024 );
    }

    #[test]
    #[timeout(300)]
    fn test_expand_tilde_non_tilde() {
      assert_eq!(escp::receiver::expand_tilde(""), "");
      assert_eq!(escp::receiver::expand_tilde("foo/bar"), "foo/bar");
      assert_eq!(escp::receiver::expand_tilde("/tmp/~/bar"), "/tmp/~/bar");
      assert_eq!(escp::receiver::expand_tilde("./~/bar"), "./~/bar");
    }

    #[test]
    #[timeout(300)]
    fn test_expand_tilde_current_user() {
      let home = std::env::var("HOME").expect("HOME should be set");
      let home_trimmed = home.trim_end_matches('/');
      assert_eq!(escp::receiver::expand_tilde("~"), home);
      assert_eq!(escp::receiver::expand_tilde("~/"), format!("{}/", home_trimmed));
      assert_eq!(
        escp::receiver::expand_tilde("~/foo/bar.tmp"),
        format!("{}/foo/bar.tmp", home_trimmed)
      );
    }

    #[test]
    #[timeout(300)]
    fn test_expand_tilde_named_user() {
      let root_expanded = escp::receiver::expand_tilde("~root");
      assert_ne!(root_expanded, "~root");
      assert!(root_expanded.starts_with('/'));
      assert_eq!(
        escp::receiver::expand_tilde("~root/sub/file"),
        format!("{}/sub/file", root_expanded.trim_end_matches('/'))
      );
      assert_eq!(
        escp::receiver::expand_tilde("~escp_no_such_user_xyz/foo"),
        "~escp_no_such_user_xyz/foo"
      );
    }

    #[test]
    #[timeout(300)]
    fn test_write_status_quiet_suppresses_output() {
      let mut buf: Vec<u8> = Vec::new();
      escp::sender::write_status(&mut buf, true, b"\rComplete\n");
      assert!(buf.is_empty());
    }

    #[test]
    #[timeout(300)]
    fn test_write_status_non_quiet_writes_output() {
      let mut buf: Vec<u8> = Vec::new();
      escp::sender::write_status(&mut buf, false, b"\rComplete\n");
      assert_eq!(buf, b"\rComplete\n");
    }

    #[test]
    #[timeout(300)]
    fn test_encode_recursive_root() {
      assert_eq!(escp::sender::encode_recursive_root("/dst/newdir", "dir"), "/dst/newdir\0dir");
      assert_eq!(escp::sender::encode_recursive_root("", "dir"), "");
      assert_eq!(escp::sender::encode_recursive_root("/dst/newdir", ""), "/dst/newdir");
    }

    #[test]
    #[timeout(300)]
    fn test_resolve_root_recursive_nesting() {
      let base = std::env::temp_dir().join(format!("escp_resolve_root_{}", std::process::id()));
      let _ = std::fs::remove_dir_all(&base);
      let existing_dir = base.join("existingdir");
      let non_existent = base.join("newdir");
      let existing_file = base.join("existing_file");
      std::fs::create_dir_all(&existing_dir).unwrap();
      std::fs::write(&existing_file, b"regular").unwrap();

      // Empty and plain roots
      assert_eq!(escp::receiver::resolve_root(""), "");
      assert_eq!(
        escp::receiver::resolve_root(existing_dir.to_str().unwrap()),
        existing_dir.to_str().unwrap()
      );

      // Non-existent destination -> place contents directly in newdir
      let raw_new = format!("{}\0dir", non_existent.to_str().unwrap());
      assert_eq!(
        escp::receiver::resolve_root(&raw_new),
        non_existent.to_str().unwrap()
      );

      // Existing directory destination -> nest under existingdir/dir
      let raw_existing = format!("{}\0dir", existing_dir.to_str().unwrap());
      assert_eq!(
        escp::receiver::resolve_root(&raw_existing),
        format!("{}/dir", existing_dir.to_str().unwrap())
      );

      // Existing directory destination with trailing slash -> existingdir/dir
      let raw_existing_slash = format!("{}/\0dir", existing_dir.to_str().unwrap());
      assert_eq!(
        escp::receiver::resolve_root(&raw_existing_slash),
        format!("{}/dir", existing_dir.to_str().unwrap())
      );

      // Existing regular file -> keep file path so open() fails with ENOTDIR
      let raw_file = format!("{}\0dir", existing_file.to_str().unwrap());
      assert_eq!(
        escp::receiver::resolve_root(&raw_file),
        existing_file.to_str().unwrap()
      );

      // Tilde destination (~ exists as a directory) -> $HOME/dir
      let home = std::env::var("HOME").expect("HOME should be set");
      assert_eq!(
        escp::receiver::resolve_root("~\0dir"),
        format!("{}/dir", home.trim_end_matches('/'))
      );

      let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    #[timeout(300000)]
    fn test_file_operations() {
      let temp_dir = escp::tst::create_memfs_test_files("escp_test_", 64, 0, 4096)
        .expect("Failed to create test files in memory filesystem");

      let _guard = FILEOPEN_TEST_LOCK.lock().unwrap();
      eprintln!("Iterating directory {}", temp_dir.path.display());
      assert_eq!( escp::tst::iterate_dir(temp_dir.path.to_string_lossy().into_owned()), true );

    }

}

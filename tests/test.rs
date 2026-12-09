#![allow(non_snake_case, unused_imports, dead_code, non_camel_case_types, non_upper_case_globals)]
use escp;

#[cfg(test)]
mod tests {
    use ntest::timeout;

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

      eprintln!("Iterating directory {}", temp_dir.path.display());
      assert_eq!( escp::tst::iterate_dir(temp_dir.path.to_string_lossy().into_owned()), true );

    }

}

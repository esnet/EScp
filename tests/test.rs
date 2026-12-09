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
    #[timeout(300000)]
    fn test_file_operations() {
      let temp_dir = escp::tst::create_memfs_test_files("escp_test_", 64, 0, 4096)
        .expect("Failed to create test files in memory filesystem");

      eprintln!("Iterating directory {}", temp_dir.path.display());
      assert_eq!( escp::tst::iterate_dir(temp_dir.path.to_string_lossy().into_owned()), true );

    }

}

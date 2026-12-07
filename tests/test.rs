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
    #[timeout(300000)]
    fn test_file_operations() {
      let temp_dir = escp::tst::create_memfs_test_files("escp_test_", 64, 0, 4096)
        .expect("Failed to create test files in memory filesystem");

      eprintln!("Iterating directory {}", temp_dir.path.display());
      assert_eq!( escp::tst::iterate_dir(temp_dir.path.to_string_lossy().into_owned()), true );

    }

}

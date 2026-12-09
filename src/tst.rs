use std::{ path::{Path, PathBuf}, fs::File, io::Write };
use std::ffi::{CStr, CString};
use std::{thread, fs, io};
use super::*;

// Collection of functions used solely in the test framework

const TMPFS_MAGIC: i64 = 0x0102_1994;
const RAMFS_MAGIC: i64 = 0x8584_58f6u32 as i64;

/// A temporary directory created in a memory filesystem that is removed on Drop.
pub struct TempMemDir {
  pub path: PathBuf,
  pub dir_count: u32,
  pub file_count: u32,
}

impl Drop for TempMemDir {
  fn drop(&mut self) {
    let _ = fs::remove_dir_all(&self.path);
  }
}

fn is_memfs(path: &Path) -> bool {
  let c_path = match CString::new(path.to_string_lossy().as_bytes()) {
    Ok(p) => p,
    Err(_) => return false,
  };
  unsafe {
    if libc::access(c_path.as_ptr(), libc::W_OK | libc::X_OK) != 0 {
      return false;
    }
    let mut st: libc::statfs = std::mem::zeroed();
    if libc::statfs(c_path.as_ptr(), &mut st) != 0 {
      return false;
    }
    let ftype = st.f_type as i64;
    ftype == TMPFS_MAGIC || ftype == RAMFS_MAGIC
  }
}

/// Find a writable memory filesystem (tmpfs/ramfs), checking /tmp and /dev/shm.
pub fn find_memfs_dir() -> PathBuf {
  for candidate in ["/tmp", "/dev/shm"] {
    let p = Path::new(candidate);
    if is_memfs(p) {
      return p.to_path_buf();
    }
  }
  std::env::temp_dir()
}

/// Prefer /dev/shm if it is a writable memory filesystem, otherwise fall back to find_memfs_dir().
pub fn find_shm_dir() -> PathBuf {
  let shm = Path::new("/dev/shm");
  if is_memfs(shm) {
    return shm.to_path_buf();
  }
  find_memfs_dir()
}

/// Create a unique temporary directory inside `base` using libc::mkdtemp.
pub fn mkdtemp_in_dir(base: &Path, prefix: &str) -> io::Result<PathBuf> {
  let template_str = format!("{}/{}XXXXXX", base.display(), prefix);
  let mut template = template_str.into_bytes();
  template.push(0);

  let res = unsafe { libc::mkdtemp(template.as_mut_ptr() as *mut libc::c_char) };
  if res.is_null() {
    return Err(io::Error::last_os_error());
  }

  let c_str = unsafe { CStr::from_ptr(res) };
  Ok(PathBuf::from(c_str.to_string_lossy().into_owned()))
}

/// Create a unique temporary directory in a memory filesystem using libc::mkdtemp.
pub fn mkdtemp_in_memfs(prefix: &str) -> io::Result<PathBuf> {
  let base = find_memfs_dir();
  mkdtemp_in_dir(&base, prefix)
}

/// Create a single large file sized to ~1/4 of the free space on /dev/shm (or memfs fallback).
pub fn create_large_shm_file(prefix: &str, filename: &str) -> io::Result<(TempMemDir, u64)> {
  let shm_base = find_shm_dir();
  let root = mkdtemp_in_dir(&shm_base, prefix)?;

  let c_path = CString::new(root.to_string_lossy().as_bytes())
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
  let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
  if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
    let err = io::Error::last_os_error();
    let _ = fs::remove_dir_all(&root);
    return Err(err);
  }

  let block_size = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
  let avail_bytes = (st.f_bavail as u64).saturating_mul(block_size);
  let target_size = (avail_bytes / 4) & !4095u64;

  eprintln!(
    "Creating large file {} ({:.2} GiB) in {}",
    filename,
    target_size as f64 / (1024.0 * 1024.0 * 1024.0),
    root.display()
  );

  let file_path = root.join(filename);
  let mut file = File::create(&file_path)?;

  let mut seed = 0u64;
  unsafe {
    file_randrd(&mut seed as *mut ::std::os::raw::c_ulong as *mut ::std::os::raw::c_void, 8);
  }
  if seed == 0 {
    seed = 0x9e37_79b9_7f4a_7c15;
  }

  const CHUNK_SZ: usize = 4 * 1024 * 1024;
  let mut buf = vec![0u8; CHUNK_SZ];
  let mut hash = seed;
  for chunk8 in buf.chunks_exact_mut(8) {
    hash = unsafe { xorshift64r(hash) };
    chunk8.copy_from_slice(&hash.to_le_bytes());
  }

  let mut remaining = target_size;
  let mut block_idx: u64 = 0;
  while remaining > 0 {
    let to_write = (remaining as usize).min(CHUNK_SZ);
    // Stamp each 4 KiB page with its unique block index so every page has distinct content.
    let mut off = 0;
    while off + 8 <= to_write {
      buf[off..off + 8].copy_from_slice(&block_idx.to_le_bytes());
      block_idx += 1;
      off += 4096;
    }
    file.write_all(&buf[..to_write])?;
    remaining -= to_write as u64;
  }

  Ok((
    TempMemDir {
      path: root,
      dir_count: 1,
      file_count: 1,
    },
    target_size,
  ))
}

/// Calculate (dir_count, files_per_dir) targeting ~1/4 of available inodes
/// and/or ~1/8 of available space for files up to `file_sz_max` bytes.
pub fn calc_memfs_file_plan(dir: &Path, file_sz_max: u32, dir_count: u32) -> io::Result<(u32, u32)> {
  let c_path = CString::new(dir.to_string_lossy().as_bytes())
    .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;

  let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
  if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
    return Err(io::Error::last_os_error());
  }

  let avail_inodes = if st.f_favail > 0 { st.f_favail as u64 } else { st.f_ffree as u64 };
  let block_size = if st.f_frsize > 0 { st.f_frsize as u64 } else { st.f_bsize as u64 };
  let avail_bytes = (st.f_bavail as u64).saturating_mul(block_size);

  // On tmpfs each non-empty file <= 4 KiB occupies at least one 4 KiB page.
  // Target ~1/4 of available inodes, while keeping a single copy <= 1/4 of available space
  // so source + destination fit safely within half of the memory filesystem.
  let bytes_per_file = (file_sz_max as u64).max(4096);
  let target_by_space = (avail_bytes / 4) / bytes_per_file;
  let target_by_inodes = avail_inodes / 4;

  let total_files = if target_by_inodes > 0 && target_by_space > 0 {
    target_by_inodes.min(target_by_space)
  } else if target_by_space > 0 {
    target_by_space
  } else if target_by_inodes > 0 {
    target_by_inodes
  } else {
    (dir_count as u64) * 1024
  };

  let usable_files = total_files.saturating_sub(dir_count as u64);
  let files_per_dir = (usable_files / (dir_count.max(1) as u64)).max(1) as u32;
  Ok((dir_count, files_per_dir))
}

/// Create a temporary directory in a memory filesystem populated with small (<= 4 KiB)
/// files sized to ~1/4 of available inodes and/or ~1/8 of available space.
pub fn create_memfs_test_files(prefix: &str, dir_count: u32, file_sz_min: u32, file_sz_max: u32) -> io::Result<TempMemDir> {
  let root = mkdtemp_in_memfs(prefix)?;
  let (dirs, files_per_dir) = calc_memfs_file_plan(&root, file_sz_max, dir_count)?;
  eprintln!(
    "Creating {} files ({} dirs x {} files, {}-{} bytes) in {}",
    (dirs as u64) * (files_per_dir as u64),
    dirs,
    files_per_dir,
    file_sz_min,
    file_sz_max,
    root.display()
  );
  if !create_files(root.to_string_lossy().into_owned(), dirs, files_per_dir, file_sz_min, file_sz_max) {
    let _ = fs::remove_dir_all(&root);
    return Err(io::Error::new(io::ErrorKind::Other, "create_files failed"));
  }
  Ok(TempMemDir {
    path: root,
    dir_count: dirs,
    file_count: files_per_dir,
  })
}

pub fn create_files( dir_root: String, dir_count: u32, file_count: u32, file_sz_min: u32, file_sz_max: u32 ) -> bool {

  let new_path = Path::new(&dir_root);

  if new_path.exists() {
    // If the directory already has entries, skip regenerating; if empty (e.g. from mkdtemp), populate it.
    if let Ok(mut entries) = fs::read_dir(new_path) {
      if entries.next().is_some() {
        return true;
      }
    }
  } else {
    fs::create_dir_all(new_path).unwrap();
  }

  let mut seed = 0u64;
  unsafe {
    file_randrd( &mut seed as *mut ::std::os::raw::c_ulong as *mut ::std::os::raw::c_void , 8 );
  }
  if seed == 0 {
    seed = 0x9e37_79b9_7f4a_7c15;
  }

  let num_threads = thread::available_parallelism()
    .map(|n| n.get())
    .unwrap_or(4)
    .min(dir_count.max(1) as usize);

  let mut handles = Vec::with_capacity(num_threads);
  for tid in 0..num_threads {
    let root = dir_root.clone();
    let mut hash = seed ^ ((tid as u64).wrapping_add(1).wrapping_mul(0x517c_c1b7_2722_0a95));
    handles.push(thread::spawn(move || {
      let mut v = vec![ 0u8; file_sz_max as usize ];
      let range = file_sz_max.saturating_sub(file_sz_min) as u64;

      let mut subdir = tid as u32;
      while subdir < dir_count {
        let d = format!("{:02X}", subdir);
        let np = Path::new(&root).join(d);
        fs::create_dir(&np).unwrap();
        for file in 0..file_count {
          hash = unsafe { xorshift64r( hash ) };
          let sz: usize = if range > 0 {
            ((hash % range) + file_sz_min as u64) as usize
          } else {
            file_sz_max as usize
          };
          for i in 0..(sz / 8) {
            hash = unsafe { xorshift64r( hash ) };
            v[i * 8] = (hash & 0xff) as u8;
            v[i * 8 + 1] = ((hash >> 8) & 0xff) as u8;
            v[i * 8 + 2] = ((hash >> 16) & 0xff) as u8;
            v[i * 8 + 3] = ((hash >> 24) & 0xff) as u8;
            v[i * 8 + 4] = 0;
            v[i * 8 + 5] = 0;
            v[i * 8 + 6] = 0;
            v[i * 8 + 7] = ((hash >> 56) & 0xff) as u8;
          }
          let fun = format!("{}/{:02X}/test-{:08X}", root, subdir, file);
          let mut fi = File::create( fun ).unwrap();
          let g = &v[..sz];
          fi.write_all( g ).unwrap();
        }
        subdir += num_threads as u32;
      }
    }));
  }

  for h in handles {
    h.join().unwrap();
  }

  true
}

pub fn iterate_dir( dir_root: String ) -> bool {

  let args = unsafe { args_new() };
  let safe_args = escp::logging::dtn_args_wrapper{ args };


  unsafe {
    (*args).recursive = true;
    (*args).io_engine_name = "posix".as_ptr() as *mut i8;
    (*args).io_engine_tx = 1;
    (*args).QD = 1;
    (*args).thread_count = 1;
    (*args).block = 1024*1024;
    (*args).fob = file_memoryinit( args as *mut ::std::os::raw::c_void, 0 );
    (*args).flags = libc::O_RDONLY;
  }

  escp::sender::reset_fileopen_state();

  let (files_in, files_out) = crossbeam_channel::bounded(15000);
  let (dir_in, dir_out) = crossbeam_channel::unbounded();
  let (msg_in, msg_out) = crossbeam_channel::bounded(400);
  let close_fd = unsafe { (*(*args).fob).close_fd.unwrap() };

  for j in 0..4 {
    let nam = format!("file_{}", j);
    let a = safe_args;
    let fo = files_out.clone();
    let di = dir_in.clone();
    let mi = msg_in.clone();
    thread::Builder::new().name(nam).spawn(move ||
      escp::sender::iterate_file_worker(fo, di, mi, a)).unwrap();
  }

  for j in 0..2 {
    let nam = format!("dir_{}", j);
    let a = safe_args;
    let dir_o = dir_out.clone();
    let fi = files_in.clone();

    thread::Builder::new().name(nam).spawn(move ||
      escp::sender::iterate_dir_worker(dir_o, fi, a)).unwrap();
  }

  let path = std::path::Path::new( &dir_root );
  _ = files_in.send( (path.parent().unwrap().to_path_buf(),
                      path.file_name().unwrap().into(),
                      String::new())
                   );

  println!("Starting tests!");

  loop{

    let (_fi, fino, _st);
    match msg_out.recv_timeout( std::time::Duration::from_millis(80) ) {
        Ok((a,b,c)) => { (_fi, fino, _st) = (a,b,c); }
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
          return true;
        }
        Err(_) => {
          println!("iterate_files: Got an abnormal from msg_out.recv, assume EOQ");
          break;
        }
    }

    if fino == 0 {
      continue;
    }

    unsafe {
      let fs = file_getstats( fino );
      (*fs).state = 1u64 << 30;
      let res = file_iow_remove(fs, 0);
      if res == 0 {
        println!("Bad return value");
      }
      close_fd( (*fs).fd );
      memset_avx( fs as *mut ::std::os::raw::c_void );
    }

    // println!("{fi}, {fino}, {st:#?}");

  }

  true
}


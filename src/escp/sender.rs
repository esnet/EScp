use super::*;
use std::sync::atomic::AtomicU64;
use std::path::PathBuf;
use std::sync::atomic::Ordering::SeqCst;
use yaml_rust2::Yaml;

static GLOBAL_FILEOPEN_COUNT: usize = 4; // # threads to use for opening files
static GLOBAL_DIROPEN_COUNT: usize = 2;  // # Threads to iterate directory
pub const MAX_DIR_DEPTH: usize = 64;     // Match OpenSSH scp max recursion depth

static GLOBAL_FILEOPEN_CLEANUP: AtomicU64 = AtomicU64::new(0);
static GLOBAL_FILEOPEN_TAIL:    AtomicU64 = AtomicU64::new(0);
static GLOBAL_FILEOPEN_ID:      AtomicU64 = AtomicU64::new(0);
static GLOBAL_FILEOPEN_MASK:    AtomicU64 = AtomicU64::new(0);
static GLOBAL_FILEOPEN_ERRORS:  AtomicU64 = AtomicU64::new(0);
static GLOBAL_FINO: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn reset_fileopen_state() {
  GLOBAL_FILEOPEN_CLEANUP.store(0, SeqCst);
  GLOBAL_FILEOPEN_TAIL.store(0, SeqCst);
  GLOBAL_FILEOPEN_ID.store(0, SeqCst);
  GLOBAL_FILEOPEN_MASK.store(0, SeqCst);
  GLOBAL_FILEOPEN_ERRORS.store(0, SeqCst);
}

pub fn fileopen_error_count() -> u64 {
  GLOBAL_FILEOPEN_ERRORS.load(SeqCst)
}

pub struct DestParts {
  pub user: Option<String>,
  pub host: Option<String>,
  pub port: Option<u16>,
  pub dest: Option<String>,
  pub error: Option<String>,
}

pub fn parse_dest(input: &str) -> DestParts {
  let mut host = None;
  let mut user = None;
  let mut port = None;
  let mut dest = None;
  let mut error = None;

  if input.is_empty() {
    error = Some("Nothing to parse".to_string());
    return DestParts { user, host, port, dest, error, };
  }

  // Parse regular or URI style destination string
  if let Some(mut remainder) = input.strip_prefix("scp://") {
    // URI style: scp://[user@]host[:port][/path] ---

    // Extract user if present.
    if let Some((user_part, rest)) = remainder.rsplit_once('@') {
      user = Some(user_part.to_string());
      remainder = rest;
    }

    // Separate the host/port from the path. The path starts at the first '/'.
    if let Some((host_port_part, path_part)) = remainder.split_once('/') {
      dest = Some(path_part.to_string());
      remainder = host_port_part;
    }

    // It could be a bracketed IPv6 address or a standard hostname.
    if remainder.starts_with('[') {
      // Handle bracketed IPv6
      if let Some((host_part, port_part)) = remainder.rsplit_once(']') {
        host = Some(host_part[1..].to_string()); // Remove leading '['
        if !port_part.is_empty() {
          match port_part
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
          {
            Some(p) => port = Some(p),
            None => {
              error = Some("Parsing port".to_string());
              return DestParts { user, host: None, port, dest, error };
            }
          }
        }
      } else {
        error = Some("Bracketed IPv6 address is malformed".to_string());
        return DestParts { user, host: None, port, dest, error };
      }
    } else {
      // Not Bracketed IPv6
      if let Some((host_part, port_part)) = remainder.rsplit_once(':') {
        host = Some(host_part.to_string());
        port = port_part.parse::<u16>().ok();
      } else {
        host = Some(remainder.to_string());
      }
    }

    if host.as_deref() == Some("") {
      error = Some("Host not specified. Expected [user@]host:[path]".to_string());
      return DestParts { user, host: None, port, dest, error };
    }

    return DestParts { user, host, port, dest, error, };
  } else {
    // Parse [user@]host:[path]

    if let Some((user_host_part, path)) = input.rsplit_once(':') {
      // Within the user/host part, find the last '@' to separate them.
      if let Some((user_part, host_part)) = user_host_part.rsplit_once('@') {
        user = Some(user_part.to_string());
        host = Some(host_part.to_string());
      } else {
        host = Some(user_host_part.to_string());
      }

      if host.as_deref() == Some("") {
        error = Some("Host not specified. Expected [user@]host:[path]".to_string());
        return DestParts { user, host: None, port, dest, error };
      }

      host = host.as_deref().map(|s| s.strip_prefix('[').and_then(|s| s.strip_suffix(']')).unwrap_or(s).to_string());
      dest = Some(path.to_string());

    } else {
      error = Some("Host not specified. Expected [user@]host:[path]".to_string());
      return DestParts { user, host: None, port, dest, error };
    }
  }
  DestParts { user, host, port, dest, error }
}


fn convert_time( ti: f32, precise: bool ) -> String {
  let t = ti as i64;

  if !precise {
    if t > 3600 {
      format!("{:02}:{:02}:{:02}", t/3600, (t/60)%60, t%60)
    } else {
      format!("{:02}:{:02}", t/60, t%60)
    }
  } else {
    let mut suffix = format!{"{:0.03}", ti%1.0};
    let (_,b) = suffix.split_at(3);
    suffix = b.to_string();

    if t < 60 {
      format!("{}.{suffix}s", t)
    } else if t < 3600 {
      format!("{}:{}.{suffix}", t/60, t%60)
    } else {
      format!("{:02}:{:02}:{:02}.{:0.02}", t/3600, (t/60)%60, t%60, ti%1.0)
    }
  }
}

pub fn encode_recursive_root(dest_path: &str, src_dir_name: &str) -> String {
  if dest_path.is_empty() || src_dir_name.is_empty() {
    dest_path.to_string()
  } else {
    format!("{}\0{}", dest_path, src_dir_name)
  }
}

pub fn write_status<W: Write>(writer: &mut W, quiet: bool, msg: &[u8]) {
  if !quiet {
    _ = writer.write(msg);
    _ = writer.flush();
  }
}

pub fn escp_sender(safe_args: logging::dtn_args_wrapper, flags: &EScp_Args) {
  let args = safe_args.args;
  let (host,dest, user, ssh_port);
  let mut fc_hash: HashMap<u64, (i64, String)> = HashMap::new();

  let destParts = parse_dest( flags.destination.as_str() );
  if destParts.host.is_none() {
    eprintln!("Error: {:?}", destParts.error.unwrap_or("Undefined".to_string()));
    process::exit(-1);
  }

  host = destParts.host.unwrap();
  dest = destParts.dest;
  ssh_port = destParts.port;
  user = destParts.user;

  logging::initialize_logging(flags.log_file.as_str(), safe_args);
  debug!("Transfer to host: {}, dest_files: {:?} ", host, dest );

  let (mut sin, mut sout, mut serr, file, proc, stream, fd);

  if !flags.mgmt.is_empty() {
    // Connect to mgmt socket

    stream = UnixStream::connect(flags.mgmt.clone())
            .expect("Unable to open mgmt connection");
    fd = stream.as_raw_fd();

    unsafe {
      file = std::fs::File::from_raw_fd(fd);
    }
    sin = &file;
    sout = &file;
    serr = &file;
  } else {
    // SSH to remote host

    let user_str;
    let mut port_str = flags.ssh_port.to_string();

    if ssh_port.is_some() {
      let  p = ssh_port.unwrap();
      debug!("Using ssh_port={} from commandline", p);
      port_str = format!("{}", p);
    }
    let mut ssh_args = vec![flags.ssh.as_str(), "-p", port_str.as_str()];
    let escp_cmd;

    if !flags.identity.is_empty() {
      ssh_args.extend(["-i", flags.identity.as_str()]);
    }

   ssh_args.extend(["-t"]);

    if !flags.ssh_option.is_empty() {
      ssh_args.extend(["-o", flags.ssh_option.as_str()]);
    }

    if flags.ipv4 {
      ssh_args.extend(["-4"]);
    }

    if flags.ipv6 {
      ssh_args.extend(["-6"]);
    }

    if flags.batch_mode {
      ssh_args.extend(["-o", "BatchMode=True"]);
    }

    if !flags.ssh_config.is_empty() {
      ssh_args.extend(["-F", flags.ssh_config.as_str() ]);
    }

    if !flags.jump_host.is_empty() {
      ssh_args.extend(["-J", flags.jump_host.as_str() ]);
    }

    if !flags.cipher.is_empty() {
      ssh_args.extend(["-c", flags.cipher.as_str()]);
    }

    if flags.agent {
      ssh_args.push("-A");
    }

    if user.is_some() {
      user_str = format!("{}@{}", user.unwrap(), host);
      ssh_args.push(user_str.as_str());
    } else {
      ssh_args.push(host.as_str());
    }

    if flags.verbose {
      escp_cmd = format!("RUST_BACKTRACE=1 {}", flags.escp);
      ssh_args.push(escp_cmd.as_str());
      ssh_args.push("-v");
    } else {
      ssh_args.push(flags.escp.as_str());
    }

    ssh_args.extend([ "--server"]);
    debug!("Executing SSH with args: {:?} ", ssh_args );

    proc = Exec::cmd(ssh_args[0])
      .args(&ssh_args[1..])
      .stdout(Redirection::Pipe)
      .stdin(Redirection::Pipe)
      .stderr(Redirection::Pipe)
      .start()
      .unwrap();

    sin  = proc.stdin.as_ref().unwrap();
    sout = proc.stdout.as_ref().unwrap();
    serr = proc.stderr.as_ref().unwrap();
  }

  { // Send session INIT message
    let (session_id, start_port, do_verbose, crypto_key, io_engine, nodirect,
         thread_count, block_sz, do_hash, do_compression, do_sparse,
         do_preserve, log_file, ip_mode, bind_interface
        );

    crypto_key = vec![ 0i8; 16 ];
    let mut builder = flatbuffers::FlatBufferBuilder::with_capacity(128);

    unsafe {
      (*args).do_crypto = true;
      do_hash = (*args).do_hash;
      tx_init(args);
      file_randrd( &mut (*args).session_id as *mut ::std::os::raw::c_ulong as *mut ::std::os::raw::c_void , 8 );
      session_id = (*args).session_id;
      start_port = (*args).active_port;
      // XXX: io_engine  = (*args).io_engine;
      io_engine  = (*args).io_engine_rx;
      nodirect  = (*args).nodirect;
      thread_count = (*args).thread_count;
      block_sz = (*args).block;
      bind_interface = Some(builder.create_string(host.as_str()));

      if flags.ipv4 {
        (*args).ip_mode |= 1;
      }

      if flags.ipv6 {
        (*args).ip_mode |= 2;
      }

      ip_mode = (*args).ip_mode;
      do_preserve = (*args).do_preserve;
      do_compression = (*args).compression > 0;
      do_sparse = (*args).sparse > 0;
      do_verbose = verbose_logging  > 0;
      log_file = Some(builder.create_string(flags.log_file.as_str()));

      std::ptr::copy_nonoverlapping( (*args).crypto_key.as_ptr() , crypto_key.as_ptr() as *mut u8, 16 );
    }

    let ckey = Some( builder.create_vector( &crypto_key ) );

    let bu = session_init::Session_Init::create(
      &mut builder, &session_init::Session_InitArgs{
        version_major: env!("CARGO_PKG_VERSION_MAJOR").parse::<i32>().unwrap(),
        version_minor: env!("CARGO_PKG_VERSION_MINOR").parse::<i32>().unwrap(),
        session_id,
        port_start: start_port as i32,
        port_end: flags.escp_portrange as i32,
        do_verbose,
        do_crypto: true,
        crypto_key: ckey,
        io_engine,
        no_direct: nodirect,
        do_hash,
        thread_count,
        block_sz,
        do_compression,
        do_sparse,
        do_preserve,
        log_file,
        ip_mode,
        bind_interface,
        ..Default::default()
      }
    );
    builder.finish( bu, None );
    let buf = builder.finished_data();

    debug!("Sending session_init message of len: {}", buf.len() );
    let hdr  = to_header( buf.len() as u32, msg_session_init );

    _ = sin.write( &hdr );
    _ = sin.write( buf );
    _ = sin.flush();
  }

  {
    debug!("Wait for response from receiver");

    let mut buf = vec![ 0u8; 6 ];
    let result = sout.read_exact( &mut buf );

    match result {
      Ok(_)  => { }
      Err(error) => {
        error!("Bad read from SSH {:?}", error );
        let mut b = Vec::new();
        _ = serr.read_to_end( &mut b );
        let s = String::from_utf8_lossy(&b);
        error!("SSH to remote returned an error: {}", s.trim() );
        eprint!("Remote server returned an error '{}'\n\
                 Is 𝘌𝘚𝘤𝘱 installed on remote host?\n", s.trim()
               );
        return
      }
    }

    let (sz, t) = from_header( buf.to_vec() );
    debug!("Got sz={:?} of type={:?}", sz, t);

    buf.resize( sz as usize, 0 );
    let result = sout.read_exact( &mut buf);
    match result {
      Ok (_) => {}
      Err(error) => {
        error!("SSH session read failed {:?}", error );
        return;
      }
    }

    let helo = flatbuffers::root::<session_init::Session_Init>(buf.as_slice()).unwrap();
    debug!("Got response from receiver");

    if (helo.version_major() == 0) && (helo.version_minor() <= 8) {
      eprintln!("Receiver version {}.{} < required 0.9 and must be updated.",
                helo.version_major(), helo.version_minor());
      error!("Receiver version {}.{} < required 0.9 and must be updated.",
                helo.version_major(), helo.version_minor());
    }


    unsafe {
      // Connect to host using port specified by receiver
      let d_str = CString::new( helo.port_start().to_string() ).unwrap();
      let host_str = CString::new( host ).unwrap();

      debug!("Sender params: {:?} {:?}", host_str, d_str);
      (*(args)).sock_store[0] =  dns_lookup( args, host_str.as_ptr() as *mut i8 , d_str.as_ptr() as *mut i8);
      (*args).sock_store_count = 1;
      (*args).active_port = helo.port_start() as u16;

      debug!("Starting Sender");
      tx_start(args);
    }
  }

  // Session is established with receiver

  let start    = std::time::Instant::now();
  let mut fi;

  unsafe {
    fi = std::fs::File::from_raw_fd(1);
    write_status(&mut fi, flags.quiet, b"\rCalculating ... ");
  }

  let fc_out;
  let fc2_out;
  {
    let fc_in;
    (fc_in, fc_out) = crossbeam_channel::unbounded();
    let fc2_in;
    (fc2_in, fc2_out) = crossbeam_channel::unbounded();

    let nam = "fc_0".to_string();
    thread::Builder::new().name(nam).spawn(move ||
      fc_worker(fc_in, fc2_in)).unwrap();
  }

  let (bytes_total, files_total, mut files_ok, dirs_total) = iterate_files(
    flags, safe_args, dest.unwrap_or("".to_string()),
    &fi,
    &mut fc_hash,
    &fc_out, &fc2_out );
  debug!("Finished iterating files, total bytes={bytes_total}, files={files_total}, dirs={dirs_total}");

  if (bytes_total <= 0) && (files_total == 0) && (dirs_total == 0) && (flags.io_engine != "shmem")  {
    eprintln!("Nothing to transfer, exiting.");
    process::exit(1);
  }

  let mut last_update = std::time::Instant::now();
  loop {

    if flags.quiet {
      break;
    }

    {
      // Note the delay below; file_check usually delays for interval specified
      if file_check(
        &mut fc_hash,
        std::time::Instant::now() + std::time::Duration::from_millis(1),
        &mut files_ok,
        &fc_out, &fc2_out
      ) != 1 {
        eprintln!("Error: CRC mismatch              \n");
        thread::sleep(std::time::Duration::from_millis(2));
        process::exit(1);
      }
    }

    let bytes_now = unsafe { get_bytes_io( args ) };
    if (last_update.elapsed().as_secs_f32() > 0.2) ||
       (bytes_now>=bytes_total) ||
       (files_ok >= files_total) {

      let duration = start.elapsed();

      let width= ((bytes_now as f32 / bytes_total as f32) * 30.0) as usize ;
      let progress = format!("{1:=>0$}", width, ">");
      let rate = if bytes_now>0 {
        bytes_now as f32/duration.as_secs_f32() } else {0.0 };

      let eta= ((bytes_total - bytes_now) as f32 / rate) + duration.as_secs_f32();

      let elapsed = convert_time(duration.as_secs_f32(), false );
      let eta_human = convert_time(eta, false );
      let (rate_str, tot_str);

      unsafe {
        let tmp = human_write( rate as u64, !flags.bits );
        rate_str= CStr::from_ptr(tmp).to_str().unwrap();

        let tmp = human_write( bytes_now as u64, true );
        tot_str= CStr::from_ptr(tmp).to_str().unwrap();

        debug!("tx progress: {}/{} {}/{}", bytes_now, bytes_total, files_ok, files_total);
      }

      let units = if flags.bits { "bits" } else { "B" };

      let bar = format!("\r [{progress: <30}] {tot_str}B {rate_str}{units}/s {elapsed:>8}/{eta_human:<8}");

      _ = fi.write(bar.as_bytes());
      _ = fi.flush();

      if (bytes_now >= bytes_total) || (files_ok >= files_total) {
        let s = format!("\rSent    : {tot_str}B in {files_total} files at {rate_str}{units}/s in {:<22}\r",
          convert_time(duration.as_secs_f32(), true));
        _ = fi.write(s.as_bytes());
        _ = fi.flush();
        info!("{}", s.trim());
        break;
      }

      last_update = std::time::Instant::now();
    }

  }

  loop {

    if files_ok as i64 >= (files_total as i64) {
      debug!("Exiting because {files_ok} >= {files_total}");
      break;
    }

    let res = file_check(
      &mut fc_hash,
      std::time::Instant::now() + std::time::Duration::from_millis(200),
      &mut files_ok,
      &fc_out, &fc2_out
    );

    if res == 0 {
      eprintln!("Error: CRC mismatch!       \n");
      thread::sleep(std::time::Duration::from_millis(2));
      process::exit(1);
    }

    debug!("Loopping {files_ok} / {files_total}");
  }

  // Finished sending data
  {
    // Let receiver know that we think the session is complete

    debug!("Send msg_session_complete");
    let hdr = to_header( 0, msg_session_complete );
    unsafe {
      meta_send( std::ptr::null_mut::<i8>(), hdr.as_ptr() as *mut i8, 0_i32 );
    }
  }

  unsafe {
    // Gracefully exit
    file_completetransfer();
  }

  debug!("Waiting for ACK");

  while unsafe{ meta_recv() }.is_null() {
    thread::sleep(std::time::Duration::from_millis(20));
  }

  unsafe { meta_complete(); }

  write_status(&mut fi, flags.quiet, b"\rComplete\n");
  info!("Transfer complete");

  unsafe {
    finish_transfer(args);
  }

  thread::sleep(std::time::Duration::from_millis(25)); // Pause for logs
  let exit_code = if GLOBAL_FILEOPEN_ERRORS.load(SeqCst) > 0 { 1 } else { 0 };
  process::exit(exit_code); // Don't wait for threads
}

fn handle_msg_from_receiver(
    hm: &mut HashMap<u64, (i64, String)>,
    files_ok: &mut u64,
    fc_out:  &crossbeam_channel::Receiver<(u64, u32)> ) -> i64
{

  let ptr = unsafe { meta_recv() };

  if ptr.is_null() {
    return 0i64;
  }


  let b = unsafe { slice::from_raw_parts(ptr, 6).to_vec() };
  let (sz, t) = from_header( b );

  if t != msg_file_stat {
    if t == msg_keepalive {
      debug!("file_check: Got keepalive, ignoring");
    } else if (t & 0x1f) == msg_message {
      let dst:[MaybeUninit<u8>; 16384] = [{ std::mem::MaybeUninit::uninit() }; 16384];
      let mut dst = unsafe { std::mem::transmute::
        <[std::mem::MaybeUninit<u8>; 16384], [u8; 16384]>(dst) };

      let res = zstd_safe::decompress(dst.as_mut_slice(),
        unsafe{slice::from_raw_parts(ptr.add(16), sz as usize)} );

      _ = res.expect("decompress failed");

      let msg_l = flatbuffers::root::<message::Message_list>(&dst).unwrap();

      let mut baz = String::new();

      for i in msg_l.messages().unwrap() {
        let v = i.code().unwrap();
        if v.len() > 1 {
          let fino=v.get(0) as u64;
          let errno=v.get(1) as i32;
          if (*hm).contains_key(&fino) {
            let b = (*hm).get(&fino).unwrap();
            (_, baz) = (*b).clone();
          }
          eprintln!("\nReceiver Error: {:?}\nfile: {:?} msg: {}",
            i.message().unwrap(), baz, io::Error::from_raw_os_error(errno) );
        } else {
          eprintln!("\nReceiver Error: {:?}", i.message().unwrap());
        }
      }
      process::exit(1);


    } else {
      info!("file_check: Got unexpected type={t}, ignoring");
    }
    unsafe{ meta_complete(); }
    return 1i64;
  }

  let dst:[MaybeUninit<u8>; 131072] = [{ std::mem::MaybeUninit::uninit() }; 131072];
  let mut dst = unsafe { std::mem::transmute::
    <[std::mem::MaybeUninit<u8>; 131072], [u8; 131072]>(dst) };

  let res = zstd_safe::decompress(dst.as_mut_slice(),
    unsafe{slice::from_raw_parts(ptr.add(16), sz as usize)} );

  _ = res.expect("decompress failed");

  let fs = flatbuffers::root::<file_spec::ESCP_file_list>(&dst).unwrap();

  for e in fs.files().unwrap() {

    let (rx_fino, rx_sz, rx_crc, rx_complete, errno) =
        (e.fino(), e.sz(), e.crc(), e.complete(), e.errno());
    debug!("file_check on {} {} {:#X} {} {}", rx_fino, rx_sz, rx_crc, rx_complete, errno);

    if errno > 0 {
      if e.errmsg().unwrap().is_empty() {
        let error = io::Error::from_raw_os_error(errno);

        eprintln!("\nReceiver error writing '{}': {}",
          e.name().unwrap(), error);
      } else {
        eprintln!("\nReceiver err writing '{}': {}:{}",
          e.name().unwrap(), e.errmsg().unwrap(), errno);
      }
      process::exit(1);
    }

    if (rx_fino == 0) && (rx_crc == 0) {
      debug!("Receiver confirmed an empty file");
      *files_ok += 1;
      continue;
    }

    loop {
      // loop until the hm contains key or fc_out returns error
      let (tx_fino, crc);

      if (*hm).contains_key(&rx_fino) {
        let (c, _) = (*hm).get(&rx_fino).unwrap();
        if *c != -1 {
          break;
        }
      }

      match fc_out.recv_timeout(std::time::Duration::from_millis(20)) {
        Ok((a,b)) => { (tx_fino, crc) = (a, b); }
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
          continue;
        }
        Err(_) => { debug!("file_check: fc_out empty; returning"); return -1i64; }
      }

      debug!("fc_pop() returned {} {:#X}", tx_fino, crc );

      if (*hm).contains_key(&tx_fino) {
        let (_, n) = (*hm).get(&tx_fino).unwrap();
        (*hm).insert( tx_fino, (crc as i64, n.to_string()) );
      } else {
        (*hm).insert( tx_fino, (crc as i64, String::new()) );
      }

      if rx_fino == tx_fino {
        break;
      }
    }

    let (crc, _) = (*hm).get(&rx_fino).unwrap();
    let crc = *crc as u32;

    /*
    if sz as i64 != rx_sz {
      error!("\rsz mismatch on {} {}!={}\n", rx_fino, sz, rx_sz);
      return 0;
    }
    */

    if crc != rx_crc {
      // Test always valid because if CRC checksum == disabled then 0 == 0
      error!("CRC mismatch on {} (computed) {:#010X}!={:#010X} (received)", rx_fino, crc, rx_crc);
      eprintln!("\n\rCRC mismatch on {} (computed) {:#010X}!={:#010X} (received)", rx_fino, crc, rx_crc);
      return -1i64;
    }

    *files_ok += 1;
    debug!("Matched successfully {}", rx_fino);
    _ = (*hm).remove(&rx_fino);
  }

  unsafe{ meta_complete(); }

  1i64
}

fn send_file_complete( fc2_out: &crossbeam_channel::Receiver<(u64, u64)> ) {
  let mut vec = VecDeque::new();

  loop {
    let (fino, blocks);
    match fc2_out.recv_timeout(std::time::Duration::from_micros(50)) {
      Ok((a,b)) => { (fino, blocks) = (a, b); }
      Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
        break;
      }
      Err(_) => { debug!("send_file_complete: fc_out empty; returning"); return; }
    }
    vec.push_back( (fino, blocks) );

    if vec.len() > 2600 {
      break;
    }
  }

  vec.make_contiguous().sort_by_key(|k| k.0);

  if !vec.is_empty() {
    let mut v = Vec::new();
    let mut builder = flatbuffers::FlatBufferBuilder::with_capacity(8192);

    for (a,b) in &vec {
      v.push(
        file_spec::File::create( &mut builder,
          &file_spec::FileArgs{
                fino: *a,
                blocks: *b as i64,
                ..Default::default()
      }));
    }

    let fi   = Some(builder.create_vector( &v ));
    let bu = file_spec::ESCP_file_list::create(
      &mut builder, &file_spec::ESCP_file_listArgs{
        files: fi,
        ..Default::default()
      }
    );
    builder.finish( bu, None );
    let buf = builder.finished_data();

    let dst:[MaybeUninit<u8>; 49152] = [{ std::mem::MaybeUninit::uninit() }; 49152];
    let mut dst = unsafe { std::mem::transmute::
      <[std::mem::MaybeUninit<u8>; 49152], [u8; 49152]>(dst) };

    let res = zstd_safe::compress( &mut dst, buf, 3 );

    let compressed_sz = res.expect("Compression failed");
    let hdr = to_header( compressed_sz as u32, msg_file_spec | msg_compressed );
    unsafe{
      meta_send(dst.as_ptr() as *mut i8, hdr.as_ptr() as *mut i8, compressed_sz as i32)
    };

    debug!("send_file_completions: orig: {} compressed: {} ({:0.02}) count: {}",
      buf.len(), compressed_sz, compressed_sz as f64 / buf.len() as f64, vec.len());
  }



}

fn file_check(
    hm: &mut HashMap<u64, (i64, String)>,
    run_until: std::time::Instant,
    files_ok: &mut u64,
    fc_out:  &crossbeam_channel::Receiver<(u64, u32)>,
    fc2_out: &crossbeam_channel::Receiver<(u64, u64)> ) -> u64
{

  let res = handle_msg_from_receiver( hm, files_ok, fc_out );

  if res < 0 {
    info!("file_check: Got an error!");
    return 0;
  }

  if res == 0 {
    let interval = run_until - std::time::Instant::now();
    if interval.as_secs_f32() > 0.0 {
      send_file_complete( fc2_out );
    } else {
      debug!("file_check: time is over (A): {}", interval.as_secs_f32());
      return 1;
    }

    let interval = run_until - std::time::Instant::now();
    if interval.as_secs_f32() > 0.0 {
      debug!("file_check: still have {}s left", interval.as_secs_f32());
      thread::sleep(interval);
    } else {
      debug!("file_check: time is over (B): {}", interval.as_secs_f32());
    }
  }

  1
}

pub fn iterate_dir_worker(  dir_out:  crossbeam_channel::Receiver<(PathBuf, PathBuf)>,
                        files_in: crossbeam_channel::Sender<(PathBuf, PathBuf, String)>,
                        args:     logging::dtn_args_wrapper ) {

  let (opendir, readdir, closedir);
  unsafe {
    opendir = (*(*args.args).fob).opendir.unwrap();
    closedir  = (*(*args.args).fob).closedir.unwrap();
    readdir   = (*(*args.args).fob).readdir.unwrap();
  }

  loop {
    let ( filename, prefix );
    match dir_out.recv() {
      Ok((p,f)) => { (prefix, filename) = (p, f); }
      Err(_) => { debug!("iterate_dir_worker: !dir_out, worker end."); return; }
    }

    let ( fi_str, p_str ) = (filename.to_str().unwrap(), prefix.to_str().unwrap());

    // debug!("iterate_dir_worker: open {filename}, fd={fd}");
    let combined = prefix.join(filename.clone());
    let combined_str = combined.to_str().unwrap();

    let mut dir: *mut __dirstream = std::ptr::null_mut();
    while dir.is_null() {
      let c_str = CString::new(combined_str).unwrap();

      dir = unsafe {
        opendir( c_str.as_ptr() )
      };

      if dir.is_null() {
        if std::io::Error::last_os_error().raw_os_error().unwrap() == 24 {
          debug!("iterate_dir_worker: err: open files > max on '{combined_str}' ({})",
                 "Typically this is a transient error.");
        } else {
          error!("iterate_dir_worker: Got an error opening '{combined_str}' {:?}",
                 std::io::Error::last_os_error().raw_os_error().unwrap());
          process::exit(1);
        }
        thread::sleep(std::time::Duration::from_millis(20));
      }
    }
    debug!("iterate_dir_worker: iterate {combined_str}");

    loop {
      let fi = unsafe { readdir( dir ) };
      if fi.is_null() {
        break;
      }

      unsafe {
        let c_str = CStr::from_ptr((*fi).d_name.as_ptr());
        let s = c_str.to_str().unwrap().to_string();

        if (s == ".") || (s == "..") {
          continue;
        }
        let new_path = filename.join(s);
        let path_name = new_path.to_str().unwrap();

        let d_type = (*fi).d_type as u32;
        if (d_type == DT_REG) || (d_type == DT_DIR) || (d_type == DT_LNK) || (d_type == DT_UNKNOWN) {
          debug!("iterate_dir_worker: added {p_str} {path_name}");
          _ = files_in.send((prefix.clone(), new_path, String::new()));
        } else {
          debug!("iterate_dir_worker: ignoring {p_str} {path_name}");
        }
      }
    }

    let _ = GLOBAL_FILEOPEN_TAIL.fetch_add(1, SeqCst);
    if unsafe{ closedir(dir) } != 0 {
      info!("iterate_dir_worker: error closing directory {p_str} {fi_str}");
    } else {
      debug!("iterate_dir_worker: Finished traversing {p_str} {fi_str}");
    }
  }
}

pub fn iterate_file_worker(
  files_out: crossbeam_channel::Receiver<(PathBuf, PathBuf, String)>,
  dir_in:    crossbeam_channel::Sender<(PathBuf, PathBuf)>,
  msg_in:    crossbeam_channel::Sender<(String, u64, stat)>,
  args:      logging::dtn_args_wrapper,
) {

  let mode:i32 = 0;
  let (mut direct_mode, mut recursive) = (true, false);
  let (open, close_fd);
  let mut exit_ready = false;
  let id = GLOBAL_FILEOPEN_ID.fetch_add(1, SeqCst);

  unsafe {
    if (*args.args).nodirect  { direct_mode = false; }
    if (*args.args).recursive { recursive   = true;  }
    open     = (*(*args.args).fob).open.unwrap();
    close_fd = (*(*args.args).fob).close_fd.unwrap();
  }

  let mut fd;
  let (mut filename, mut prefix, mut c_str, mut destname);

  loop {

    match files_out.recv_timeout(std::time::Duration::from_millis(4)) {
      Ok((p, f, d)) => { (prefix, filename, destname) = (p, f, d); }
      Err(crossbeam_channel::RecvTimeoutError::Timeout) => {

        if GLOBAL_FILEOPEN_TAIL.load(SeqCst) ==
           GLOBAL_FILEOPEN_CLEANUP.load(SeqCst) {

          if !exit_ready {
            _ = GLOBAL_FILEOPEN_MASK.fetch_or(1 << id, SeqCst);
            debug!("iterate_file_worker: Worker {} ready to exit", id);
            exit_ready = true;
          }

          let mask = GLOBAL_FILEOPEN_MASK.load(SeqCst);
          if mask ==  ((1 << GLOBAL_FILEOPEN_COUNT)  - 1) {
            debug!("iterate_file_worker: All workers finished, exiting");
            break;
          }

        }
        continue;
      }
      Err(_) => { debug!("iterate_file_worker: !files_out, worker end."); return; }
    }

    if exit_ready {
      _ = GLOBAL_FILEOPEN_MASK.fetch_and(!(1 << id), SeqCst);
      exit_ready = false;
      debug!("iterate_file_worker: Worker {} is unready", id);
    }

    let full_path = prefix.join(&filename);
    if filename.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
      eprintln!("iterate_file_worker: Ignoring {:?}, outside of prefix {:?}",
            full_path, prefix);
      info!("iterate_file_worker: Ignoring {:?}, outside of prefix {:?}",
            full_path, prefix);
      continue;
    }

    let meta = match fs::metadata(&full_path) {
      Ok(m) => m,
      Err(e) => {
        info!("iterate_file_worker: Ignoring p={:?} f={:?}, {}", prefix, filename, e);
        eprintln!("iterate_file_worker: Ignoring p={:?} f={:?}, {}", prefix, filename, e);
        GLOBAL_FILEOPEN_ERRORS.fetch_add(1, SeqCst);
        continue;
      }
    };

    if !meta.is_file() && !meta.is_dir() {
      info!("Ignoring non-regular file {:?}", full_path);
      eprintln!("\rIgnoring non-regular file {:?}", full_path);
      continue;
    }

    c_str = CString::new(full_path.to_str().unwrap()).unwrap();

    unsafe {
      let mut st: stat = std::mem::zeroed();

      let mut open_failed = false;
      loop {
        if direct_mode {
          fd = open(c_str.as_ptr(), (*args.args).flags | libc::O_DIRECT, mode);
          if (fd == -1) && (*libc::__errno_location() == 22) {
            direct_mode = false;
            fd = open(c_str.as_ptr(), (*args.args).flags, mode);
          }
        } else {
          fd = open(c_str.as_ptr(), (*args.args).flags, mode);
        }

        if fd == -1 {
          if std::io::Error::last_os_error().raw_os_error().unwrap() == 24 {
            debug!("Open failed on {:?} {:?}; retrying.", c_str,
                     std::io::Error::last_os_error() );
            thread::sleep(std::time::Duration::from_millis(20));
            continue;
          }
          error!("trying to open {:?} {:?}", c_str,
                   std::io::Error::last_os_error() );
          eprintln!("trying to open {:?} {:?}", c_str,
                     std::io::Error::last_os_error() );
          GLOBAL_FILEOPEN_ERRORS.fetch_add(1, SeqCst);
          open_failed = true;
          break;
        }

        break;
      }

      if open_failed {
        continue;
      }

      let res = ((*(*(args.args)).fob).fstat.unwrap())( fd, &mut st as * mut _ );
      if res == -1 {
        error!("trying to stat {:?} {}", c_str,
                  std::io::Error::last_os_error().raw_os_error().unwrap() );
        _ = close_fd(fd);
        GLOBAL_FILEOPEN_ERRORS.fetch_add(1, SeqCst);
        continue;
      }

      let f = c_str.to_str().unwrap();
      match st.st_mode & libc::S_IFMT {

        libc::S_IFDIR => {
          if recursive {
            let depth = filename.components().count();
            if depth >= MAX_DIR_DEPTH {
              error!("Maximum directory depth exceeded: {} levels at {:?}", MAX_DIR_DEPTH, filename);
              eprintln!("\rMaximum directory depth exceeded: {} levels", MAX_DIR_DEPTH);
              GLOBAL_FILEOPEN_ERRORS.fetch_add(1, SeqCst);
            } else {
              let dir_name = filename.to_str().unwrap().to_string();
              _ = msg_in.send((dir_name, 0, st));
              let _ = GLOBAL_FILEOPEN_CLEANUP.fetch_add(1, SeqCst);
              _ = dir_in.send((prefix, filename));
            }
          } else {
            info!("Ignoring directory {f} because recursive mode not set");
            eprintln!("\rIgnoring directory {f} because recursive mode not set");
          }
          if close_fd(fd) == -1 {
            info!("Error closing file descriptor (directory)");
          }
          continue;
        }
        libc::S_IFREG => { /* add */ }

        _ => {
          info!("Ignoring {:#X} {f}", st.st_mode & libc::S_IFMT);
          eprintln!("\rIgnoring {:#X} {f}", st.st_mode & libc::S_IFMT);
          if close_fd(fd) == -1 {
            info!("Error closing file descriptor (catch-all)");
          }
          continue;
        }

      }

      let fname = filename.to_str().unwrap();
      let fino = 1+GLOBAL_FINO.fetch_add(1, SeqCst);

      let mut res;
      let mut timeout = 160.3;
      loop {
        res = file_addfile( fino, fd, 0, 0 );
        if !res.is_null() {
          break;
        }
        timeout *= 1.05771;
        if timeout > 275000.0 {
          timeout /= 2.0;
        }
        thread::sleep(std::time::Duration::from_micros(timeout as u64)); // Wait: queues to clear
      }


      if destname.is_empty() {
        _ = msg_in.send( (fname.to_string(), fino, st) );
        debug!("addfile: {fname} fn={fino} sz={:?} slot={}",
          st.st_size, (*res).position);
      } else {
        debug!("addfile_destname: {destname} fn={fino} sz={:?} slot={}",
          st.st_size, (*res).position);

        let mut combined = String::new();
        combined.push_str(destname.as_str());
        combined.push_str("\0");
        combined.push_str(fname);

        _ = msg_in.send( (combined, fino, st) );
      }
    }
  }

  debug!("iterate_file_worker: exiting");
}

fn iterate_files ( flags: &EScp_Args,
                    args: logging::dtn_args_wrapper,
           mut dest_path: String,
                mut sout: &std::fs::File,
                 fc_hash: &mut HashMap<u64, (i64, String)>,
                  fc_out: &crossbeam_channel::Receiver<(u64, u32)>,
                 fc2_out: &crossbeam_channel::Receiver<(u64, u64)>
                 ) -> (i64,u64,u64,u64) {

  let msg_out;
  let mut files_ok:u64=0;
  let (files_in, files_out) = crossbeam_channel::bounded(15000);

  reset_fileopen_state();

  {
    // Spawn helper threads
    let (dir_in, dir_out) = crossbeam_channel::unbounded();

    let msg_in;
    (msg_in, msg_out) = crossbeam_channel::bounded(400);

    _ = GLOBAL_FILEOPEN_CLEANUP.fetch_add(1, SeqCst);

    for j in 0..GLOBAL_FILEOPEN_COUNT{
      let nam = format!("file_{}", j as i32);
      let a = args;
      let fo = files_out.clone();
      let di = dir_in.clone();
      let mi = msg_in.clone();
      thread::Builder::new().name(nam).spawn(move ||
        iterate_file_worker(fo, di, mi, a)).unwrap();
    }

    for j in 0..GLOBAL_DIROPEN_COUNT{
      let nam = format!("dir_{}", j as i32);
      let a = args;
      let dir_o = dir_out.clone();
      let fi = files_in.clone();

      thread::Builder::new().name(nam).spawn(move ||
        iterate_dir_worker(dir_o, fi, a)).unwrap();
    }

    debug!("iterate_files: source={:?} ({:?}) dest={:?}", flags.source, flags.source.len(), dest_path);

    let recursive = unsafe { (*args.args).recursive };
    let single_source = flags.source.len() == 1 && flags.file_list.is_empty();

    for fi in &flags.source {
      if fi.is_empty() { continue; };

      let fi_path = match fs::canonicalize(PathBuf::from(fi)) {
        Ok(a) => { a }
        Err(e) => {
          let errmsg = format!("\rCould not open file='{}': {}", fi, e);
          info!("{errmsg}");
          eprintln!("\n{errmsg}");
          fi.into()
        }
      };

      if single_source && !recursive {
        _ = files_in.send(
              (fi_path.parent().unwrap().to_path_buf(),
               std::path::Path::new(fi_path.file_name().unwrap().to_str().unwrap()).to_path_buf(),
               dest_path
              ));
         dest_path = String::from("");
      } else if single_source && recursive && fi_path.is_dir() && !dest_path.is_empty() {
        if let Some(dir_name) = fi_path.file_name().and_then(|n| n.to_str()) {
          dest_path = encode_recursive_root(&dest_path, dir_name);
        }
        _ = files_in.send((fi_path, PathBuf::new(), String::new()));
      } else {
        _ = files_in.send(
              (fi_path.parent().unwrap().to_path_buf(),
               std::path::Path::new(fi_path.file_name().unwrap().to_str().unwrap()).to_path_buf(),
               String::new()
              ));
      }
    }
  }

  let mut file_list = Vec::new();
  if !flags.file_list.is_empty() {

    let mut file;
    let mut content = String::new();

    match std::fs::File::open( &flags.file_list ) {
        Ok(value) => { file = value }
        Err(e) =>  {
          info!("Error opening file_list, err={:?}", e);
          eprintln!("\nError opening file_list, err={:?}", e);
          thread::sleep(std::time::Duration::from_millis(2));
          process::exit(1);
        }
    }
    let _ = file.read_to_string(&mut content);

    let mut is_yaml = true;
    let mut yaml = None;
    match yaml_rust2::YamlLoader::load_from_str(&content) {
        Ok(value) => { yaml = Some(value) }
        Err(_) => { is_yaml = false }
    }

    if is_yaml {
      /* Process YAML */
      for i in yaml.unwrap() {
        for j in i {
          match j {
            yaml_rust2::Yaml::Array(x) => {
              if x.len() >= 2 {
                match (x[0].as_str(), x[1].as_str()) {
                  (Some(a),Some(b)) => {
                    file_list.push([String::from(a), String::from(b)])
                  }
                  _ => { println!("Error parsing YAML line {:?}", x); }
                }
              } else if x.len() >= 1 {
                match x[0].as_str() {
                  Some(a) => {
                    file_list.push([String::from(a), String::new()])
                  }
                  _ => { println!("Error parsing YAML line {:?}", x); }
                }
              }
            }
            yaml_rust2::Yaml::String(value) => {
              file_list.push([String::from(value), String::new()])
            }
            _ => { println!("Error parsing YAML line: {:?}", j) }
          }
        }
      }
    } else {  // Process new-line
      let nl = content.split("\n");
      for i in nl {
        if !i.is_empty() {
          file_list.push([String::from(i).trim_end_matches("\r").to_string(), String::new()]);
        }
      }
    }

    debug!("file_list parsed as: {:?}", file_list);
  }


  let mut bytes_total=0;
  let mut files_total=0;
  let mut dirs_total=0;
  let mut files_sent=0;

  let mut builder = flatbuffers::FlatBufferBuilder::with_capacity(1);

  let mut do_break = false;
  let mut did_init = false;
  let mut counter: i64 = 0;
  let mut counter_max = 8;
  let mut vec = VecDeque::new();

  let start = std::time::Instant::now();

  let _ = GLOBAL_FILEOPEN_TAIL.fetch_add(1, SeqCst);

  let mut last_update = std::time::Instant::now();

  loop {
    loop {  // Try to add files from file_list (if any)
      let i = match file_list.pop() {
        Some(v) => { v }
        _ => { break }
      };

      let res;
      {
        let pb = std::path::Path::new(&i[0]);
        res = files_in.send(
          (pb.parent().unwrap().to_path_buf(),
           std::path::Path::new(pb.file_name().unwrap().to_str().unwrap()).to_path_buf(),
           i[1].clone() ));
      }

      if res == Ok(()) {
        debug!("add: {:?} {:?}", i[0], i[1]);
      } else {
        file_list.push(i);
        break;
      }
    }


    if !flags.quiet && (last_update.elapsed().as_secs_f32() > 0.15) {
      last_update = std::time::Instant::now();

      let a = unsafe { human_write( files_total, true )};
      let mut rate = "0";

      if files_total >= 1 {
        unsafe {
          let b = human_write(
            (files_total as f32/start.elapsed().as_secs_f32()) as u64, true);
          rate = CStr::from_ptr(b).to_str().unwrap();
        }
      }

      let tot  = unsafe { CStr::from_ptr(a).to_str().unwrap() };
      let mut transfer = String::from("");

      let bytes_now = unsafe { get_bytes_io(args.args) };
      let mut elapsed = "".to_string();
      if bytes_now > 0 {

        let duration = start.elapsed();
        let rate = bytes_now as f32/duration.as_secs_f32();
        let units = if flags.bits { "bits" } else { "B" };

        let tmp = unsafe { human_write(rate as u64, !flags.bits) };
        let rate_str= unsafe { CStr::from_ptr(tmp).to_str().unwrap() };

        let tmp = unsafe { human_write(bytes_now as u64, true) };
        let tot_str= unsafe { CStr::from_ptr(tmp).to_str().unwrap() };

        transfer = format!("Bytes: {}B {}{}/s",
                           tot_str, rate_str, units);

        let seconds = (duration.as_secs_f32() % 60.0) as i32;
        let minutes = (duration.as_secs_f32() / 60.0) as i64;
        elapsed = format!("{:02}:{:02}", minutes, seconds);
      }

      let l = format!("\rIterating ... Files: {tot} ({rate}/s)   {transfer} {elapsed} ");
      _ = sout.write(l.as_bytes());
      _ = sout.flush();
    }


    loop {
      let (fi, fino, st);

      if !did_init {
        builder = flatbuffers::FlatBufferBuilder::with_capacity(8192);
        did_init = true;
      }

      match msg_out.recv_timeout(std::time::Duration::from_micros(97)) {
        Ok((a,b,c)) => { (fi, fino, st) = (a,b,c); }
        Err(crossbeam_channel::RecvTimeoutError::Timeout) => {

          if file_check(
            fc_hash,
            std::time::Instant::now() + std::time::Duration::from_millis(2),
            &mut files_ok,
            fc_out, fc2_out
          ) != 1 {
            eprintln!("Exiting because of CRC mismatch");
            thread::sleep(std::time::Duration::from_millis(2));
            process::exit(1);
          }

          break;
        }

        Err(_) => {
          debug!("iterate_files: Got an abnormal from msg_out.recv, assume EOQ");
          do_break = true;
          break;
        }
      }

      if fino > 0 {
        if (*fc_hash).contains_key(&fino) {
          let (crc, _) = (*fc_hash).get(&fino).unwrap();
          (*fc_hash).insert( fino, ( *crc, fi.clone() ) );
        } else {
          (*fc_hash).insert( fino, ( -1, fi.clone() ) );
        }
        files_total += 1;
        bytes_total += st.st_size;
      } else {
        dirs_total += 1;
      }

      vec.push_back( (fino, fi, st) );
      counter += 1;

      if counter > counter_max {
        counter_max = 300;
        break;
      }
    }

    if counter > 0 {
      vec.make_contiguous().sort_by_key(|k| k.0);

      let mut v = Vec::new();
      let mut iterations = 0;

      for (a,b,c) in &vec {
        if (*a>0) && (*a != (files_sent+1)) {
          break;
        }

        did_init = false;
        iterations+=1;

        if *a>0 {
          files_sent+=1;
        }

        let name = Some(builder.create_string((*b).as_str()));
        if flags.preserve {
          v.push(
          file_spec::File::create( &mut builder,
            &file_spec::FileArgs{
                  fino: *a,
                  name,
                  sz: c.st_size,
                  mode: c.st_mode,
                  uid: c.st_uid,
                  gid: c.st_gid,
                  atim_sec: c.st_atim.tv_sec,
                  atim_nano: c.st_atim.tv_nsec,
                  mtim_sec: c.st_mtim.tv_sec,
                  mtim_nano: c.st_mtim.tv_nsec,
                  ..Default::default()
            }));
        } else {
          v.push(
          file_spec::File::create( &mut builder,
            &file_spec::FileArgs{
                  fino: *a,
                  name,
                  sz: c.st_size,
                  ..Default::default()
            }));
        }
      }

      if iterations == 0 {
        continue;
      }

      for _ in 0..iterations {
        vec.pop_front();
      }

      let root = Some(builder.create_string((dest_path).as_str()));
      let fi   = Some(builder.create_vector( &v ));
      let bu = file_spec::ESCP_file_list::create(
        &mut builder, &file_spec::ESCP_file_listArgs{
          root,
          files: fi,
          complete: do_break,
          ..Default::default()
        }
      );
      builder.finish( bu, None );

      let buf = builder.finished_data();

      if buf.len() > 160 {

        let dst:[MaybeUninit<u8>; 49152] = [{ std::mem::MaybeUninit::uninit() }; 49152 ];
        let mut dst = unsafe { std::mem::transmute::
          <[std::mem::MaybeUninit<u8>; 49152], [u8; 49152]>(dst) };

        // let dst = Vec::<u8>::with_capacity(49152);

        let res = zstd_safe::compress( &mut dst, buf, 3 );

        let compressed_sz = res.expect("Compression failed");
        let hdr = to_header( compressed_sz as u32, msg_file_spec | msg_compressed );
        debug!("iterate_files: Sending compressed meta {}/{}, size {}/{} #{}",
               counter, files_total, buf.len(), compressed_sz, iterations);
        unsafe{ meta_send(dst.as_ptr() as *mut i8, hdr.as_ptr() as *mut i8, compressed_sz as i32) };
      } else {
        let hdr = to_header( buf.len() as u32, msg_file_spec );

        debug!("iterate_files: Sending file meta data for {}/{}, size is {} #={}",
               counter, files_total, buf.len(), iterations);
        unsafe{ meta_send(buf.as_ptr() as *mut i8, hdr.as_ptr() as *mut i8, buf.len() as i32) };
      }

      counter -= iterations;
    }

    if do_break {
      debug!("iterate_files: do_break flagged");
      break;
    }
  }

  debug!("iterate_files: is finished");
  (bytes_total, files_total, files_ok, dirs_total)
}



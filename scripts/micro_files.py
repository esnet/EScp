#!/usr/bin/python3

import os
import random
import sys
import tempfile

FILE_SZ_MAX = 4096
DIR_COUNT = 64


def find_memfs_dir():
  memfs_types = {"tmpfs", "ramfs"}
  mounts = {}
  try:
    with open("/proc/mounts", "r") as f:
      for line in f:
        parts = line.split()
        if len(parts) >= 3:
          mounts[parts[1]] = parts[2]
  except OSError:
    pass

  for candidate in ("/tmp", "/dev/shm"):
    if mounts.get(candidate) in memfs_types and os.access(candidate, os.W_OK | os.X_OK):
      return candidate
  return tempfile.gettempdir()


def calc_file_plan(root, dir_count=DIR_COUNT, file_sz_max=FILE_SZ_MAX):
  st = os.statvfs(root)
  avail_inodes = st.f_favail or st.f_ffree
  block_size = st.f_frsize or st.f_bsize
  avail_bytes = st.f_bavail * block_size

  bytes_per_file = max(file_sz_max, 4096)
  target_by_space = (avail_bytes // 8) // bytes_per_file
  target_by_inodes = avail_inodes // 4

  if target_by_inodes > 0 and target_by_space > 0:
    total_files = min(target_by_inodes, target_by_space)
  else:
    total_files = max(target_by_inodes, target_by_space, dir_count * 1024)

  usable_files = max(total_files - dir_count, dir_count)
  files_per_dir = max(usable_files // dir_count, 1)
  return dir_count, files_per_dir


def main():
  if len(sys.argv) > 1:
    root = sys.argv[1]
    os.makedirs(root, exist_ok=True)
  else:
    root = tempfile.mkdtemp(dir=find_memfs_dir(), prefix="escp_test_")

  dirs, files_per_dir = calc_file_plan(root)
  for j in range(dirs):
    subdir = os.path.join(root, "%02X" % j)
    os.makedirs(subdir, exist_ok=True)
    for i in range(files_per_dir):
      with open(os.path.join(subdir, "test-%08X" % i), "wb") as fi:
        sz = random.randint(0, FILE_SZ_MAX)
        fi.write(os.urandom(sz))

  print(root)


if __name__ == "__main__":
  main()


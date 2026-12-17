# GCSF Integration Tests

Comprehensive end-to-end tests that validate all common filesystem operations on a mounted GCSF instance.

## Prerequisites

1. **Build GCSF**
   ```bash
   cargo build --release
   ```

2. **Set up authentication**
   ```bash
   cargo run --release -- login test_session
   ```

3. **Configure GCSF**

   Edit `~/.config/gcsf/gcsf.toml`:
   ```toml
   rename_identical_files = true
   sync_interval = 5
   ```

   Note: Keep `read_cache_max_bytes` at or below the default `64 MiB` so Test 17's 66 MiB file bypasses the whole-file cache and exercises HTTP `Range` reads. (`rename_identical_files = true` is optional for this suite.)

## Running the Tests

```bash
# Terminal 1: Mount GCSF
mkdir -p ~/gcsf_test_mount
cargo run --release -- mount ~/gcsf_test_mount -s test_session

# Terminal 2: Run tests
cd tests/integration
./test_filesystem_operations.sh --accept-risk ~/gcsf_test_mount

# Terminal 1: Unmount when done
fusermount -u ~/gcsf_test_mount
# Or press Ctrl+C in the mount terminal
```

## What Gets Tested

The test suite includes **18 test categories** covering all typical filesystem operations:

1. **File Creation** - touch (exact 0-byte size & empty read), echo, printf, heredoc
2. **File Writing** - overwrite, shorter overwrite, append, multiple appends, Drive persistence check
3. **File Reading** - cat, head, tail, wc, grep
4. **File & Directory Moving / Renaming** - mv within/across directories, non-empty directory move, `EEXIST` collision refusal
5. **File Deletion & Virtual Trash** - single files, Trash move + permanent delete (when `skip_trash = false`), wildcards, selective deletion
6. **Directory Operations & Error Guards** - mkdir, nested dirs, `ENOTEMPTY` on non-empty rmdir, `EISDIR` on rm dir, rmdir, rm -rf
7. **Large Files** - 1MiB and 10MiB random data, exact byte sizes, head verification, copy checksum & Drive persistence
8. **Special Characters** - spaces, dots, parentheses in filenames
9. **Content Integrity** - exact byte comparison for ASCII, Unicode, and binary (`\x00`/`\xFF`) data + Drive persistence
10. **Concurrent Operations** - parallel file creation with writer exit-code checks and exact byte verification
11. **Copy Operations** - cp, cp -r for files and directories
12. **Unique File Naming** - unique files don't get `.1` suffixes
13. **Same Filename, Different Directories** - files in different dirs don't get suffixes
14. **Nested Directories** - same filename in nested paths behaves correctly
15. **Large File Sequential Read** - a cached 64MiB file reads back intact and fast, including after a partial overwrite persisted to Drive
16. **Drive Metadata Extended Attributes** - `user.gcsf.*` checksums, `listxattr`, pending-write checksum suppression + `fsync` restoration, and directory xattrs (requires `getfattr` on Linux or `xattr` on macOS)
17. **Chunked HTTP Range Reads (>64MiB Uncached File)** - uploads a 66MiB file (verifying Drive persistence), tests tail read, single-syscall 4MiB chunk-boundary `pread()`, unflushed pending-write overlay across Range chunks, full 17-chunk read + LRU chunk eviction/re-fetch, truncate shrink (`66MiB -> 65MiB`), and truncate extend (`65MiB -> 66MiB`) straddling the old EOF
18. **O_SYNC Writes, Truncate-to-Zero, Sparse Writes, and `statfs`** - `O_SYNC` write persistence, `truncate -s 0` + rewrite, sparse write past EOF, and `df` (`statfs`)

## Expected Output

```
================================================
  GCSF Comprehensive Filesystem Operations Test
================================================

=== TEST 1: Basic file creation ===
✓ PASS: Empty file created with touch
✓ PASS: File created with echo redirect
✓ PASS: Echo redirect content
...

=== TEST 14: Same filename in nested directories ===
✓ PASS: data.txt in a/b/c
✓ PASS: data.txt in a/b/d
✓ PASS: data.txt in x/y/z
...

================================================
  Test Summary
================================================
Tests run:    18
Tests passed: 130+
Tests failed: 0
Pass rate:    100%

✓✓✓ All tests passed! GCSF is working correctly ✓✓✓
```

## Troubleshooting

### "Mount point does not exist"
```bash
mkdir -p ~/gcsf_test_mount
```

### "Permission denied"
```bash
chmod +x ./test_filesystem_operations.sh
```

### "Authentication failed"
```bash
cargo run --release -- logout test_session
cargo run --release -- login test_session
```

### Tests fail with "file does not exist"
- Verify mount is active: `mount | grep gcsf`
- Check config has `rename_identical_files = true`
- Try increasing `sync_interval` in config if operations are too fast

### Mount is slow or unresponsive
- Check network connection
- Enable debug logging: set `debug = true` in config
- Check Google Drive API quota/rate limits

## Cleanup

The test script automatically cleans up on exit. If cleanup fails:

```bash
rm -rf ~/gcsf_test_mount/gcsf_ops_test_*
```

## Notes

- Tests run in an isolated directory with timestamp to avoid conflicts
- All tests continue even if some fail
- Total runtime: typically <10 minutes depending on network speed
- The `--accept-risk` flag is required as tests modify your Google Drive
- With default `skip_trash = false`, cleanup moves deleted test files (~200 MiB across Tests 15 and 17) into Google Drive Trash; empty Trash periodically if testing repeatedly

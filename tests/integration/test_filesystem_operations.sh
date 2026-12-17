#!/bin/bash
#
# Comprehensive GCSF Filesystem Operations Test Suite
#
# Tests all common filesystem operations that a typical user would perform:
# - Creating files and directories
# - Writing to files (new, overwrite, shorter overwrite, append, O_SYNC, sparse)
# - Reading from files (cached, uncached HTTP Range, pending-write overlay)
# - Moving and renaming files and directories (including EEXIST collision guard)
# - Deleting files, directories, and virtual Trash lifecycle
# - Validating file contents, exact sizes, and Drive xattr persistence
# - Edge cases and POSIX error conditions
#
# REQUIREMENTS:
# - gcsf must be mounted at the specified mount point
# - Default read_cache_max_bytes <= 64MiB (so Test 17's 66MiB file bypasses whole-file cache)
#
# USAGE:
#   ./test_filesystem_operations.sh --accept-risk <mount_point>
#

set -euo pipefail

# Colors for output
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
NC='\033[0m' # No Color

# Test counters
TESTS_RUN=0
TESTS_PASSED=0
TESTS_FAILED=0

# Parse arguments strictly
ACCEPT_RISK=false
MOUNT_POINT=""

while [ $# -gt 0 ]; do
    case "$1" in
        --accept-risk)
            ACCEPT_RISK=true
            ;;
        -h|--help)
            echo "Usage: $0 --accept-risk <mount_point>"
            echo "Example: $0 --accept-risk ~/gcsf_mount"
            exit 0
            ;;
        -*)
            echo -e "${RED}ERROR: Unknown flag '$1'${NC}" >&2
            echo "Usage: $0 --accept-risk <mount_point>" >&2
            exit 1
            ;;
        *)
            if [ -n "$MOUNT_POINT" ]; then
                echo -e "${RED}ERROR: Unexpected extra argument '$1'${NC}" >&2
                echo "Usage: $0 --accept-risk <mount_point>" >&2
                exit 1
            fi
            MOUNT_POINT="$1"
            ;;
    esac
    shift
done

# Check arguments
if [ -z "$MOUNT_POINT" ]; then
    echo "Usage: $0 [--accept-risk] <mount_point>"
    echo "Example: $0 --accept-risk ~/gcsf_mount"
    exit 1
fi

# Safety check - require explicit confirmation
if [ "$ACCEPT_RISK" = false ]; then
    echo -e "${YELLOW}╔═══════════════════════════════════════════════════════════════╗${NC}"
    echo -e "${YELLOW}║${NC}  ${RED}⚠ WARNING: This test will modify your Google Drive${NC}          ${YELLOW}║${NC}"
    echo -e "${YELLOW}╚═══════════════════════════════════════════════════════════════╝${NC}"
    echo ""
    echo -e "${CYAN}This test script will:${NC}"
    echo "  • Create files and directories in your mounted Google Drive"
    echo "  • Write, modify, truncate, and delete test data"
    echo "  • Move files and directories"
    echo "  • Create files up to 66MiB in size (deleted files move to Drive Trash if skip_trash = false)"
    echo ""
    echo -e "${CYAN}Mount point:${NC} $MOUNT_POINT"
    echo -e "${CYAN}Test directory:${NC} $MOUNT_POINT/gcsf_ops_test_*"
    echo ""
    echo -e "${YELLOW}The test creates an isolated directory and cleans up after itself,${NC}"
    echo -e "${YELLOW}but you should understand the risks before proceeding.${NC}"
    echo ""
    echo -e "${GREEN}To run this test, add the --accept-risk flag:${NC}"
    echo -e "  $0 ${GREEN}--accept-risk${NC} $MOUNT_POINT"
    echo ""
    exit 1
fi

# Validate mount point exists
if [ ! -d "$MOUNT_POINT" ]; then
    echo -e "${RED}ERROR: Mount point '$MOUNT_POINT' does not exist${NC}"
    exit 1
fi

MOUNT_POINT=$(cd "$MOUNT_POINT" && pwd -P)

# Portable tool preflight
if command -v sha256sum >/dev/null 2>&1; then
    HASH_SHA256_CMD="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
    HASH_SHA256_CMD="shasum -a 256"
else
    echo -e "${RED}ERROR: Neither sha256sum nor shasum is installed${NC}" >&2
    exit 1
fi

if command -v sha1sum >/dev/null 2>&1; then
    HASH_SHA1_CMD="sha1sum"
elif command -v shasum >/dev/null 2>&1; then
    HASH_SHA1_CMD="shasum -a 1"
else
    echo -e "${RED}ERROR: Neither sha1sum nor shasum is installed${NC}" >&2
    exit 1
fi

if command -v md5sum >/dev/null 2>&1; then
    HASH_MD5_CMD="md5sum"
elif command -v md5 >/dev/null 2>&1; then
    HASH_MD5_CMD="md5 -q"
else
    echo -e "${RED}ERROR: Neither md5sum nor md5 is installed${NC}" >&2
    exit 1
fi

hash_sha256() {
    if [ $# -gt 0 ]; then
        $HASH_SHA256_CMD "$1" | awk '{print $1}'
    else
        $HASH_SHA256_CMD | awk '{print $1}'
    fi
}

hash_sha1() {
    if [ $# -gt 0 ]; then
        $HASH_SHA1_CMD "$1" | awk '{print $1}'
    else
        $HASH_SHA1_CMD | awk '{print $1}'
    fi
}

hash_md5() {
    if [ $# -gt 0 ]; then
        $HASH_MD5_CMD "$1" | awk '{print $1}'
    else
        $HASH_MD5_CMD | awk '{print $1}'
    fi
}

file_size() {
    stat -c%s "$1" 2>/dev/null || stat -f%z "$1" 2>/dev/null
}

now_ms() {
    if command -v python3 >/dev/null 2>&1; then
        python3 -c 'import time; print(time.monotonic_ns() // 1_000_000)'
    else
        date +%s%3N
    fi
}

truncate_file() {
    local path="$1"
    local size="$2"
    if command -v truncate >/dev/null 2>&1; then
        truncate -s "$size" "$path"
    else
        python3 -c 'import os, sys; os.truncate(sys.argv[1], int(sys.argv[2]))' "$path" "$size"
    fi
}

# Issues a single pread(fd, length, offset) syscall so chunk-boundary tests actually
# trigger one multi-chunk FUSE read() rather than two aligned reads.
pread_slice() {
    local path="$1"
    local offset="$2"
    local length="$3"
    if command -v python3 >/dev/null 2>&1; then
        python3 -c '
import os, sys
path, off, length = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
fd = os.open(path, os.O_RDONLY)
try:
    data = os.pread(fd, length, off)
    sys.stdout.buffer.write(data)
finally:
    os.close(fd)
' "$path" "$offset" "$length"
    else
        dd if="$path" iflag=skip_bytes skip="$offset" bs="$length" count=1 2>/dev/null
    fi
}

assert_mount_active() {
    local mount_line
    mount_line=$(mount | grep -F " on $MOUNT_POINT " || true)
    if [ -z "$mount_line" ]; then
        echo -e "${RED}ERROR: GCSF is no longer mounted at '$MOUNT_POINT'${NC}"
        exit 1
    fi
    if ! printf '%s\n' "$mount_line" | grep -qiE 'fuse|gcsf|macfuse'; then
        echo -e "${RED}ERROR: '$MOUNT_POINT' is mounted, but does not look like a FUSE/GCSF mount:${NC}"
        echo "  $mount_line"
        exit 1
    fi
}

assert_mount_active

# Create test directory with timestamp and local scratch dir (both cleaned on exit)
TEST_DIR="$MOUNT_POINT/gcsf_ops_test_$(date +%s)"
LOCAL_TMP_DIR=$(mktemp -d)

cleanup() {
    echo ""
    echo -e "${BLUE}=== Cleanup ===${NC}"
    if [ -n "${LOCAL_TMP_DIR:-}" ] && [ -d "$LOCAL_TMP_DIR" ]; then
        rm -rf "$LOCAL_TMP_DIR" || true
    fi
    if [ -d "$TEST_DIR" ]; then
        echo "Removing test directory: $TEST_DIR"
        if ! rm -rf "$TEST_DIR" 2>/dev/null || [ -d "$TEST_DIR" ]; then
            echo -e "${YELLOW}⚠ Warning: failed to completely remove $TEST_DIR; please clean up manually.${NC}"
        fi
    fi
}

trap cleanup EXIT

# Logging functions
log_test() {
    echo ""
    echo -e "${BLUE}=== TEST $1: $2 ===${NC}"
    TESTS_RUN=$((TESTS_RUN + 1))
}

log_pass() {
    echo -e "${GREEN}✓ PASS${NC}: $1"
    TESTS_PASSED=$((TESTS_PASSED + 1))
}

log_fail() {
    echo -e "${RED}✗ FAIL${NC}: $1"
    TESTS_FAILED=$((TESTS_FAILED + 1))
}

log_info() {
    echo -e "${CYAN}ℹ${NC} $1"
}

# Wait for filesystem sync
wait_for_sync() {
    sleep 0.2
    assert_mount_active
}

# Run a command that must succeed; logs a failure if it exits non-zero.
run_step() {
    local description="$1"
    shift
    if "$@"; then
        return 0
    else
        local rc=$?
        log_fail "$description (exit code $rc)"
        return 1
    fi
}

# Assertion helpers
assert_file_exists() {
    local filepath="$1"
    local description="$2"

    if [ -f "$filepath" ]; then
        log_pass "$description"
        return 0
    else
        log_fail "$description - file not found: $filepath"
        return 1
    fi
}

assert_file_not_exists() {
    local filepath="$1"
    local description="$2"

    if [ ! -f "$filepath" ]; then
        log_pass "$description"
        return 0
    else
        log_fail "$description - file should not exist: $filepath"
        return 1
    fi
}

assert_dir_exists() {
    local dirpath="$1"
    local description="$2"

    if [ -d "$dirpath" ]; then
        log_pass "$description"
        return 0
    else
        log_fail "$description - directory not found: $dirpath"
        return 1
    fi
}

# Compares exact bytes (including trailing newline and NUL bytes) against expected text + '\n'.
assert_content_equals() {
    local filepath="$1"
    local expected="$2"
    local description="$3"

    if [ ! -f "$filepath" ]; then
        log_fail "$description - file not found: $filepath"
        return 1
    fi

    if printf '%s\n' "$expected" | cmp -s - "$filepath"; then
        log_pass "$description"
        return 0
    else
        log_fail "$description"
        local actual_size
        actual_size=$(file_size "$filepath" || echo "?")
        echo "  Expected (with newline): '$expected'"
        echo "  Actual size:             $actual_size bytes"
        return 1
    fi
}

assert_content_contains() {
    local filepath="$1"
    local substring="$2"
    local description="$3"

    if [ ! -f "$filepath" ]; then
        log_fail "$description - file not found: $filepath"
        return 1
    fi

    if grep -Fq "$substring" "$filepath"; then
        log_pass "$description"
        return 0
    else
        log_fail "$description - substring not found: '$substring'"
        echo "  File contents:"
        cat "$filepath"
        return 1
    fi
}

assert_file_size_equals() {
    local filepath="$1"
    local expected_size="$2"
    local description="$3"

    if [ ! -f "$filepath" ]; then
        log_fail "$description - file not found: $filepath"
        return 1
    fi

    local actual_size
    if ! actual_size=$(file_size "$filepath") || [ -z "$actual_size" ]; then
        log_fail "$description - stat failed on $filepath"
        return 1
    fi

    if [ "$actual_size" -eq "$expected_size" ]; then
        log_pass "$description (size: $actual_size bytes)"
        return 0
    else
        log_fail "$description - expected $expected_size bytes, got $actual_size"
        return 1
    fi
}

assert_hashes_equal() {
    local actual="$1"
    local expected="$2"
    local description="$3"

    if [ -n "$expected" ] && [ -n "$actual" ] && [ "$actual" = "$expected" ]; then
        log_pass "$description"
        return 0
    else
        log_fail "$description"
        echo "  Expected hash: '$expected'"
        echo "  Got hash:      '$actual'"
        return 1
    fi
}

# Xattr helpers (used by Test 16 and persistence checks across tests)
has_xattr_tool() {
    command -v getfattr >/dev/null 2>&1 || command -v xattr >/dev/null 2>&1
}

read_xattr() {
    if command -v getfattr >/dev/null 2>&1; then
        getfattr --only-values -n "$2" "$1" 2>/dev/null
    else
        xattr -p "$2" "$1" 2>/dev/null
    fi
}

list_xattrs() {
    if command -v getfattr >/dev/null 2>&1; then
        getfattr -d "$1" 2>/dev/null
    else
        xattr "$1" 2>/dev/null
    fi
}

# Asserts that extended attribute $2 of file $1 matches extended regex $3.
# Drive may omit a field from an upload response; it then appears once a
# change sync (triggered by listing the directory) delivers the metadata.
assert_xattr_matches() {
    local filepath="$1"
    local name="$2"
    local pattern="$3"
    local description="$4"
    local actual=""

    for _attempt in {1..6}; do
        if actual=$(read_xattr "$filepath" "$name") && [[ "$actual" =~ $pattern ]]; then
            log_pass "$description"
            return 0
        fi
        sleep 2
        ls "$(dirname "$filepath")" >/dev/null
    done

    log_fail "$description"
    echo "  Expected to match: '$pattern'"
    echo "  Got:               '$actual'"
    return 1
}

# Asserts that extended attribute $2 of file $1 equals literal non-empty string $3.
assert_xattr_equals() {
    local filepath="$1"
    local name="$2"
    local expected="$3"
    local description="$4"
    local actual=""

    if [ -z "$expected" ]; then
        log_fail "$description - expected value was empty"
        return 1
    fi

    for _attempt in {1..6}; do
        if actual=$(read_xattr "$filepath" "$name") && [ "$actual" = "$expected" ]; then
            log_pass "$description"
            return 0
        fi
        sleep 2
        ls "$(dirname "$filepath")" >/dev/null
    done

    log_fail "$description"
    echo "  Expected: '$expected'"
    echo "  Got:      '$actual'"
    return 1
}

# Asserts that extended attribute $2 of file $1 is set and differs from $3.
assert_xattr_differs() {
    local filepath="$1"
    local name="$2"
    local previous="$3"
    local description="$4"
    local actual=""

    if [ -z "$previous" ]; then
        log_fail "$description - previous value was empty"
        return 1
    fi

    for _attempt in {1..6}; do
        if actual=$(read_xattr "$filepath" "$name") && [ -n "$actual" ] && [ "$actual" != "$previous" ]; then
            log_pass "$description"
            return 0
        fi
        sleep 2
        ls "$(dirname "$filepath")" >/dev/null
    done

    log_fail "$description (still '$actual')"
    return 1
}

# Asserts that $1 exists and extended attribute $2 is absent (distinguishing absence from EIO/ENOENT).
assert_xattr_absent() {
    local filepath="$1"
    local name="$2"
    local description="$3"

    if [ ! -e "$filepath" ]; then
        log_fail "$description - path does not exist: $filepath"
        return 1
    fi

    local listed
    if ! listed=$(list_xattrs "$filepath"); then
        log_fail "$description - failed to list xattrs on $filepath"
        return 1
    fi

    if printf '%s\n' "$listed" | grep -Fq "$name"; then
        log_fail "$description - attribute '$name' was unexpectedly present"
        return 1
    fi

    if read_xattr "$filepath" "$name" >/dev/null; then
        log_fail "$description - attribute '$name' returned a value"
        return 1
    fi

    log_pass "$description"
}

# Verifies Drive actually persisted $1 by comparing Drive's user.gcsf.sha256 xattr
# against the local reference file $2 (GCSF hides checksum xattrs while writes are pending).
assert_persisted() {
    local mount_file="$1"
    local local_ref="$2"
    local description="$3"

    if ! has_xattr_tool; then
        log_info "Skipping Drive xattr persistence check (no getfattr/xattr tool)"
        return 0
    fi

    local expected_sha256
    expected_sha256=$(hash_sha256 "$local_ref")
    assert_xattr_equals "$mount_file" user.gcsf.sha256 "$expected_sha256" "$description"
}

#############################################################################
# TEST 1: Basic File Creation
#############################################################################
test_file_creation() {
    log_test "1" "Basic file creation"

    local test_dir="$TEST_DIR/test1"
    run_step "Create test1 dir" mkdir -p "$test_dir"

    # Method 1: touch (also exercises 0-byte create, size==0, and empty read short-circuit)
    log_info "Creating empty file with touch"
    run_step "touch empty.txt" touch "$test_dir/empty.txt"
    wait_for_sync
    assert_file_exists "$test_dir/empty.txt" "Empty file created with touch"
    assert_file_size_equals "$test_dir/empty.txt" 0 "Empty file has size 0"
    local empty_read_bytes
    empty_read_bytes=$(wc -c < "$test_dir/empty.txt" | tr -d ' ')
    if [ "$empty_read_bytes" = "0" ]; then
        log_pass "Empty file reads back 0 bytes"
    else
        log_fail "Empty file read back $empty_read_bytes bytes (expected 0)"
    fi

    # Method 2: echo redirect
    log_info "Creating file with echo redirect"
    echo "Hello, World!" > "$test_dir/hello.txt"
    wait_for_sync
    assert_file_exists "$test_dir/hello.txt" "File created with echo redirect"
    assert_content_equals "$test_dir/hello.txt" "Hello, World!" "Echo redirect content"

    # Method 3: printf
    log_info "Creating file with printf"
    printf "Line 1\nLine 2\nLine 3\n" > "$test_dir/multiline.txt"
    wait_for_sync
    assert_file_exists "$test_dir/multiline.txt" "File created with printf"
    assert_content_contains "$test_dir/multiline.txt" "Line 2" "Multiline content"

    # Method 4: cat with heredoc
    log_info "Creating file with cat heredoc"
    cat > "$test_dir/heredoc.txt" << 'EOF'
This is a heredoc
with multiple lines
and special characters: !@#$%
EOF
    wait_for_sync
    assert_file_exists "$test_dir/heredoc.txt" "File created with heredoc"
    assert_content_contains "$test_dir/heredoc.txt" "special characters" "Heredoc content"
}

#############################################################################
# TEST 2: Writing to Files
#############################################################################
test_file_writing() {
    log_test "2" "Writing to files (overwrite, shorter overwrite, and append)"

    local test_dir="$TEST_DIR/test2"
    run_step "Create test2 dir" mkdir -p "$test_dir"

    # Create initial file
    echo "Initial content" > "$test_dir/data.txt"
    wait_for_sync
    assert_content_equals "$test_dir/data.txt" "Initial content" "Initial file content"

    # Overwrite with longer content
    log_info "Overwriting file with longer content"
    echo "Overwritten content" > "$test_dir/data.txt"
    wait_for_sync
    assert_content_equals "$test_dir/data.txt" "Overwritten content" "Overwritten content"

    # Overwrite with shorter content (verifies truncation on O_TRUNC without trailing garbage/NULs)
    log_info "Overwriting file with shorter content"
    echo "Short" > "$test_dir/data.txt"
    wait_for_sync
    assert_file_size_equals "$test_dir/data.txt" 6 "Shorter overwrite updated exact size"
    assert_content_equals "$test_dir/data.txt" "Short" "Shorter overwrite content exact"

    # Append
    log_info "Appending to file"
    echo "Appended line" >> "$test_dir/data.txt"
    wait_for_sync
    assert_content_contains "$test_dir/data.txt" "Short" "Original content still present"
    assert_content_contains "$test_dir/data.txt" "Appended line" "Appended content present"

    # Multiple appends + Drive persistence verification
    log_info "Multiple appends"
    echo "Line 2" >> "$test_dir/data.txt"
    echo "Line 3" >> "$test_dir/data.txt"
    wait_for_sync
    local line_count
    line_count=$(wc -l < "$test_dir/data.txt" | tr -d ' ')
    if [ "$line_count" -eq 4 ]; then
        log_pass "Multiple appends resulted in 4 lines"
    else
        log_fail "Expected 4 lines, got $line_count"
    fi

    local local_ref="$LOCAL_TMP_DIR/test2_data.txt"
    printf 'Short\nAppended line\nLine 2\nLine 3\n' > "$local_ref"
    assert_persisted "$test_dir/data.txt" "$local_ref" "Appended file persisted on Drive (user.gcsf.sha256)"
}

#############################################################################
# TEST 3: Reading from Files
#############################################################################
test_file_reading() {
    log_test "3" "Reading from files"

    local test_dir="$TEST_DIR/test3"
    run_step "Create test3 dir" mkdir -p "$test_dir"

    # Create test file
    cat > "$test_dir/test.txt" << 'EOF'
Line 1
Line 2
Line 3
Line 4
Line 5
EOF
    wait_for_sync

    # cat
    log_info "Reading entire file with cat"
    local cat_out
    if cat_out=$(cat "$test_dir/test.txt") && printf '%s\n' "$cat_out" | grep -Fq "Line 3"; then
        log_pass "cat successfully read file"
    else
        log_fail "cat did not read file correctly"
    fi

    # head
    log_info "Reading first lines with head"
    local first_line
    first_line=$(head -n 1 "$test_dir/test.txt")
    if [ "$first_line" = "Line 1" ]; then
        log_pass "head -n 1 read first line"
    else
        log_fail "head -n 1 failed (got: '$first_line')"
    fi

    # tail
    log_info "Reading last lines with tail"
    local last_line
    last_line=$(tail -n 1 "$test_dir/test.txt")
    if [ "$last_line" = "Line 5" ]; then
        log_pass "tail -n 1 read last line"
    else
        log_fail "tail -n 1 failed (got: '$last_line')"
    fi

    # wc
    log_info "Counting lines with wc"
    local line_count
    line_count=$(wc -l < "$test_dir/test.txt" | tr -d ' ')
    if [ "$line_count" -eq 5 ]; then
        log_pass "wc -l counted 5 lines"
    else
        log_fail "wc -l failed (got: $line_count)"
    fi

    # grep
    log_info "Searching with grep"
    if grep -Fq "Line 3" "$test_dir/test.txt"; then
        log_pass "grep found 'Line 3'"
    else
        log_fail "grep did not find 'Line 3'"
    fi
}

#############################################################################
# TEST 4: File and Directory Moving, Renaming, and Collision Protection
#############################################################################
test_file_moving() {
    log_test "4" "Moving and renaming files and directories"

    local test_dir="$TEST_DIR/test4"
    run_step "Create test4 dirs" mkdir -p "$test_dir/source" "$test_dir/dest"

    # Create source file
    echo "movable content" > "$test_dir/source/original.txt"
    wait_for_sync

    # Rename within same directory
    log_info "Renaming file in same directory"
    run_step "mv original -> renamed" mv "$test_dir/source/original.txt" "$test_dir/source/renamed.txt"
    wait_for_sync
    assert_file_not_exists "$test_dir/source/original.txt" "Original file removed after rename"
    assert_file_exists "$test_dir/source/renamed.txt" "Renamed file exists"
    assert_content_equals "$test_dir/source/renamed.txt" "movable content" "Content preserved after rename"

    # Move to different directory
    log_info "Moving file to different directory"
    run_step "mv renamed -> dest/moved" mv "$test_dir/source/renamed.txt" "$test_dir/dest/moved.txt"
    wait_for_sync
    assert_file_not_exists "$test_dir/source/renamed.txt" "File removed from source"
    assert_file_exists "$test_dir/dest/moved.txt" "File exists in destination"
    assert_content_equals "$test_dir/dest/moved.txt" "movable content" "Content preserved after move"

    # Move and rename simultaneously
    log_info "Move and rename simultaneously"
    echo "combo content" > "$test_dir/source/file1.txt"
    wait_for_sync
    run_step "mv file1 -> dest/file2" mv "$test_dir/source/file1.txt" "$test_dir/dest/file2.txt"
    wait_for_sync
    assert_file_not_exists "$test_dir/source/file1.txt" "Source file removed"
    assert_file_exists "$test_dir/dest/file2.txt" "Destination file exists with new name"
    assert_content_equals "$test_dir/dest/file2.txt" "combo content" "Content preserved"

    # Collision protection: GCSF intentionally returns EEXIST when renaming onto an existing file
    log_info "Verifying mv onto existing destination fails cleanly (EEXIST)"
    if mv "$test_dir/dest/moved.txt" "$test_dir/dest/file2.txt" 2>/dev/null; then
        log_fail "mv onto existing file unexpectedly succeeded"
    else
        log_pass "mv onto existing file refused (EEXIST)"
    fi
    assert_content_equals "$test_dir/dest/moved.txt" "movable content" "Source file intact after refused mv"
    assert_content_equals "$test_dir/dest/file2.txt" "combo content" "Destination file intact after refused mv"

    # Rename/move a non-empty directory and verify children survive
    log_info "Moving non-empty directory"
    run_step "Create nested source dir" mkdir -p "$test_dir/source/dir_to_move"
    echo "inside dir" > "$test_dir/source/dir_to_move/child.txt"
    wait_for_sync
    run_step "mv non-empty dir" mv "$test_dir/source/dir_to_move" "$test_dir/dest/dir_moved"
    wait_for_sync
    if [ ! -d "$test_dir/source/dir_to_move" ] && [ -d "$test_dir/dest/dir_moved" ]; then
        log_pass "Non-empty directory moved"
    else
        log_fail "Non-empty directory move failed"
    fi
    assert_content_equals "$test_dir/dest/dir_moved/child.txt" "inside dir" "Child inside moved directory preserved"
}

#############################################################################
# TEST 5: File Deletion and Virtual Trash Lifecycle
#############################################################################
test_file_deletion() {
    log_test "5" "Deleting files and virtual Trash"

    local test_dir="$TEST_DIR/test5"
    run_step "Create test5 dir" mkdir -p "$test_dir"

    # Create and delete single file
    log_info "Creating and deleting single file"
    local trash_probe="trash_probe_$(date +%s).txt"
    echo "temporary" > "$test_dir/$trash_probe"
    wait_for_sync
    assert_file_exists "$test_dir/$trash_probe" "File created"

    run_step "rm single file" rm "$test_dir/$trash_probe"
    wait_for_sync
    assert_file_not_exists "$test_dir/$trash_probe" "File deleted"

    # If skip_trash = false (default), deleted file appears in $MOUNT_POINT/Trash
    # and deleting it from Trash removes it permanently.
    if [ -d "$MOUNT_POINT/Trash" ] && [ -f "$MOUNT_POINT/Trash/$trash_probe" ]; then
        log_pass "Deleted file moved to virtual Trash"
        run_step "Permanently delete from Trash" rm "$MOUNT_POINT/Trash/$trash_probe"
        wait_for_sync
        assert_file_not_exists "$MOUNT_POINT/Trash/$trash_probe" "File permanently removed from Trash"
    else
        log_info "skip_trash appears enabled (file not in Trash); skipping Trash permanent-delete check"
    fi

    # Create multiple files and delete selectively
    log_info "Selective deletion"
    echo "keep" > "$test_dir/keep1.txt"
    echo "keep" > "$test_dir/keep2.txt"
    echo "delete" > "$test_dir/delete.txt"
    wait_for_sync

    run_step "rm delete.txt" rm "$test_dir/delete.txt"
    wait_for_sync

    assert_file_exists "$test_dir/keep1.txt" "Keep1 still exists"
    assert_file_exists "$test_dir/keep2.txt" "Keep2 still exists"
    assert_file_not_exists "$test_dir/delete.txt" "Delete file removed"

    # Delete with wildcard
    log_info "Deleting with wildcard pattern"
    echo "x" > "$test_dir/remove1.txt"
    echo "x" > "$test_dir/remove2.txt"
    echo "x" > "$test_dir/remove3.txt"
    wait_for_sync

    run_step "rm wildcard files" rm "$test_dir"/remove*.txt
    wait_for_sync

    assert_file_not_exists "$test_dir/remove1.txt" "Wildcard deleted file 1"
    assert_file_not_exists "$test_dir/remove2.txt" "Wildcard deleted file 2"
    assert_file_not_exists "$test_dir/remove3.txt" "Wildcard deleted file 3"
}

#############################################################################
# TEST 6: Directory Operations and Error Guards
#############################################################################
test_directory_operations() {
    log_test "6" "Directory operations and error guards"

    local test_dir="$TEST_DIR/test6"
    run_step "Create test6 dir" mkdir -p "$test_dir"

    # Create single directory
    log_info "Creating directory with mkdir"
    run_step "mkdir dir1" mkdir "$test_dir/dir1"
    wait_for_sync
    assert_dir_exists "$test_dir/dir1" "Directory created"

    # Create nested directories
    log_info "Creating nested directories with mkdir -p"
    run_step "mkdir -p a/b/c/d" mkdir -p "$test_dir/a/b/c/d"
    wait_for_sync
    assert_dir_exists "$test_dir/a/b/c/d" "Nested directories created"

    # Create file in nested directory
    echo "nested" > "$test_dir/a/b/c/d/file.txt"
    wait_for_sync
    assert_file_exists "$test_dir/a/b/c/d/file.txt" "File in nested directory"

    # List directory contents
    log_info "Listing directory contents"
    run_step "touch dir1 files" touch "$test_dir/dir1/file1.txt" "$test_dir/dir1/file2.txt"
    wait_for_sync

    local file_count
    file_count=$(ls "$test_dir/dir1" | wc -l | tr -d ' ')
    if [ "$file_count" -eq 2 ]; then
        log_pass "Directory listing shows 2 files"
    else
        log_fail "Expected 2 files, got $file_count"
    fi

    # Error guards: rmdir on non-empty dir must fail (ENOTEMPTY) and rm on dir must fail (EISDIR)
    log_info "Verifying rmdir refuses non-empty directory and rm refuses directory"
    if rmdir "$test_dir/dir1" 2>/dev/null; then
        log_fail "rmdir on non-empty directory unexpectedly succeeded"
    else
        log_pass "rmdir refused non-empty directory (ENOTEMPTY)"
    fi
    assert_file_exists "$test_dir/dir1/file1.txt" "Child survived refused rmdir"

    if rm "$test_dir/dir1" 2>/dev/null; then
        log_fail "rm (without -r) on directory unexpectedly succeeded"
    else
        log_pass "rm (without -r) refused directory (EISDIR)"
    fi

    # Remove empty directory
    log_info "Removing empty directory"
    run_step "mkdir empty" mkdir "$test_dir/empty"
    wait_for_sync
    run_step "rmdir empty" rmdir "$test_dir/empty"
    wait_for_sync
    if [ ! -d "$test_dir/empty" ]; then
        log_pass "Empty directory removed"
    else
        log_fail "Empty directory still exists"
    fi

    # Remove directory with contents
    log_info "Removing directory tree with rm -rf"
    run_step "mkdir tree" mkdir -p "$test_dir/tree/sub1/sub2"
    echo "x" > "$test_dir/tree/file.txt"
    echo "x" > "$test_dir/tree/sub1/file.txt"
    wait_for_sync

    run_step "rm -rf tree" rm -rf "$test_dir/tree"
    wait_for_sync
    if [ ! -d "$test_dir/tree" ]; then
        log_pass "Directory tree removed"
    else
        log_fail "Directory tree still exists"
    fi
}

#############################################################################
# TEST 7: Large Files
#############################################################################
test_large_files() {
    log_test "7" "Large file handling"

    local test_dir="$TEST_DIR/test7"
    run_step "Create test7 dir" mkdir -p "$test_dir"

    local ref_1mb="$LOCAL_TMP_DIR/ref_1mb.dat"
    local ref_10mb="$LOCAL_TMP_DIR/ref_10mb.dat"
    head -c 1048576 /dev/urandom > "$ref_1mb"
    head -c 10485760 /dev/urandom > "$ref_10mb"

    # Upload 1MiB random file
    log_info "Uploading 1MiB random file"
    run_step "cp 1MiB file" cp "$ref_1mb" "$test_dir/1mb.dat"
    wait_for_sync
    assert_file_exists "$test_dir/1mb.dat" "1MiB file created"
    assert_file_size_equals "$test_dir/1mb.dat" 1048576 "1MiB file has exact size"
    assert_hashes_equal "$(hash_sha256 "$test_dir/1mb.dat")" "$(hash_sha256 "$ref_1mb")" "1MiB file content matches"

    # Upload 10MiB random file
    log_info "Uploading 10MiB random file"
    run_step "cp 10MiB file" cp "$ref_10mb" "$test_dir/10mb.dat"
    wait_for_sync
    assert_file_exists "$test_dir/10mb.dat" "10MiB file created"
    assert_file_size_equals "$test_dir/10mb.dat" 10485760 "10MiB file has exact size"

    # Read first 100 bytes from 10MiB file and verify exact bytes (not empty/zeros)
    log_info "Reading first 100 bytes from 10MiB file"
    local expected_head actual_head
    expected_head=$(head -c 100 "$ref_10mb" | hash_sha256)
    actual_head=$(head -c 100 "$test_dir/10mb.dat" | hash_sha256)
    assert_hashes_equal "$actual_head" "$expected_head" "First 100 bytes of 10MiB file match"

    # Copy 1MiB file and verify exact size + content
    log_info "Copying 1MiB file"
    run_step "cp 1mb.dat -> 1mb_copy.dat" cp "$test_dir/1mb.dat" "$test_dir/1mb_copy.dat"
    wait_for_sync
    assert_file_exists "$test_dir/1mb_copy.dat" "1MiB file copied"
    assert_file_size_equals "$test_dir/1mb_copy.dat" 1048576 "Copied file has exact size"
    assert_hashes_equal "$(hash_sha256 "$test_dir/1mb_copy.dat")" "$(hash_sha256 "$ref_1mb")" "Copied 1MiB file content matches"
    assert_persisted "$test_dir/1mb_copy.dat" "$ref_1mb" "Copied 1MiB file persisted on Drive"
}

#############################################################################
# TEST 8: Special Characters in Filenames
#############################################################################
test_special_characters() {
    log_test "8" "Special characters in filenames"

    local test_dir="$TEST_DIR/test8"
    run_step "Create test8 dir" mkdir -p "$test_dir"

    # Spaces
    log_info "Testing spaces in filename"
    echo "content" > "$test_dir/file with spaces.txt"
    wait_for_sync
    assert_file_exists "$test_dir/file with spaces.txt" "File with spaces"
    assert_content_equals "$test_dir/file with spaces.txt" "content" "Content of file with spaces"

    # Dashes and underscores
    log_info "Testing dashes and underscores"
    echo "content" > "$test_dir/file-with_dashes.txt"
    wait_for_sync
    assert_file_exists "$test_dir/file-with_dashes.txt" "File with dashes/underscores"

    # Dots
    log_info "Testing multiple dots"
    echo "content" > "$test_dir/file.name.with.dots.txt"
    wait_for_sync
    assert_file_exists "$test_dir/file.name.with.dots.txt" "File with multiple dots"

    # Numbers
    log_info "Testing numbers in filename"
    echo "content" > "$test_dir/file123.txt"
    wait_for_sync
    assert_file_exists "$test_dir/file123.txt" "File with numbers"

    # Parentheses
    log_info "Testing parentheses"
    echo "content" > "$test_dir/file (1).txt"
    wait_for_sync
    assert_file_exists "$test_dir/file (1).txt" "File with parentheses"
}

#############################################################################
# TEST 9: File Content Integrity
#############################################################################
test_content_integrity() {
    log_test "9" "File content integrity"

    local test_dir="$TEST_DIR/test9"
    run_step "Create test9 dir" mkdir -p "$test_dir"

    # Write known ASCII content
    log_info "Writing known ASCII content"
    local expected="The quick brown fox jumps over the lazy dog. 0123456789 !@#$%^&*()"
    echo "$expected" > "$test_dir/integrity.txt"
    wait_for_sync
    assert_content_equals "$test_dir/integrity.txt" "$expected" "Content integrity preserved"

    # Unicode characters
    log_info "Testing Unicode content"
    echo "Hello 世界 🌍" > "$test_dir/unicode.txt"
    wait_for_sync
    assert_content_equals "$test_dir/unicode.txt" "Hello 世界 🌍" "Unicode content preserved byte-for-byte"

    # Binary content with NUL and 0xFF bytes: verify both exact size AND byte-for-byte read-back
    log_info "Testing binary content (NUL and 0xFF bytes)"
    local bin_ref="$LOCAL_TMP_DIR/binary_ref.dat"
    printf '\x00\x01\x02\xFF' > "$bin_ref"
    run_step "cp binary_ref.dat" cp "$bin_ref" "$test_dir/binary.dat"
    wait_for_sync
    assert_file_size_equals "$test_dir/binary.dat" 4 "Binary data size correct"
    if cmp -s "$bin_ref" "$test_dir/binary.dat"; then
        log_pass "Binary bytes preserved on read-back"
    else
        log_fail "Binary bytes corrupted on read-back"
    fi
    assert_persisted "$test_dir/binary.dat" "$bin_ref" "Binary file persisted on Drive"
}

#############################################################################
# TEST 10: Concurrent Operations
#############################################################################
test_concurrent_operations() {
    log_test "10" "Concurrent file operations"

    local test_dir="$TEST_DIR/test10"
    run_step "Create test10 dir" mkdir -p "$test_dir"

    # Create multiple files in parallel
    log_info "Creating 10 files concurrently"
    local pids=()
    for i in {1..10}; do
        (echo "file$i" > "$test_dir/concurrent$i.txt") &
        pids+=($!)
    done
    local write_failures=0
    for pid in "${pids[@]}"; do
        if ! wait "$pid"; then
            write_failures=$((write_failures + 1))
        fi
    done
    if [ "$write_failures" -eq 0 ]; then
        log_pass "All 10 concurrent writer processes exited 0"
    else
        log_fail "$write_failures/10 concurrent writer processes failed"
    fi

    # Give FUSE/Drive time to settle
    sleep 2
    assert_mount_active

    # Verify all files were created
    local created_count
    created_count=$(ls "$test_dir"/concurrent*.txt 2>/dev/null | wc -l | tr -d ' ')
    if [ "$created_count" -eq 10 ]; then
        log_pass "All 10 concurrent files created"
    else
        log_fail "Expected 10 files, found $created_count"
    fi

    # Verify exact bytes of concurrent files with retry logic
    log_info "Verifying concurrent file contents"
    local content_ok=0
    local failed_files=""

    for attempt in {1..3}; do
        content_ok=0
        failed_files=""

        for i in {1..10}; do
            if [ -f "$test_dir/concurrent$i.txt" ]; then
                if printf 'file%s\n' "$i" | cmp -s - "$test_dir/concurrent$i.txt"; then
                    content_ok=$((content_ok + 1))
                else
                    failed_files="$failed_files\n  concurrent$i.txt: content mismatch"
                fi
            else
                failed_files="$failed_files\n  concurrent$i.txt: file not found"
            fi
        done

        if [ "$content_ok" -eq 10 ]; then
            break
        fi

        if [ "$attempt" -lt 3 ]; then
            log_info "Retry $attempt: Only $content_ok/10 correct, waiting 1s before retry"
            sleep 1
        fi
    done

    if [ "$content_ok" -eq 10 ]; then
        log_pass "All concurrent file contents correct"
    else
        log_fail "Only $content_ok/10 files have correct content after 3 attempts"
        echo -e "${RED}Failed files:$failed_files${NC}"
    fi
}

#############################################################################
# TEST 11: Copy Operations
#############################################################################
test_copy_operations() {
    log_test "11" "File copy operations"

    local test_dir="$TEST_DIR/test11"
    run_step "Create test11 dirs" mkdir -p "$test_dir/source" "$test_dir/dest"

    # Create source file
    echo "original content" > "$test_dir/source/original.txt"
    wait_for_sync

    # Simple copy
    log_info "Simple file copy with cp"
    run_step "cp original -> copy" cp "$test_dir/source/original.txt" "$test_dir/dest/copy.txt"
    wait_for_sync

    assert_file_exists "$test_dir/source/original.txt" "Original file still exists"
    assert_file_exists "$test_dir/dest/copy.txt" "Copy created"
    assert_content_equals "$test_dir/dest/copy.txt" "original content" "Copy content matches"

    # Copy and modify
    log_info "Modifying copy doesn't affect original"
    echo "modified content" > "$test_dir/dest/copy.txt"
    wait_for_sync

    assert_content_equals "$test_dir/source/original.txt" "original content" "Original unchanged"
    assert_content_equals "$test_dir/dest/copy.txt" "modified content" "Copy modified"

    # Copy directory
    log_info "Copying directory recursively"
    run_step "mkdir source/subdir" mkdir -p "$test_dir/source/subdir"
    echo "sub content" > "$test_dir/source/subdir/file.txt"
    wait_for_sync

    run_step "cp -r source -> source_copy" cp -r "$test_dir/source" "$test_dir/dest/source_copy"
    wait_for_sync

    assert_dir_exists "$test_dir/dest/source_copy" "Directory copied"
    assert_file_exists "$test_dir/dest/source_copy/subdir/file.txt" "Subdirectory file copied"
    assert_content_equals "$test_dir/dest/source_copy/subdir/file.txt" "sub content" "Subdirectory file content"
}

#############################################################################
# TEST 12: Duplicate File Handling - Same Directory
#############################################################################
test_duplicate_same_directory() {
    log_test "12" "Unique file gets no duplicate suffix"

    local test_dir="$TEST_DIR/test12"
    run_step "Create test12 dir" mkdir -p "$test_dir"

    log_info "Creating single file 'photo.jpg'"
    echo "content1" > "$test_dir/photo.jpg"
    wait_for_sync

    assert_file_exists "$test_dir/photo.jpg" "Single file exists without suffix"
    assert_file_not_exists "$test_dir/photo.jpg.1" "No .1 suffix for unique file"
    assert_content_equals "$test_dir/photo.jpg" "content1" "File content correct"
}

#############################################################################
# TEST 13: Same Filename in Different Directories
#############################################################################
test_same_name_different_dirs() {
    log_test "13" "Same filename in different directories (no suffixes)"

    local test_dir="$TEST_DIR/test13"
    run_step "Create test13 dirs" mkdir -p "$test_dir/dir1" "$test_dir/dir2"

    log_info "Creating 'photo.jpg' in dir1 and dir2"
    echo "content_dir1" > "$test_dir/dir1/photo.jpg"
    echo "content_dir2" > "$test_dir/dir2/photo.jpg"
    wait_for_sync

    assert_file_exists "$test_dir/dir1/photo.jpg" "File in dir1 exists without suffix"
    assert_file_exists "$test_dir/dir2/photo.jpg" "File in dir2 exists without suffix"
    assert_file_not_exists "$test_dir/dir1/photo.jpg.1" "No .1 suffix in dir1"
    assert_file_not_exists "$test_dir/dir2/photo.jpg.1" "No .1 suffix in dir2"
    assert_content_equals "$test_dir/dir1/photo.jpg" "content_dir1" "Dir1 content correct"
    assert_content_equals "$test_dir/dir2/photo.jpg" "content_dir2" "Dir2 content correct"
}

#############################################################################
# TEST 14: Nested Directories with Same Filenames
#############################################################################
test_nested_same_names() {
    log_test "14" "Same filename in nested directories"

    local test_dir="$TEST_DIR/test14"
    run_step "Create test14 dirs" mkdir -p "$test_dir/a/b/c" "$test_dir/a/b/d" "$test_dir/x/y/z"

    log_info "Creating 'data.txt' in multiple nested paths"
    echo "content_abc" > "$test_dir/a/b/c/data.txt"
    echo "content_abd" > "$test_dir/a/b/d/data.txt"
    echo "content_xyz" > "$test_dir/x/y/z/data.txt"
    wait_for_sync

    assert_file_exists "$test_dir/a/b/c/data.txt" "data.txt in a/b/c"
    assert_file_exists "$test_dir/a/b/d/data.txt" "data.txt in a/b/d"
    assert_file_exists "$test_dir/x/y/z/data.txt" "data.txt in x/y/z"
    assert_file_not_exists "$test_dir/a/b/c/data.txt.1" "No suffix in a/b/c"
    assert_file_not_exists "$test_dir/a/b/d/data.txt.1" "No suffix in a/b/d"
    assert_file_not_exists "$test_dir/x/y/z/data.txt.1" "No suffix in x/y/z"
    assert_content_equals "$test_dir/a/b/c/data.txt" "content_abc" "Content in a/b/c"
    assert_content_equals "$test_dir/a/b/d/data.txt" "content_abd" "Content in a/b/d"
    assert_content_equals "$test_dir/x/y/z/data.txt" "content_xyz" "Content in x/y/z"
}

#############################################################################
# TEST 15: Sequential Read Throughput of a Cached Large File
#############################################################################
# Regression test: every read() used to copy the entire cached file, so reading
# a file sequentially in kernel-sized chunks was quadratic in its size (a 3GB
# file read at ~120kB/s). A cached read must cost O(chunk), not O(file).
test_large_file_sequential_read() {
    log_test "15" "Sequential read throughput of a cached large file"

    local test_dir="$TEST_DIR/test15"
    run_step "Create test15 dir" mkdir -p "$test_dir"

    local size_mib=64
    # With the bug, this read takes tens of seconds; when fixed, well under one.
    local max_seconds=5

    local local_copy="$LOCAL_TMP_DIR/test15_random.dat"
    head -c $((size_mib * 1024 * 1024)) /dev/urandom > "$local_copy"
    local expected_sum
    expected_sum=$(hash_sha256 "$local_copy")

    log_info "Uploading ${size_mib}MiB of random data"
    run_step "cp 64MiB file" cp "$local_copy" "$test_dir/random.dat"
    wait_for_sync
    assert_persisted "$test_dir/random.dat" "$local_copy" "64MiB upload persisted on Drive"

    # At <= 64MiB (default read_cache_max_bytes), flush keeps the file in GCSF's whole-file cache.
    log_info "Verifying content from cache"
    local actual_sum
    actual_sum=$(hash_sha256 "$test_dir/random.dat")
    assert_hashes_equal "$actual_sum" "$expected_sum" "Large file content matches after upload"

    # GCSF does not set FOPEN_KEEP_CACHE, so this re-open bypasses the kernel
    # page cache and every chunk is served by GCSF from its own cache.
    log_info "Timing sequential read in 128KiB chunks"
    local start_ms end_ms elapsed_ms
    start_ms=$(now_ms)
    if dd if="$test_dir/random.dat" of=/dev/null bs=128k 2>/dev/null; then
        end_ms=$(now_ms)
        elapsed_ms=$((end_ms - start_ms))
        if [ "$elapsed_ms" -lt $((max_seconds * 1000)) ]; then
            log_pass "Sequential read of ${size_mib}MiB took ${elapsed_ms}ms (limit ${max_seconds}s)"
        else
            log_fail "Sequential read of ${size_mib}MiB took ${elapsed_ms}ms (limit ${max_seconds}s)"
        fi
    else
        log_fail "Sequential read of ${size_mib}MiB failed with I/O error"
    fi

    # A partial overwrite downloads the base from Drive, patches it, re-uploads, and must persist.
    log_info "Overwriting bytes in the middle of the large file"
    local patch_offset=$((size_mib * 1024 * 1024 / 2 + 3))
    printf 'PATCHED' | dd of="$local_copy" bs=1 seek="$patch_offset" conv=notrunc 2>/dev/null
    if printf 'PATCHED' | dd of="$test_dir/random.dat" bs=1 seek="$patch_offset" conv=notrunc 2>/dev/null; then
        wait_for_sync
        expected_sum=$(hash_sha256 "$local_copy")
        actual_sum=$(hash_sha256 "$test_dir/random.dat")
        assert_hashes_equal "$actual_sum" "$expected_sum" "Partial overwrite of large file reads back correctly"
        assert_persisted "$test_dir/random.dat" "$local_copy" "Partial overwrite of large file persisted on Drive"
    else
        log_fail "Partial overwrite dd failed on large file"
    fi
}

#############################################################################
# TEST 16: Drive Metadata Exposed as Extended Attributes
#############################################################################
test_drive_xattrs() {
    log_test "16" "Drive metadata exposed as extended attributes"

    if ! has_xattr_tool; then
        log_fail "Neither getfattr (Linux: attr package) nor xattr (macOS) is installed"
        return 1
    fi

    local test_dir="$TEST_DIR/test16"
    run_step "Create test16 dir" mkdir -p "$test_dir"
    local file="$test_dir/random.dat"

    local local_copy="$LOCAL_TMP_DIR/test16_random.dat"
    head -c $((1024 * 1024)) /dev/urandom > "$local_copy"

    log_info "Uploading 1MiB of random data"
    run_step "cp 1MiB xattr test file" cp "$local_copy" "$file"
    wait_for_sync
    assert_xattr_equals "$file" user.gcsf.md5 "$(hash_md5 "$local_copy")" "user.gcsf.md5 matches local md5"
    assert_xattr_equals "$file" user.gcsf.sha1 "$(hash_sha1 "$local_copy")" "user.gcsf.sha1 matches local sha1"
    assert_xattr_equals "$file" user.gcsf.sha256 "$(hash_sha256 "$local_copy")" "user.gcsf.sha256 matches local sha256"
    assert_xattr_matches "$file" user.gcsf.id '^[A-Za-z0-9_-]{10,}$' "user.gcsf.id is a Drive id"
    assert_xattr_matches "$file" user.gcsf.mime_type '^[a-z]+/[^ ]+$' "user.gcsf.mime_type is a MIME type"
    assert_xattr_matches "$file" user.gcsf.owner '^[^@,]+@[^@,]+(,[^@,]+@[^@,]+)*$' "user.gcsf.owner is an email"
    assert_xattr_matches "$file" user.gcsf.web_link '^https://' "user.gcsf.web_link is a URL"
    assert_xattr_matches "$file" user.gcsf.revision '.+' "user.gcsf.revision is set"

    # Verify listxattr exposes user.gcsf.* keys
    local listed
    if listed=$(list_xattrs "$file") && printf '%s\n' "$listed" | grep -Fq "user.gcsf.id" && printf '%s\n' "$listed" | grep -Fq "user.gcsf.sha256"; then
        log_pass "listxattr lists user.gcsf.* attributes"
    else
        log_fail "listxattr missing expected user.gcsf.* attributes"
    fi

    local id revision
    id=$(read_xattr "$file" user.gcsf.id || true)
    revision=$(read_xattr "$file" user.gcsf.revision || true)

    # Verify checksum xattrs are hidden while writes are pending (open fd, before fsync/close)
    # and reappear with the updated checksum once fsync flushes the file (before close).
    #
    # IMPORTANT: Never spawn a subprocess (like getfattr/xattr) while holding a dirty fd on a
    # FUSE mount. On Linux, the forked child closes its inherited copy of the fd before execve,
    # which triggers FUSE_FLUSH and uploads pending_writes before the child even runs.
    if command -v python3 >/dev/null 2>&1; then
        log_info "Checking checksum xattr suppression while writes are pending"
        printf 'DIRTY!' | dd of="$local_copy" bs=1 seek=500 conv=notrunc 2>/dev/null
        local expected_dirty_md5
        expected_dirty_md5=$(hash_md5 "$local_copy")
        local xattr_check_status
        xattr_check_status=$(python3 -c '
import ctypes, errno, os, sys, time

path, expected_md5 = sys.argv[1], sys.argv[2]
NAME = "user.gcsf.md5"
ABSENT = {getattr(errno, n) for n in ("ENODATA", "ENOATTR") if hasattr(errno, n)}

if hasattr(os, "getxattr"):  # Linux
    def raw_getxattr(p, name):
        return os.getxattr(p, name)
else:  # macOS: no os.getxattr; call libc directly via CDLL(None) (dlopen(NULL), no fork)
    libc = ctypes.CDLL(None, use_errno=True)
    libc.getxattr.restype = ctypes.c_ssize_t
    libc.getxattr.argtypes = [
        ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p,
        ctypes.c_size_t, ctypes.c_uint32, ctypes.c_int,
    ]
    def raw_getxattr(p, name):
        buf = ctypes.create_string_buffer(4096)
        n = libc.getxattr(os.fsencode(p), name.encode("utf-8"), buf, len(buf), 0, 0)
        if n < 0:
            err = ctypes.get_errno()
            raise OSError(err, os.strerror(err))
        return buf.raw[:n]

def get_md5():
    try:
        return raw_getxattr(path, NAME).decode("utf-8") or None
    except OSError as e:
        if e.errno in ABSENT:
            return None
        raise

try:
    before = get_md5()
    fd = os.open(path, os.O_RDWR)
    try:
        # Another process on the host (e.g. an AV/EDR scanner reacting to an earlier write)
        # can open and close the file, causing a foreign FLUSH. Retry re-dirtying a few times.
        dirty = None
        for _ in range(5):
            os.pwrite(fd, b"DIRTY!", 500)
            dirty = get_md5()
            if dirty is None:
                break
            time.sleep(0.5)

        os.fsync(fd)

        # Verify fsync itself restored the updated MD5 BEFORE os.close(fd) runs.
        # Retry with in-process os.listdir in case Drive omitted md5Checksum from upload response.
        synced = None
        parent_dir = os.path.dirname(path)
        for _ in range(6):
            synced = get_md5()
            if synced == expected_md5:
                break
            time.sleep(2)
            os.listdir(parent_dir)
    finally:
        os.close(fd)

    if before is None:
        status = "md5_absent_before_write"
    elif dirty is not None:
        status = "still_visible_while_dirty"
    elif synced != expected_md5:
        status = "fsync_md5_mismatch:%r" % (synced,)
    else:
        status = "ok"
except Exception as e:
    status = "error:%r" % (e,)
print(status)
' "$file" "$expected_dirty_md5")
        if [ "$xattr_check_status" = "ok" ]; then
            log_pass "user.gcsf.md5 hidden while writes are pending and restored with updated checksum by fsync"
        else
            log_fail "Pending-write / fsync xattr check failed ($xattr_check_status)"
        fi
    fi

    log_info "Overwriting part of the file"
    printf 'PATCHED' | dd of="$local_copy" bs=1 seek=1000 conv=notrunc 2>/dev/null
    if printf 'PATCHED' | dd of="$file" bs=1 seek=1000 conv=notrunc 2>/dev/null; then
        wait_for_sync
        assert_xattr_equals "$file" user.gcsf.md5 "$(hash_md5 "$local_copy")" "user.gcsf.md5 follows content changes"
        assert_xattr_differs "$file" user.gcsf.revision "$revision" "user.gcsf.revision changes with the content"
        assert_xattr_equals "$file" user.gcsf.id "$id" "user.gcsf.id is stable across content changes"
    else
        log_fail "Partial overwrite dd failed in Test 16"
    fi

    log_info "Checking directory attributes"
    assert_xattr_matches "$test_dir" user.gcsf.id '^[A-Za-z0-9_-]{10,}$' "Directory has user.gcsf.id"
    assert_xattr_equals "$test_dir" user.gcsf.mime_type 'application/vnd.google-apps.folder' \
        "Directory has the folder MIME type"
    assert_xattr_absent "$test_dir" user.gcsf.md5 "Directory has no user.gcsf.md5"
}

#############################################################################
# TEST 17: Chunked HTTP Range Reads on an Uncached (>64MiB) File
#############################################################################
test_chunked_range_reads() {
    log_test "17" "Chunked HTTP Range reads on an uncached (>64MiB) file"

    local test_dir="$TEST_DIR/test17"
    run_step "Create test17 dir" mkdir -p "$test_dir"
    local file="$test_dir/range_66m.dat"

    # Larger than the default 64MiB read_cache_max_bytes so flush_inner does not
    # pin the uploaded file in the whole-file cache; reads must hit HTTP Range.
    local initial_bytes=$((66 * 1024 * 1024))
    local shrunk_bytes=$((65 * 1024 * 1024))
    local boundary_offset=$((4 * 1024 * 1024 - 4096))

    local local_copy="$LOCAL_TMP_DIR/test17_range_66m.dat"
    head -c "$initial_bytes" /dev/urandom > "$local_copy"

    log_info "Uploading 66MiB random file (exceeds default 64MiB whole-file cache threshold)"
    run_step "cp 66MiB file" cp "$local_copy" "$file"
    wait_for_sync
    assert_persisted "$file" "$local_copy" "66MiB upload persisted on Drive (user.gcsf.sha256)"

    # 1. Read only the last 64KiB at the end of the 66MiB file.
    log_info "Reading tail 64KiB via HTTP Range"
    local expected_tail actual_tail
    expected_tail=$(tail -c 65536 "$local_copy" | hash_sha256)
    actual_tail=$(tail -c 65536 "$file" | hash_sha256)
    assert_hashes_equal "$actual_tail" "$expected_tail" "Tail 64KiB of uncached 66MiB file matches via Range read"

    # 2. Issue ONE single 8KiB pread() straddling the 4MiB chunk boundary (chunks 0 and 1).
    log_info "Reading single 8KiB pread() across the 4MiB chunk boundary"
    local expected_cross actual_cross
    expected_cross=$(pread_slice "$local_copy" "$boundary_offset" 8192 | hash_sha256)
    actual_cross=$(pread_slice "$file" "$boundary_offset" 8192 | hash_sha256)
    assert_hashes_equal "$actual_cross" "$expected_cross" "Single read straddling 4MiB chunk boundary matches"

    # 3. Unflushed pending-write overlay on top of uncached Range chunks (open fd, read before close).
    # Keep everything between pwrite(wfd) and pread(rfd) in-process (no subprocesses/forks),
    # otherwise closing an inherited fd in a child triggers FUSE_FLUSH early.
    if command -v python3 >/dev/null 2>&1; then
        log_info "Verifying pending-write overlay on uncached Range chunks before flush"
        local overlay_ok
        overlay_ok=$(python3 -c '
import os, sys
mount_path, ref_path, boundary = sys.argv[1], sys.argv[2], int(sys.argv[3])
patch_off = boundary + 4093  # straddles exact 4MiB boundary (3 bytes in chunk 0, 5 in chunk 1)
patch = b"RANGEOVL"
with open(ref_path, "r+b") as rf:
    rf.seek(patch_off)
    rf.write(patch)
    rf.seek(boundary)
    expected = rf.read(8192)
wfd = os.open(mount_path, os.O_RDWR)
try:
    os.pwrite(wfd, patch, patch_off)
    # Read from a separate open fd BEFORE closing wfd (pending_writes still unflushed).
    rfd = os.open(mount_path, os.O_RDONLY)
    try:
        actual = os.pread(rfd, 8192, boundary)
    finally:
        os.close(rfd)
finally:
    os.close(wfd)
print("ok" if actual == expected else f"mismatch len={len(actual)}")
' "$file" "$local_copy" "$boundary_offset")
        if [ "$overlay_ok" = "ok" ]; then
            log_pass "Unflushed pending write overlays cleanly across 4MiB Range chunks"
        else
            log_fail "Pending-write overlay on uncached Range chunks failed ($overlay_ok)"
        fi
        wait_for_sync
        assert_persisted "$file" "$local_copy" "Patched 66MiB file persisted on Drive"
    fi

    # 4. Full sequential read across all 17 chunks (> 16-chunk default LRU), then re-read chunk 0
    # to verify evicted chunks re-download cleanly via HTTP Range.
    log_info "Reading full 66MiB file (forces chunk LRU eviction) and re-reading chunk 0"
    assert_hashes_equal "$(hash_sha256 "$file")" "$(hash_sha256 "$local_copy")" "Full 66MiB sequential Range read matches"
    local expected_head actual_head
    expected_head=$(pread_slice "$local_copy" 0 8192 | hash_sha256)
    actual_head=$(pread_slice "$file" 0 8192 | hash_sha256)
    assert_hashes_equal "$actual_head" "$expected_head" "Re-read of evicted chunk 0 matches"

    # 5. Shrink 66MiB -> 65MiB (still >64MiB, so still uncached) and verify size, tail, and persistence.
    log_info "Shrinking file to 65MiB and verifying Range read at new EOF"
    truncate_file "$local_copy" "$shrunk_bytes"
    run_step "truncate 66MiB -> 65MiB" truncate_file "$file" "$shrunk_bytes"
    wait_for_sync

    assert_file_size_equals "$file" "$shrunk_bytes" "Shrunk 65MiB file reports exact size"
    expected_tail=$(tail -c 65536 "$local_copy" | hash_sha256)
    actual_tail=$(tail -c 65536 "$file" | hash_sha256)
    assert_hashes_equal "$actual_tail" "$expected_tail" "Tail 64KiB after truncate shrink matches via Range read"
    assert_persisted "$file" "$local_copy" "Shrunk 65MiB file persisted on Drive"

    # 6. Extend 65MiB -> 66MiB and verify size + a window straddling the old 65MiB EOF
    # (4KiB of original random bytes followed by 4KiB of zeros, catching any zero-fill bug).
    log_info "Extending file back to 66MiB and verifying window straddling old 65MiB EOF"
    truncate_file "$local_copy" "$initial_bytes"
    run_step "truncate 65MiB -> 66MiB" truncate_file "$file" "$initial_bytes"
    wait_for_sync

    assert_file_size_equals "$file" "$initial_bytes" "Extended 66MiB file reports exact size"
    local eof_straddle_offset=$((shrunk_bytes - 4096))
    expected_tail=$(pread_slice "$local_copy" "$eof_straddle_offset" 8192 | hash_sha256)
    actual_tail=$(pread_slice "$file" "$eof_straddle_offset" 8192 | hash_sha256)
    assert_hashes_equal "$actual_tail" "$expected_tail" "Window straddling old 65MiB EOF has intact data + zero extension"
    assert_persisted "$file" "$local_copy" "Extended 66MiB file persisted on Drive"
}

#############################################################################
# TEST 18: O_SYNC Writes, Truncate-to-Zero, Sparse Writes, and statfs (df)
#############################################################################
test_sync_writes_truncate_zero_and_statfs() {
    log_test "18" "O_SYNC writes, truncate-to-zero, sparse writes, and statfs"

    local test_dir="$TEST_DIR/test18"
    run_step "Create test18 dir" mkdir -p "$test_dir"

    # 1. O_SYNC write (exercises FileManager::write_and_flush + remote size tracking)
    if command -v python3 >/dev/null 2>&1; then
        log_info "Testing O_SYNC write and read-back"
        local sync_file="$test_dir/osync.dat"
        local sync_ref="$LOCAL_TMP_DIR/osync_ref.dat"
        head -c 131072 /dev/urandom > "$sync_ref"
        local expected_sync_sha256
        expected_sync_sha256=$(hash_sha256 "$sync_ref")
        local osync_status
        osync_status=$(python3 -c '
import ctypes, errno, os, sys, time

src, dst, expected_sha256 = sys.argv[1], sys.argv[2], sys.argv[3]
NAME = "user.gcsf.sha256"
ABSENT = {getattr(errno, n) for n in ("ENODATA", "ENOATTR") if hasattr(errno, n)}

if hasattr(os, "getxattr"):
    def raw_getxattr(p, name):
        return os.getxattr(p, name)
else:
    libc = ctypes.CDLL(None, use_errno=True)
    libc.getxattr.restype = ctypes.c_ssize_t
    libc.getxattr.argtypes = [
        ctypes.c_char_p, ctypes.c_char_p, ctypes.c_void_p,
        ctypes.c_size_t, ctypes.c_uint32, ctypes.c_int,
    ]
    def raw_getxattr(p, name):
        buf = ctypes.create_string_buffer(4096)
        n = libc.getxattr(os.fsencode(p), name.encode("utf-8"), buf, len(buf), 0, 0)
        if n < 0:
            err = ctypes.get_errno()
            raise OSError(err, os.strerror(err))
        return buf.raw[:n]

def get_sha256():
    try:
        return raw_getxattr(dst, NAME).decode("utf-8") or None
    except OSError as e:
        if e.errno in ABSENT:
            return None
        raise

try:
    with open(src, "rb") as f:
        payload = f.read()
    flags = os.O_WRONLY | os.O_CREAT | os.O_TRUNC | getattr(os, "O_SYNC", 0)
    fd = os.open(dst, flags, 0o644)
    try:
        view = memoryview(payload)
        written = 0
        while written < len(payload):
            written += os.write(fd, view[written:])

        # Verify O_SYNC already persisted to Drive BEFORE os.close(fd) runs.
        synced = None
        parent_dir = os.path.dirname(dst)
        for _ in range(6):
            synced = get_sha256()
            if synced == expected_sha256:
                break
            time.sleep(2)
            os.listdir(parent_dir)
    finally:
        os.close(fd)
    status = "ok" if synced == expected_sha256 else "sha256_before_close_mismatch:%r" % (synced,)
except Exception as e:
    status = "error:%r" % (e,)
print(status)
' "$sync_ref" "$sync_file" "$expected_sync_sha256")
        if [ "$osync_status" = "ok" ]; then
            log_pass "O_SYNC write persisted to Drive before close (user.gcsf.sha256)"
            wait_for_sync
            assert_file_size_equals "$sync_file" 131072 "O_SYNC file has exact size"
            assert_hashes_equal "$(hash_sha256 "$sync_file")" "$expected_sync_sha256" "O_SYNC file content matches"
        else
            log_fail "O_SYNC write / pre-close persistence failed ($osync_status)"
        fi
    fi

    # 2. Truncate a non-empty file down to 0 bytes (exercises timed 0-byte upload + skip_base_download)
    log_info "Testing truncate-to-zero and rewrite"
    local trunc_file="$test_dir/trunc_zero.txt"
    echo "before truncate to zero" > "$trunc_file"
    wait_for_sync
    run_step "truncate to 0" truncate_file "$trunc_file" 0
    wait_for_sync
    assert_file_size_equals "$trunc_file" 0 "File truncated to 0 reports size 0"
    local zero_bytes
    zero_bytes=$(wc -c < "$trunc_file" | tr -d ' ')
    if [ "$zero_bytes" = "0" ]; then
        log_pass "Truncated-to-0 file reads back 0 bytes"
    else
        log_fail "Truncated-to-0 file read back $zero_bytes bytes"
    fi
    echo "after rewrite" > "$trunc_file"
    wait_for_sync
    assert_content_equals "$trunc_file" "after rewrite" "Rewrite after truncate-to-0 reads back cleanly"

    # 3. Sparse write past EOF (verifies zero-filled hole semantics and persistence)
    log_info "Testing sparse write past EOF"
    local sparse_file="$test_dir/sparse.dat"
    local sparse_ref="$LOCAL_TMP_DIR/sparse_ref.dat"
    : > "$sparse_ref"
    : > "$sparse_file"
    printf 'SPARSE_END' | dd of="$sparse_ref" bs=1 seek=65536 conv=notrunc 2>/dev/null
    if printf 'SPARSE_END' | dd of="$sparse_file" bs=1 seek=65536 conv=notrunc 2>/dev/null; then
        wait_for_sync
        assert_file_size_equals "$sparse_file" 65546 "Sparse file has exact size"
        assert_hashes_equal "$(hash_sha256 "$sparse_file")" "$(hash_sha256 "$sparse_ref")" "Sparse hole reads as zeros and tail matches"
        assert_persisted "$sparse_file" "$sparse_ref" "Sparse file persisted on Drive"
    else
        log_fail "Sparse write dd failed"
    fi

    # 4. statfs (df) exercises DriveFacade::size_and_capacity (about.get)
    log_info "Testing statfs via df"
    if df -P "$MOUNT_POINT" >/dev/null 2>&1; then
        log_pass "statfs (df) succeeded on GCSF mount"
    else
        log_fail "statfs (df) failed on GCSF mount"
    fi
}

#############################################################################
# Main Execution
#############################################################################
main() {
    echo -e "${BLUE}================================================${NC}"
    echo -e "${BLUE}  GCSF Comprehensive Filesystem Operations Test${NC}"
    echo -e "${BLUE}================================================${NC}"
    echo ""
    echo "Mount point: $MOUNT_POINT"
    echo "Test directory: $TEST_DIR"
    echo ""

    # Create main test directory
    mkdir -p "$TEST_DIR"

    # Run all tests (functions return non-zero on assertion failure without aborting remaining tests;
    # individual critical commands are checked via run_step / explicit exit checks).
    test_file_creation || true
    test_file_writing || true
    test_file_reading || true
    test_file_moving || true
    test_file_deletion || true
    test_directory_operations || true
    test_large_files || true
    test_special_characters || true
    test_content_integrity || true
    test_concurrent_operations || true
    test_copy_operations || true
    test_duplicate_same_directory || true
    test_same_name_different_dirs || true
    test_nested_same_names || true
    test_large_file_sequential_read || true
    test_drive_xattrs || true
    test_chunked_range_reads || true
    test_sync_writes_truncate_zero_and_statfs || true

    # Print summary
    echo ""
    echo -e "${BLUE}================================================${NC}"
    echo -e "${BLUE}  Test Summary${NC}"
    echo -e "${BLUE}================================================${NC}"
    echo "Tests run:    $TESTS_RUN"
    echo -e "Tests passed: ${GREEN}$TESTS_PASSED${NC}"
    echo -e "Tests failed: ${RED}$TESTS_FAILED${NC}"

    if [ $((TESTS_PASSED + TESTS_FAILED)) -gt 0 ]; then
        local pass_rate=$((TESTS_PASSED * 100 / (TESTS_PASSED + TESTS_FAILED)))
        echo "Pass rate:    ${pass_rate}%"
    fi
    echo ""

    if [ "$TESTS_FAILED" -eq 0 ] && [ "$TESTS_PASSED" -gt 0 ]; then
        echo -e "${GREEN}✓✓✓ All tests passed! GCSF is working correctly ✓✓✓${NC}"
        exit 0
    else
        echo -e "${YELLOW}⚠ Some tests failed - see details above${NC}"
        exit 1
    fi
}

# Run main function
main

# extstore

A macFUSE filesystem that keeps a directory (e.g. `~/.cache`) always
available while storing its bulk on an external drive. See
[DESIGN.md](DESIGN.md).

**Status:** milestone 6 (all planned milestones done). Reads come from the internal tree, then the
external drive while it is connected; changes land on the internal tree and
are copied to the drive (right away, or when it is plugged back in).
Deletes and renames made while the drive was away are applied to it when it
returns. With `--max-local`, the least recently used files that are safely
on the drive are removed from the internal copy to stay under the limit,
and drive files that keep being read are copied back. `extstore setup`
moves an existing folder in and installs a LaunchAgent that mounts it at
login and restarts it if it crashes. Pinned files and folders (`extstore
pin`, or the `org.extstore.pinned` xattr) always stay on the internal drive
and do not count toward the limit.

## Commands

```sh
extstore setup --external DIR [--max-local SIZE] [mount options] MOUNTPOINT
extstore status [NAME]
extstore remove NAME
extstore pin PATH...                       # keep on the internal drive
extstore unpin PATH...
extstore pins [NAME|PATH] [--paths [-0] | --json | --prune]
extstore [mount] [options] MOUNTPOINT      # mount directly (what the agent runs)
```

`setup` takes the same options as a mount, and:

1. refuses a mount point that is a file or already mounted;
2. if the mount point is a symlink (the usual way to put a folder on another
   drive), replaces it with an empty folder, and leaves the symlink's target
   alone;
3. moves anything already in the folder into the internal copy and queues it
   for the drive;
4. writes `~/Library/LaunchAgents/local.extstore.NAME.plist` (runs at login;
   restarted by launchd if it exits abnormally; log in the state folder);
5. loads it with `launchctl bootstrap gui/UID` (skip with `--no-load`; it
   prints the command instead).

`status` lists each agent's mount point, whether it is mounted, whether the
drive is connected, the size of the internal copy and the number of changes
not yet on the drive. It only reads files; it does not ask launchd.

`remove` unloads the agent (skip with `--no-load`), unmounts, and deletes
the plist. The internal copy and the drive folder are left in place; the
mount point becomes an ordinary empty folder.

### Pins

`pin` keeps files or folders on the internal drive: they are never
evicted, do not count toward `--max-local`, and anything under them that is
only on the drive is copied in (as long as at least `--min-free` stays free
on the internal drive). A pinned folder covers everything below it,
including files created later. Paths need not exist yet, and the mount need
not be running. The xattr does the same from inside the mount:

```sh
extstore pin ~/.cache/huggingface/hub/models--foo
xattr -w org.extstore.pinned 1 ~/.cache/huggingface/hub/models--foo   # same
xattr -p org.extstore.pinned ~/.cache/huggingface/hub/models--foo/x   # "1", or "inherited"
extstore unpin ~/.cache/huggingface/hub/models--foo                    # or xattr -d
```

`pins` lists them for every mount, one mount (by name or mount point), or
a folder in one:

```
$ extstore pins ~/.cache
PIN                                LOCAL  DRIVE ONLY       STATE
huggingface/hub/models--foo      12.4 GB  -                complete
pip/wheels                        340 MB  2 files, 1.1 GB  copying in
3 pins · 12.7 GB local (not counted toward the 20.0 GB limit) · 1.1 GB still to copy in
```

`--paths` prints just the absolute paths (`-0` for NUL-separated),
`--json` everything, and `--prune` removes pins whose path no longer exists
on either drive. From inside the mount, `xattr -p org.extstore.pins
~/.cache` lists them too. Pins follow paths: replacing a pinned file keeps
the pin, renaming it through the mount moves the pin, and deleting it does
not remove the pin. The commands find the mount from the path; for a mount
outside the default location without an agent, pass `--state DIR`.

A mount also looks after itself:

* if a previous run was killed and left a dead mount behind, it is cleared
  before mounting again;
* files that a tool wrote into the bare folder while extstore was not
  running are moved into the internal copy (a file there replaces the
  internal one of the same name) and queued for the drive;
* it refuses to mount over a non-empty folder it has never been mounted on,
  so files are never hidden by accident (use `setup` for that).

## Options

| Option | Default | |
|---|---|---|
| `--external DIR` | none | folder on the external drive; without it, a plain passthrough |
| `--max-local SIZE` | none | limit for the internal copy, e.g. `20G` (needs `--external`) |
| `--promote-after N` | 2 | copy a drive-only file to the internal copy after N opens (0 = never; files over a tenth of the limit never) |
| `--evict-interval SECS` | 30 | how often the limit is checked (also after writes) |
| `--min-free SIZE` | 1G | keep this much free on the internal drive when copying pinned files in |
| `--external-uuid UUID` | learned | only accept this volume (`diskutil info`) |
| `--name`, `--local`, `--state` | derived | see Locations |
| `-f`, `-d`, `-o OPT` | | foreground, libfuse debug, macFUSE mount options |

## Requirements

* macOS 26+ on Apple Silicon or Intel
* macFUSE 5.x (provides libfuse3 at `/usr/local/lib`, `/usr/local/include/fuse3`)
* Rust (stable) and the Xcode command line tools (bindgen uses libclang)

## Build

```sh
make                 # cargo build --release
make test            # everything (see Testing); make test-unit, make test-pins, ...
make install         # target/release/extstore -> ~/.local/bin/extstore
make uninstall
```

`make install PREFIX=/usr/local` (or `BINDIR=...`) installs elsewhere;
`DESTDIR` is honoured. A LaunchAgent runs the binary from the path it had
when `extstore setup` ran, so run `setup` with the installed binary. A
running mount keeps using the old build until it is restarted.

`build.rs` finds libfuse3 through pkg-config (adding
`/usr/local/lib/pkgconfig` to the search path), generates bindings with
bindgen, and compiles a tiny C shim around `fuse_main()`.

## Locations

Without `--local`, a mount named NAME keeps its internal copy in
`$HOME/Library/Application Support/extstore/NAME/data` (excluded from Time
Machine) and its state in `.../NAME/state`. NAME defaults to the mount
point relative to `$HOME` with dots dropped (`~/.cache` → `cache`); set it
with `--name`. `--local DIR` and `--state DIR` override the locations.

## Testing

All testing happens inside the project's `testdata/` directory (ignored by
git). The "external drive" is a disk image mounted at a folder inside
`testdata/` instead of `/Volumes`, and `HOME` is pointed at a fake home in
`testdata/` so nothing is written to your real `~/Library` or `~/.cache`.
No real directories or drives are involved.

### Automated

```sh
cargo test
```

runs everything:

| Suite | What it checks |
|---|---|
| unit tests (`src/`) | size/name/UUID parsing, path helpers, xattr name mapping, journal encoding/coalescing/persistence, eviction version check, promotion threshold, open-file table, pin rules (covering, add/remove, renames, file format, edits seen across processes), size formatting |
| `tests/external_drive.rs` | merged view, copy-up, in-place metadata, unlink/rename/rmdir; unplug and replug; forced eject with a file open; another volume at the drive's path (also after a restart); default Application Support layout and Time Machine exclusion |
| `tests/fsx.rs` | fsx-style data integrity: random writes, reads, truncates, mmap reads, fsyncs and reopens checked against an in-memory model, on a new local file, on a file copied up from the drive, and random reads of a drive-only file |
| `tests/write_back.rs` | changes reach a connected drive (files, dirs, symlinks, chmod, appends to drive files); a file renamed while open is written back under its new name; offline writes, deletes, renames and `rm -rf` applied on replug with stale drive copies hidden meanwhile; a drive-only directory renamed offline keeps its contents; the journal survives a restart; hard links (separate drive copies, the stale name healed before eviction); `RENAME_SWAP` and `RENAME_EXCL`; a change the drive keeps refusing is dropped after 5 attempts and healed later; a drive pulled out mid-copy leaves no temp file behind |
| `tests/evict.rs` | the limit is kept and evicted files stay readable; least recently used goes first; files not yet on the drive are never evicted (and are once written back); open files are not evicted; drive files read twice are promoted and survive unplugging; no promotion without a limit; 4 writers and 4 readers under a 1 MB limit (thousands of evictions and promotions, every read checked); writers and readers under a 512 KB limit while the drive is force-ejected over and over; files missing from the drive (or stale there) are written back before they are evicted |
| `tests/setup.rs` | `setup` moves an existing folder in, writes a valid agent, and the agent's own arguments mount it with the files reaching the drive; `status` and `remove`; a symlink to the drive replaced by a folder; refusing a file; refusing an unknown non-empty folder; files written while unmounted adopted (and winning); restart after `kill -9` clears the dead mount. Run with the fake home and `--no-load`, so launchd is never involved |
| `tests/pins.rs` | pinned files are never evicted and not counted toward the limit, and count again once unpinned; the xattr values (`1`, `inherited`, the root's list) and that nothing is stored on backing files; pinning copies drive-only folders in, also when pinned while the drive is away; pins survive rename-over, move with renames, outlast deletes, and `--prune` drops them; the command and the xattr follow the same rules; the mount is found from a path with the default layout, also when not running; `--min-free` holds copy-in back; `XATTR_CREATE`/`XATTR_REPLACE`; drive files appearing under a pin are copied in when opened; copy-in is retried after a failure; a yank during copy-in leaves only complete files; listing several mounts, a folder, `status`'s pins line, `--prune` refused without the drive |
| `tests/xattrs.rs` | `com.apple.*` names stored as `org.apple.*` and back, attribute changes written back (and removals), changes in place on drive-only files, the backing volume's own attributes and stray `org.extstore.*` ones hidden |
| `tests/edge.rs` | FIFOs stay local; `statfs` reports the internal drive; `setup` refuses to move contents across volumes; a full internal drive fails writes with `ENOSPC` and the mount carries on |
| `tests/stress.rs` | 8 concurrent workers (create, append, read, rename, unlink, mkdir/rmdir, readdir checked against per-worker models, plus reads of drive-only files) with the drive steady, and while it is force-ejected and re-attached under them; afterwards the drive must match every worker's model exactly. Also 8 threads racing to copy up the same file |
| `tests/optin.rs` | only when asked: the FSKit backend (`EXTSTORE_TEST_FSKIT=1`, needs macFUSE's file system extension enabled), and a real LaunchAgent (`EXTSTORE_TEST_LAUNCHD=1`: loaded under a unique label, restarted after a crash, left stopped after a clean unmount, removed) |

Each mount test works in its own `testdata/<test>/` with its own disk image,
so the tests run in parallel, and removes it afterwards. Mount tests skip
themselves when macFUSE is not installed. Instead of sleeping, tests wait
for what the mount logs: drive presence changes, and progress markers it
logs for them (target `progress`, debug level, e.g. "eviction pass done").

| Variable | Effect |
|---|---|
| `EXTSTORE_KEEP=1` | keep `testdata/<test>/` for inspection |
| `EXTSTORE_SKIP_MOUNT_TESTS=1` | run only the unit tests |
| `EXTSTORE_FSX_SEED`, `EXTSTORE_STRESS_SEED`, `EXTSTORE_EVICT_SEED` | replay a randomized run (the seed is printed; see it with `-- --nocapture`) |
| `EXTSTORE_FSX_OPS` (3000), `EXTSTORE_STRESS_OPS` (400) | operations per run (stress: minimum per worker) |
| `EXTSTORE_STRESS_YANKS` (4) | forced ejects the stress workers must run through |
| `EXTSTORE_TEST_FSKIT=1`, `EXTSTORE_TEST_LAUNCHD=1` | run the opt-in tests in `tests/optin.rs` |

Two variables are read by the mount itself, for tests:
`EXTSTORE_PIN_RETRY_SECS` (60) is how long copy-in waits before trying
again, and `EXTSTORE_TEST_WRITEBACK_PAUSE_MS` holds the first write-back copy on
the drive under its temp name (until the drive goes away or the time is
up) before renaming it into place.

### Coverage

```sh
make coverage        # summary per file (needs cargo-llvm-cov and llvm-tools-preview)
make coverage-html   # target/llvm-cov/html/index.html
```

The mounts the tests start are instrumented too, so their code counts.

Examples: `cargo test --test stress`, `EXTSTORE_FSX_OPS=50000 cargo test --test fsx -- --nocapture`.

### By hand

Terminal 1, from the project directory:

```sh
cargo build
T=$PWD/testdata/manual
mkdir -p "$T/drive" "$T/home/.cache"

# create the test drive once
[ -f testdata/testdrive.sparseimage ] ||
    hdiutil create -size 512m -type SPARSE -fs APFS -volname TestDrive testdata/testdrive.sparseimage

# plug in, and give it a folder
hdiutil attach -nobrowse -mountpoint "$T/drive" testdata/testdrive.sparseimage
mkdir -p "$T/drive/manual"

# mount, with the fake home standing in for $HOME
HOME="$T/home" ./target/debug/extstore --external "$T/drive/manual" -f "$T/home/.cache"
```

Terminal 2, from the project directory:

```sh
T=$PWD/testdata/manual
echo hello > "$T/home/.cache/a.txt"                          # use the mount
ls "$T/home/Library/Application Support/extstore/cache/data"  # internal copy
echo ext > "$T/drive/manual/b.txt"; ls "$T/home/.cache"       # drive content shows up

hdiutil detach "$T/drive"                                     # unplug
ls "$T/home/.cache"                                           # b.txt gone, a.txt still there
hdiutil attach -nobrowse -mountpoint "$T/drive" testdata/testdrive.sparseimage   # plug back in
```

To try `setup`, `status` and `remove` against the fake home (stop the mount
in terminal 1 first). `--no-load` keeps launchd out of it; run the agent's
command by hand instead:

```sh
T=$PWD/testdata/manual
echo old > "$T/home/.cache/existing.txt"
HOME="$T/home" ./target/debug/extstore setup --no-load --external "$T/drive/manual" --max-local 50M "$T/home/.cache"
plutil -p "$T/home/Library/LaunchAgents/local.extstore.cache.plist"   # what launchd would run
HOME="$T/home" ./target/debug/extstore --name cache --external "$T/drive/manual" --max-local 50M -f "$T/home/.cache" &
HOME="$T/home" ./target/debug/extstore status
HOME="$T/home" ./target/debug/extstore remove cache --no-load        # unmounts; data stays
```

Clean up (Ctrl-C in terminal 1 also unmounts):

```sh
umount "$T/home/.cache"
hdiutil detach "$T/drive"
rm -rf "$T"
```

macOS 27 prints a deprecation warning for `hdiutil attach`/`detach`; they
still work (the tests pass `-quiet`).

Add `-o backend=fskit` to use macFUSE's FSKit backend instead of the kernel
extension (it needs the macFUSE file system extension enabled in System
Settings → General → Login Items & Extensions).

## Intended use for ~/.cache

```sh
make install
mkdir -p /Volumes/External/cache
extstore setup --external /Volumes/External/cache --max-local 20G ~/.cache
extstore status
```

Quit programs that are writing to `~/.cache` first. The agent runs the
binary from where it was when `setup` ran, so build (or install) it
somewhere it will stay. Everything already in `~/.cache` is copied to the
drive in the background, and the internal copy shrinks to the limit as
those copies complete. If `~/.cache` is currently a symlink to a folder
on the drive, pass that folder as `--external`: its contents are used as
they are.

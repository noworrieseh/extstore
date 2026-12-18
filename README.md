# extstore

[![CI](https://github.com/noworrieseh/extstore/actions/workflows/ci.yml/badge.svg)](https://github.com/noworrieseh/extstore/actions/workflows/ci.yml)

A macFUSE filesystem that keeps a directory (e.g. `~/.cache`) always
available while storing its bulk on an external drive. See
[DESIGN.md](DESIGN.md), and the site at
<https://noworrieseh.github.io/extstore/>.

```sh
curl -fsSL https://noworrieseh.github.io/extstore/install | sh
```

**Status:** milestone 13. Reads come from the internal tree, then the
external drive while it is connected; changes land on the internal tree and
are copied to the drive (right away, or when it is plugged back in).
Deletes and renames made while the drive was away are applied to it when it
returns. With `--max-local`, the least recently used files that are safely
on the drive are removed from the internal copy to stay under the limit,
and drive files that keep being read are copied back. Pinned files and
folders (`extstore pin`, or the `org.extstore.pinned` xattr) always stay on
the internal drive and do not count toward the limit.

Every mount is listed in one config file and run by one supervisor
(`extstore daemon`), which a single LaunchAgent starts at login. Each mount
is its own process, so one that crashes is restarted without touching the
others. The supervisor watches volumes with DiskArbitration: mounts learn
at once when their drive comes or goes, and ejecting the drive waits (up
to 2 s) for a copy to it that is in progress, so nothing is left
half-written on it.

## Commands

```sh
extstore setup --external DIR [--max-local SIZE] [mount options] MOUNTPOINT
                                           # add, and install the LaunchAgent
extstore add   --external DIR [--max-local SIZE] [mount options] MOUNTPOINT
extstore remove NAME [--keep-data] [--delete-external]
extstore start NAME | stop NAME [--force] | restart NAME
extstore status [NAME] [--json]
extstore reload                            # apply config.toml now
extstore agent install | uninstall | restart   [--no-load]
extstore pin PATH...                       # keep on the internal drive
extstore unpin PATH...
extstore pins [NAME|PATH] [--paths [-0] | --json | --prune]
extstore daemon                            # the supervisor (what the agent runs)
extstore [mount] [options] -f MOUNTPOINT   # one mount by hand (what the supervisor runs)
```

`add` takes the same options as a mount, and:

1. refuses a mount point that is a file or already mounted, and an entry
   the config would not accept (a name in use, folders that overlap);
2. if the mount point is a symlink (the usual way to put a folder on another
   drive), replaces it with an empty folder, and leaves the symlink's target
   alone;
3. moves anything already in the folder into the internal copy and queues it
   for the drive;
4. adds a `[[mount]]` entry to `config.toml`;
5. asks the supervisor to mount it, if it is running (skip with
   `--no-start`).

`setup` does the same and then installs the LaunchAgent
(`~/Library/LaunchAgents/local.extstore.plist`, running `extstore daemon`
at login; restarted by launchd if it crashes) and loads it, unless it is
already there (`--no-load` writes it without calling launchctl).

`remove` stops the mount and takes it out of the config. By default it puts
the folder back the way it was before `add`: it first has every pending
change written to the drive, then moves the internal copy back into the
mount point and copies in the files that are only on the drive (with their
extended attributes as the mount showed them). It refuses, and changes
nothing, if the drive is not connected, files are open in the mount, or
there is not room; if it is interrupted, running it again finishes the job.
The drive folder is kept unless `--delete-external` is given. `--keep-data`
(or `restore_on_remove = false`) leaves the data where it is and the mount
point empty instead.

`start` and `stop` also enable and disable the mount in the config; `stop`
refuses a mount with files open unless `--force`. `restart` picks up a new
binary after `make install` (`extstore agent restart` restarts the
supervisor and every mount).

`status` shows, per mount, the supervisor's view (state, pid, uptime, why
it failed), whether it is mounted, whether the drive is connected, the size
of the internal copy, the changes not yet on the drive, and pins. Without a
running supervisor it reads the files.

### The config file

`~/Library/Application Support/extstore/config.toml`. `add`, `start`,
`stop` and `remove` edit it (keeping comments); you can edit it too. The
supervisor notices a change on its own (or on `extstore reload`, or SIGHUP)
and touches only the mounts whose entry changed: new ones start, removed or
disabled ones stop, new limits (`max_local`, `min_free`, `evict_interval`,
`promote_after`) apply to the running mount at once, and ones whose other
mount options changed restart (a busy one stays up and is retried every
5 s; adding or removing `max_local` also restarts). A file that does not parse or validate
is not applied; `status` says why. Unknown keys are errors.

```toml
[supervisor]                  # optional
log_max_size = "10M"          # rotate a log when it passes this size
log_keep = 5                  # rotated files kept per log

[defaults]                    # optional; any mount can override any of these
min_free = "1G"
evict_interval = 30
promote_after = 2
crash_loop_limit = 5          # crashes within crash_loop_window ...
crash_loop_window = "10m"     # ... mark the mount failed
restart_backoff_max = "5m"    # cap on the restart back-off (1 s, doubling)
restore_on_remove = true      # remove moves the data back into the mount point

[[mount]]
name = "cache"                # optional; derived from the mount point
mountpoint = "~/.cache"
external = "/Volumes/External/cache"
external_uuid = "..."         # optional; learned otherwise
max_local = "20G"
options = []                  # extra -o options
enabled = true
# local, state: optional overrides
```

### Logs

Each mount logs to `state/extstore.log`; the supervisor to
`supervisor.log` next to `config.toml` (and anything before its log opens
to `supervisor.stderr`). The supervisor writes them all and rotates them by
size (`log_max_size`, keeping `log_keep`).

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
outside the default location and not in the config, pass `--state DIR`.

A mount also looks after itself:

* if a previous run was killed and left a dead mount behind, it is cleared
  before mounting again;
* files that a tool wrote into the bare folder while extstore was not
  running are moved into the internal copy (a file there replaces the
  internal one of the same name) and queued for the drive;
* it refuses to mount over a non-empty folder it has never been mounted on,
  so files are never hidden by accident (use `add` for that).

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

## Install a release

Each [release](https://github.com/noworrieseh/extstore/releases) has a
universal binary (Apple Silicon and Intel) with a SHA-256 checksum. Install
macFUSE first, then:

```sh
tar xzf extstore-VERSION-macos-universal.tar.gz
install -m 755 extstore-VERSION-macos-universal/extstore ~/.local/bin/
xattr -d com.apple.quarantine ~/.local/bin/extstore 2>/dev/null   # if downloaded with a browser
extstore setup --external /Volumes/External/cache --max-local 20G ~/.cache
```

## Build

```sh
make                 # cargo build --release
make universal       # arm64 + x86_64 in one binary: target/universal/extstore
make test            # everything (see Testing); make test-unit, make test-pins, ...
make install         # target/release/extstore -> ~/.local/bin/extstore
make uninstall
```

`make install PREFIX=/usr/local` (or `BINDIR=...`) installs elsewhere;
`DESTDIR` is honoured. The LaunchAgent runs the binary from the path it had
when `extstore setup` (or `agent install`) ran, so run it with the installed
binary; `status` warns if that file has gone. Running mounts keep using the
old build until `extstore restart NAME` (one mount) or `extstore agent
restart` (everything).

## Continuous integration and releases

`.github/workflows/ci.yml` runs on every push to `main` and every pull
request: `cargo fmt --check` (settings in `rustfmt.toml`; `make fmt`
formats), clippy with warnings as errors, a build of every target, and the
tests. GitHub's macOS runners cannot load macFUSE, so the tests that mount
skip themselves there (`EXTSTORE_SKIP_MOUNT_TESTS=1`); run `make test`
locally before a release.

`.github/workflows/release.yml` runs when a `vX.Y.Z` tag is pushed. It checks
that the tag matches the version in `Cargo.toml`, runs the tests, builds the
universal binary, and publishes a GitHub release with
`extstore-X.Y.Z-macos-universal.tar.gz` and its `.sha256`. To release:

```sh
# bump version in Cargo.toml, commit, then
git tag v0.2.0 && git push origin main v0.2.0
```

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
| unit tests (`src/`) | config parsing, defaults and validation, config edits that keep comments, child command lines, protocol and control messages, the socket path for long homes, log rotation and the log thread, the restore (merge, drive-only copies, xattrs, resuming), the agent plist, size/name/UUID parsing, path helpers, xattr name mapping, journal encoding/coalescing/persistence, eviction version check, promotion threshold, open-file table, pin rules (covering, add/remove, renames, file format, edits seen across processes), size formatting |
| `tests/external_drive.rs` | merged view, copy-up, in-place metadata, unlink/rename/rmdir; unplug and replug; forced eject with a file open; another volume at the drive's path (also after a restart); default Application Support layout and Time Machine exclusion |
| `tests/fsx.rs` | fsx-style data integrity: random writes, reads, truncates, mmap reads, fsyncs and reopens checked against an in-memory model, on a new local file, on a file copied up from the drive, and random reads of a drive-only file |
| `tests/write_back.rs` | changes reach a connected drive (files, dirs, symlinks, chmod, appends to drive files); a file renamed while open is written back under its new name; offline writes, deletes, renames and `rm -rf` applied on replug with stale drive copies hidden meanwhile; a drive-only directory renamed offline keeps its contents; the journal survives a restart; hard links (separate drive copies, the stale name healed before eviction); `RENAME_SWAP` and `RENAME_EXCL`; a change the drive keeps refusing is dropped after 5 attempts and healed later; a drive pulled out mid-copy leaves no temp file behind |
| `tests/evict.rs` | the limit is kept and evicted files stay readable; least recently used goes first; files not yet on the drive are never evicted (and are once written back); open files are not evicted; drive files read twice are promoted and survive unplugging; no promotion without a limit; 4 writers and 4 readers under a 1 MB limit (thousands of evictions and promotions, every read checked); writers and readers under a 512 KB limit while the drive is force-ejected over and over; files missing from the drive (or stale there) are written back before they are evicted |
| `tests/supervised.rs` | the child side of the supervisor protocol, driven through a socketpair: `ready`, drive and stats messages, `stop` (and `busy`), unknown messages, unmounting when the supervisor goes away (also while busy), exit codes 78 and 75 |
| `tests/daemon.rs` | the supervisor: two mounts, a crashed child restarted and the other untouched, the crash-loop limit, a config error not retried, a disabled mount, log rotation, SIGTERM (also with a busy mount), the supervisor killed and replaced, one instance only, a bad config |
| `tests/manage.rs` | `add` while running, `stop`/`start`/`restart` (busy, `--force`), `status --json`, `remove` putting everything back (internal copy, drive-only files, a pending delete, pins, xattrs), its refusals, `--keep-data`, `--delete-external`, an interrupted `remove` resumed and never remounted meanwhile |
| `tests/reload.rs` | config edits picked up: added, changed (restart), supervisor-only (no restart), disabled, enabled, removed; a bad config not applied and `status` saying so; `extstore reload` and SIGHUP; a busy mount restarted once free; a failed mount retried when its entry changes; a lower `max_local` evicting without a restart |
| `tests/diskarb.rs` | the supervisor's DiskArbitration watcher: a detached and re-attached drive image reaches the mount at once (its own poll slowed to 10 s), and an eject in the middle of a write-back copy waits until the file is complete on the drive |
| `tests/setup.rs` | `add` moves an existing folder in and writes the config entry, and the supervisor mounts it with the files reaching the drive; `setup --no-load` writes the agent (one, running `extstore daemon`, with `HOME`); a symlink to the drive replaced by a folder; refusing a file and an entry that would break the config; refusing an unknown non-empty folder; files written while unmounted adopted (and winning); restart after `kill -9` clears the dead mount |
| `tests/pins.rs` | pinned files are never evicted and not counted toward the limit, and count again once unpinned; the xattr values (`1`, `inherited`, the root's list) and that nothing is stored on backing files; pinning copies drive-only folders in, also when pinned while the drive is away; pins survive rename-over, move with renames, outlast deletes, and `--prune` drops them; the command and the xattr follow the same rules; the mount is found from a path with the default layout, also when not running; `--min-free` holds copy-in back; `XATTR_CREATE`/`XATTR_REPLACE`; drive files appearing under a pin are copied in when opened; copy-in is retried after a failure; a yank during copy-in leaves only complete files; listing several mounts, a folder, `status`'s pins line, `--prune` refused without the drive |
| `tests/xattrs.rs` | `com.apple.*` names stored as `org.apple.*` and back, attribute changes written back (and removals), changes in place on drive-only files, the backing volume's own attributes and stray `org.extstore.*` ones hidden |
| `tests/edge.rs` | FIFOs stay local; `statfs` reports the internal drive; `add` refuses to move contents across volumes; a full internal drive fails writes with `ENOSPC` and the mount carries on |
| `tests/stress.rs` | 8 concurrent workers (create, append, read, rename, unlink, mkdir/rmdir, readdir checked against per-worker models, plus reads of drive-only files) with the drive steady, and while it is force-ejected and re-attached under them; afterwards the drive must match every worker's model exactly. Also 8 threads racing to copy up the same file |
| `tests/optin.rs` | only when asked: the FSKit backend (`EXTSTORE_TEST_FSKIT=1`, needs macFUSE's file system extension enabled), and a real LaunchAgent for the supervisor (`EXTSTORE_TEST_LAUNCHD=1`: loaded under a label of its own, never `local.extstore`, with `HOME` in `testdata/`; it mounts, is restarted by launchd after a crash, `agent restart`, `agent uninstall` stops every mount) |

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

The tests also run the CLI with `EXTSTORE_AGENT_LABEL` set to a label of
their own, so `status` and `agent` never look at a real `local.extstore`.

Some variables are read by extstore itself, for tests:
`EXTSTORE_STATS_INTERVAL_MS` (10000) is how often a supervised mount sends
`stats`, `EXTSTORE_TEST_NO_DISKARB` turns the supervisor's volume watcher
off, `EXTSTORE_TEST_RESTORE_FAIL_AFTER` stops `remove` after that many
copied files,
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

## License

MIT. See [LICENSE](LICENSE).

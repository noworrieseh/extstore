# extstore design

Goal: keep a directory such as `~/.cache` always mounted, with most of its
bulk on an external drive, a bounded working set on the internal drive, and
no breakage when the external drive is unplugged.

## Layout

Each mount has a name (`--name`, default derived from the mount point:
`~/.cache` → `cache`).

```
~/.cache                                        <- the mount (macFUSE, libfuse3 high-level API)
~/Library/Application Support/extstore/cache/
    data/                                       <- internal backing tree ("local"), excluded from Time Machine
    state/                                      <- external-uuid, journal.log; LRU index (planned)
/Volumes/External/cache                         <- external backing tree ("external")
```

Application Support rather than `~/Library/Caches`: while the drive is
unplugged the local tree can hold the only copy of recent writes, and the
journal must match it, so it must not be somewhere cleanup tools and
"Optimize Storage" feel free to empty. `data/` is excluded from Time
Machine (cached bulk); `state/` is backed up. Both are on the same APFS
volume as `$HOME`, so migrating an existing directory is a rename.

## Semantics

| Situation | Behaviour |
|---|---|
| Read, file local | served from local |
| Read, file only external, drive mounted | served from external; copied to local ("promoted") after `--promote-after` opens, with `--max-local` |
| Read, file only external, drive absent | ENOENT: a normal cache miss, so the tool downloads it again |
| Write / truncate of file contents | lands on local (external-only files are copied up first); copied to the drive when the file is closed |
| mkdir, symlink, link, chmod/utimes/xattrs of a local entry | done locally; copied to the drive |
| chmod, chown, utimes, chflags, xattrs on an external-only entry | applied in place on the drive (no copy-up) |
| Delete / rename, drive present | applied to both trees, drive first |
| Swap (`renamex_np` `RENAME_SWAP`) | swapped atomically on the local copies (drive-only files copied up first), both names written back; refused (`ENOTSUP`) if either is a directory on the drive |
| Hard link | the local copy gets a second name (drive-only files are copied up first); on the drive each name is a separate copy |
| Delete / rename, drive absent | done locally; journaled for the drive, whose stale copies stay hidden until it has been applied (a delete there is recursive; a rename moves drive-only content along) |
| Eject while a file on the drive is open | normal eject refused (volume busy); forced eject makes reads on that handle fail with EIO, the mount stays up |
| Other volume mounted at the same path | ignored (volume UUID mismatch); the UUID is remembered in `state/external-uuid` across restarts |
| Drive returns | journal replayed onto it in order; the local tree is authoritative |
| Local over `--max-local` | least recently used files that are closed and identical on the drive are removed from local until under 90% of the limit; they stay readable from the drive |
| Path pinned | always kept local: never evicted, not counted toward `--max-local`, copied in from the drive (see Pins) |

Showing files that exist only externally while the drive is absent was
rejected: cache users treat ENOENT as a miss but usually crash on EIO.

Metadata changes are applied in place because macOS itself generates them:
renaming a file from a provenance-tracked process makes the kernel set
`com.apple.provenance` on it, which would otherwise copy a multi-GB model
onto the internal drive just to attach an 11-byte attribute.

Directory listings are merged into a snapshot, so no descriptor on the
drive stays open while a directory is open (Finder keeps directories open
for a long time, which would block ejecting). The snapshot is taken each
time a listing starts at offset 0 and never at `opendir`: macFUSE may serve
a listing through a different open handle of the same directory, so an
`opendir`-time snapshot can be used much later, after the directory changed
(the stress test caught this as listings that missed just-created files).

When the drive goes away, the kernel's cached entries for everything that
was served from it are invalidated (`fuse_invalidate_path`). Otherwise the
next access revalidates a cached vnode, and macFUSE reports the resulting
"not found" as `ENXIO`. Disabling the name cache (`-o novncache`) also
works but made metadata operations about 50× slower.

## Write-back

`src/journal.rs`, `src/writeback.rs`.

The journal (`state/journal.log`) is an ordered queue of three kinds of
entry:

* **push p** – make the drive's copy of `p` match the local one. Recorded
  when a written file is closed (under its *current* name, via
  `F_GETPATH`, so renames while open are handled), and for mkdir, symlink,
  link and local metadata changes. Applied by copying whatever is local at
  replay time, so a push for something since deleted or renamed is a no-op.
  Repeated pushes of a path coalesce.
* **remove p** – recursively delete `p` on the drive.
* **rename a b** – rename on the drive, so drive-only content moves along.
  A rename also moves pending pushes below `a` to `b`, after the rename.

Removes and renames are journaled when the drive is absent, when the path
already has pending entries (to keep order), and whenever the drive might
have vanished during the operation: the presence flag lags by up to a
second, and an `ENOENT` from a vanished volume must not be mistaken for
"the drive never had it". Replay is idempotent, so journaling one entry too
many is always safe. Until applied, removes and renames hide the drive
paths they cover from lookups and listings, so deleted files do not
reappear.

A worker thread applies entries in order while the drive is present, each
after a 300 ms debounce:

* files are copied (`copyfile`, data and metadata) to a hidden temp name
  next to the destination and renamed into place;
* if the local file changed during the copy, the copy is discarded and
  retried; if it was deleted or renamed meanwhile, the copy is taken back
  out;
* if the drive disappears, the entry stays queued; other failures are
  retried with back-off and dropped after 5 attempts so one bad entry
  cannot block the queue (eviction queues the file again if the drive's
  copy is missing or differs);
* the temp file being copied is recorded in `state/writeback.tmp` until it
  is renamed into place or removed; if the drive vanishes mid-copy (or
  extstore is killed), the leftover is removed from the drive before the
  next entry is applied.

The log is appended without fsync and emptied when the queue drains.
Losing its tail in a crash means a file may not be copied out (it is still
local, and eviction will check the drive's copy itself) or a deleted file
reappears from the drive; for a cache both are harmless.

## Size limit

`src/lru.rs`. With `--max-local SIZE` (which requires `--external`):

* **Eviction.** An evictor thread checks the local tree's allocated size
  every `--evict-interval` seconds (default 30) and whenever writes finish
  or the journal drains. Over the limit, it removes files in order of
  recency (latest of atime, mtime and the last open through the mount)
  until usage is under 90% of the limit. A file is only removed if the
  drive is connected, no journal entry is pending for it, it is not open
  through the mount, and the drive's copy has the same size and
  modification time (within 2 s, for drives with coarse timestamps).
* **Opens vs eviction.** Opening a local file and registering it as open
  happen under the same lock the evictor holds while it checks and removes
  a file, so nothing is evicted out from under a new open. If the local
  copy disappears between lookup and open, the open retries and gets the
  drive's identical copy.
* **Healing.** A local file whose drive copy is missing or different, with
  no journal entry to fix that (a journal tail lost in a crash, or files
  that were already in the local tree before extstore was set up), is
  queued for write-back instead of being evicted.
* **Promotion.** A drive-only file opened for reading `--promote-after`
  times (default 2; 0 disables) and no larger than a tenth of the limit is
  copied to the local tree in the background, so frequently used files
  survive unplugging. Promoted copies are clean, so eviction can take them
  back out.
* Writes never fail because of the limit. Files not yet on the drive stay
  local, so the limit can be exceeded while the drive is unplugged (logged
  once).
* Pinned files (below) are left out of all of this: they are not counted
  toward the limit, never evicted, and copied in by the pinner rather than
  by promotion.

## Local usage

Each mount keeps a running total of its internal copy's size
(`src/usage.rs`), so `extstore status` reports it without walking the
tree. (It used to walk it: about a minute for a 730,000-file cache.)

* **Counted:** regular files, by allocated blocks, each inode once
  however many hard links it has. Copy-in temp files, folders and
  symlinks are not counted.
* **Changed by the mount only**, where the local tree changes: a new
  file, a file copied in, the release of a written file (its blocks now
  minus its blocks at first open, or before an `O_TRUNC` open), a
  truncate by path, the last link of a file going (an open file's
  release then adds nothing), and eviction. A file that is open shows its
  growth once it is closed.
* **Saved** in `state/usage` (`bytes=`, `files=`, `clean=`) every 5 s
  when it has changed, and with `clean=1` on unmount. A mount that starts
  with a clean file loads it and marks it unclean at once.
* **Recounted** by a background walk when the file is missing or
  unclean, after files were adopted from the bare mount point, and once a
  day to correct drift (a difference is logged). Changes made while a
  walk runs may be missed until the next one.
* **Reported** in the child's `stats` (`local_bytes`, `local_files`), and
  by `status`: the supervisor's live numbers, else `state/usage`; unknown
  until first counted (`null` in `--json`).
* Eviction still scans the tree on each pass to choose what to evict.

## Pins

`src/pins.rs`, `src/pincmd.rs`.

A pin keeps a file, or a folder and everything that is or will be below
it, on the internal drive. Three ways to use them, all equivalent:

```sh
xattr -w org.extstore.pinned 1 ~/.cache/huggingface/hub/models--foo   # pin
xattr -d org.extstore.pinned ~/.cache/huggingface/hub/models--foo     # unpin
extstore pin   ~/.cache/huggingface/hub/models--foo [more paths]
extstore unpin ~/.cache/huggingface/hub/models--foo
extstore pins  [NAME | PATH] [--paths [-0] | --json | --prune]
xattr -p org.extstore.pins ~/.cache                                   # list, from inside
```

* **Storage.** Pins are mount-relative paths in `state/pins`, one per line
  relative to the mount root. The mount (through the xattr) and the
  commands edit it the same way: flock `state/pins.lock`, re-read, change,
  write a new copy and rename it into place. The mount notices edits made
  by the commands by checking the file's inode, size and mtime before it
  uses its pins, so `extstore pin` followed by `xattr -p` agrees at once,
  and the commands work whether or not the mount is running.
* **Pins follow paths, not files.** Cache tools replace files by renaming a
  new one over them, which would lose a per-file flag; a path pin stays. A
  rename through the mount moves pins at or below the old name. Deleting a
  pinned path keeps the pin (tools often delete and download again);
  `extstore pins --prune` drops pins whose path exists on neither drive
  (only with the drive connected, so drive-only folders are not mistaken
  for missing ones).
* **Rules** (the same for the xattr and the commands): a folder pin covers
  everything below it; pinning something already covered does nothing (the
  command says through which folder); unpinning a path that is only covered
  fails and names the folder (`ENOATTR` through the xattr); pins below a
  pinned folder are kept, so unpinning the folder does not drop them; the
  mount root cannot be pinned (`EPERM`; raise `--max-local` instead).
* **The attribute.** `org.extstore.pinned` reads `1` on a pinned path and
  `inherited` below a pinned folder, and is listed on both.
  `org.extstore.pins` exists only on the mount root, lists every pin, and
  is read-only. `org.extstore.*` names are answered by the mount and never
  stored on a backing file; such attributes found on backing files are
  hidden. A pinned file copied out keeps an inert `org.extstore.pinned`
  attribute (`cp -p`, Finder); copied into a mount, it pins the copy.
* **Copy-in.** A pinner thread (running whenever `--external` is given)
  copies the drive-only files under a pin to the internal copy when the pin
  is added, when the drive connects, when such a file is opened, and a
  minute after copying was held back. It walks the drive tree below the
  pin, skipping entries the journal hides, and uses the same `copy_up` as
  writes. Before each file it checks the internal volume: it stops if the
  copy would leave less than `--min-free` (default 1 GB) free, logs a
  warning once, and tries again later. Writes are never blocked.
* **Commands find the mount from the path**, by matching it against the
  mount point recorded in each known state folder (`state/mountpoint`):
  mounts in the default location and mounts in the config. Others need
  `--state`. `state/mount-info` (written at each mount and by `add`)
  tells them the internal and external folders, the limit and
  `--min-free`.
* **Listing.** `extstore pins` shows per pin its allocated size on the
  internal drive, the drive-only files still to copy in, and a state:
  `complete`, `copying in`, `waiting for mount`, `waiting: low disk`,
  `drive absent`, or `missing`. Totals do not count nested pins twice.
  `extstore status` prints a one-line summary.

## Darwin specifics

* Darwin extensions are on: `fuse_darwin_attr` (birth time, flags),
  a single `setattr`, positional xattrs, `struct statfs`.
* `com.apple.*` xattrs are stored as `org.apple.*` on backing files (as in
  macFUSE's loopback demo) so quarantine and provenance handling on the
  backing volume does not interfere. Unlike the demo, `listxattr` maps
  them back to `com.apple.*` and hides the backing file's own `com.apple.*`
  attributes, so names round-trip and nothing is listed twice.
* The external drive is identified by volume UUID, not by mount path: pinned
  with `--external-uuid`, or learned on first sight and kept in
  `state/external-uuid` (delete it to switch drives). Presence is polled
  once a second, or every 10 s under a supervisor that watches volumes
  with DiskArbitration and tells the mount at once (see below).
* libfuse's `auto_cache` is on: opening a file drops the kernel's cached
  data if the file changed behind the kernel's back. libfuse gives every
  name its own node, so the names of a hard-linked file are cached
  separately; a write through one name shows through the other once its
  cached attributes expire (1 s).
* Backend: macFUSE's kernel extension by default; `-o backend=fskit` once
  the FSKit backend is solid enough. Both work through libfuse3, so the
  code does not change (`tests/optin.rs` runs a smoke test on it when
  asked).

## The supervisor, the config and the LaunchAgent

`src/daemon.rs`, `src/conf.rs`, `src/protocol.rs`, `src/supervised.rs`,
`src/control.rs`, `src/manage.rs`, `src/logfile.rs`, `src/agent.rs`.

**Config.** Every mount is a `[[mount]]` entry in
`~/Library/Application Support/extstore/config.toml`, with `[defaults]`
that any entry can override and `[supervisor]` log settings. The file is
parsed whole and validated (unknown keys, duplicate names, mount points,
internal and state folders that overlap) before anything uses it. The CLI
edits it under `config.lock` with `toml_edit`, so comments and layout
survive, and writes it with a rename.

**Supervisor.** `extstore daemon` runs each enabled entry as a child,
`extstore mount -f` with the entry's options on its command line, so a
crash, a hang or a failed start in one mount touches no other. One `kqueue`
loop on the main thread handles signals, child exits, child messages,
control connections and a 250 ms tick for deadlines; a separate thread
writes the logs, so nothing the loop does can leave a child's output pipe
full and stall its file system. A second supervisor refuses to start
(`supervisor.lock`).

**Child protocol.** The child inherits one end of a socketpair as fd 3
(`EXTSTORE_SUPERVISOR_FD`); both directions carry one JSON object per line.
The child sends `ready` once mounted, its drive state when it changes, and
`stats` every 10 s; it answers `stop` by unmounting itself (or `busy`) and
`drain` once its journal is applied (or `drive-absent`). EOF means the
supervisor is gone: the child moves its output to `state/extstore.log` and
unmounts, retrying every 5 s while busy, so a new supervisor never finds an
orphaned mount. Without the variable, `extstore mount` behaves as before.

**Restart policy**, by how a child exited: 0 (a clean unmount) leaves it
stopped; 78 (cannot start as configured) marks it failed until the entry
changes or `start`; 75 (mount point still mounted or busy) retries with
back-off; anything else is a crash, restarted after 1 s, doubling up to
`restart_backoff_max`, and `crash_loop_limit` crashes within
`crash_loop_window` mark it failed. A child that does not report `ready`
within 30 s is terminated and counts as a crash. Stopping sends `stop`;
after 10 s SIGTERM, after 15 s SIGKILL. On SIGTERM the supervisor stops
every child that way and exits 0.

**Reload.** The tick checks the config file's mtime, size and inode; once
a change has been stable for 500 ms (or on SIGHUP, or `extstore reload`)
the new config is compared with the running mounts. New entries start;
removed or disabled ones stop; new values of `max_local`, `min_free`,
`evict_interval` and `promote_after` go to the running mount
(`set-limits`), which applies them at once (a lower limit evicts right
away) and updates `state/mount-info`; adding or removing `max_local`, or
any other change to the command line, restarts the mount (a busy one stays
up and the stop is retried every 5 s); changes only the supervisor uses
(the crash policy, `restore_on_remove`) apply in place; a failed mount
whose entry changed is tried again. A file that does not parse
or validate is not applied, and `status` shows why.

**Control socket.** `control.sock` next to the config (mode 0600, peer uid
checked; in the per-user temp folder under a hashed name when the support
folder's path is too long for a Unix socket). The CLI sends one request and
waits for the reply: `status`, `start` (answered once mounted or failed),
`stop` (once exited, or `busy`), `restart`, `drain`, `forget`, `reload`.
Without a supervisor, commands change only the config, and `status` reads
files.

**Remove.** By default `remove` restores the folder: with the drive
connected and room for the drive-only files (else it refuses and changes
nothing), it has the child drain its journal, stops it, marks the entry
`removing = true` (the supervisor never mounts such an entry), `rename`s
the internal copy into the mount point, copies in drive files that have no
local counterpart (temp name, then rename), and puts extended attributes
back the way the mount showed them: stored `org.apple.X` becomes
`com.apple.X`, the backing volume's own `com.apple.*` and any
`org.extstore.*` go. Every step skips what is done, so running it again
after an interruption finishes the job. Then the entry and the support
folder are deleted; the drive folder stays unless `--delete-external`.

**Volumes.** A supervisor thread runs a DiskArbitration session
(`src/diskarb.rs`). When a disk appears, disappears or has its volume
mounted or unmounted, the mounts on that volume (matched by UUID) get
`drive-changed` and check their drive at once; they poll only every 10 s
otherwise. Before an eject, DiskArbitration asks for approval: the
supervisor sends `prepare-eject` to the mounts on that volume, each holds
write-back (no new copies for 10 s) and waits up to 1.8 s for the copy in
progress, and answers `eject-ok`; the eject is approved once all have
answered, or after 2 s. It is never refused, only delayed, so no temp file
is left half-copied on the drive. (Copies from the drive, for pins and
promotion, are not held; an open file on the drive fails the eject as
before.)

**Logs.** Per mount `state/extstore.log`, the supervisor's
`supervisor.log`, both written only by the supervisor and rotated by size
(rename `x.log` → `x.log.1` …, keep `log_keep`). launchd's capture of the
supervisor's own stderr goes to `supervisor.stderr`, rotated at start.

**LaunchAgent.** One: `~/Library/LaunchAgents/local.extstore.plist`, running
`<binary> daemon` with `HOME` set, RunAtLoad, and KeepAlive
`{SuccessfulExit: false}`: launchd restarts the supervisor after a crash,
not after a clean exit. `extstore setup` is `add` plus installing and
loading it if needed; `extstore agent install | uninstall | restart`
manage it directly (`restart` is `bootout`, which sends SIGTERM, then
`bootstrap`).

Mount points and the files under them:

* A symlink at the mount point is replaced with an empty folder; its
  target is not touched.
* Existing contents are moved into the internal copy with `rename` (the
  internal copy must be on the same volume, so this is instant and never
  copies data), directories merged, and every moved path queued as a push.
  When both sides have the same file, the incoming one wins: it is what was
  in the folder the user saw.
* `state/mountpoint` records the folder a mount has used. A later mount
  that finds files in that folder knows they were written while it was
  not running (a launchd restart gap, or before login) and adopts them the
  same way. A non-empty folder that was never a mount point is refused, so
  a mistyped path cannot hide anything.
* A mount killed with SIGKILL leaves a dead mount (listed in the mount
  table, every access fails with ENXIO/ENOTCONN). On start, a mount point
  that is in the mount table but whose root fails with one of those errors
  is cleared with `unmount(MNT_FORCE)`; a mount that answers is never
  touched, and the mount refuses to start on it.

## Milestones

1. **Passthrough** onto the local tree. *(done)*
2. **Union reads**: local, then external; copy-up; parents recreated
   locally for writes; drive presence monitoring by volume UUID; default
   layout under Application Support. *(done; `cargo test`)*
3. **Write-back journal**: op log, replay worker, tombstones. *(done)*
4. **LRU limit and promotion**: access tracking, eviction, background
   copy-in of frequently read external files. *(done)*
5. **launchd agent** and migration helper for an existing directory:
   `setup`/`status`/`remove`, adoption of files written while unmounted,
   dead-mount recovery. *(done)*
6. **Pins**: `org.extstore.pinned`, `pin`/`unpin`/`pins`, copy-in with
   `--min-free`, pinned files outside the limit. *(done)*
7. **Child protocol**: `extstore mount` under a supervisor (fd 3), and
   exit codes 78 / 75 / 1. *(done)*
8. **Supervisor**: `extstore daemon`, `config.toml`, the restart policy,
   logs and rotation. *(done)*
9. **Control socket and CLI**: `add`, `remove` (with the restore),
   `start`/`stop`/`restart`, `status`; the per-mount agents went. *(done)*
10. **Reload**: config edits, SIGHUP, `extstore reload`. *(done)*
11. **Single agent**: `setup`, `agent install | uninstall | restart`. *(done)*
12. **DiskArbitration** in the supervisor: drive events forwarded to the
    mounts, and an eject held until in-flight copies finish. *(done)*
13. **Live limits**: `max_local` and the other limits changed without a
    restart. *(done)*
14. **Test hardening**: CI runs the unit tests only, `make test` requires
    the mount tests; copy-in, metadata and back-off tests.
15. **Local usage**: a running total of the internal copy's size, saved
    in `state/usage`, so `status` never walks the tree. *(done)*

## Known gaps

* The agent records the binary's path at setup time; moving or deleting
  the binary breaks the agent until `extstore agent install` is run again
  (`status` says so).
* `add` does not detect programs that have files open in the folder being
  moved; quit them first.
* A mount that is SIGKILLed while busy (a stop that escalated) leaves a
  dead mount until its next start clears it; programs using it get
  `ENXIO` meanwhile.
* Adding or removing `max_local` (rather than changing its value) restarts
  the mount.
* Creation dates set with `setattrlist(2)` (`SetFile -d`) do not reach
  the file system: macFUSE's libfuse3 offers no extended-times
  capability. SetFile reports success and nothing changes.

* A mount run without the supervisor (or with `EXTSTORE_TEST_NO_DISKARB`)
  still polls its drive once a second, and an eject does not wait for a
  copy in progress; the temp file it leaves is removed when the drive
  returns.
* Hard links become separate files on the drive, and a write through one
  name is written back under that name only: the drive's copies of the
  other names stay stale until eviction notices they differ and writes
  them back (it does so before evicting them, so nothing reads old data,
  but without `--max-local` nothing does).
* A copy-up cut off by a crash can leave a hidden `.extstore-copyup.*`
  temp file in the internal copy (never shown).
* Each eviction pass walks the whole local tree; fine for tens of
  thousands of files, but an index would scale better.
* Access counts for promotion and open-through-the-mount times live in
  memory only, so after a restart recency falls back to atime/mtime.
* Pins compare paths byte for byte: on a case-insensitive volume, a pin on
  `Foo` does not cover a file opened as `foo`.
* `extstore pins` counts drive-only files without consulting the journal,
  so drive copies hidden by a pending delete are counted until it is
  applied.
* A pinned file that was in the internal copy before extstore was set up
  and whose drive copy is missing is not "healed" (queued for write-back)
  by the evictor, which skips pinned files; it reaches the drive the next
  time it is written.

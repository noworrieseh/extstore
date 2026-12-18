// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

/*
 * Header fed to bindgen. Must match the FUSE_USE_VERSION used in
 * csrc/shim.c so the generated `fuse_operations` layout is the one the
 * shim hands to fuse_main().
 *
 * Darwin extensions are left enabled (the macFUSE default), so callbacks
 * use `struct fuse_darwin_attr`, `struct statfs`, positional xattrs, and
 * the single `setattr` operation.
 */
#define FUSE_USE_VERSION 317

#include <fuse.h>
#include <fuse_lowlevel.h> /* FUSE_SET_ATTR_* */

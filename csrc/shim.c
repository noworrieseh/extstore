// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

/*
 * fuse_main() and fuse_new() are macros / static inline functions in
 * libfuse3 that pick versioned and $DARWIN symbols at compile time, so
 * they are called from C rather than through bindgen.
 */
#define FUSE_USE_VERSION 317

#include <fuse.h>

int
extstore_fuse_main(int argc, char *argv[], const struct fuse_operations *op,
                   void *private_data)
{
    return fuse_main(argc, argv, op, private_data);
}

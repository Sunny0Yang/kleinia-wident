#!/usr/bin/env python3
# Reads a large file for a minute, straight through the storage: the reads
# are direct, so the page cache is gone around and every read is IO.
#
#   read-direct.py FILE sequential   from the start to the end, 1 MiB at a time
#   read-direct.py FILE random       4 KiB at random offsets

import mmap
import os
import random
import sys
import time

path, mode, seconds = sys.argv[1], sys.argv[2], float(sys.argv[3])
# Direct reads need buffers aligned to pages, which anonymous mappings are.
fd = os.open(path, os.O_RDONLY | os.O_DIRECT)
size = os.fstat(fd).st_size
big = mmap.mmap(-1, 1 << 20)
small = mmap.mmap(-1, 4096)
offsets = random.Random(7)
end = time.monotonic() + seconds
while time.monotonic() < end:
    if mode == "sequential":
        os.lseek(fd, 0, os.SEEK_SET)
        while os.readv(fd, [big]):
            pass
    else:
        os.preadv(fd, [small], offsets.randrange(0, max(size - 4096, 1)) // 4096 * 4096)

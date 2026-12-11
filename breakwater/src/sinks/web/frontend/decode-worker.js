// Decode worker: one instance per pool slot, spawned by the frame worker.
//
// Inflating a frame is by far the most expensive thing the browser does for us - at 1920x1080 it is
// ~97% of the client-side frame cost, and a single thread can't do it 30 times a second with any
// margin. The server already compresses each frame as several independent zlib streams, so the work
// parallelises perfectly: each pool slot inflates a contiguous *band* of the framebuffer (a run of
// consecutive chunks) and hands the finished bytes back.
//
// Output buffers are passed back and forth rather than allocated per frame, so a steady 30 fps
// doesn't generate megabytes of garbage per second.

"use strict";

// Decompress a single zlib (deflate) chunk straight into `dest` at `offset`, using only the
// browser-native DecompressionStream. No third-party JavaScript required.
//
// We deliberately drain the stream ourselves instead of the much shorter
// `new Response(stream).arrayBuffer()`: that would allocate a fresh buffer per chunk and then
// copy it into the destination a second time. Copying every ~64 KiB output piece to its final
// place as it arrives removes a full frame worth of allocation *and* of memcpy per frame.
//
// `limit` is how many bytes may be written before we'd run past the end of the band; a corrupt
// or malicious message must not be able to write out of bounds. Returns the bytes written.
async function inflateInto(compressed, dest, offset, limit) {
  const ds = new DecompressionStream("deflate");
  const writer = ds.writable.getWriter();
  // Feed the compressed bytes *without* awaiting: a TransformStream only accepts more input
  // once its output has been drained, so awaiting the write before the read loop below starts
  // would deadlock. Failures are swallowed here and surface on the reader instead, which fails
  // with the same error - otherwise they'd show up as an unhandled promise rejection.
  const feeding = writer.write(compressed).then(() => writer.close()).catch(() => {});

  const reader = ds.readable.getReader();
  let written = 0;
  try {
    for (;;) {
      const { done, value } = await reader.read();
      if (done) {
        break;
      }
      if (written + value.length > limit) {
        throw new Error("frame chunk decompressed to more bytes than expected");
      }
      dest.set(value, offset + written);
      written += value.length;
    }
  } catch (err) {
    // Giving up mid-stream leaves the decompressor holding undelivered output and the `write`
    // above pending forever. Cancelling tears both down right here; without it the abandoned
    // stream reports its failure later, outside of any `await`, where it surfaces as an
    // uncaught error rather than as the rejection our caller is ready to handle.
    await reader.cancel().catch(() => {});
    throw err;
  }

  await feeding;
  return written;
}

// Inflate one band: `lengths.length` consecutive chunks, all of `chunkSize` uncompressed bytes
// except possibly the last one. The reply always hands `out` back - even on failure - so the
// frame worker can keep reusing the same buffer instead of allocating a new one per frame.
self.onmessage = async ({ data: job }) => {
  const { id, compressed, lengths, chunkSize, bandLength } = job;
  const out = job.out && job.out.byteLength >= bandLength
    ? job.out
    : new ArrayBuffer(bandLength);
  const dest = new Uint8Array(out);

  try {
    let offset = 0;
    const tasks = lengths.map((len, i) => {
      const view = new Uint8Array(compressed, offset, len);
      offset += len;
      const target = i * chunkSize;
      return inflateInto(view, dest, target, Math.max(0, Math.min(chunkSize, bandLength - target)));
    });

    // `allSettled` rather than `all`: the chunks run concurrently, so if one fails the others
    // still reject a moment later. `Promise.all` would already have rejected by then and nobody
    // would be observing those - which the browser reports as unhandled rejections.
    const results = await Promise.allSettled(tasks);
    const failed = results.find((result) => result.status === "rejected");
    if (failed) {
      throw failed.reason;
    }
    // Guards against a truncated band leaving stale pixels from the previous frame behind.
    const sum = results.reduce((acc, result) => acc + result.value, 0);
    if (sum !== bandLength) {
      throw new Error(`band decompressed to ${sum} bytes, expected ${bandLength}`);
    }
    self.postMessage({ id, out, ok: true }, [out]);
  } catch (err) {
    self.postMessage({ id, out, ok: false, error: String(err) }, [out]);
  }
};

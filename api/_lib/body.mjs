export async function readBody(stream, limit) {
  const chunks = [];
  let total = 0;
  for await (const chunk of (stream[Symbol.asyncIterator] ? stream : [])) {
    const buf = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
    total += buf.length;
    if (total > limit) return null;
    chunks.push(buf);
  }
  if (total || stream.body == null) return Buffer.concat(chunks);
  // Vercel may have consumed the stream into req.body before invoking the handler.
  const body = stream.body;
  const encoded = typeof body === "string" || Buffer.isBuffer(body) ? body
    : stream.headers["content-type"]?.includes("application/x-www-form-urlencoded")
      ? new URLSearchParams(body).toString() : JSON.stringify(body);
  return Buffer.byteLength(encoded) <= limit ? Buffer.from(encoded) : null;
}

export async function readLimited(response, limit) {
  if (!response.body) return Buffer.alloc(0);
  const reader = response.body.getReader();
  const chunks = [];
  let total = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) return Buffer.concat(chunks, total);
    total += value.length;
    if (total > limit) {
      await reader.cancel();
      return null;
    }
    chunks.push(value);
  }
}

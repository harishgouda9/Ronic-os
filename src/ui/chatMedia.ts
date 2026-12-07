function mediaPathPattern(): RegExp {
  return /[A-Za-z]:[\\/](?:[^\\/:*?"<>|\r\n]+[\\/])*[^\\/:*?"<>|\r\n]+?\.(?:png|jpe?g|gif|webp|bmp|mp4|webm|mov|mkv)\b/gi;
}

const IMAGE = new Set(["png", "jpg", "jpeg", "gif", "webp", "bmp"]);
const VIDEO = new Set(["mp4", "webm", "mov", "mkv"]);

export function mediaKind(raw: string): "image" | "video" | null {
  const path = raw.trim();
  if (!/^[A-Za-z]:[\\/]/.test(path) || /[\r\n`]/.test(path)) return null;
  const ext = path.match(/\.([A-Za-z0-9]+)$/)?.[1]?.toLowerCase() ?? "";
  if (IMAGE.has(ext)) return "image";
  if (VIDEO.has(ext)) return "video";
  return null;
}

export function mediaMime(path: string): string {
  const ext = path.match(/\.([A-Za-z0-9]+)$/)?.[1]?.toLowerCase() ?? "";
  switch (ext) {
    case "png":
      return "image/png";
    case "jpg":
    case "jpeg":
      return "image/jpeg";
    case "gif":
      return "image/gif";
    case "webp":
      return "image/webp";
    case "bmp":
      return "image/bmp";
    case "mp4":
      return "video/mp4";
    case "webm":
      return "video/webm";
    case "mov":
      return "video/quicktime";
    case "mkv":
      return "video/x-matroska";
    default:
      return "application/octet-stream";
  }
}

export function mediaPaths(text: string): string[] {
  const found = text.match(mediaPathPattern()) ?? [];
  return [...new Set(found)];
}

function inCode(text: string, offset: number): boolean {
  const fences = text.slice(0, offset).match(/```/g);
  if ((fences?.length ?? 0) % 2 === 1) return true;
  let ticks = 0;
  for (let i = 0; i < offset; i++) {
    if (text[i] === "`") ticks += 1;
  }
  return ticks % 2 === 1;
}

/** Wrap a bare local image or video path so the chat can render it. Paths already in code stay put. */
export function markMediaPaths(text: string): string {
  return text.replace(mediaPathPattern(), (path, offset) => (inCode(text, offset) ? path : `\`${path}\``));
}

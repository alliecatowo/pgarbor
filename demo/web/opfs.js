// Origin Private File System (OPFS) persistence helpers for the PGArbor browser playground.
// Falls back cleanly to an in-memory Map when OPFS is unavailable (e.g. insecure contexts
// or restricted private browsing sessions).

export const DEFAULT_OPFS_FILENAME = 'pgarbor-playground.pga';

const memoryStore = new Map();

function toUint8Array(bytes) {
  if (bytes instanceof Uint8Array) return bytes;
  if (bytes instanceof ArrayBuffer) return new Uint8Array(bytes);
  if (ArrayBuffer.isView(bytes)) {
    return new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
  }
  throw new TypeError('Expected Uint8Array, ArrayBuffer, or typed array view.');
}

/**
 * Returns true when the browser exposes navigator.storage.getDirectory().
 */
export function isOpfsSupported() {
  return (
    typeof navigator !== 'undefined'
    && navigator !== null
    && typeof navigator.storage?.getDirectory === 'function'
  );
}

/**
 * Persists a .pga database image to OPFS, falling back to in-memory storage on failure.
 * @returns {Promise<{ ok: true, storage: 'opfs' | 'memory', filename: string, bytes: number, fallbackReason?: string }>}
 */
export async function saveToOpfs(bytes, filename = DEFAULT_OPFS_FILENAME) {
  const data = toUint8Array(bytes);
  if (!isOpfsSupported()) {
    memoryStore.set(filename, data.slice());
    return {
      ok: true,
      storage: 'memory',
      filename,
      bytes: data.byteLength,
      fallbackReason: 'OPFS is not supported in this browser context.',
    };
  }
  try {
    const root = await navigator.storage.getDirectory();
    const handle = await root.getFileHandle(filename, { create: true });
    const writable = await handle.createWritable();
    await writable.write(data);
    await writable.close();
    memoryStore.delete(filename);
    return { ok: true, storage: 'opfs', filename, bytes: data.byteLength };
  } catch (error) {
    memoryStore.set(filename, data.slice());
    return {
      ok: true,
      storage: 'memory',
      filename,
      bytes: data.byteLength,
      fallbackReason: error instanceof Error ? error.message : String(error),
    };
  }
}

/**
 * Loads a saved .pga image from OPFS (or in-memory fallback). Returns null if none exists.
 * @returns {Promise<{ bytes: Uint8Array, storage: 'opfs' | 'memory', filename: string } | null>}
 */
export async function loadFromOpfs(filename = DEFAULT_OPFS_FILENAME) {
  if (isOpfsSupported()) {
    try {
      const root = await navigator.storage.getDirectory();
      const handle = await root.getFileHandle(filename);
      const file = await handle.getFile();
      const buffer = await file.arrayBuffer();
      return { bytes: new Uint8Array(buffer), storage: 'opfs', filename };
    } catch (error) {
      if (error && error.name === 'NotFoundError') {
        const fallback = memoryStore.get(filename);
        return fallback ? { bytes: fallback.slice(), storage: 'memory', filename } : null;
      }
      const fallback = memoryStore.get(filename);
      if (fallback) return { bytes: fallback.slice(), storage: 'memory', filename };
      throw error;
    }
  }
  const fallback = memoryStore.get(filename);
  return fallback ? { bytes: fallback.slice(), storage: 'memory', filename } : null;
}

/**
 * Deletes the saved .pga image from OPFS and the in-memory fallback store.
 * @returns {Promise<{ ok: true, storage: 'opfs' | 'memory', filename: string }>}
 */
export async function clearOpfs(filename = DEFAULT_OPFS_FILENAME) {
  memoryStore.delete(filename);
  if (!isOpfsSupported()) {
    return { ok: true, storage: 'memory', filename };
  }
  try {
    const root = await navigator.storage.getDirectory();
    await root.removeEntry(filename);
  } catch (error) {
    if (!error || error.name !== 'NotFoundError') {
      return { ok: true, storage: 'memory', filename };
    }
  }
  return { ok: true, storage: 'opfs', filename };
}

/**
 * Triggers a browser file download of a .pga database image.
 */
export function downloadPga(bytes, filename = DEFAULT_OPFS_FILENAME) {
  const data = toUint8Array(bytes);
  const blob = new Blob([data], { type: 'application/octet-stream' });
  const url = URL.createObjectURL(blob);
  const link = document.createElement('a');
  link.href = url;
  link.download = filename;
  link.rel = 'noopener';
  document.body.append(link);
  link.click();
  link.remove();
  setTimeout(() => URL.revokeObjectURL(url), 1000);
}

/**
 * Reads an uploaded File object into a Uint8Array for open_image().
 */
export async function readPgaFile(file) {
  if (!file || typeof file.arrayBuffer !== 'function') {
    throw new TypeError('Expected a File object.');
  }
  const buffer = await file.arrayBuffer();
  return new Uint8Array(buffer);
}

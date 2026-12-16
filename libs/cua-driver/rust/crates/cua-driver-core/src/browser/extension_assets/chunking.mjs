// SPDX-License-Identifier: MIT

const encoder = new TextEncoder();
const decoder = new TextDecoder();

export const MAX_HOST_FRAME_BYTES = 1024 * 1024;
export const MAX_REASSEMBLED_BYTES = 32 * 1024 * 1024;
const DEFAULT_CHUNK_BYTES = 512 * 1024;

function toBase64(bytes) {
  let binary = '';
  const step = 0x8000;
  for (let i = 0; i < bytes.length; i += step) {
    binary += String.fromCharCode(...bytes.subarray(i, i + step));
  }
  return btoa(binary);
}

function fromBase64(text) {
  const binary = atob(text);
  const bytes = new Uint8Array(binary.length);
  for (let i = 0; i < binary.length; i++) {
    bytes[i] = binary.charCodeAt(i);
  }
  return bytes;
}

let nextChunkId = 1;

export function splitOutgoing(message, maxBytes = DEFAULT_CHUNK_BYTES) {
  const raw = encoder.encode(JSON.stringify(message));
  if (raw.length <= maxBytes) return [message];
  const chunkId = String(nextChunkId++);
  const partBytes = Math.max(1024, Math.floor((maxBytes * 3) / 4));
  const parts = Math.ceil(raw.length / partBytes);
  const frames = [];
  for (let part = 0; part < parts; part++) {
    frames.push({
      type: 'chunk',
      chunkId,
      part,
      parts,
      data: toBase64(raw.subarray(part * partBytes, (part + 1) * partBytes)),
    });
  }
  return frames;
}

export class ChunkReassembler {
  constructor(maxBytes = MAX_REASSEMBLED_BYTES) {
    this.maxBytes = maxBytes;
    this.pending = new Map();
  }

  reset() {
    this.pending.clear();
  }

  accept(frame) {
    if (!frame || frame.type !== 'chunk') return frame;
    const { chunkId, part, parts, data } = frame;
    if (
      typeof chunkId !== 'string' ||
      !Number.isInteger(part) ||
      !Number.isInteger(parts) ||
      parts < 1 ||
      part < 0 ||
      part >= parts ||
      typeof data !== 'string'
    ) {
      throw new Error('Malformed chunk frame');
    }
    let state = this.pending.get(chunkId);
    if (!state) {
      if (part !== 0) throw new Error('Out-of-order chunk start');
      state = { parts, next: 0, total: 0, buffers: [] };
      this.pending.set(chunkId, state);
    }
    try {
      if (part !== state.next || parts !== state.parts) {
        throw new Error('Chunk sequence mismatch');
      }
      const bytes = fromBase64(data);
      state.total += bytes.length;
      if (state.total > this.maxBytes) {
        throw new Error('Reassembled message exceeds size budget');
      }
      state.buffers.push(bytes);
      state.next += 1;
      if (state.next < state.parts) return null;
      this.pending.delete(chunkId);
      const joined = new Uint8Array(state.total);
      let offset = 0;
      for (const buf of state.buffers) {
        joined.set(buf, offset);
        offset += buf.length;
      }
      return JSON.parse(decoder.decode(joined));
    } catch (error) {
      this.pending.delete(chunkId);
      throw error;
    }
  }
}

export interface MediaReferenceUrl {
  id: string;
  url: string;
}

export function createMediaReferenceUrl(): MediaReferenceUrl {
  return { id: crypto.randomUUID(), url: "" };
}

/** Move the same reference object so its identity and payload stay together. */
export function moveMediaReference<T>(items: T[], index: number, direction: -1 | 1): T[] {
  const target = index + direction;
  if (index < 0 || index >= items.length || target < 0 || target >= items.length) return items;
  const next = [...items];
  [next[index], next[target]] = [next[target], next[index]];
  return next;
}

/** Keep empty slots in place: callers must require all numbered URLs to be filled. */
export function orderedMediaReferenceUrls(items: MediaReferenceUrl[]): string[] {
  return items.map((item) => item.url.trim());
}

/** Snapshot UI order while keeping each edit target paired with its own mask. */
export function imageEditInputs<T extends { id: string; source: { id: string }; mask?: { id: string } }>(
  entries: T[], references: { id: string }[],
) {
  return entries.map((entry, index) => ({
    entry,
    referenceAttachmentIds: [entry.source.id, ...references.map((item) => item.id)],
    editSourceImageNumber: index + 1,
    maskAttachmentId: entry.mask?.id,
  }));
}

/** Preserve per-kind order and limits when the model or generation mode changes. */
export function keepVideoReferences<T extends { id: string; kind: string }>(
  items: T[], mode: string,
  limits: { referenceLimit: number; referenceVideoLimit: number; referenceAudioLimit: number; referenceTotalLimit?: number },
) {
  const remaining: Record<string, number> = {
    image: mode === "video" ? 0 : limits.referenceLimit,
    video: mode === "video" ? 1 : limits.referenceVideoLimit,
    audio: limits.referenceAudioLimit,
  };
  const seen = new Set<string>();
  return items.filter(({ kind, id }) => {
    if (seen.size >= (limits.referenceTotalLimit ?? Infinity) || seen.has(id) || !(remaining[kind] > 0)) return false;
    seen.add(id);
    remaining[kind]--;
    return true;
  });
}

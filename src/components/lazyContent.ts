/**
 * Pure helpers shared by the two lazily-loaded document viewers.
 *
 * No DOM, React or IPC dependencies here so the race/retention behaviour can
 * be exercised with `node --test` without adding test dependencies.
 */

/** Invalidatable request generation. Every in-flight reply must be checked. */
export interface RequestGuard {
  next(): number;
  invalidate(): void;
  isCurrent(requestId: number): boolean;
}

export function createRequestGuard(): RequestGuard {
  let generation = 0;
  return {
    next() {
      generation += 1;
      return generation;
    },
    invalidate() {
      generation += 1;
    },
    isCurrent(requestId: number) {
      return requestId === generation;
    },
  };
}

/**
 * Retry counters are scoped to a key (task/spec identity + query). When the
 * key changes the counter naturally reads as zero, so a stale retry never
 * triggers an extra fetch on a different task/project/search.
 */
export interface RetryToken {
  key: string;
  count: number;
}

export const NO_RETRY: RetryToken = { key: "", count: 0 };

export function retryCountFor(token: RetryToken, key: string): number {
  return token.key === key ? token.count : 0;
}

export function nextRetryToken(token: RetryToken, key: string): RetryToken {
  return { key, count: retryCountFor(token, key) + 1 };
}

/** Editor URLs use the canonical `.trellis/spec/<relative path>` location. */
export function specEditorPath(
  projectPath: string,
  specPath: string,
  normalize: (raw: string) => string,
): string {
  return `${projectPath}/.trellis/spec/${normalize(specPath)}`;
}

/**
 * Preserve the existing "open spec referenced by a task" matching rules:
 * exact normalized path, its index.md, or an exact name match.
 */
export function findInitialSpec<
  T extends { path: string; name: string },
>(
  specs: T[],
  initialPath: string | null | undefined,
  normalize: (raw: string) => string,
): T | null {
  if (!initialPath) return null;
  const normalized = normalize(initialPath).replace(/\/+$/, "");
  return (
    specs.find(
      (spec) =>
        normalize(spec.path) === normalized ||
        normalize(spec.path) === `${normalized}/index.md` ||
        spec.name === initialPath,
    ) || null
  );
}

/** Exactly one document's text is ever held in component state. */
export interface ContentViewState {
  content: string | null;
  loading: boolean;
  error: string | null;
}

export const EMPTY_CONTENT: ContentViewState = { content: null, loading: false, error: null };

export function loadingContent(): ContentViewState {
  return { content: null, loading: true, error: null };
}

export function loadedContent(content: string): ContentViewState {
  return { content, loading: false, error: null };
}

export function failedContent(message: string): ContentViewState {
  return { content: null, loading: false, error: message };
}

export function errorMessage(err: unknown): string {
  if (err instanceof Error) return err.message || err.name;
  return String(err || "Unknown error");
}

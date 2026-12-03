import test from "node:test";
import assert from "node:assert/strict";
import {
  createRequestGuard,
  EMPTY_CONTENT,
  errorMessage,
  failedContent,
  findInitialSpec,
  loadedContent,
  loadingContent,
  nextRetryToken,
  NO_RETRY,
  retryCountFor,
  specEditorPath,
} from "../src/components/lazyContent.ts";

const normalize = (raw) =>
  String(raw)
    .replace(/\\/g, "/")
    .trim()
    .replace(/^[./]+/, "")
    .replace(/^(?:\.?trellis\/)?spec\//, "");

function deferred() {
  let resolve;
  let reject;
  const promise = new Promise((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

test("fast task switch: older metadata reply is ignored", async () => {
  const guard = createRequestGuard();
  let docs = [];
  const slow = deferred();

  const older = (async () => {
    const id = guard.next();
    const result = await slow.promise;
    if (guard.isCurrent(id)) docs = result;
  })();

  const newer = (async () => {
    const id = guard.next();
    const result = await Promise.resolve([{ name: "design.md", content: "" }]);
    if (guard.isCurrent(id)) docs = result;
  })();

  slow.resolve([{ name: "prd.md", content: "" }]);
  await Promise.all([older, newer]);

  assert.deepEqual(
    docs.map((d) => d.name),
    ["design.md"],
  );
});

test("fast tab switch: only the selected document's text survives", async () => {
  const guard = createRequestGuard();
  let view = EMPTY_CONTENT;
  const slowFirstTab = deferred();

  // Tab A starts loading.
  view = loadingContent();
  const firstId = guard.next();
  const loadFirst = (async () => {
    const text = await slowFirstTab.promise;
    if (guard.isCurrent(firstId)) view = loadedContent(text);
  })();

  // User switches to tab B: cleanup invalidates A, selection resets content.
  guard.invalidate();
  view = loadingContent();
  assert.equal(view.content, null, "switching tabs must discard the previous text");

  const secondId = guard.next();
  await (async () => {
    const text = await Promise.resolve("design body");
    if (guard.isCurrent(secondId)) view = loadedContent(text);
  })();

  // A's reply arrives after B has already won.
  slowFirstTab.resolve("prd body");
  await loadFirst;

  assert.equal(view.content, "design body");
  assert.equal(view.error, null);
});

test("close + reopen: a reply from the unmounted modal is ignored", async () => {
  const oldGuard = createRequestGuard();
  const pending = deferred();
  let received = null;
  const oldId = oldGuard.next();

  const staleRequest = (async () => {
    const text = await pending.promise;
    if (oldGuard.isCurrent(oldId)) received = text;
  })();

  oldGuard.invalidate(); // unmount on close
  const freshGuard = createRequestGuard();
  const freshId = freshGuard.next();
  assert.equal(oldGuard.isCurrent(oldId), false);
  assert.equal(freshGuard.isCurrent(freshId), true);

  pending.resolve("content from the previous session");
  await staleRequest;
  assert.equal(received, null);
});

test("errors never retain the previous document text", () => {
  const view = failedContent("read failed");
  assert.equal(view.content, null);
  assert.equal(view.loading, false);
  assert.equal(view.error, "read failed");
  assert.equal(errorMessage(new Error("boom")), "boom");
  assert.equal(errorMessage("plain"), "plain");
});

test("Open in Editor uses the canonical .trellis/spec path", () => {
  assert.equal(
    specEditorPath("/repo", "frontend\\component-guidelines.md", normalize),
    "/repo/.trellis/spec/frontend/component-guidelines.md",
  );
  assert.equal(
    specEditorPath("/repo", ".trellis/spec/index.md", normalize),
    "/repo/.trellis/spec/index.md",
  );
});

test("initial spec matching keeps exact path / index.md / name rules", () => {
  const specs = [
    {
      path: ".trellis/spec/frontend/component-guidelines.md",
      name: "component-guidelines.md",
      category: "frontend",
    },
    { path: ".trellis/spec/tauri/index.md", name: "index.md", category: "tauri" },
  ];
  assert.equal(
    findInitialSpec(specs, "frontend/component-guidelines.md", normalize)?.name,
    "component-guidelines.md",
  );
  assert.equal(
    findInitialSpec(specs, "tauri", normalize)?.path,
    ".trellis/spec/tauri/index.md",
  );
  assert.equal(
    findInitialSpec(specs, "component-guidelines.md", normalize)?.name,
    "component-guidelines.md",
  );
  assert.equal(findInitialSpec(specs, null, normalize), null);
  assert.equal(findInitialSpec(specs, "missing.md", normalize), null);
});

test("retry tokens reset when task/project/search scope changes", () => {
  let token = NO_RETRY;
  assert.equal(retryCountFor(token, "taskA"), 0);
  token = nextRetryToken(token, "taskA");
  assert.equal(retryCountFor(token, "taskA"), 1);
  assert.equal(retryCountFor(token, "taskB"), 0, "switching scope drops old retries");

  token = nextRetryToken(token, "taskB");
  assert.equal(retryCountFor(token, "taskB"), 1);
  assert.equal(retryCountFor(token, "taskA"), 0);
  assert.equal(retryCountFor(token, "taskB::new query"), 0);
});

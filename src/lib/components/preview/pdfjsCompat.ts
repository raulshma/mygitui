/**
 * The two library built-ins the pdf.js *legacy* build still assumes but
 * does not polyfill: `Promise.withResolvers` (Chromium 119 / Safari 17.4)
 * and `Array.prototype.toSpliced` (Chromium 110 / Safari 16.4). Everything
 * else newer — `URL.parse`, the iterator helpers, `Map.getOrInsert`,
 * `Uint8Array.fromBase64`, `Math.sumPrecise`, `Set.intersection` — ships
 * polyfilled inside that build. Installed only when absent, and imported
 * first on both threads (the viewer's loader and the worker entry) so the
 * pdf.js modules never evaluate against a missing global.
 */

export {};

type Resolvers = {
  promise: Promise<unknown>;
  resolve: (value: unknown) => void;
  reject: (reason: unknown) => void;
};

type PromiseCtorWithResolvers = {
  withResolvers?: () => Resolvers;
};

const promiseCtor = Promise as unknown as PromiseCtorWithResolvers;
if (typeof promiseCtor.withResolvers !== "function") {
  promiseCtor.withResolvers = function withResolvers(): Resolvers {
    let resolve!: (value: unknown) => void;
    let reject!: (reason: unknown) => void;
    const promise = new Promise<unknown>((res, rej) => {
      resolve = res;
      reject = rej;
    });
    return { promise, resolve, reject };
  };
}

type ArrayWithToSpliced = ArrayConstructor & {
  prototype: unknown[] & { toSpliced?: unknown[] };
};

const arrayCtor = Array as unknown as ArrayWithToSpliced;
if (typeof arrayCtor.prototype.toSpliced !== "function") {
  Object.defineProperty(Array.prototype, "toSpliced", {
    value: function toSpliced<T>(
      this: T[],
      start: number,
      deleteCount?: number,
      ...items: T[]
    ): T[] {
      const copy = this.slice();
      // Omitted deleteCount deletes to the end (native semantics), with a
      // negative start counting back from the end like `splice` does.
      const from = start < 0 ? Math.max(copy.length + start, 0) : Math.min(start, copy.length);
      copy.splice(from, deleteCount ?? copy.length - from, ...items);
      return copy;
    },
    writable: true,
    configurable: true,
    enumerable: false,
  });
}

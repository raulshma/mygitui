// mygitui Browser Client service worker (Milestone 3, spec 11
// "Installation and updates"): caches ONLY the app shell and static
// interface assets so the Client can launch offline from its serving
// Host. Repository data never enters this cache: the MGP transport is
// a WebSocket (/mgp, not interceptable here and explicitly bypassed),
// and no dynamic Host response is cached — only same-origin GETs for
// the navigation document and static asset extensions. The optional
// encrypted offline repository cache is a separate, later mechanism
// and is deliberately NOT this cache.
//
// The Host daemon serves this file with `Cache-Control: no-cache`, so
// the browser's periodic update check always sees fresh bytes; a
// changed worker installs waiting and the page prompts to reload
// (see src/lib/pwa.svelte.ts). Bump CACHE on shell-strategy changes.

const CACHE = "mygitui-shell-v1";

const PRECACHE = [
  "/",
  "/index.html",
  "/manifest.webmanifest",
  "/favicon.png",
  "/icon-192.png",
  "/icon-512.png",
  "/icon-maskable-512.png",
  "/apple-touch-icon.png",
];

const STATIC_ASSET = /\.(?:js|mjs|css|png|svg|ico|woff2?|ttf|webmanifest)$/;

self.addEventListener("install", (event) => {
  event.waitUntil(
    (async () => {
      const cache = await caches.open(CACHE);
      // Best-effort precache: one missing icon must not fail install
      // (older Host bundles may lack newer assets).
      await Promise.all(
        PRECACHE.map((url) => cache.add(url).catch(() => undefined)),
      );
    })(),
  );
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    (async () => {
      const keys = await caches.keys();
      await Promise.all(
        keys.filter((key) => key !== CACHE).map((key) => caches.delete(key)),
      );
      await self.clients.claim();
    })(),
  );
});

self.addEventListener("message", (event) => {
  if (event.data && event.data.type === "SKIP_WAITING") {
    self.skipWaiting();
  }
});

self.addEventListener("fetch", (event) => {
  const { request } = event;
  if (request.method !== "GET") return;
  const url = new URL(request.url);
  if (url.origin !== self.location.origin) return;
  // Transport and the worker script itself are never cached.
  if (url.pathname === "/mgp" || url.pathname === "/sw.js") return;

  if (request.mode === "navigate") {
    // Network-first for the shell document (the daemon serves it
    // no-cache, so a navigation online always picks up the current
    // bundle); fall back to the cached shell when the Host is
    // unreachable, so the Client still launches offline.
    event.respondWith(
      (async () => {
        try {
          const response = await fetch(request);
          if (response.ok) {
            const cache = await caches.open(CACHE);
            await cache.put("/index.html", response.clone());
          }
          return response;
        } catch {
          const cache = await caches.open(CACHE);
          const cached = (await cache.match("/index.html")) ?? (await cache.match("/"));
          if (cached) return cached;
          throw new Error("offline and no cached app shell");
        }
      })(),
    );
    return;
  }

  if (STATIC_ASSET.test(url.pathname)) {
    // Cache-first for hashed interface assets (the daemon serves
    // them `immutable`); runtime-populate so the first online load
    // makes the next offline launch complete.
    event.respondWith(
      (async () => {
        const cache = await caches.open(CACHE);
        const cached = await cache.match(request);
        if (cached) return cached;
        const response = await fetch(request);
        if (response.ok) await cache.put(request, response.clone());
        return response;
      })(),
    );
  }
  // Anything else: network-only, never cached.
});

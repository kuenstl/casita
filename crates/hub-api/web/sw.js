// casita service worker: opens the dashboard from the device, whether or
// not the hub can be reached, and shows push notifications. It never
// caches data.

// The hub puts a fingerprint of all dashboard files here, so every change
// to one of them makes a new worker with a complete new set of files.
const CACHE = "casita-shell-{{FINGERPRINT}}";
const SHELL = [
  "/",
  "/app.js",
  "/style.css",
  "/commissioner.woff2",
  "/icon.svg",
  "/icon-192.png",
  "/badge-96.png",
  "/manifest.webmanifest",
];

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(SHELL)));
});

// A new worker waits until the page says that a reload disturbs nobody.
self.addEventListener("message", (event) => {
  if (event.data === "activate") self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((key) => key !== CACHE).map((key) => caches.delete(key))))
      .then(() => self.clients.claim()),
  );
});

// Shell files come from the device: away from home the network would not
// say no, it would say nothing for a minute. Everything else (the API) is
// left alone.
self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== "GET" || url.origin !== location.origin || !SHELL.includes(url.pathname)) {
    return;
  }
  event.respondWith(
    caches
      .open(CACHE)
      .then((cache) => cache.match(url.pathname))
      .then((kept) => kept || fetch(event.request)),
  );
});

self.addEventListener("push", (event) => {
  let message = { title: "casita", body: "" };
  try {
    message = { ...message, ...event.data.json() };
  } catch {
    if (event.data) message.body = event.data.text();
  }
  event.waitUntil(
    self.registration.showNotification(message.title, {
      body: message.body,
      icon: "/icon-192.png",
      // Android uses only its outline.
      badge: "/badge-96.png",
      timestamp: message.at,
      // A camera picture; only some browsers show it (Chrome on Android).
      image: message.image,
    }),
  );
});

self.addEventListener("notificationclick", (event) => {
  event.notification.close();
  event.waitUntil(
    self.clients.matchAll({ type: "window", includeUncontrolled: true }).then((clients) => {
      // The list of notifications, with their pictures, is in the settings.
      const list = "/#settings";
      const open = clients.find((client) => new URL(client.url).origin === location.origin);
      if (!open) return self.clients.openWindow(list);
      return open
        .focus()
        .then((client) => client.navigate(list))
        .catch(() => {});
    }),
  );
});

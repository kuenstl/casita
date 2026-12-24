// casita service worker: keeps the dashboard shell available when the hub
// cannot be reached, and shows push notifications. It never caches data.
const CACHE = "casita-shell-v14";
const SHELL = ["/", "/app.js", "/style.css", "/commissioner.woff2", "/icon.svg", "/icon-192.png", "/manifest.webmanifest"];

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(SHELL)));
  self.skipWaiting();
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((keys) => Promise.all(keys.filter((key) => key !== CACHE).map((key) => caches.delete(key))))
      .then(() => self.clients.claim()),
  );
});

// Shell files: the hub first, the cached copy only if it does not answer.
// Everything else (the API) is left alone.
self.addEventListener("fetch", (event) => {
  const url = new URL(event.request.url);
  if (event.request.method !== "GET" || url.origin !== location.origin || !SHELL.includes(url.pathname)) {
    return;
  }
  event.respondWith(
    fetch(event.request)
      .then((response) => {
        if (response.ok) {
          const copy = response.clone();
          caches.open(CACHE).then((cache) => cache.put(event.request, copy));
        }
        return response;
      })
      .catch(() => caches.match(event.request)),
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
      badge: "/icon-192.png",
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

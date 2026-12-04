// Fits each message's frame to the message it shows, as the Inbox draws it in a frame
// of its own: the frame runs no script, so the page measures it. Frames load after the
// page, and the runtime may draw them again, so it listens for every frame that loads.
const fit = (frame) => {
  const page = frame.contentDocument?.documentElement;
  if (!page) return;
  const tallest = Math.max(page.scrollHeight, frame.contentDocument.body?.scrollHeight ?? 0);
  // The frame's height counts its border, which its message does not fill.
  const border = frame.offsetHeight - frame.clientHeight;
  frame.style.height = `${tallest + border}px`;
};

const watched = new WeakSet();

const watch = (frame) => {
  fit(frame);
  const page = frame.contentDocument?.documentElement;
  if (!page || watched.has(page)) return;
  watched.add(page);
  // Images and fonts that load later change its height.
  new ResizeObserver(() => fit(frame)).observe(page);
};

document.addEventListener(
  "load",
  (event) => {
    if (event.target instanceof HTMLIFrameElement && event.target.hasAttribute("data-message")) {
      watch(event.target);
    }
  },
  true,
);

for (const frame of document.querySelectorAll("iframe[data-message]")) {
  if (frame.contentDocument?.readyState === "complete") watch(frame);
}

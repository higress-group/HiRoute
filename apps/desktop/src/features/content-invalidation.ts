const EVENT = 'hiroute-content-invalidated';
let channel: BroadcastChannel | undefined;
let listeners = 0;

function openChannel() {
  try { return new BroadcastChannel(EVENT); }
  catch { return undefined; }
}

export function notifyContentInvalidated() {
  window.dispatchEvent(new Event(EVENT));
  const sender = channel ?? openChannel();
  try { sender?.postMessage(null); }
  catch { /* A peer can still recheck when it returns to the foreground. */ }
  finally { if (sender !== channel) sender?.close(); }
}

export function listenForContentInvalidation(invalidate: () => void) {
  window.addEventListener(EVENT, invalidate);
  if (listeners++ === 0) channel = openChannel();
  const receive = ({ data }: MessageEvent) => { if (data === null) invalidate(); };
  channel?.addEventListener('message', receive);
  return () => {
    window.removeEventListener(EVENT, invalidate);
    channel?.removeEventListener('message', receive);
    if (--listeners === 0) {
      channel?.close();
      channel = undefined;
    }
  };
}

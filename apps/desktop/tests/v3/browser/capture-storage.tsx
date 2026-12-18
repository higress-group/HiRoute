import { useState } from 'react';
import { createRoot } from 'react-dom/client';
import { mockIPC } from './host-mock';
import { CaptureStorageSettings } from '../../../src/features/CaptureStorageSettings';
import { consoleTransport } from '../../../src/host/console';
import { PresentationRoot, ProductPage } from '../../../src/ui';
import '../../../src/occami/styles.css';

const params = new URLSearchParams(location.search);
const language = params.get('lang') === 'zh' ? 'zh' : 'en';
const mib = 1024 * 1024;
const oversized = params.has('oversized');
const hasRejection = oversized || params.has('blocked');
let status = {
  revision: '9007199254740993', managed_available: !params.has('unmanaged'), capacity_bytes: oversized ? mib : 512 * mib,
  retained_bytes: oversized ? 0 : params.has('blocked') ? 512 * mib : params.has('near') ? 490 * mib : 128 * mib,
  retention_days: 7, rejected_captures: hasRejection ? 12 : 0,
  last_rejected_at_ms: hasRejection ? 1796916561086 : null,
  last_rejected_bytes: hasRejection ? 2 * mib : null,
  last_cleanup_at_ms: null as number | null, last_cleanup_bytes: 0, cleanup_pending: params.has('cleanup-pending'),
  capacity_state: params.has('blocked') ? 'blocked' : params.has('near') ? 'near_capacity' : 'available',
};
const trace: { command: string; args: any }[] = [];
let readError = params.has('read-error'), conflict = false, hold = false;
let release: (() => void) | undefined;
let holdRead = false;
let releaseRead: (() => void) | undefined;
let changeLanguage: (value: 'zh' | 'en') => void = () => {};
mockIPC(async (command, args: any) => {
  trace.push({ command, args });
  if (command === 'workspace_capture_storage_read') {
    if (readError) throw { code: 'CAPTURE_STORAGE_UNAVAILABLE' };
    const captured = { ...status };
    if (holdRead) await new Promise<void>(resolve => { releaseRead = resolve; });
    return captured;
  }
  if (!['workspace_capture_storage_set', 'workspace_capture_storage_cleanup'].includes(command)) throw Error(`Unexpected ${command}`);
  if (conflict || args.expected_revision !== status.revision) throw { code: 'CAPTURE_STORAGE_CONFLICT' };
  if (hold) await new Promise<void>(resolve => { release = resolve; });
  status = { ...status, revision: String(BigInt(status.revision) + 1n) };
  if (command === 'workspace_capture_storage_set') status = { ...status, capacity_bytes: args.capacity_bytes, retention_days: args.retention_days };
  else {
    const released = Math.min(status.retained_bytes, 32 * mib);
    status = { ...status, retained_bytes: status.retained_bytes - released, last_cleanup_at_ms: 1796916561086, last_cleanup_bytes: released };
  }
  return { ...status };
});
Object.assign(window, { captureStorageFixture: {
  trace,
  set: (value: Partial<typeof status>) => { status = { ...status, ...value }; },
  readError: (value: boolean) => { readError = value; },
  conflict: (value: boolean) => { conflict = value; },
  hold: (value: boolean) => { hold = value; },
  release: () => { hold = false; release?.(); },
  holdRead: () => { holdRead = true; },
  releaseRead: () => { holdRead = false; releaseRead?.(); },
  language: (value: 'zh' | 'en') => changeLanguage(value),
  probeRoutes: async () => {
    const original = window.fetch;
    const calls: { url: string; body: unknown; authenticated: boolean }[] = [];
    window.fetch = async (url, init) => {
      calls.push({ url: String(url), body: JSON.parse(String(init?.body)), authenticated: new Headers(init?.headers).has('Authorization') });
      return new Response(JSON.stringify(status), { status: 200, headers: { 'Content-Type': 'application/json' } });
    };
    sessionStorage.setItem('hiroute.console.session', 'a'.repeat(64));
    try {
      for (const action of ['read', 'set', 'cleanup']) await consoleTransport.call(`workspace_capture_storage_${action}`, { expected_revision: '9007199254740993' });
      return calls;
    } finally { window.fetch = original; sessionStorage.removeItem('hiroute.console.session'); }
  },
} });
function Fixture() {
  const [currentLanguage, setLanguage] = useState<'zh' | 'en'>(language);
  changeLanguage = setLanguage;
  return <PresentationRoot language={currentLanguage} theme={params.get('theme') === 'dark' ? 'dark' : 'light'} textScale={1}><ProductPage title={currentLanguage === 'zh' ? '网关配置' : 'Gateway configuration'}><div className="settings-wrap"><CaptureStorageSettings language={currentLanguage} /></div></ProductPage></PresentationRoot>;
}
createRoot(document.getElementById('root')!).render(<Fixture />);

import type { ConsoleIdentity, HostCapabilities, HostTransport } from './types.ts';
import { browserCapabilities, linuxShellWindow } from './types.ts';
import { safeDiagnosticCode } from '../error-code.ts';
const SESSION_KEY = 'hiroute.console.session';
const CONTEXT_KEY = 'hiroute.console.context';
const API = '/api/console/v1';
export const CONSOLE_EXPIRED_EVENT = 'hiroute-console-expired';
export const CONSOLE_UNAVAILABLE_EVENT = 'hiroute-console-unavailable';
let context: string | undefined;
let nativeBearer: string | null = null;
let activeWorkspace: string | null = null;
let sessionLifetime = new AbortController();
let workspaceLifetime = new AbortController();
let capabilities: HostCapabilities = browserCapabilities;
let transport: ConsoleIdentity['transport'] = 'loopback';
const failure = (code: string) => ({ kind: 'native', code });
function storage(): Storage { try { return window.sessionStorage; } catch { throw failure('CONSOLE_STORAGE_UNAVAILABLE'); } }
export function getActiveConsoleWorkspace(): string | null { return activeWorkspace; }
export function setActiveConsoleWorkspace(workspaceId: string | null): void {
  const next = workspaceId?.trim() || null;
  if (next === activeWorkspace) return;
  const previous = workspaceLifetime;
  activeWorkspace = next;
  workspaceLifetime = new AbortController();
  previous.abort();
}
export function sessionBearer(): string | null { if (linuxShellWindow()) return nativeBearer; try { return storage().getItem(SESSION_KEY); } catch { return null; } }
export function clearConsoleSession(): void {
  const previous = sessionLifetime;
  sessionLifetime = new AbortController();
  nativeBearer = null;
  activeWorkspace = null;
  try { storage().removeItem(SESSION_KEY); } catch { /* Read-only/denied storage has no usable session. */ }
  previous.abort();
}
function contextId(): string {
  if (context) return context;
  // Reload reuses this tab's context. A new document/tab gets its own random id,
  // even when the browser initially clones the opener's sessionStorage.
  const navigation = performance.getEntriesByType('navigation')[0] as PerformanceNavigationTiming | undefined;
  const retained = navigation?.type === 'reload' ? storage().getItem(CONTEXT_KEY) : null;
  context = retained && /^[a-f0-9]{32}$/.test(retained) ? retained
    : Array.from(crypto.getRandomValues(new Uint8Array(16)), byte => byte.toString(16).padStart(2, '0')).join('');
  storage().setItem(CONTEXT_KEY, context);
  return context;
}
async function request<T>(path: string, options: RequestInit = {}, authenticated = true, notifyUnavailable = true, trackSession = true): Promise<T> {
  const lifetime = sessionLifetime;
  const scope = authenticated && (path.startsWith('/workspace/') || path.startsWith('/command/'))
    ? workspaceLifetime : null;
  const requireCurrentSession = () => {
    if (trackSession && lifetime !== sessionLifetime) throw failure('CONSOLE_AUTH_REQUIRED');
    if (scope && scope !== workspaceLifetime) throw failure('WORKSPACE_CHANGED');
  };
  const headers = new Headers(options.headers);
  headers.set('Content-Type', 'application/json');
  if (authenticated) {
    const bearer = sessionBearer();
    if (!bearer) throw failure('CONSOLE_AUTH_REQUIRED');
    headers.set('Authorization', `Bearer ${bearer}`);
    headers.set('X-HiRoute-Context', contextId());
    if (activeWorkspace && scope) {
      headers.set('X-HiRoute-Workspace', activeWorkspace);
    }
  }
  let response: Response;
  const timeout = AbortSignal.timeout(90_000);
  const signals = [timeout];
  if (options.signal) signals.push(options.signal);
  if (trackSession) signals.push(lifetime.signal);
  if (scope) signals.push(scope.signal);
  try {
    response = await fetch(`${API}${path}`, { ...options, headers, credentials: 'omit', cache: 'no-store', redirect: 'error', signal: AbortSignal.any(signals) });
  } catch {
    requireCurrentSession();
    if (options.signal && timeout.aborted) throw failure('MODEL_TEST_TIMEOUT');
    if (notifyUnavailable) window.dispatchEvent(new Event(CONSOLE_UNAVAILABLE_EVENT));
    throw failure('CONSOLE_UNAVAILABLE');
  }
  requireCurrentSession();
  let value: unknown;
  try { value = await response.json(); } catch { requireCurrentSession(); throw failure('RESPONSE_DATA_INVALID'); }
  requireCurrentSession();
  if (!response.ok) {
    if (response.status === 401 && authenticated) { clearConsoleSession(); window.dispatchEvent(new Event(CONSOLE_EXPIRED_EVENT)); }
    throw value;
  }
  return value as T;
}
export async function exchangeConsoleCredential(kind: 'launch' | 'token', value: string): Promise<ConsoleIdentity> {
  clearConsoleSession();
  const exchange = await request<{ bearer: string }>(`/session/${kind}`, { method: 'POST', body: JSON.stringify(kind === 'launch' ? { code: value } : { token: value }) }, false);
  if (!/^[a-f0-9]{64}$/.test(exchange.bearer)) throw failure('RESPONSE_DATA_INVALID');
  if (linuxShellWindow()) nativeBearer = exchange.bearer;
  else storage().setItem(SESSION_KEY, exchange.bearer);
  return readConsoleSession();
}
export async function readConsoleSession(): Promise<ConsoleIdentity> {
  const identity = await request<ConsoleIdentity>('/session');
  if (!identity.session?.id || !['loopback', 'network_plaintext'].includes(identity.transport) || typeof identity.assets_available !== 'boolean') throw failure('RESPONSE_DATA_INVALID');
  transport = identity.transport;
  capabilities = { ...browserCapabilities, platform: typeof identity.capabilities?.platform === 'string' ? identity.capabilities.platform : 'browser', diagnostic_directory: identity.capabilities?.diagnostic_directory, recovery_directory: identity.capabilities?.recovery_directory, workstation_model_tools: identity.capabilities?.workstation_model_tools };
  return identity;
}
export async function logoutConsole(): Promise<void> {
  const bearer = sessionBearer();
  const headers = bearer ? { Authorization: `Bearer ${bearer}`, 'X-HiRoute-Context': contextId() } : undefined;
  // End local access immediately, including in-flight reads and confirmation polls.
  clearConsoleSession();
  window.dispatchEvent(new Event(CONSOLE_EXPIRED_EVENT));
  if (!headers) return;
  try {
    // Revocation belongs to the captured session and cannot expire a later login.
    await request('/session', { method: 'DELETE', headers }, false, false, false);
  } catch { /* Local sign-out is complete even when server revocation is unavailable. */ }
}
export const plaintextConsole = () => transport === 'network_plaintext';
export const consoleCapabilities = () => capabilities;
export const consoleTransport: HostTransport = {
  capabilities: consoleCapabilities,
  async call<T>(command: string, args: Record<string, unknown> = {}): Promise<T> {
    if (command === 'startup_status') {
      // The console starts after daemon admission. Confirm the live session
      // instead of turning an earlier request error into a startup failure.
      await readConsoleSession();
      return { state: 'ready', recovery_available: false } as T;
    }
    if (command === 'workspace_model_test') {
      return request<T>('/workspace/model-test', {
        method: 'POST', body: JSON.stringify(args.request), signal: args.signal as AbortSignal,
      }, true, false);
    }
    if (command === 'workspace_gateway_instances_read') {
      return request<T>('/workspace/gateway-instances/read', { method: 'POST', body: JSON.stringify(args) }, true, false);
    }
    const clusterPaths: Record<string, string> = {
      cluster_workspaces_read: '/cluster/workspaces/read',
      cluster_workspace_create: '/cluster/workspaces/create',
      cluster_workspace_update: '/cluster/workspaces/update',
      cluster_workspace_archive: '/cluster/workspaces/archive',
      cluster_join_token_create: '/cluster/join-tokens/create',
      cluster_join_token_revoke: '/cluster/join-tokens/revoke',
      cluster_node_revoke: '/cluster/nodes/revoke',
    };
    if (command in clusterPaths) {
      return request<T>(clusterPaths[command], { method: 'POST', body: JSON.stringify(args) }, true, false);
    }
    if (['workspace_content_capture_read', 'workspace_content_capture_set', 'workspace_upstream_capture_read', 'workspace_upstream_capture_set'].includes(command)) {
      const action = command.endsWith('_read') ? 'read' : 'set';
      const policy = command.startsWith('workspace_upstream_') ? 'upstream-capture' : 'content-capture';
      return request<T>(`/workspace/${policy}/${action}`, { method: 'POST', body: JSON.stringify(args) }, true, false);
    }
    if (['workspace_capture_storage_read', 'workspace_capture_storage_set', 'workspace_capture_storage_cleanup'].includes(command)) {
      const action = command.slice('workspace_capture_storage_'.length);
      return request<T>(`/workspace/capture-storage/${action}`, { method: 'POST', body: JSON.stringify(args) }, true, false);
    }
    if (command === 'workspace_upstream_capture_attempts') {
      const path = '/workspace/upstream-capture/attempts';
      try {
        return await request<T>(path, { method: 'POST', body: JSON.stringify({ ...args, encoding: 'base64' }) }, true, false);
      } catch (error) {
        // The prior management API rejects the additional encoding field.
        if (safeDiagnosticCode(error, 'UPSTREAM_CAPTURE_UNAVAILABLE') !== 'REQUEST_INVALID') throw error;
        return request<T>(path, { method: 'POST', body: JSON.stringify(args) }, true, false);
      }
    }
    // Observation reads report a network interruption to their page owner.
    // Authentication failures still expire the session in request().
    return request<T>(`/command/${encodeURIComponent(command)}`, { method: 'POST', body: JSON.stringify(args) },
      true, command !== 'observation_read');
  },
};

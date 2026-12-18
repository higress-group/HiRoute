import type {
  HomeAgents,
  HomeCandidate,
  HomeCompute,
  HomeFacetState,
  HomeOperation,
  HomePlans,
  HomeRead,
  HomeReads,
  HomeService,
  HomeSubscriptionCheck,
} from './types';

export type HomePrimaryMode = 'loading' | 'unavailable' | 'first-use' | 'partial' | 'configured-empty' | 'daily';

export type DomainReadSlot<T> = {
  requestId: string | null;
  targetKey: string | null;
  read: HomeRead<T>;
};

export function beginDomainRead<T>(
  current: DomainReadSlot<T>,
  requestId: string,
  targetKey: string,
): DomainReadSlot<T> {
  const previous = current.targetKey === targetKey
    ? current.read.status === 'ready' ? current.read.data : current.read.previous
    : undefined;
  return {
    requestId,
    targetKey,
    read: previous === undefined ? { status: 'loading', requestId } : { status: 'loading', requestId, previous },
  };
}

export function resolveDomainRead<T>(
  current: DomainReadSlot<T>,
  requestId: string,
  targetKey: string,
  data: T,
  revision?: string,
): DomainReadSlot<T> {
  if (current.requestId !== requestId || current.targetKey !== targetKey) return current;
  return { requestId, targetKey, read: { status: 'ready', data, revision } };
}

export function failDomainRead<T>(
  current: DomainReadSlot<T>,
  requestId: string,
  targetKey: string,
  code: string,
  message?: string,
): DomainReadSlot<T> {
  if (current.requestId !== requestId || current.targetKey !== targetKey) return current;
  const previous = current.read.status === 'ready' ? current.read.data : current.read.previous;
  return {
    requestId,
    targetKey,
    read: { status: 'error', code, message, previous, retryable: true },
  };
}

export function visibleData<T>(read: HomeRead<T>): T | undefined {
  return read.status === 'ready' ? read.data : read.previous;
}

export function deriveHomeServiceStatus(read: HomeRead<HomeService>): {
  state: 'ready' | 'read_only' | 'connection_lost' | 'unavailable' | 'unknown';
  operational: boolean;
} {
  if (read.status !== 'ready') {
    // A failed page read does not establish that the service stopped. Only an
    // actual service response may describe it as unavailable.
    return { state: 'unknown', operational: false };
  }
  const service = read.data;
  const running = service.daemon === 'running'
    && (service.management || ['ready', 'empty', 'no_new_calls'].includes(service.gateway));
  return {
    state: service.nativeConnectionLost ? 'connection_lost' : service.daemon === 'read_only' ? 'read_only'
      : service.daemon === 'unavailable' || (!service.management && service.gateway === 'unavailable') ? 'unavailable'
        : running ? 'ready' : 'unknown',
    operational: running && Boolean(service.recoveryReady) && !service.nativeConnectionLost,
  };
}

// A previous result is only presentation while a read for the same target is
// in flight. It is never passed to deriveHomeServiceStatus for authorization.
export function deriveHomeServicePresentation(read: HomeRead<HomeService>): {
  state: ReturnType<typeof deriveHomeServiceStatus>['state'];
  refreshing: boolean;
  checkFailed: boolean;
} {
  const refreshing = read.status === 'loading';
  const checkFailed = read.status === 'error';
  const data = read.status === 'ready' ? read.data : refreshing ? read.previous : undefined;
  if (!data) return { state: 'unknown', refreshing, checkFailed };
  const status = deriveHomeServiceStatus({ status: 'ready', data });
  return {
    state: status.state === 'ready' && !status.operational ? 'unknown' : status.state,
    refreshing,
    checkFailed,
  };
}

function configuredFacet(state: HomeFacetState): boolean {
  return state !== 'unconfigured' && state !== 'restored' && state !== 'unknown' && state !== 'unavailable' && state !== 'unsupported';
}

function hasAnyConfiguration(compute?: HomeCompute, plans?: HomePlans, agents?: HomeAgents): boolean {
  return Boolean(
    compute?.sources.length ||
    compute?.saveAttempts.length ||
    plans?.plans.length ||
    plans?.drafts.length ||
    agents?.agents.some(agent => configuredFacet(agent.model) || configuredFacet(agent.collaboration)),
  );
}

function hasCompleteRoute(management: boolean, compute?: HomeCompute, plans?: HomePlans, agents?: HomeAgents): boolean {
  const hasSavedSource = Boolean(compute?.sources.length);
  const hasPublishedPlan = Boolean(plans?.plans.some(plan => plan.publication === 'published'));
  const hasConfiguredAgent = Boolean(agents?.agents.some(agent =>
    ['configured', 'verified'].includes(agent.model) || ['configured', 'verified'].includes(agent.collaboration),
  ));
  return hasSavedSource && hasPublishedPlan && (management || hasConfiguredAgent);
}

export function deriveHomePrimaryMode(reads: HomeReads, management = false): HomePrimaryMode {
  const compute = visibleData(reads.compute);
  const plans = visibleData(reads.plans);
  const agents = management ? undefined : visibleData(reads.agents);
  const activity = visibleData(reads.activity);
  const requiredUnresolved = [reads.compute, reads.plans, ...(management ? [] : [reads.agents])].some(read =>
    read.status !== 'ready' && read.previous === undefined,
  );

  if (requiredUnresolved) return 'loading';
  const configured = hasAnyConfiguration(compute, plans, agents);
  if (!configured) {
    const incompleteAgentCoverage = agents?.agents.some(agent =>
      ['unknown', 'unavailable'].includes(agent.model) || ['unknown', 'unavailable'].includes(agent.collaboration),
    );
    return incompleteAgentCoverage ? 'unavailable' : 'first-use';
  }
  if (activity && (activity.sessions.length > 0 || activity.tasks.length > 0)) return 'daily';
  if (!hasCompleteRoute(management, compute, plans, agents)) return 'partial';
  return 'configured-empty';
}

export function acceptOperation(current: HomeOperation | undefined, incoming: HomeOperation): HomeOperation {
  if (!current || current.operationId !== incoming.operationId) return incoming;
  return incoming.sequence >= current.sequence ? incoming : current;
}

export type SubscriptionPresentation = 'checking' | 'verified-not-saved' | 'saving' | 'saved-retained' | 'released' | 'failed' | 'unknown';

export function subscriptionPresentation(check: HomeSubscriptionCheck): SubscriptionPresentation {
  if (check.state === 'checking' || check.state === 'cancelling') return 'checking';
  if (check.state === 'verified') return check.saveOperationId ? 'saving' : 'verified-not-saved';
  if (check.state === 'retained') return check.saveOperationId ? 'saved-retained' : 'unknown';
  if (check.state === 'released') return 'released';
  if (check.state === 'failed') return 'failed';
  if (check.state === 'release_pending') return 'checking';
  return 'unknown';
}

export function isExplicitlyFree(priceKnowledge: HomeCompute['sources'][number]['priceKnowledge']): boolean {
  return priceKnowledge === 'free';
}

export type CandidateFactPresentation = 'needs-credential' | 'needs-approved-check' | 'facts-complete';

export function candidateFactPresentation(candidate: HomeCandidate): CandidateFactPresentation {
  if (candidate.factState === 'pending_credential') return 'needs-credential';
  if (candidate.factState === 'pending_approval') return 'needs-approved-check';
  return 'facts-complete';
}

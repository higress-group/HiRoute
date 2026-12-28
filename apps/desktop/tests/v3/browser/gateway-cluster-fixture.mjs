const target = { controlEpoch: 'east', digest: 'a'.repeat(64), revision: '9007199254740993' };
const first = {
  instance: 'gateway-a',
  pod: 'gateway-east-0',
  target,
  confirmed: { ...target },
  rejected: null,
  lastContactMs: Date.UTC(2026, 11, 1, 12, 30),
  contact: 'recent',
};

export const instances = [
  first,
  {
    ...first,
    instance: 'gateway-b',
    pod: 'gateway-production-long-namespace-replica-7d5cff9dfc-kb2wr',
    confirmed: { ...target, revision: '9007199254740992' },
    rejected: { ...target },
    rejectionReason: 'DIGEST_MISMATCH',
    lastContactMs: Date.UTC(2026, 10, 30, 15, 30),
    contact: 'stale',
  },
];

export type ContentState = 'complete' | 'partial' | 'not_captured' | 'unknown' | 'cleared';

export const isCleared = (state?: string | null) => state === 'deleted' || state === 'expired';

export function contentCaptureState(state?: string | null): ContentState {
  if (isCleared(state)) return 'cleared';
  if (state === 'complete' || state === 'partial' || state === 'not_captured') return state;
  return 'unknown';
}

export function requestContentState(reported?: ContentState, observed?: ContentState): ContentState | undefined {
  if (reported === 'cleared' || observed === 'cleared') return 'cleared';
  return reported ?? observed;
}

const labels: Record<ContentState, { zh: string; en: string }> = {
  complete: { zh: '已采集正文完整', en: 'Captured content complete' },
  partial: { zh: '已采集正文不完整', en: 'Captured content incomplete' },
  not_captured: { zh: '未采集正文', en: 'Content not captured' },
  unknown: { zh: '采集状态未知', en: 'Capture status unknown' },
  cleared: { zh: '正文已清理', en: 'Content cleared' },
};

export const contentStateLabel = (state: ContentState, language: 'zh' | 'en') => labels[state][language];

import { useEffect, useId, useRef, useState } from 'react';
import { invoke } from '../host/index.ts';
import { safeDiagnosticCode } from '../error-code';
import { notifyContentInvalidated } from './content-invalidation';
import { Dialog } from '../ui/Dialog';
import type { Language } from '../ui/preferences';

const MIB = 1024 * 1024;
type Status = {
  revision: string; managed_available: boolean; capacity_bytes: number; retained_bytes: number;
  retention_days: number; rejected_captures: number; last_rejected_at_ms: number | null;
  last_rejected_bytes: number | null; last_cleanup_at_ms: number | null; last_cleanup_bytes: number;
  capacity_state: 'available' | 'near_capacity' | 'blocked'; cleanup_pending: boolean;
};
type Update = { expected_revision: string; capacity_bytes: number; retention_days: number };
function validateStatus(value: Status): Status {
  const natural = (n: unknown) => typeof n === 'number' && Number.isSafeInteger(n) && n >= 0;
  if (!value || typeof value.managed_available !== 'boolean' || typeof value.revision !== 'string' || !/^(0|[1-9][0-9]{0,19})$/.test(value.revision)
    || !natural(value.capacity_bytes) || value.capacity_bytes < MIB || value.capacity_bytes > MIB * 1048576
    || !natural(value.retained_bytes) || !natural(value.retention_days) || value.retention_days < 1 || value.retention_days > 7
    || !natural(value.rejected_captures) || !natural(value.last_cleanup_bytes) || typeof value.cleanup_pending !== 'boolean'
    || ![value.last_rejected_at_ms, value.last_rejected_bytes, value.last_cleanup_at_ms].every(n => n === null || natural(n))
    || !['available', 'near_capacity', 'blocked'].includes(value.capacity_state)) throw { code: 'RESPONSE_DATA_INVALID' };
  return value;
}

export function CaptureStorageSettings({ language, readOnly = false }: { language: Language; readOnly?: boolean }) {
  const text = (zh: string, en: string) => language === 'zh' ? zh : en;
  const heading = useId();
  const [status, setStatus] = useState<Status | null>(null);
  const [capacity, setCapacity] = useState('512');
  const [days, setDays] = useState('7');
  const [reading, setReading] = useState(true);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const [notice, setNotice] = useState<'' | 'refreshed' | 'saved' | 'cleaned'>('');
  const [refresh, setRefresh] = useState(0);
  const [confirmation, setConfirmation] = useState<Update | null>(null);
  const editing = useRef(false);
  const mutating = useRef(false);
  const mounted = useRef(true);
  useEffect(() => { mounted.current = true; return () => { mounted.current = false; }; }, []);
  // Presentation changes must not start a read that can overwrite an in-flight save.
  useEffect(() => {
    let current = true;
    void invoke<Status>('workspace_capture_storage_read').then(validateStatus).then(value => {
      if (!current) return;
      setStatus(value);
      if (!editing.current) { setCapacity(String(value.capacity_bytes / MIB)); setDays(String(value.retention_days)); setNotice(''); }
      else setNotice('refreshed');
    }).catch(cause => { if (current) setError(safeDiagnosticCode(cause, 'CAPTURE_STORAGE_UNAVAILABLE')); })
      .finally(() => { if (current) setReading(false); });
    return () => { current = false; };
  }, [refresh]);

  const capacityBytes = Number(capacity) * MIB;
  const retentionDays = Number(days);
  const valid = capacity.trim() !== '' && days.trim() !== '' && Number.isSafeInteger(capacityBytes)
    && capacityBytes >= MIB && capacityBytes <= MIB * 1048576
    && Number.isInteger(retentionDays) && retentionDays >= 1 && retentionDays <= 7;
  const dirty = Boolean(status && (capacityBytes !== status.capacity_bytes || retentionDays !== status.retention_days));
  const unavailable = readOnly || !status?.managed_available;
  const locked = reading || busy || unavailable || confirmation !== null;
  const size = (bytes: number) => `${(bytes / MIB).toLocaleString(language === 'zh' ? 'zh-CN' : 'en', { maximumFractionDigits: 2 })} MiB`;
  const time = (at: number | null) => at === null ? text('暂无记录', 'No record') : new Date(at).toLocaleString(language === 'zh' ? 'zh-CN' : 'en');
  function reset() {
    if (!status) return;
    editing.current = false; setCapacity(String(status.capacity_bytes / MIB)); setDays(String(status.retention_days)); setNotice('');
  }
  async function mutate(update: Update | null) {
    if (!status?.managed_available || reading || mutating.current) return;
    mutating.current = true; setBusy(true); setError(''); setNotice('');
    try {
      const value = validateStatus(await invoke<Status>(update ? 'workspace_capture_storage_set' : 'workspace_capture_storage_cleanup', update ?? { expected_revision: status.revision }));
      if (update === null ? value.last_cleanup_bytes > 0 : value.retention_days < status.retention_days) {
        notifyContentInvalidated();
      }
      if (!mounted.current) return;
      setStatus(value);
      if (update) {
        editing.current = false; setCapacity(String(value.capacity_bytes / MIB)); setDays(String(value.retention_days));
        setNotice('saved');
      } else setNotice('cleaned');
    } catch (cause) { if (mounted.current) setError(safeDiagnosticCode(cause, 'CAPTURE_STORAGE_UNAVAILABLE')); }
    finally {
      mutating.current = false;
      if (mounted.current) { setBusy(false); setConfirmation(null); }
    }
  }
  function save() {
    if (!status || !valid || !dirty || locked || error) return;
    const update = { expected_revision: status.revision, capacity_bytes: capacityBytes, retention_days: retentionDays };
    if (retentionDays < status.retention_days) setConfirmation(update);
    else void mutate(update);
  }

  const noticeText = notice === 'refreshed'
    ? text('已刷新容量状态，编辑中的草稿已保留。请核对后保存。', 'Storage status refreshed. Your draft is retained; review it before saving.')
    : notice === 'saved'
      ? text('采集容量与保留期已保存。', 'Capture capacity and retention saved.')
      : notice === 'cleaned' && status
        ? status.cleanup_pending
          ? text(`已执行一批到期清理，本次释放 ${size(status.last_cleanup_bytes)}。后台会继续处理剩余到期正文。`, `Ran a batch of expired-content cleanup and released ${size(status.last_cleanup_bytes)}. Background cleanup continues for remaining expired content.`)
          : text(`已执行到期清理，本次释放 ${size(status.last_cleanup_bytes)}。`, `Ran expired-content cleanup and released ${size(status.last_cleanup_bytes)}.`)
        : '';

  return <section className="settings-group capture-storage-settings" aria-labelledby={heading}>
    <h2 id={heading}>{text('采集容量与保留', 'Capture storage and retention')}</h2>
    <div className="settings-list">
      <div className="settings-row"><div className="settings-copy">
        <strong>{text('工作区正文存储', 'Workspace captured content')}</strong>
        <span>{text('容量统计包括上传中的会话正文和上游原始报文。已发布的会话正文另有存储统计，请求事实与账务另行保存。', 'Usage includes conversation content being uploaded and upstream raw bodies. Published conversation content has separate storage accounting. Request facts and accounting are stored separately.')}</span>
        <span>{text('到期正文会自动清理。手动清理仅移除已到期正文，未到期内容继续保留。', 'Expired content is cleaned up automatically. Manual cleanup removes expired content and retains content still within its retention period.')}</span>
        <span>{text('采集开关保存成功只表示策略已保存，正文是否入库请查看运行记录。', 'Saving a capture switch confirms the policy was saved. Check Run records to confirm retained content.')}</span>
      </div></div>
      {status?.managed_available && <>
        <div className="settings-row capture-storage-usage"><div className="settings-copy">
          <strong>{text(`已用 ${size(status.retained_bytes)} / ${size(status.capacity_bytes)}`, `Used ${size(status.retained_bytes)} / ${size(status.capacity_bytes)}`)}</strong>
          <span>{text(`剩余 ${size(Math.max(0, status.capacity_bytes - status.retained_bytes))}`, `Remaining ${size(Math.max(0, status.capacity_bytes - status.retained_bytes))}`)}</span>
        </div></div>
        {status.capacity_state !== 'available' && <div className={`settings-row callout ${status.capacity_state === 'blocked' ? 'bad' : 'warn'}`} role="status">
          <span>{status.capacity_state === 'blocked'
            ? text('采集容量已满，新正文可能无法完整保存。模型调用继续处理。请增加容量或清理到期正文。', 'Capture storage is full. New content may not be saved completely. Model calls continue. Increase capacity or clean up expired content.')
            : text('采集容量即将用满，请增加容量或清理到期正文，以减少后续正文采集丢失。', 'Capture storage is nearly full. Increase capacity or clean up expired content to reduce capture loss.')}</span>
        </div>}
        <div className="settings-row"><div className="oc-field-grid" style={{ width: '100%' }}>
          <label className="field"><span className="field-label">{text('采集容量（MiB）', 'Capture capacity (MiB)')}</span><input className="input" name="capture-capacity" type="number" min="1" max="1048576" step="any" value={capacity} disabled={locked} onChange={event => { editing.current = true; setCapacity(event.target.value); setNotice(''); }} /><span className="field-help">{text('1 MiB 至 1 TiB，默认 512 MiB。', '1 MiB to 1 TiB; default 512 MiB.')}</span></label>
          <label className="field"><span className="field-label">{text('正文保留天数', 'Content retention (days)')}</span><input className="input" name="capture-retention" type="number" min="1" max="7" step="1" value={days} disabled={locked} onChange={event => { editing.current = true; setDays(event.target.value); setNotice(''); }} /><span className="field-help">{text('1 至 7 天，默认 7 天。缩短后会清理超过新期限的已有正文。', '1 to 7 days; default 7. Shortening retention removes existing content older than the new period.')}</span></label>
        </div></div>
        {dirty && !valid && <p className="settings-inline-error" role="alert">{text('请输入有效容量和 1 至 7 天的整数保留期。', 'Enter a valid capacity and a whole retention period from 1 to 7 days.')}</p>}
        <div className="settings-row"><div className="form-actions">
          <button className="btn btn-primary" type="button" disabled={locked || !dirty || !valid || Boolean(error)} onClick={save}>{busy ? text('正在处理…', 'Working…') : text('保存容量与保留期', 'Save capacity and retention')}</button>
          <button className="btn" type="button" disabled={locked || !dirty} onClick={reset}>{text('取消修改', 'Cancel changes')}</button>
          <button className="btn" type="button" disabled={locked || Boolean(error)} onClick={() => void mutate(null)}>{text('清理到期正文', 'Clean up expired content')}</button>
        </div></div>
        <div className="settings-row"><div className="settings-copy capture-storage-history">
          <strong>{text(`容量拒绝 ${status.rejected_captures.toLocaleString()} 次`, `${status.rejected_captures.toLocaleString()} capacity rejections`)}</strong>
          <span>{text(`最近拒绝：${time(status.last_rejected_at_ms)}${status.last_rejected_bytes === null ? '' : ` · ${size(status.last_rejected_bytes)}`}`, `Last rejection: ${time(status.last_rejected_at_ms)}${status.last_rejected_bytes === null ? '' : ` · ${size(status.last_rejected_bytes)}`}`)}</span>
          {status.last_rejected_bytes !== null && status.last_rejected_bytes > status.capacity_bytes &&
            <span>{text('最近被拒的单条采集超过当前总容量。', 'The most recent rejected capture exceeds the total configured capacity.')}</span>}
          <span>{text(`最近清理：${time(status.last_cleanup_at_ms)} · 释放 ${size(status.last_cleanup_bytes)}`, `Last cleanup: ${time(status.last_cleanup_at_ms)} · released ${size(status.last_cleanup_bytes)}`)}</span>
          {status.cleanup_pending && <span>{text('仍有到期正文待清理，后台会继续分批处理。', 'Expired content remains pending cleanup. Background cleanup will continue in batches.')}</span>}
        </div></div>
      </>}
      <div className="settings-row"><div className="settings-copy" role="status">
        <span>{reading ? text('正在读取采集容量…', 'Reading capture storage…') : status && !status.managed_available ? text('此部署不支持动态管理采集容量。', 'Dynamic capture storage management is unavailable on this deployment.') : noticeText}</span>
        {error && <span role="alert">{error.includes('CONFLICT') ? text('设置版本已变化。请刷新容量状态，核对保留的草稿后再保存。', 'The settings revision changed. Refresh storage status, review your retained draft, then save again.') : text(`无法确认采集容量（${error}）。请刷新后重试。`, `Capture storage could not be confirmed (${error}). Refresh and retry.`)}</span>}
      </div><button className="btn" type="button" disabled={reading || busy || confirmation !== null} onClick={() => { setError(''); setReading(true); setRefresh(value => value + 1); }}>{text('刷新容量状态', 'Refresh storage status')}</button></div>
    </div>
    <Dialog open={confirmation !== null} title={text('缩短正文保留期？', 'Shorten content retention?')} closeLabel={text('取消', 'Cancel')} closeDisabled={busy} onClose={() => setConfirmation(null)} footer={<><button className="btn" type="button" disabled={busy} onClick={() => setConfirmation(null)}>{text('取消', 'Cancel')}</button><button className="btn btn-danger" type="button" disabled={busy} onClick={() => confirmation && void mutate(confirmation)}>{busy ? text('正在保存…', 'Saving…') : text('保存并清理到期正文', 'Save and remove expired content')}</button></>}>
      <p>{text(`已有正文超过 ${confirmation?.retention_days ?? ''} 天的部分将分批清理，此操作无法撤销。请求事实与账务继续保留。`, `Existing content older than ${confirmation?.retention_days ?? ''} days will be removed in batches. This cannot be undone. Request facts and accounting remain retained.`)}</p>
    </Dialog>
  </section>;
}

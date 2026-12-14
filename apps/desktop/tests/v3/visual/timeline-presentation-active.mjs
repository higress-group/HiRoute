import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { connectPage, evaluate, waitFor } from './cdp-client.mjs';

const [port, base, output] = process.argv.slice(2);
const transport = process.env.HIROUTE_BROWSER_TRANSPORT ?? 'tauri';
if (!['tauri', 'console'].includes(transport)) throw new Error('Unknown browser host transport');
const client = await connectPage(Number(port));
const results = [];
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const shot = async name => {
  const image = await client.send('Page.captureScreenshot', { format: 'png' });
  await writeFile(path.join(output, `${name}.png`), Buffer.from(image.data, 'base64'));
};
async function open(scenario, lang = 'en', theme = 'light', width = 1200, height = 813) {
  await client.send('Page.enable'); await client.send('Runtime.enable');
  await client.send('Emulation.setDeviceMetricsOverride', { width, height, deviceScaleFactor: 1, mobile: false });
  const url = new URL('timeline-presentation.html', base);
  url.search = new URLSearchParams({ scenario, lang, theme, transport }).toString();
  await client.send('Page.navigate', { url: url.href });
  await waitFor(client, `!!document.querySelector('.routing-timeline') && !!window.presentationFixture${transport === 'console' ? " && window.fixtureTransport === 'console'" : ''}`);
  await evaluate(client, 'document.fonts.ready.then(()=>true)');
}
async function select(n) {
  await evaluate(client, `document.querySelector('[data-overview-turn="turn-${n}"]').dispatchEvent(new MouseEvent('click', { bubbles: true }));true`);
  await waitFor(client, `document.querySelector('.routing-detail-head > strong')?.textContent === 'T${n}'`);
  await evaluate(client, `document.querySelector('.routing-turn-detail').scrollIntoView({block:'center'});true`);
}
async function check(id, run) {
  if (process.env.PRESENTATION_CASE && !id.startsWith(process.env.PRESENTATION_CASE)) return;
  try { await run(); results.push({ id, status: 'passed' }); }
  catch (error) { await shot(`failure-${id}`); results.push({ id, status: 'failed', error: String(error.stack ?? error) }); }
}
try {
  for (const lang of ['en', 'zh']) for (const theme of ['light', 'dark']) for (const [width, height] of [[1200, 813], [755, 600]]) {
    const name = `${lang}-${theme}-${width}`;
    await check(`identity-${name}`, async () => {
      await open('coordinates', lang, theme, width, height);
      await waitFor(client, `document.querySelectorAll('.routing-turn').length === 18`);
      await select(14);
      const details = await evaluate(client, `document.querySelector('.routing-turn-detail').textContent`);
      assert.ok(details.includes(lang === 'zh' ? '覆盖轮次 T14' : 'covers turn T14'), details);
      assert.ok(!details.includes('2–2'), details);
      assert.ok(details.includes(lang === 'zh' ? '请求间切换证据尚不完整' : 'Request transition evidence incomplete'), details);
      assert.ok(details.includes(lang === 'zh' ? '跨轮模型切换' : 'Between-turn model change'), details);
      assert.ok(details.includes(lang === 'zh' ? '本轮请求间模型变化' : 'Model change between requests in this turn'), details);
      assert.ok(details.includes('different-model → managed-provider/exact-model-id'), details);
      assert.ok(details.includes(lang === 'zh' ? '请求内模型回退' : 'Within-request fallback'), details);
      const model = await evaluate(client, `document.querySelector('.routing-detail-head').textContent`);
      assert.ok(model.includes(lang === 'zh' ? '模型：managed-provider/exact-model-id' : 'Model: managed-provider/exact-model-id'), model);
      assert.ok(await evaluate(client, `document.documentElement.scrollWidth <= innerWidth + 1 && [...document.querySelectorAll('.routing-turn-detail,.routing-overview')].every(e=>e.scrollWidth<=e.clientWidth+1)`));
      await shot(`identity-${name}`);
      await select(15);
      const missing = await evaluate(client, `document.querySelector('.routing-turn-detail').textContent`);
      assert.ok(missing.includes(lang === 'zh' ? '当前已加载范围外' : 'outside the loaded range'), missing);
      assert.ok(missing.includes(lang === 'zh' ? '切换证据尚不完整' : 'Transition evidence incomplete'), missing);
      assert.ok(!missing.includes(lang === 'zh' ? '请求间切换证据尚不完整' : 'Request transition evidence incomplete'), missing);
      await select(16);
      const ambiguous = await evaluate(client, `document.querySelector('.routing-detail-block:last-of-type').textContent`);
      assert.ok(ambiguous.includes(lang === 'zh' ? '身份未确认' : 'without a confirmed identity'), ambiguous);
      assert.ok(!ambiguous.includes('T17') && !ambiguous.includes('T18'), ambiguous);
    });
    await check(`occlusion-focus-${name}`, async () => {
      await open('coordinates', lang, theme, width, height);
      await waitFor(client, `document.querySelectorAll('.routing-turn').length === 18`);
      await evaluate(client, `document.querySelector('.routing-lanes-scroll').scrollIntoView({block:'center'});true`);
      const mask = await evaluate(client, `(()=>{const s=document.querySelector('.routing-lanes-scroll'),label=s.querySelector('.routing-lane-label');let leak=null;for(let x=100;x<Math.min(s.scrollWidth-s.clientWidth,1800);x+=8){s.scrollLeft=x;const r=s.getBoundingClientRect(),l=label.getBoundingClientRect(),hit=document.elementFromPoint(r.left+1,l.top+l.height/2);if(hit?.closest('.routing-turn')){leak={x,hit:hit.className};break;}}const r=s.getBoundingClientRect(),l=label.getBoundingClientRect();return {gap:l.left-r.left,leak};})()`);
      assert.equal(mask.gap, 0, 'sticky layer must cover the scroller left edge');
      assert.equal(mask.leak, null, 'hidden cards must not intercept pointer input beneath labels');
      await evaluate(client, `(()=>{const s=document.querySelector('.routing-lanes-scroll');s.scrollLeft=0;const b=s.querySelector('.routing-turn');b.focus();return true;})()`);
      await client.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Tab', code: 'Tab', windowsVirtualKeyCode: 9 });
      await client.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Tab', code: 'Tab', windowsVirtualKeyCode: 9 });
      const focus = await evaluate(client, `(()=>{const b=document.activeElement,s=document.querySelector('.routing-lanes-scroll'),r=b.getBoundingClientRect(),p=s.getBoundingClientRect(),style=getComputedStyle(b);return {button:b.matches('.routing-turn'),visible:b.matches(':focus-visible'),width:parseFloat(style.outlineWidth),offset:parseFloat(style.outlineOffset),left:r.left-p.left,right:p.right-r.right};})()`);
      assert.ok(focus.button && focus.visible && focus.width >= 2, JSON.stringify(focus));
      assert.ok(focus.left >= 0 && focus.right >= 0 && focus.offset <= -focus.width, JSON.stringify(focus));
      await shot(`occlusion-focus-${name}`);
      const click = await evaluate(client, `(()=>{const s=document.querySelector('.routing-lanes-scroll'),b=s.querySelector('[data-turn-id="turn-2"]'),r=b.getBoundingClientRect();return {x:r.left+r.width/2,y:r.top+r.height/2};})()`);
      await client.send('Input.dispatchMouseEvent', { type: 'mousePressed', button: 'left', clickCount: 1, ...click });
      await client.send('Input.dispatchMouseEvent', { type: 'mouseReleased', button: 'left', clickCount: 1, ...click });
      await waitFor(client, `document.querySelector('.routing-detail-head > strong')?.textContent==='T2'`);
    });
  }
  await check('timeout-retains-selection-and-backs-off', async () => {
    await open('timeout'); await waitFor(client, `document.querySelectorAll('.routing-turn').length===18`);
    await select(14);
    await waitFor(client, `!!document.querySelector('[data-observation-recovery]')`);
    const stale = await evaluate(client, `({title:document.querySelector('.routing-detail-head > strong').textContent,status:document.querySelector('.routing-live').textContent,count:document.querySelectorAll('.routing-turn').length})`);
    assert.equal(stale.title, 'T14'); assert.equal(stale.count, 18);
    assert.ok(stale.status.includes('Update delayed'), stale.status);
    await evaluate(client, `document.querySelector('.routing-live').scrollIntoView({block:'start'});true`);
    await shot('timeout-retained');
    assert.ok(!await evaluate(client, `!!document.querySelector('[data-error-code]')`));
    await waitFor(client, `presentationFixture.reads.length>=4 && !document.querySelector('[data-observation-recovery]')`);
    const readTimes = await evaluate(client, 'presentationFixture.reads');
    assert.ok(readTimes[2].at-readTimes[1].at>=390 && readTimes[3].at-readTimes[2].at>=990, JSON.stringify(readTimes));
    assert.equal(await evaluate(client, `document.querySelector('.routing-detail-head > strong').textContent`), 'T14');
    assert.ok(await evaluate(client, `document.querySelector('.routing-live').textContent.includes('Live')`));
  });
  await check('stale-watermark-rebuilds-and-restores-selection', async () => {
    await open('stale', 'zh', 'dark', 755, 600);
    await waitFor(client, `document.querySelectorAll('.routing-turn').length===18`);
    await select(14);
    await waitFor(client, `!!document.querySelector('[data-observation-recovery="rebuilding"]')`);
    assert.equal(await evaluate(client, `document.querySelectorAll('.routing-turn').length`), 0);
    assert.ok(!await evaluate(client, `!!document.querySelector('[data-error-code]')`));
    await shot('stale-rebuilding');
    await waitFor(client, `document.querySelectorAll('.routing-turn').length===17 && document.querySelector('.routing-detail-head > strong')?.textContent==='T13'`);
    assert.deepEqual(await evaluate(client, `presentationFixture.reads.slice(0,4).map(read=>read.after)`), [null, 'old-snapshot', null, 'new-snapshot']);
    assert.ok(!await evaluate(client, `!!document.querySelector('.routing-turn[data-turn-id="turn-1"]')`));
  });
  await check('stale-rebuild-transfers-focus-to-the-absorbing-turn', async () => {
    await open('stale-absorption');
    await waitFor(client, `document.querySelectorAll('.routing-turn').length===18`);
    await select(14);
    await evaluate(client, `document.querySelector('[data-overview-turn="turn-14"]').focus();true`);
    await waitFor(client, `!!document.querySelector('[data-observation-recovery="rebuilding"]')`);
    await waitFor(client, `document.querySelectorAll('.routing-turn').length===17 && document.querySelector('.routing-detail-head > strong')?.textContent==='T13'`);
    assert.equal(await evaluate(client, `document.activeElement.getAttribute('data-overview-turn')`), 'turn-13');
  });
  await check('capacity-requires-explicit-retry', async () => {
    await open('scope'); await waitFor(client, `!!document.querySelector('[data-error-code]')`);
    // A capacity limit is terminal, so the live line must not describe it as a
    // transient delay that recovers on its own.
    const live = await evaluate(client, `({status:document.querySelector('.routing-live').textContent,blocked:document.querySelector('.routing-live').dataset.capacityBlocked})`);
    assert.equal(live.blocked, 'true', JSON.stringify(live));
    assert.ok(live.status.includes('Over read limit'), live.status);
    assert.doesNotMatch(live.status, /Update delayed|Waiting to read/);
    await sleep(4200);
    assert.equal(await evaluate(client, 'presentationFixture.reads.length'), 1);
    await evaluate(client, `document.querySelector('[data-error-code] button').click();true`);
    await waitFor(client, `document.querySelectorAll('.routing-turn').length===18`);
    assert.ok(await evaluate(client, `document.querySelector('.routing-live').textContent.includes('Live')`));
    assert.ok(!await evaluate(client, `document.querySelector('.routing-live').dataset.capacityBlocked`));
  });
  await check('capacity-blocked-status-localized', async () => {
    await open('scope', 'zh', 'dark', 755, 600);
    await waitFor(client, `!!document.querySelector('[data-error-code]')`);
    const live = await evaluate(client, `document.querySelector('.routing-live').textContent`);
    assert.ok(live.includes('已超出读取范围'), live);
    assert.doesNotMatch(live, /更新延迟|等待读取/);
    await evaluate(client, `document.querySelector('.routing-live').scrollIntoView({block:'start'});true`);
    await shot('capacity-blocked-zh');
  });
  for (const lang of ['en', 'zh']) await check(`extension-late-assessment-${lang}`, async () => {
    await open('extension-late-assessment', lang);
    await waitFor(client, `document.querySelectorAll('.routing-turn').length===18`);
    await select(14);
    async function assertExtension(scored) {
      const view = await evaluate(client, `({title:document.querySelector('.routing-detail-head > strong').textContent,count:document.querySelectorAll('.routing-turn').length,details:document.querySelector('.routing-turn-detail').textContent,score:document.querySelector('.routing-detail-block:last-of-type').textContent,card:document.querySelector('[data-turn-id="turn-14"]').textContent,protected:document.querySelectorAll('[data-turn-id="turn-14"] .routing-protection-badge').length})`);
      assert.equal(view.title, 'T14'); assert.equal(view.count, 18);
      assert.ok(view.details.includes('Extension chose regular'), view.details);
      assert.ok(view.details.includes(lang === 'zh' ? '→ 常规' : '→ Regular'), view.details);
      assert.equal(view.protected, 0);
      assert.doesNotMatch(view.details, /floor|protection|threshold|下限|保护|阈值/i);
      if (scored) {
        assert.ok(view.score.includes('0.10'), view.score);
        assert.ok(view.score.includes(lang === 'zh' ? '覆盖轮次 T14' : 'covers turn T14'), view.score);
        assert.ok(!view.score.includes('2–2'), view.score);
        assert.ok(view.card.includes('0.10'), view.card);
      } else assert.ok(!view.score.includes('0.10'), view.score);
      return view;
    }
    // Two transient errors must retain the selected extension decision. Only a
    // changed T14 is resent on recovery, with a score targeting its AgentTurnId.
    await waitFor(client, `!!document.querySelector('[data-observation-recovery]')`);
    const retained = await assertExtension(false);
    await waitFor(client, `presentationFixture.reads.length>=4 && !document.querySelector('[data-observation-recovery]')`, { timeout: 12000 });
    const recovered = await assertExtension(true);
    await shot(`extension-late-assessment-${lang}`);
    const before = await evaluate(client, 'presentationFixture.reads.length');
    await evaluate(client, `document.querySelector('#refresh-timeline').click();true`);
    await waitFor(client, `presentationFixture.reads.length>${before} && document.querySelector('.routing-detail-head > strong')?.textContent==='T14'`);
    const refreshed = await assertExtension(true);
    await writeFile(path.join(output, `extension-late-assessment-${lang}.json`), JSON.stringify({ retained, recovered, refreshed, reads: await evaluate(client, 'presentationFixture.reads') }, null, 2));
  });
} finally {
  await writeFile(path.join(output, 'timeline-presentation-results.json'), JSON.stringify({ proof: 'production components/styles with controlled IPC; no native/provider calls', results }, null, 2));
  client.close();
}
console.log(JSON.stringify({ suite: 'timeline-presentation', total: results.length, failed: results.filter(r=>r.status!=='passed').length }));
if (!results.length || results.some(result=>result.status!=='passed')) process.exitCode=1;

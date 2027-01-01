import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import path from 'node:path';
import { connectPage, evaluate, waitFor } from './cdp-client.mjs';
import { checkCaptureRetention, checkSessionDeletion } from './capture-retention-scenario.mjs';
const [port, base, output] = process.argv.slice(2);
const client = await connectPage(Number(port));
const results = [];
const shot = async (id, target = client) => { const image = await target.send('Page.captureScreenshot', {format:'png'}); await writeFile(path.join(output, `${id}.png`), Buffer.from(image.data, 'base64')); };
async function open(extra = '', lang = 'en', theme = 'light', width = 1200, height = 813) {
  await client.send('Page.enable'); await client.send('Runtime.enable');
  await client.send('Emulation.setDeviceMetricsOverride', {width,height,deviceScaleFactor:1,mobile:false});
  await client.send('Page.navigate', {url:`${base}capture-storage.html?transport=console&lang=${lang}&theme=${theme}&${extra}`});
  await waitFor(client, `!!window.captureStorageFixture && !!document.querySelector('.capture-storage-settings') && !document.querySelector('.capture-storage-settings').textContent.includes(${JSON.stringify(lang === 'zh' ? '正在读取采集容量' : 'Reading capture storage')})`);
  await evaluate(client, 'document.fonts.ready.then(()=>true)');
}
const click = label => evaluate(client, `[...document.querySelectorAll('button')].find(n=>n.textContent===${JSON.stringify(label)}).click();true`);
const input = (name, value) => evaluate(client, `(()=>{const el=document.querySelector('[name="${name}"]');Object.getOwnPropertyDescriptor(HTMLInputElement.prototype,'value').set.call(el,${JSON.stringify(value)});el.dispatchEvent(new Event('input',{bubbles:true}));return true;})()`);
async function check(id, run) { try { await run(); results.push({id,status:'passed'}); } catch(error) { await shot(`failure-${id}`); results.push({id,status:'failed',error:String(error.stack ?? error)}); } }
try {
  for (const [lang,theme,width,height] of [['en','light',1200,813],['en','dark',755,600],['zh','light',1200,813],['zh','dark',755,600]]) {
    await check(`blocked-layout-${lang}-${width}`, async()=>{
      await open('blocked=1',lang,theme,width,height);
      const text = await evaluate(client, `document.querySelector('.capture-storage-settings').textContent`);
      assert.ok(text.includes(lang==='zh'?'模型调用继续处理':'Model calls continue'));
      assert.ok(text.includes('512 MiB')&&text.includes('12'));
      assert.ok(text.includes(lang==='zh'?'上传中的会话正文':'conversation content being uploaded'));
      assert.ok(await evaluate(client, `document.documentElement.scrollWidth<=innerWidth+1 && [...document.querySelectorAll('.settings-row,input')].every(n=>n.scrollWidth<=n.clientWidth+1)`));
      await shot(`blocked-${lang}-${width}`);
      await input('capture-retention','3');
      await click(lang==='zh'?'保存容量与保留期':'Save capacity and retention');
      await waitFor(client, `!!document.querySelector('[role="dialog"]')`);
      assert.ok(await evaluate(client, `document.querySelector('[role="dialog"]').textContent.includes(${JSON.stringify(lang==='zh'?'请求事实与账务继续保留':'Request facts and accounting remain retained')})`));
      assert.ok(await evaluate(client, `(()=>{const f=document.querySelector('.modal-foot').getBoundingClientRect();return f.bottom<=innerHeight+1})()`));
      await waitFor(client, `getComputedStyle(document.querySelector('.modal')).opacity==='1' && getComputedStyle(document.querySelector('.modal-backdrop')).opacity==='1'`);
      await shot(`retention-confirm-${lang}-${width}`);
      await click(lang==='zh'?'取消':'Cancel');
      assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set')).length`),0);
      assert.equal(await evaluate(client, `document.querySelector('[name="capture-retention"]').value`),'3');
      await click(lang==='zh'?'保存容量与保留期':'Save capacity and retention');
      await click(lang==='zh'?'保存并清理到期正文':'Save and remove expired content');
      await waitFor(client, `!document.querySelector('[role="dialog"]') && captureStorageFixture.trace.some(x=>x.command.endsWith('_set'))`);
      assert.deepEqual(await evaluate(client, `captureStorageFixture.trace.find(x=>x.command.endsWith('_set')).args`),{expected_revision:'9007199254740993',capacity_bytes:512*1024*1024,retention_days:3});
    });
    await check(`oversized-rejection-history-${lang}-${width}`, async () => {
      await open('oversized=1', lang, theme, width, height);
      await shot(`oversized-rejection-${lang}-${width}`);
      const rejection = lang === 'zh'
        ? '最近被拒的单条采集超过当前总容量。'
        : 'The most recent rejected capture exceeds the total configured capacity.';
      const history = () => evaluate(client, `[...document.querySelector('.capture-storage-history').children].map(node => node.textContent)`);
      const initialHistory = await history();
      assert.equal(initialHistory[0], lang === 'zh' ? '容量拒绝 12 次' : '12 capacity rejections');
      assert.ok(initialHistory[1].endsWith(' · 2 MiB'));
      assert.ok(!initialHistory[1].includes(lang === 'zh' ? '暂无记录' : 'No record'));
      assert.ok(initialHistory.includes(rejection));
      assert.ok(await evaluate(client, `!document.querySelector('.capture-storage-settings .callout')`));
      assert.equal(await evaluate(client, `document.querySelector('.capture-storage-usage span').textContent`), lang === 'zh' ? '剩余 1 MiB' : 'Remaining 1 MiB');
      assert.ok(await evaluate(client, `document.documentElement.scrollWidth <= innerWidth + 1 && [...document.querySelectorAll('.capture-storage-history, .capture-storage-history span')].every(node => node.scrollWidth <= node.clientWidth + 1)`));

      await input('capture-capacity', '2');
      await click(lang === 'zh' ? '保存容量与保留期' : 'Save capacity and retention');
      await waitFor(client, `document.querySelector('.capture-storage-usage span').textContent === ${JSON.stringify(lang === 'zh' ? '剩余 2 MiB' : 'Remaining 2 MiB')}`);
      const expandedHistory = await history();
      assert.deepEqual(expandedHistory.slice(0, 2), initialHistory.slice(0, 2));
      assert.ok(!expandedHistory.includes(rejection));

      await evaluate(client, `captureStorageFixture.set({retained_bytes: 1984 * 1024, capacity_state: 'near_capacity'});true`);
      await click(lang === 'zh' ? '刷新容量状态' : 'Refresh storage status');
      await waitFor(client, `!!document.querySelector('.capture-storage-settings .callout.warn')`);
      assert.ok(await evaluate(client, `!document.querySelector('.capture-storage-settings .callout.bad')`));
      assert.deepEqual(await history(), expandedHistory);
    });
  }
  await check('save-refresh-conflict-cancel',async()=>{
    await open();
    await input('capture-capacity','1024');
    await evaluate(client, `captureStorageFixture.set({revision:'9007199254740994',capacity_bytes:2048*1024*1024});true`);
    await click('Save capacity and retention');
    await waitFor(client, `document.querySelector('[role="alert"]')?.textContent.includes('revision changed')`);
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set')).length`),1);
    await click('Refresh storage status');
    await waitFor(client, `!document.querySelector('[role="alert"]') && document.querySelector('.capture-storage-settings').textContent.includes('Your draft is retained')`);
    assert.equal(await evaluate(client, `document.querySelector('[name="capture-capacity"]').value`),'1024');
    await click('Save capacity and retention');
    await waitFor(client, `document.querySelector('.capture-storage-settings').textContent.includes('retention saved')`);
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set'))[1].args.expected_revision`),'9007199254740994');
    await input('capture-capacity','4096'); await click('Cancel changes');
    assert.equal(await evaluate(client, `document.querySelector('[name="capture-capacity"]').value`),'1024');
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set')).length`),2);
  });
  await check('pending-write-and-cleanup',async()=>{
    await open(); await input('capture-capacity','1024');
    await evaluate(client, `captureStorageFixture.hold(true);true`); await click('Save capacity and retention');
    await waitFor(client, `document.querySelector('[name="capture-capacity"]').disabled`);
    assert.ok(await evaluate(client, `[...document.querySelectorAll('button')].every(n=>n.disabled)`));
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set')).length`),1);
    await evaluate(client, `captureStorageFixture.release();true`);
    await waitFor(client, `!document.querySelector('[name="capture-capacity"]').disabled`);
    await input('capture-capacity','2048');
    await evaluate(client, `captureStorageFixture.set({cleanup_pending:true});true`);
    await click('Clean up expired content');
    await waitFor(client, `document.querySelector('.capture-storage-settings').textContent.includes('Ran a batch')`);
    assert.equal(await evaluate(client, `document.querySelector('[name="capture-capacity"]').value`),'2048');
    assert.ok(await evaluate(client, `document.querySelector('.capture-storage-history').textContent.includes('32 MiB')`));
    assert.deepEqual(await evaluate(client, `captureStorageFixture.trace.find(x=>x.command.endsWith('_cleanup')).args`),{expected_revision:'9007199254740994'});
    assert.ok(await evaluate(client, `document.querySelector('.capture-storage-settings').textContent.includes('Background cleanup continues')`));
    await evaluate(client, `captureStorageFixture.set({cleanup_pending:false});true`);
    await click('Refresh storage status');
    await waitFor(client, `document.querySelector('.capture-storage-settings').textContent.includes('Your draft is retained')`);
    assert.ok(await evaluate(client, `!document.querySelector('.capture-storage-settings').textContent.includes('remaining expired content') && !document.querySelector('.capture-storage-history').textContent.includes('remains pending cleanup')`));
    await click('Clean up expired content');
    await waitFor(client, `document.querySelector('.capture-storage-settings').textContent.includes('Ran expired-content cleanup and released')`);
    assert.ok(await evaluate(client, `!document.querySelector('.capture-storage-settings').textContent.includes('remaining expired content')`));
  });
  await check('language-change-cannot-replace-a-completed-save-with-a-deferred-read',async()=>{
    await open();
    await input('capture-capacity','1024');
    await evaluate(client, `captureStorageFixture.hold(true);captureStorageFixture.holdRead();true`);
    await click('Save capacity and retention');
    await waitFor(client, `captureStorageFixture.trace.some(x=>x.command.endsWith('_set'))`);
    await evaluate(client, `captureStorageFixture.language('zh');true`);
    await waitFor(client, `document.querySelector('h1').textContent==='网关配置'`);
    await evaluate(client, `new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)))`);
    await evaluate(client, `captureStorageFixture.release();true`);
    await waitFor(client, `!document.querySelector('[name="capture-capacity"]').disabled`);
    await evaluate(client, `captureStorageFixture.releaseRead();true`);
    await evaluate(client, `new Promise(resolve=>requestAnimationFrame(()=>requestAnimationFrame(resolve)))`);
    assert.equal(await evaluate(client, `document.querySelector('[name="capture-capacity"]').value`),'1024');
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_read')).length`),1);
    assert.ok(await evaluate(client, `document.querySelector('.capture-storage-settings').textContent.includes('采集容量与保留期已保存')`));
    await input('capture-capacity','2048');
    await click('保存容量与保留期');
    await waitFor(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set')).length===2`);
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set'))[1].args.expected_revision`),'9007199254740994');
  });
  await check('read-error-and-unmanaged',async()=>{
    await open('read-error=1');
    assert.ok(await evaluate(client, `document.querySelector('[role="alert"]').textContent.includes('CAPTURE_STORAGE_UNAVAILABLE')`));
    await evaluate(client, `captureStorageFixture.readError(false);true`);await click('Refresh storage status');
    await waitFor(client, `!!document.querySelector('[name="capture-capacity"]')`);
    await open('unmanaged=1');
    assert.equal(await evaluate(client, `document.querySelectorAll('input').length`),0);
    assert.ok(await evaluate(client, `!document.querySelector('.capture-storage-settings [role="alert"]')`));
    assert.ok(await evaluate(client, `document.querySelector('.capture-storage-settings').textContent.includes('unavailable on this deployment')`));
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>!x.command.endsWith('_read')).length`),0);
  });
  await check('cleanup-pending-response-validation',async()=>{
    await open();
    await evaluate(client, `captureStorageFixture.set({cleanup_pending:'true'});true`);
    await click('Refresh storage status');
    await waitFor(client, `document.querySelector('[role="alert"]')?.textContent.includes('RESPONSE_DATA_INVALID')`);
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set')||x.command.endsWith('_cleanup')).length`),0);
  });
  await check('validation-near-capacity-and-console-routing',async()=>{
    await open('near=1');
    assert.ok(await evaluate(client, `document.querySelector('.capture-storage-settings').textContent.includes('nearly full')`));
    await input('capture-capacity','0'); await input('capture-retention','8');
    assert.ok(await evaluate(client, `document.querySelector('[role="alert"]').textContent.includes('valid capacity')`));
    assert.ok(await evaluate(client, `[...document.querySelectorAll('button')].find(n=>n.textContent==='Save capacity and retention').disabled`));
    assert.equal(await evaluate(client, `captureStorageFixture.trace.filter(x=>x.command.endsWith('_set')).length`),0);
    const calls=await evaluate(client, `captureStorageFixture.probeRoutes()`);
    assert.deepEqual(calls.map(x=>x.url),['/api/console/v1/workspace/capture-storage/read','/api/console/v1/workspace/capture-storage/set','/api/console/v1/workspace/capture-storage/cleanup']);
    assert.ok(calls.every(x=>x.authenticated&&x.body.expected_revision==='9007199254740993'));
  });
  await check('shortened-retention-withdraws-open-upstream-bodies', async () => {
    await open();
    await checkCaptureRetention({ settings: client, port, base, changeDays: value => input('capture-retention', value),
      save: () => click('Save capacity and retention'), click, shot });
  });
  for (const language of ['en', 'zh']) {
    for (const scope of ['content_only', 'facts_and_content']) {
      await check(`session-deletion-withdraws-open-upstream-bodies-${scope}-${language}`, () =>
        checkSessionDeletion({ sender: client, port, base, language, scope }));
    }
  }
} finally { await writeFile(path.join(output,'capture-storage-results.json'),JSON.stringify(results,null,2)); await client.close(); }
if(results.some(x=>x.status!=='passed'))process.exitCode=1;

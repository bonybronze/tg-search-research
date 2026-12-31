// Usage: node rust/tests/webhook.mjs path/to/tgsearch (port 18091 must be free).
// All Telegram calls and search results are simulated on loopback.
import http from 'node:http';
import {spawn} from 'node:child_process';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import {once} from 'node:events';
import {setTimeout as delay} from 'node:timers/promises';

const tmp = process.env.TMPDIR || path.join(os.homedir(), '.buildtmp', 'tmp');
fs.mkdirSync(tmp, {recursive: true});
const data = fs.mkdtempSync(path.join(tmp, 'webhook-'));
const secret = 'a'.repeat(40);
const target = 'http://127.0.0.1:18091';
let sends = 0;
const srv = http.createServer(async (req, res) => {
  let raw = '';
  for await (const chunk of req) raw += chunk;
  const body = JSON.parse(raw || '{}');
  const ok = result => res.end(JSON.stringify({ok:true, result}));
  if (req.url === '/getMe') return ok({id:456, username:'testbot'});
  if (req.url === '/sendMessage') {
    assert.equal(body.chat_id, 888);
    assert(body.text.includes('11'));
    sends++;
    return ok({message_id:5});
  }
  if (req.url.startsWith('/api/search?')) {
    return res.end(JSON.stringify({total:0, hits:[], ms:1, query:'11'}));
  }
  assert(!req.url.includes('getUpdates'));
  ok(true);
});
await new Promise(resolve => srv.listen(0, '127.0.0.1', resolve));
const base = `http://127.0.0.1:${srv.address().port}`;
async function send(key, body) {
  const headers = {'X-Telegram-Bot-Api-Secret-Token':key};
  return (await fetch(target + '/telegram/updates', {method:'POST', headers, body})).status;
}
try {
  for (let i=0; i<2; i++) {
    const proc = spawn(process.argv[2], ['webhook'], {stdio:'inherit', env:{
      PATH:process.env.PATH, TMPDIR:tmp, TGSEARCH_WEBHOOK_SECRET:secret,
      TGSEARCH_BOT_DATA:data, TGSEARCH_BOT_TG_API:base, TGSEARCH_BOT_API:base,
      TGSEARCH_BOT_TOKEN:'456:' + 'a'.repeat(40),
    }});
    try {
      for (let k=0; k<30; k++) {
        if (await fetch(target+'/ready').then(r=>r.ok).catch(()=>false)) break;
        await delay(80);
      }
      assert.equal(await send('wrong', '{}'), 403);
      assert.equal(await send(secret, '{'), 400);
      const body = JSON.stringify({update_id:21, message:{from:{id:888}, chat:{id:888,type:'private'}, text:'11'}});
      assert.deepEqual(await Promise.all([send(secret,body), send(secret,body)]), [200,200]);
      assert.equal(sends, 1);
    } finally {
      proc.kill();
      if (proc.exitCode===null && proc.signalCode===null) await once(proc, 'exit');
    }
  }
} finally {
  srv.close();
  fs.rmSync(data, {recursive:true});
}
console.log('PASS auth, malformed, private 11, concurrent replay and restart dedup');

import assert from 'node:assert/strict';
import { readFile } from 'node:fs/promises';
import { webcrypto } from 'node:crypto';
globalThis.crypto ??= webcrypto;
const senderSource = (await readFile(process.argv[2], 'utf8')).replaceAll('__CONFIG_PATH__', '"descriptor"');
const guardSource = (await readFile(process.env.SWARM_GUARD_FIXTURE_SOURCE ?? new URL('./guard.js', import.meta.url), 'utf8')).replaceAll('__CONFIG_PATH__', '"descriptor"');
let copies = 0;
async function fixture(guard = false, manager = false) {
  const source = guard ? guardSource : senderSource;
  const hooks = new Map(), catches = new Map(), calls = [];
  let id = 'original', tick, expire, canceled = false, nextExchange, nextGuard, nextTurn;
  const responses = new Map();
  const nativeQueue = [];
  const $ = {
    fs: { read: async () => JSON.stringify({ generation: 'shim', socket_path: 'private', token: 'own-token', native_turns: true, sender_name: manager ? 'manager-sender' : 'swarm-native-input', manager_conversation_id: manager ? 'conversation' : '' }) },
    session: { id: async () => id, version: async () => ({ version: '2.1.296' }) },
    clock: {
      every: (_, fn) => { tick = fn; return { cancel() { canceled = true; } }; },
      sleep: (_, {signal}) => new Promise((resolve, reject) => {
        expire = resolve;
        signal.addEventListener('abort', () => reject(signal.reason), { once: true });
      }),
    },
    http: { fetch: async (url, options) => {
      const path = new URL(url).pathname, body = JSON.parse(options.body);
      calls.push({ path, body });
      if (responses.has(path)) return responses.get(path)(body);
      if (path === '/exchange' && !body.operation_id && nextExchange) return nextExchange();
      if (path === '/guard' && nextGuard) return nextGuard();
      if (path === '/turn' && nextTurn) return nextTurn();
      return { ok: true, text: 'null' };
    } },
    prompt: { submit: ({ text }) => new Promise(resolve => nativeQueue.push({ text, resolve })) },
    tool: { list: async () => ['publish', 'swarm_read_note'].map(name => ({name:'mcp__swarm_voice__'+name,mcp:true})) },
    turn: { abort: async ({turnId}) => { calls.push({path:'native-abort',body:{turnId}}); } },
  };
  const mod = await import('data:text/javascript;base64,' + Buffer.from(source + '\n//' + copies++).toString('base64'));
  mod.register((name, fn) => {
    hooks.set(name, fn);
    return { catch(fn) { catches.set(name, fn); } };
  });
  const next = async event => event;
  next.signal = new AbortController().signal;
  await hooks.get('session.start')($, {}, next);
  return { $, calls, hooks, catches, next, nativeQueue, response(path,fn) {responses.set(path,fn);}, tick: () => tick(), setID(value) { id = value; },
    exchange(fn) { nextExchange = fn; }, guard(fn) {nextGuard=fn;}, turnReply(fn) {nextTurn=fn;}, canceled: () => canceled, expire: () => expire() };
}
{
  const f = await fixture(); f.setID('replacement'); await f.tick();
  assert.equal(f.calls.filter(c => c.path === '/exchange').length, 0);
  assert.equal(f.calls.at(-1).path, '/revoke'); assert(f.canceled());
}
{
  const f = await fixture();
  f.exchange(async () => { f.setID('replacement'); return { ok: true, text: JSON.stringify({ operation_id: 'old', text: 'must not enqueue' }) }; });
  await f.tick(); assert.equal(f.nativeQueue.length, 0); assert.equal(f.calls.at(-1).path, '/revoke');
}
{
  const f = await fixture(true);
  f.setID('replacement');
  const result = await f.hooks.get('prompt.submit')(f.$, { text: 'queued before transition', origin: { kind: 'plugin', name: 'swarm-native-input@inline' } }, f.next);
  assert(result.drop); assert.equal(f.calls.at(-1).body.state, 'revoked');
}

{
  const f = await fixture();
  const next = async event => { assert.equal(f.calls.at(-1).path, '/revoke'); assert(f.canceled()); return event; };
  await f.hooks.get('command.run')(f.$, { command: 'clear' }, next);
  const count = f.calls.length; await f.tick(); assert.equal(f.calls.length, count);
  f.setID('replacement'); await f.hooks.get('session.start')(f.$, {}, f.next);
  await f.tick(); assert(!f.calls.slice(count).some(c => c.path === '/exchange'));
  const g = await fixture(true); await g.hooks.get('session.end')(g.$, {}, g.next);
  const owner = { text: 'normal owner prompt', origin: { kind: 'composer' } };
  assert.equal(await g.hooks.get('prompt.submit')(g.$, owner, g.next), owner);
  const other = { text: 'other plugin', origin: { kind: 'plugin', name: 'other' } };
  assert.equal(await g.hooks.get('prompt.submit')(g.$, other, g.next), other);
}
{
  const f = await fixture(true);
  await f.hooks.get('session.end')(f.$, { sessionId: 'original' }, f.next);
  const count = f.calls.length; await f.tick(); assert.equal(f.calls.length, count);
  const old = { text: 'stale', origin: { kind: 'plugin', name: 'swarm-native-input' } };
  assert((await f.hooks.get('prompt.submit')(f.$, old, f.next)).drop);
}
{
  const f = await fixture(true);
  await f.hooks.get('turn.start')(f.$, {turnId:'main'}, f.next);
  const start = f.calls.find(c=>c.path==='/turn' && c.body.turn.state==='running');
  assert.equal(start.body.turn.turn_id,'main');
  await f.hooks.get('turn.start')(f.$,{turnId:'child',agentId:'agent'},f.next);
  assert.equal(f.calls.filter(c=>c.path==='/turn' && c.body.turn.state==='running').length,1);
  await f.hooks.get('turn.complete')(f.$,{turnId:'child',agentId:'agent',reason:'answer'},f.next);
  assert(!f.calls.some(c=>c.path==='/turn' && c.body.turn.state==='completed'));
  f.guard(async()=>({ok:true,text:JSON.stringify({operation_id:'stop-old',turn_id:'old'})}));
  await f.tick(); assert(!f.calls.some(c=>c.path==='native-abort'));
  f.guard(async()=>({ok:true,text:JSON.stringify({operation_id:'stop-main',turn_id:'main'})}));
  await f.tick(); assert.equal(f.calls.filter(c=>c.path==='native-abort').length,1);
  await f.hooks.get('turn.complete')(f.$,{turnId:'main',reason:'aborted'},f.next);
  assert.equal(f.calls.at(-1).body.turn.reason,'aborted');
  await f.tick(); assert.equal(f.calls.filter(c=>c.path==='native-abort').length,1);
  const native = {text:'identical text',origin:{kind:'plugin',name:'swarm-native-input'}};
  await f.hooks.get('prompt.submit')(f.$,native,f.next);
  assert(!f.calls.some(c=>c.path==='/activity'));
  await f.hooks.get('prompt.submit')(f.$,{text:'identical text',origin:{kind:'composer'}},f.next);
  assert.equal(f.calls.at(-1).body.external_input,1);
}
{
  const f = await fixture(true, true);
  f.turnReply(async()=>({ok:false,text:'refused'}));
  await f.hooks.get('turn.start')(f.$,{turnId:'unobserved-main'},f.next);
  assert(f.canceled()); assert.equal(f.calls.at(-1).body.state,'revoked');
  assert((await f.hooks.get('prompt.submit')(f.$,{text:'later',origin:{kind:'plugin',name:'manager-sender'}},f.next)).drop);
}
for (const fault of ['observation', 'canceled-prompt']) {
  const f = await fixture(true);
  const hook = f.hooks.get('prompt.submit');
  const owner = {text:'owner input',origin:{kind:'composer'}};
  const native = {text:'native input',origin:{kind:'plugin',name:'swarm-native-input'}};
  await f.hooks.get('turn.start')(f.$, {turnId:'old'}, f.next);
  if (fault === 'observation') {
    f.response('/activity', async()=>{throw new Error('temporary transport failure');});
    assert.equal(await hook(f.$, owner, f.next), owner);
  } else {
    let release, entered;
    const inFlight = new Promise(resolve=>{entered=resolve;});
    f.guard(()=>new Promise(resolve=>{release=resolve; entered();}));
    const tick = f.tick();
    await inFlight;
    const canceled = async()=>assert.fail('canceled input forwarded');
    canceled.signal = AbortSignal.abort();
    assert((await hook(f.$, native, canceled)).drop);
    release({ok:true,text:JSON.stringify({operation_id:'in-flight',turn_id:'old'})});
    await tick;
    assert.equal(f.calls.at(-1).body.state,'rejected');
  }
  assert(!f.canceled(), fault + ' retired the same conversation');
  const expiring = hook(f.$, native, f.next);
  f.guard(async()=>({ok:true,text:'false'}));
  await f.tick();
  assert.equal(f.calls.at(-1).body.state, 'revalidate');
  f.expire();
  assert((await expiring).drop, 'unverified proof did not time out');
  let forwarded = false;
  const next = async event=>{forwarded=true; return event;};
  next.signal = f.next.signal;
  const waiting = hook(f.$, native, next);
  f.guard(async()=>({ok:true,text:'true'}));
  await f.tick();
  assert(!forwarded, 'input forwarded before guard confirmation');
  const before = f.calls.length;
  assert.equal(await hook(f.$, owner, f.next), owner);
  assert.equal(f.calls.length, before, 'owner input restarted recovery during confirmation');
  f.guard(async()=>({ok:true,text:'null'}));
  await f.tick();
  assert.equal(f.calls.at(-1).body.state, '');
  assert.equal(await waiting, native);
  assert(forwarded);
  f.guard(async()=>({ok:true,text:JSON.stringify({operation_id:'old-interrupt',turn_id:'old'})}));
  await f.tick();
  assert(!f.calls.some(call=>call.path==='native-abort'));
  f.setID('replacement');
  await f.tick();
  assert(f.canceled());
  assert.equal(f.calls.at(-1).body.state, 'revoked');
}
{
  const f = await fixture(true);
  const id = f.$.session.id;
  let release;
  f.$.session.id = () => new Promise(resolve=>{release=resolve;});
  const stale = f.hooks.get('turn.start')(f.$, {turnId:'old'}, f.next);
  f.$.session.id = id;
  const canceled = async()=>assert.fail('canceled input forwarded');
  canceled.signal = AbortSignal.abort();
  const input = {text:'native input',origin:{kind:'plugin',name:'swarm-native-input'}};
  assert((await f.hooks.get('prompt.submit')(f.$, input, canceled)).drop);
  f.guard(async()=>({ok:true,text:'true'}));
  await f.tick();
  f.guard(async()=>({ok:true,text:'null'}));
  await f.tick();
  release(await id());
  await stale;
  assert(!f.calls.some(call=>call.path==='/turn' && call.body.turn.turn_id==='old'));
  await f.hooks.get('turn.start')(f.$, {turnId:'new'}, f.next);
  assert(f.calls.some(call=>call.path==='/turn' && call.body.turn.turn_id==='new'));
}
{
  const f = await fixture(true);
  const submit = f.hooks.get('prompt.submit');
  f.response('/activity', async()=>({ok:false,text:'refused'}));
  await submit(f.$, {text:'owner input',origin:{kind:'composer'}}, f.next);
  const input = {text:'native input',origin:{kind:'plugin',name:'swarm-native-input'}};
  const blocked = async()=>assert.fail('unverified input forwarded');
  blocked.signal = f.next.signal;
  f.$.clock.sleep = async()=>{throw new Error('clock refused the recovery delay');};
  assert((await submit(f.$, input, blocked)).drop);
  const onError = f.catches.get('prompt.submit');
  assert(onError(f.$, input, blocked).drop, 'hook failure let native input proceed');
  const owner = {text:'owner input',origin:{kind:'composer'}};
  assert.equal(await onError(f.$, owner, f.next), owner);
}
{
  const f = await fixture(true);
  const submit = f.hooks.get('prompt.submit');
  f.response('/activity', async()=>({ok:false,text:'refused'}));
  await submit(f.$, {text:'owner input',origin:{kind:'composer'}}, f.next);
  const waiting = submit(f.$, {text:'native input',origin:{kind:'plugin',name:'swarm-native-input'}}, f.next);
  f.guard(async()=>({ok:true,text:'true'}));
  await f.tick();
  f.setID('replacement');
  await f.tick();
  assert((await waiting).drop, 'held prompt reached the replacement conversation');
  assert(f.canceled());
}
{
  const f = await fixture(true);
  const submit = f.hooks.get('prompt.submit');
  f.response('/activity', async()=>({ok:false,text:'refused'}));
  await submit(f.$, {text:'owner input',origin:{kind:'composer'}}, f.next);
  const signal = new AbortController();
  const canceled = async()=>assert.fail('canceled input forwarded');
  canceled.signal = signal.signal;
  const input = {text:'native input',origin:{kind:'plugin',name:'swarm-native-input'}};
  const waiting = submit(f.$, input, canceled);
  f.guard(async()=>({ok:true,text:'true'}));
  await f.tick();
  const id = f.$.session.id;
  let identityReads = 0;
  f.$.session.id = async()=>{
    if (++identityReads === 2) {
      signal.abort();
      throw new Error('native hook context canceled');
    }
    return id();
  };
  f.guard(async()=>({ok:true,text:'null'}));
  await f.tick();
  assert((await waiting).drop);
  assert(!f.canceled(), 'same conversation retired while checking canceled prompt');
  assert.equal(await submit(f.$, input, f.next), input);
}
{
  const f=await fixture(true,true), nonce='a'.repeat(64), envelope='[SWARM_MANAGER_INPUT_V1:'+nonce+']\nhuman words';
  assert((await f.hooks.get('prompt.submit')(f.$,{text:envelope,origin:{kind:'composer'}},f.next)).drop);
  f.response('/manager-prompt',async()=>({ok:true,text:JSON.stringify({nonce})}));
  const owned={text:envelope,origin:{kind:'plugin',name:'manager-sender@inline'}};
  assert.equal(await f.hooks.get('prompt.submit')(f.$,owned,f.next),owned);
  const projected='The manager-sender plugin sent a message:\n'+envelope+"\n\nThis is how Claude Code surfaces a prompt a plugin submits between turns — it starts this turn in the user's place. Address the message above.";
  const append={message:{type:'user',content:[{type:'text',text:'before downstream rewrite'}]},door:'prompt',uuid:'native-message',origin:owned.origin};
  const stored=async()=>({message:{type:'user',content:[{type:'text',text:projected}]},uuid:'native-message'});
  await f.hooks.get('session.append')(f.$,append,stored);
  await f.hooks.get('turn.start')(f.$,{turnId:'child',agentId:'agent',text:projected},f.next);
  await f.hooks.get('turn.start')(f.$,{turnId:'main',text:projected},f.next);
  const bound=f.calls.find(c=>c.path==='/turn'&&c.body.turn.turn_id==='main');
  assert.equal(bound.body.turn.native_input_id,nonce);assert.equal(bound.body.turn.native_message_id,'native-message');
  const next=async function*(){yield {kind:'tool',id:'call',name:'mcp__swarm_voice__publish'};return {answer:'done'}};
  for await(const c of f.hooks.get('turn.step')(f.$,{turnId:'main'},next)) assert.equal(c.id,'call');
  const tool={tool:'mcp__swarm_voice__publish',tool_use_id:'call',consent:'reserved metadata',text:'phrase',sequence:1};
  assert.equal(await f.hooks.get('tool.call')(f.$,tool,f.next),tool);
  const attestation=f.calls.find(c=>c.path==='/manager-tool');
  assert.deepEqual(attestation.body.call.arguments,{text:'phrase',sequence:1});
  assert.equal(attestation.body.call.turn_id,'main');assert.equal(attestation.body.call.tool_name,'publish');
}
{
  const f=await fixture(true,true);
  await f.hooks.get('turn.start')(f.$,{turnId:'permission-turn'},f.next);
  const stream=async function*(){yield {kind:'tool',id:'permission-call',name:'mcp__swarm_voice__publish'}};
  for await(const _ of f.hooks.get('turn.step')(f.$,{turnId:'permission-turn'},stream)) {}
  const aborted=new AbortController();
  const canceled=async e=>{aborted.abort();return e};canceled.signal=aborted.signal;
  f.response('/manager-tool-complete',async()=>{throw new Error('hook native context canceled')});
  const tool={tool:'mcp__swarm_voice__publish',tool_use_id:'permission-call',text:'neutral'};
  await f.hooks.get('tool.call')(f.$,tool,canceled);
  assert(!f.canceled(),'canceled tool context retired the session before fresh native completion');
  assert((await f.hooks.get('tool.call')(f.$,tool,f.next)).deny,'closed call reused while closure awaited fresh context');
  f.response('/manager-tool-complete',async()=>({ok:true,text:'null'}));
  const from=f.calls.length;
  await f.hooks.get('turn.complete')(f.$,{turnId:'permission-turn',reason:'answer'},f.next);
  const events=f.calls.slice(from);
  assert(events.findIndex(c=>c.path==='/manager-tool-complete')<events.findIndex(c=>c.path==='/turn'));
  assert.equal(events.at(-1).path,'/manager-idle');assert(!f.canceled());
}
{
  const f=await fixture(true,true);
  await f.hooks.get('turn.start')(f.$,{turnId:'long-main'},f.next);
  for(let i=0;i<1100;i++){
    const id='long-call-'+i;
    const stream=async function*(){yield {kind:'tool',id,name:'mcp__swarm_voice__publish'}};
    for await(const _ of f.hooks.get('turn.step')(f.$,{turnId:'long-main'},stream)){}
    const tool={tool:'mcp__swarm_voice__publish',tool_use_id:id,text:'neutral'};
    assert.equal(await f.hooks.get('tool.call')(f.$,tool,f.next),tool,'closed local cache exhausted native call admission');
  }
  assert(!f.canceled(),'closed broker-owned negative guards retained local full call cache');
}
{
  const f = await fixture(true, true);
  const catalog = f.$.tool.list;
  f.$.tool.list = async () => [];
  await f.tick();
  assert(!f.calls.some(c => c.path === '/manager-idle'));
  f.$.tool.list = catalog;
  await f.tick();
  await f.tick();
  assert.equal(f.calls.filter(c => c.path === '/manager-idle').length, 1);
}
async function workerWake() {
  const f = await fixture(true, true);
  const turn = { turnId: 'worker-wake', reason: 'answer' };
  await f.hooks.get('turn.start')(f.$, turn, f.next);
  const stream = async function* () {
    yield { kind: 'tool', id: 'wake-call', name: 'mcp__swarm_voice__swarm_read' };
  };
  for await (const _ of f.hooks.get('turn.step')(f.$, turn, stream)) {}
  const tool = { tool: 'mcp__swarm_voice__swarm_read', tool_use_id: 'wake-call', session: 'worker' };
  const invoke = next => f.hooks.get('tool.call')(f.$, tool, next);
  const complete = () => f.hooks.get('turn.complete')(f.$, turn, f.next);
  const events = () => f.calls.filter(c => c.path === '/manager-tool-complete' ||
    c.path === '/turn' && c.body.turn.state === 'completed' ||
    c.path === '/manager-idle' && c.body.turn_id === turn.turnId);
  return { ...f, invoke, complete, events };
}
{
  const f = await workerWake();
  let release, entered, effects = 0;
  const started = new Promise(resolve => { entered = resolve; });
  f.response('/manager-tool-complete', () => new Promise(resolve => { release = resolve; entered(); }));
  const effect = async event => { effects++; return event; };
  effect.signal = f.next.signal;
  const running = f.invoke(effect);
  await started;
  assert((await f.invoke(effect)).deny, 'a concurrent callback invoked the same tool twice');
  const end = f.complete();
  const heartbeat = f.tick();
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(f.events().map(c => c.path), ['/manager-tool-complete']);
  release({ok:true, text:'null'});
  await Promise.all([running, end, heartbeat]);
  assert.deepEqual(f.events().map(c => c.path), ['/manager-tool-complete', '/turn', '/manager-idle']);
  assert.equal(effects, 1);
}
{
  const f = await workerWake();
  const failed = f.catches.get('tool.call');
  const event = {tool:'mcp__swarm_voice__swarm_read'};
  assert(failed(f.$, event, () => assert.fail('failed hook allowed an unproved tool')).deny);
  const cached = () => 'prior result';
  cached.called = true;
  assert.equal(failed(f.$, event, cached), 'prior result');
}
for (const fault of ['lost response', 'heartbeat expired']) {
  const f = await workerWake();
  f.response('/manager-tool-complete', async () => {
    if (fault === 'lost response') throw new Error('lost reply');
    return {ok:false, status:503, text:'null'};
  });
  await f.invoke(f.next);
  assert(!f.canceled());
  assert((await f.invoke(f.next)).deny);
  await f.complete();
  assert(!f.events().some(c => c.path === '/turn'));
  f.response('/manager-tool-complete', async () => ({ok:true, text:'null'}));
  await f.tick();
  const receipts = f.events().filter(c => c.path === '/manager-tool-complete');
  assert(receipts.length >= 2);
  assert(receipts.every(c => JSON.stringify(c.body) === JSON.stringify(receipts[0].body)));
  assert.equal(f.calls.filter(c => c.path === '/manager-tool').length, 1);
  assert.deepEqual(f.events().slice(-3).map(c => c.path), ['/manager-tool-complete', '/turn', '/manager-idle']);
}
{
  const f = await workerWake();
  let finish, entered;
  const started = new Promise(resolve => { entered = resolve; });
  const effect = async event => {
    event.session = 'mutated downstream';
    entered();
    await new Promise(resolve => { finish = resolve; });
  };
  effect.signal = f.next.signal;
  const running = f.invoke(effect);
  await started;
  await f.complete();
  await f.tick();
  assert.deepEqual(f.events(), []);
  finish();
  await running;
  assert.deepEqual(f.events().map(c => c.path), ['/manager-tool-complete', '/turn', '/manager-idle']);
  assert.equal(f.events()[0].body.call.arguments.session, 'worker');
}
for (const fault of ['refused', 'retired']) {
  const f = await workerWake();
  f.response('/manager-tool-complete', async () => {
    if (fault === 'retired') throw new Error('lost response');
    return {ok:false, text:'null'};
  });
  await f.invoke(f.next);
  if (fault === 'retired') f.setID('replaced');
  await f.tick();
  await f.complete();
  assert(f.canceled());
  assert.deepEqual(f.events().map(c => c.path), ['/manager-tool-complete']);
}
// A stalled host delays the check of a prompt. Waiting for it must not retire the dispatcher.
async function busyPrompt(refusals, status = 503, cancel = false) {
  const f = await fixture(true, true);
  const person = new AbortController();
  f.next.signal = person.signal;
  let left = refusals, asked = 0;
  f.$.clock.sleep = async () => { if (cancel) person.abort(); };
  f.response('/manager-prompt', async () => {
    asked++;
    return left-- > 0 ? {ok:false, status, text:'null'} : {ok:true, status:200, text:'{"nonce":"' + 'a'.repeat(64) + '"}'};
  });
  const event = {text:'[SWARM_MANAGER_INPUT_V1:' + 'a'.repeat(64) + ']\nhello', origin:{kind:'plugin', name:'manager-sender@inline'}};
  const result = await f.hooks.get('prompt.submit')(f.$, event, f.next);
  return { f, event, result, asked: () => asked };
}
{
  const busy = await busyPrompt(3);
  assert.equal(busy.result, busy.event);
  assert.equal(busy.asked(), 4);
  assert(!busy.f.canceled(), 'a busy broker retired the dispatcher');
  const stuck = await busyPrompt(Infinity);
  assert(stuck.result.drop && stuck.f.canceled(), 'an endless hold must still retire');
  assert(stuck.asked() <= 41);
  const canceled = await busyPrompt(1, 503, true);
  assert(canceled.result.drop, 'a prompt canceled while it waited was still submitted');
  assert(!canceled.f.canceled());
  const refused = await busyPrompt(1, 409);
  assert(refused.result.drop && refused.f.canceled());
  assert.equal(refused.asked(), 1);
}
{
  const f = await fixture(true, true);
  let left = 2;
  f.$.clock.sleep = async () => {};
  f.turnReply(async () => left-- > 0 ? {ok:false, status:503, text:'null'} : {ok:true, status:200, text:'null'});
  await f.hooks.get('turn.start')(f.$, {turnId:'main'}, f.next);
  assert(!f.canceled(), 'a busy broker retired the dispatcher at its turn');
}
console.log('plugin lifecycle interleavings passed');

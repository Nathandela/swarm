// Loopback transport probe. Never open an audio device or connect to a Discord account.
'use strict';
const assert = require('node:assert/strict');
const { createRequire } = require('node:module');
const { once } = require('node:events');
const { createInterface } = require('node:readline');
const { setTimeout: delay } = require('node:timers/promises');
const path = require('node:path');
const media = createRequire(path.join(process.argv[2], 'package.json'));
const { WebSocketServer, WebSocket } = media('ws');
const Opus = media('opusscript');
const server = new WebSocketServer({ host: '127.0.0.1', port: 0, maxPayload: 1 << 20 });
const count = 32;
let echoed = 0;
let sessions = 0;

server.on('connection', (peer, request) => {
  assert.equal(++sessions, 1);
  assert.equal(request.url.split('?')[0], '/v1/realtime');
  const session = { id: 'loopback', model: 'fixture', type: 'realtime' };
  const send = value => peer.send(JSON.stringify(value));
  send({ type: 'session.created', session });
  peer.on('message', raw => {
    const m = JSON.parse(raw);
    if (m.type === 'session.update') send({ type: 'session.updated', session });
    if (m.type === 'input_audio_buffer.append') {
      const bytes = Buffer.from(m.audio, 'base64');
      assert.equal(bytes.length, 960);
      // Real deltas need not end at the helper's 20 ms frame boundary.
      for (const segment of [bytes.subarray(0, 240), bytes.subarray(240)]) {
        send({ type: 'response.output_audio.delta', response_id: 'r', item_id: 'i',
          output_index: 0, content_index: 0, delta: segment.toString('base64') });
      }
      echoed++;
    }
  });
});

async function trial({ socket, threadId }) {
  assert.equal(socket, path.join(process.cwd(), '..', 'state', 'rust-v1', 'c0d3c01dc0d3c01dc0d3c01d', 'b'));
  assert.match(threadId, /^[a-f0-9-]{36}$/);
  const { pcmFrame, frameBytes, frameSamples } = await import(process.argv[2] + '/media.mjs');
  const local = new Opus(24000, 1, Opus.Application.VOIP);
  const discord = new Opus(48000, 1, Opus.Application.VOIP);
  const ws = new WebSocket('ws+unix:' + socket + ':/rpc', { perMessageDeflate: false, maxPayload: 1 << 20 });
  const frames = [];
  let seq = 0;
  let buffered = Buffer.alloc(0);
  const pending = [];
  const times = [];
  const recv = async () => {
    if (!frames.length) await once(ws, 'message');
    const e = frames.shift();
    assert(!e.error && e.method !== 'thread/realtime/error', 'native voice method failed');
    if (e.method?.startsWith('thread/realtime/')) assert.equal(e.params.threadId, threadId);
    return e;
  };
  const send = (method, params, id) => ws.send(JSON.stringify({ id, method, params }));
  ws.on('message', raw => frames.push(JSON.parse(raw)));
  async function rpc(method, params) {
    send(method, params, ++seq);
    for (;;) {
      const m = await recv();
      if (m.id === seq) return m.result;
    }
  }
  try {
    await once(ws, 'open');
    await rpc('initialize', {clientInfo: {name: 'swarm_fixture', version: '1'},
      capabilities: {experimentalApi: true, requestAttestation: false}});
    send('initialized', {});
    const {thread} = await rpc('thread/resume', {threadId, excludeTurns: true});
    assert.equal(thread.id, threadId);
    assert.equal(thread.cwd, process.cwd());
    assert.equal(thread.status.type, 'idle');
    send('thread/realtime/start', {threadId, outputModality:'audio', includeStartupContext:false,
      realtimeSessionId:'loopback', version:'v2', transport:{type:'websocket'}}, ++seq);
    let started = false, accepted = false;
    while (!(started && accepted)) {
      const e = await recv();
      if (e.id === seq) accepted = true;
      if (e.method === 'thread/realtime/started') {
        assert.equal(e.params.realtimeSessionId, 'loopback');
        started = true;
      }
    }
    for (let i = 0; i < count; i++) {
      const tone = Buffer.alloc(2 * frameBytes);
      for (let j = 0; j < 2 * frameSamples; j++) {
        tone.writeInt16LE(Math.round(Math.sin((j + i * 960) * 2 * Math.PI * 500 / 48000) * 14000), j * 2);
      }
      const input = local.decode(discord.encode(tone, 2 * frameSamples));
      const data = input.toString('base64');
      assert.deepEqual(pcmFrame(data), input);
      pending.push({input, at:performance.now()});
      send('thread/realtime/appendAudio', {threadId, audio:{data, numChannels:1, sampleRate:24000, samplesPerChannel:frameSamples}}, ++seq);
      await delay(20);
      while (pending.length && (frames.length || pending.length === 5 || i === count - 1)) {
        const m = await recv();
        if (m.method !== 'thread/realtime/outputAudio/delta') continue;
        const audio = m.params.audio;
        assert.equal(audio.sampleRate, 24000);
        assert.equal(audio.numChannels, 1);
        const part = Buffer.from(audio.data, 'base64');
        assert(part.length && !(part.length % 2) && part.length <= 6 * frameBytes);
        assert.equal(audio.samplesPerChannel ?? part.length / 2, part.length / 2);
        buffered = Buffer.concat([buffered, part]);
        while (buffered.length >= frameBytes) {
          const {input, at} = pending.shift();
          const frame = buffered.subarray(0,frameBytes);
          assert.deepEqual(frame, input);
          const output = discord.decode(local.encode(frame, frameSamples));
          assert.equal(output.length, 2 * frameBytes);
          assert(output.some(value => value !== 0));
          times.push(performance.now() - at);
          buffered = buffered.subarray(frameBytes);
        }
      }
    }
    assert.equal(buffered.length,0);
    assert.equal(echoed,count);
    assert.equal(times.length,count);
    send('thread/realtime/stop', {threadId}, ++seq);
    let stopped = false, closed = false;
    while (!(stopped && closed)) {
      const e = await recv();
      assert.notEqual(e.method,'thread/realtime/outputAudio/delta');
      stopped ||= e.id === seq;
      closed ||= e.method === 'thread/realtime/closed';
    }
    times.sort((a,b)=>a-b);
    console.log(JSON.stringify({frames:count, exact:true, stopped:true,
      loopbackWith20msPacingP95Ms:Math.round(times[Math.ceil(count*.95)-1])}));
  } finally {
    local.delete();
    discord.delete();
    ws.close();
    server.close();
  }
}
server.once('listening', () => console.log(server.address().port));
const commands = createInterface({input:process.stdin});
commands.once('line', command => {
  commands.close();
  trial(JSON.parse(command)).catch(error => { console.error(error); process.exitCode = 1; });
});
